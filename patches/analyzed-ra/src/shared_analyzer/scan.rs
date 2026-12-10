use super::*;

pub(super) struct ScanScope {
    entries: Vec<vfs::loader::Entry>,
    roots: BTreeMap<VfsPath, bool>,
}

impl ScanScope {
    pub(super) fn new(mut entries: Vec<vfs::loader::Entry>, roots: Vec<(VfsPath, bool)>) -> Self {
        if cfg!(windows) {
            let normalize = |paths: &mut [AbsPathBuf]| {
                for path in paths {
                    *path = normalize_vfs_path(&VfsPath::from(path.clone()))
                        .as_path()
                        .unwrap()
                        .to_owned();
                }
            };
            for entry in &mut entries {
                match entry {
                    vfs::loader::Entry::Files(files) => normalize(files),
                    vfs::loader::Entry::Directories(dirs) => {
                        normalize(&mut dirs.include);
                        normalize(&mut dirs.exclude);
                    }
                }
            }
        }
        Self {
            entries,
            roots: roots
                .into_iter()
                .map(|(p, exists)| (normalize_vfs_path(&p), exists))
                .collect(),
        }
    }

    fn covers(&self, path: &VfsPath) -> bool {
        let path = normalize_vfs_path(path);
        self.roots.contains_key(&path)
            || path
                .as_path()
                .is_some_and(|p| self.entries.iter().any(|entry| entry.contains_file(p)))
    }
}

#[derive(Default)]
struct Observations {
    confirmed: BTreeSet<VfsPath>,
    committed: Vec<(usize, Arc<ScanScope>)>,
}

#[derive(Default)]
pub(super) struct Scans {
    next: u64,
    active: BTreeMap<u64, Observations>,
    commits: Arc<Mutex<()>>,
}

impl Scans {
    pub(super) fn confirm(&mut self, path: &VfsPath) {
        for scan in self.active.values_mut() {
            scan.confirmed.insert(path.clone());
        }
    }
}

pub(super) struct Scan<'a> {
    world: &'a Mutex<SharedWorld>,
    id: u64,
    pub(super) file_ids: Arc<SharedBaseFileIds>,
}

impl Drop for Scan<'_> {
    fn drop(&mut self) {
        self.world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scans
            .active
            .remove(&self.id);
    }
}

impl<'a> Scan<'a> {
    pub(super) fn start(world: &'a Mutex<SharedWorld>) -> anyhow::Result<Self> {
        let mut state = lock_world(world)?;
        let scans = &mut state.scans;
        let id = scans.next;
        scans.next += 1;
        scans.active.insert(id, Observations::default());
        Ok(Self {
            world,
            id,
            file_ids: Arc::clone(&state.base_file_ids),
        })
    }

    pub(super) fn commit(
        self,
        mut loads: Vec<PreparedWorkspaceLoad>,
        config: &SharedAnalyzerConfig,
        reload: Option<&[ProcMacroSpawnKey]>,
    ) -> anyhow::Result<Vec<usize>> {
        let (commits, files, access) = {
            let world = lock_world(self.world)?;
            (
                world.scans.commits.clone(),
                world.base_file_access(),
                world.access(),
            )
        };
        // Another scan cannot introduce new conflicts during the reread. Saves can still finish.
        let _commit = commits
            .lock()
            .map_err(|e| anyhow::anyhow!("workspace scan commit mutex is poisoned: {e}"))?;
        let conflicts = {
            let world = lock_world(self.world)?;
            let db = world.host.raw_database();
            let observed = &world.scans.active[&self.id];
            let mut paths = BTreeSet::new();
            for (i, load) in loads.iter().enumerate() {
                for (index, scope) in &observed.committed {
                    load.conflicts(
                        &world.loaded_workspaces[*index],
                        scope,
                        &mut paths,
                        |id, text| db.file_text(id).text(db).as_ref() == text,
                    );
                }
                for prev in &loads[..i] {
                    load.conflicts(&prev.workspace, &prev.scope, &mut paths, |id, text| {
                        prev.texts.get(&id).and_then(Option::as_deref) == Some(text)
                    });
                }
            }
            paths.retain(|p| !observed.confirmed.contains(p));
            paths
        };
        let mut reread = BTreeMap::new();
        for path in conflicts {
            let bytes = match std::fs::read(path.as_path().unwrap()) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            reread.insert(path.clone(), SharedBaseFileChange::from_bytes(path, bytes));
        }
        let _files = files
            .lock()
            .map_err(|e| anyhow::anyhow!("shared base-file mutex is poisoned: {e}"))?;
        let _writer = access.write(self.world, None);
        let mut world = lock_world(self.world)?;
        let Observations {
            confirmed,
            committed,
        } = world.scans.active.remove(&self.id).unwrap();
        reread.retain(|p, _| !confirmed.contains(p));
        let revision = world.input_generation.load(Ordering::SeqCst);
        let mut rebuild = BTreeSet::new();
        if !reread.is_empty() {
            for (path, file) in &reread {
                let key = path.to_string();
                for index in world.base_file_workspaces(&[], &file.path, path, &key) {
                    let files = &world.loaded_workspaces[index]._vfs;
                    if files.file_id(&key).is_some_and(|id| files.exists(id)) != file.exists {
                        rebuild.insert(index);
                    }
                }
            }
            world.apply_base_file_changes(
                &[],
                reread.iter().map(|(p, f)| (p.clone(), f.clone())).collect(),
            )?;
        }
        for path in confirmed {
            if loads.iter().any(|l| {
                l.scope.covers(&path) || l.workspace._vfs.file_id(&path.to_string()).is_some()
            }) {
                let file = world.disk_file(&path);
                reread.insert(path, file);
            }
        }
        for (index, scope) in committed {
            for (path, file) in &reread {
                if scope
                    .roots
                    .get(path)
                    .is_some_and(|existed| *existed != file.exists)
                {
                    let key = path.to_string();
                    let id = world.base_file_ids.resolve(key.clone());
                    world.loaded_workspaces[index].set_disk_file(id, &key, file);
                    rebuild.insert(index);
                }
            }
        }
        let mut pending = Vec::new();
        for index in rebuild {
            let ws = &mut world.loaded_workspaces[index];
            let ready = ws.input.proc_macros_loaded;
            ws.rebuild_scanned_graph(config);
            if ready && !ws.input.proc_macros_loaded {
                pending.push(index);
            }
        }
        let scopes: Vec<_> = loads
            .iter_mut()
            .map(|load| {
                load.reconcile(&world.base_file_ids, &reread, config);
                load.scope.clone()
            })
            .collect();
        let indexes = world.commit_workspace_batch(loads, reload, config)?;
        if !pending.is_empty() {
            world.notify_workspace_updates(0, &pending);
        }
        for scan in world.scans.active.values_mut() {
            scan.committed
                .extend(indexes.iter().copied().zip(scopes.iter().cloned()));
        }
        if world.input_generation.load(Ordering::SeqCst) != revision {
            ide_db::gc::changed();
        }
        Ok(indexes)
    }
}

fn lock_world(
    world: &Mutex<SharedWorld>,
) -> anyhow::Result<std::sync::MutexGuard<'_, SharedWorld>> {
    world
        .lock()
        .map_err(|e| anyhow::anyhow!("shared world mutex is poisoned: {e}"))
}

impl SharedWorld {
    fn disk_file(&self, path: &VfsPath) -> SharedBaseFileChange {
        let key = path.to_string();
        let db = self.host.raw_database();
        for ws in &self.loaded_workspaces {
            if let Some(id) = ws._vfs.file_id(&key)
                && ws._vfs.exists(id)
            {
                let line_endings = ws.line_endings.get(&id).copied();
                return SharedBaseFileChange {
                    path: path.clone(),
                    exists: true,
                    line_endings,
                    text: line_endings.map(|_| db.file_text(id).text(db).to_string()),
                };
            }
        }
        let external = self.external_files.get(path);
        let (text, line_endings) = external.cloned().unwrap_or_default();
        SharedBaseFileChange {
            path: path.clone(),
            exists: external.is_some(),
            text,
            line_endings,
        }
    }
}

impl PreparedWorkspaceLoad {
    fn conflicts(
        &self,
        other: &LoadedWorkspace,
        scope: &ScanScope,
        paths: &mut BTreeSet<VfsPath>,
        equal: impl Fn(FileId, &str) -> bool,
    ) {
        let ws = &self.workspace;
        for (id, p) in ws._vfs.iter() {
            if !other._vfs.contains_file(id) && !scope.covers(p) {
                continue;
            }
            if ws._vfs.exists(id) != other._vfs.exists(id)
                || ws.line_endings.get(&id) != other.line_endings.get(&id)
                || self
                    .texts
                    .get(&id)
                    .and_then(Option::as_deref)
                    .is_some_and(|text| !equal(id, text))
            {
                paths.insert(normalize_vfs_path(p));
            }
        }
        for (id, p) in other._vfs.iter() {
            if other._vfs.exists(id) && !ws._vfs.contains_file(id) && self.scope.covers(p) {
                paths.insert(normalize_vfs_path(p));
            }
        }
    }

    fn reconcile(
        &mut self,
        ids: &SharedBaseFileIds,
        changes: &BTreeMap<VfsPath, SharedBaseFileChange>,
        config: &SharedAnalyzerConfig,
    ) {
        let ws = &mut self.workspace;
        for (path, file) in changes {
            let key = path.to_string();
            let id = ws._vfs.file_id(&key);
            if id.is_none() && !self.scope.covers(&file.path) {
                continue;
            }
            let id = id.unwrap_or_else(|| ids.resolve(key.clone()));
            ws.set_disk_file(id, &key, file);
            self.texts.insert(id, file.text.clone());
        }
        if self.scope.roots.iter().any(|(path, exists)| {
            ws._vfs
                .file_id(&path.to_string())
                .is_some_and(|id| ws._vfs.exists(id))
                != *exists
        }) {
            ws.rebuild_scanned_graph(config);
        }
    }
}

impl LoadedWorkspace {
    fn rebuild_scanned_graph(&mut self, config: &SharedAnalyzerConfig) {
        let (graph, paths) = self.workspace.to_crate_graph(
            &mut |path| self._vfs.existing_file_id(path),
            &config.cargo_config.extra_env,
        );
        let state = metadata_proc_macro_state(config);
        let mut macros = collect_proc_macros(
            &None,
            paths.clone(),
            &config.load.key.ignored_proc_macros,
            state,
            &|_| {},
        );
        let previous: FxHashMap<_, _> = self
            .input
            .proc_macros
            .iter()
            .filter_map(|(id, result)| Some((self.input.proc_macro_paths.get(id)?, result)))
            .collect();
        let mut ready = true;
        for (id, result) in &mut macros {
            if let Some(old) = previous.get(&paths[id]) {
                result.clone_from(old);
                ready &= self.input.proc_macros_loaded;
            } else {
                ready &= state == ProcMacroLoadState::Disabled;
            }
        }
        self.input.proc_macros = macros;
        self.input.proc_macros_loaded = ready;
        self.input.crate_graph = graph;
        self.input.proc_macro_paths = paths;
    }
}
