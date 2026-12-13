use super::*;

impl SharedWorld {
    pub(super) fn proc_macro_reload_keys(&self, ids: &[WorkspaceId]) -> Vec<ProcMacroSpawnKey> {
        let mut keys = Vec::new();
        for ws in self.loaded_workspaces_in(ids) {
            if let Some(key) = ws.input.proc_macro_source.key()
                && !keys.contains(key)
            {
                keys.push(key.clone());
            }
        }
        keys
    }

    pub(super) fn proc_macro_clients(&self) -> Vec<SharedProcMacroClient> {
        self.loaded_workspaces
            .values()
            .filter_map(|ws| {
                let source = &ws.input.proc_macro_source;
                Some((
                    source.key()?.clone(),
                    source.client.as_ref()?.as_ref().ok()?.clone(),
                ))
            })
            .collect()
    }

    pub(super) fn proc_macro_clients_for(
        &self,
        workspace_ids: &[WorkspaceId],
    ) -> Vec<Option<anyhow::Result<ProcMacroClient>>> {
        workspace_ids
            .iter()
            .map(|index| {
                self.loaded_workspaces[index]
                    .input
                    .proc_macro_source
                    .server()
                    .map(|client| client.map_err(anyhow::Error::new))
            })
            .collect()
    }

    pub(super) fn build_data_snapshot(
        &self,
        workspace_ids: &[WorkspaceId],
        workspaces: &[ProjectWorkspace],
        build_scripts: &[anyhow::Result<WorkspaceBuildScripts>],
        scope: BuildDataScope,
    ) -> anyhow::Result<Option<BuildDataSnapshot>> {
        if workspace_ids.len() != workspaces.len() || workspaces.len() != build_scripts.len() {
            anyhow::bail!("shared build-data response is inconsistent");
        }

        let mut updated_workspaces = FxHashMap::default();
        for ((index, workspace), build_scripts) in
            workspace_ids.iter().zip(workspaces).zip(build_scripts)
        {
            let loaded = &self.loaded_workspaces[index].workspace;
            if !matches!(
                workspace.kind,
                ProjectWorkspaceKind::DetachedFile { cargo: None, .. }
            ) && !loaded.eq_ignore_build_data(workspace)
            {
                return Ok(None);
            }
            let mut workspace = workspace.clone();
            workspace.set_build_scripts(build_scripts.as_ref().ok().cloned().unwrap_or_default());
            updated_workspaces.insert(index, workspace);
        }

        let operation_keys = match scope {
            BuildDataScope::Normal => None,
            BuildDataScope::Reload(keys) => Some((false, keys)),
            BuildDataScope::Rebuild => Some((true, self.proc_macro_reload_keys(workspace_ids))),
        };
        let keys = operation_keys.as_ref().map(|(_, keys)| keys.as_slice());
        let workspaces = self
            .proc_macro_ids(workspace_ids, keys)
            .into_iter()
            .map(|id| {
                let loaded = &self.loaded_workspaces[&id];
                let update = updated_workspaces
                    .remove(&id)
                    .map(|ws| (ws, loaded._vfs.clone()));
                BuildDataWorkspace {
                    load: loaded.load.clone(),
                    id,
                    update,
                    source: loaded.input.proc_macro_source.clone(),
                }
            })
            .collect();
        Ok(Some(BuildDataSnapshot {
            workspaces,
            operation_keys,
        }))
    }

    pub(super) fn commit_build_data(
        &mut self,
        prepared: &mut PreparedBuildData,
    ) -> anyhow::Result<bool> {
        if prepared.workspaces.iter().any(|p| {
            p.graph.as_ref().is_some_and(|g| {
                self.loaded_workspaces
                    .get(&p.id)
                    .is_some_and(|ws| !Arc::ptr_eq(&ws._vfs, &g.files))
            })
        }) {
            return Ok(false);
        }
        for prepared in prepared.workspaces.drain(..) {
            let Some(loaded) = self.loaded_workspaces.get_mut(&prepared.id) else {
                continue;
            };
            if let Some(graph) = prepared.graph {
                loaded.workspace = graph.workspace;
                loaded.input.source_root_config = graph.source_root_config;
                loaded.input.crate_graph = graph.crate_graph;
                loaded.input.build_data_loaded = true;
            }
            loaded.input.proc_macros = prepared.macros;
            loaded.input.proc_macros_loaded = loaded.load.macro_state()
                == ProcMacroLoadState::Disabled
                || prepared.source.paths.is_empty();
            loaded.summary.proc_macro_server =
                prepared.source.client.as_ref().is_some_and(Result::is_ok);
            loaded.input.proc_macro_source = prepared.source;
        }
        self.apply_base_inputs(Vec::new(), Default::default())?;
        Ok(true)
    }

    fn proc_macro_ids(
        &self,
        ids: &[WorkspaceId],
        reload_keys: Option<&[ProcMacroSpawnKey]>,
    ) -> Vec<WorkspaceId> {
        let mut targets = ids.to_vec();
        if let Some(keys) = reload_keys {
            targets.extend(
                self.loaded_workspaces
                    .iter()
                    .filter(|(id, ws)| {
                        !ids.contains(id)
                            && ws
                                .input
                                .proc_macro_source
                                .key()
                                .is_some_and(|key| keys.contains(key))
                    })
                    .map(|(id, _)| id.clone()),
            );
        }
        targets
    }

    pub(super) fn build_data_pending(&self, workspace_ids: &[WorkspaceId]) -> bool {
        workspace_ids.iter().any(|index| {
            self.loaded_workspaces
                .get(index)
                .is_some_and(|workspace| !workspace.input.build_data_loaded)
        })
    }

    pub(super) fn proc_macros_pending(
        &self,
        workspace_ids: &[WorkspaceId],
        reload_keys: Option<&[ProcMacroSpawnKey]>,
    ) -> bool {
        self.proc_macro_ids(workspace_ids, reload_keys)
            .into_iter()
            .any(|index| {
                let Some(workspace) = self.loaded_workspaces.get(&index) else {
                    return false;
                };
                workspace.input.build_data_loaded && !workspace.input.proc_macros_loaded
            })
    }

    pub(super) fn proc_macro_load_request(
        &self,
        workspace_ids: &[WorkspaceId],
        reload_keys: Option<&[ProcMacroSpawnKey]>,
    ) -> Option<SharedProcMacroLoadRequest> {
        let workspace_ids = self.proc_macro_ids(workspace_ids, reload_keys);
        let workspaces = workspace_ids
            .iter()
            .filter_map(|index| {
                let workspace = self.loaded_workspaces.get(index)?;
                let pending =
                    workspace.input.build_data_loaded && !workspace.input.proc_macros_loaded;
                pending.then(|| {
                    (
                        index.clone(),
                        workspace.input.proc_macro_source.clone(),
                        workspace.load.clone(),
                    )
                })
            })
            .collect::<Vec<_>>();
        (!workspaces.is_empty()).then(|| SharedProcMacroLoadRequest { workspaces })
    }

    pub(super) fn commit_proc_macro_load(
        &mut self,
        response: SharedProcMacroLoadResponse,
    ) -> anyhow::Result<bool> {
        if response.workspaces.iter().any(|(id, source, _)| {
            self.loaded_workspaces
                .get(id)
                .is_some_and(|ws| !Arc::ptr_eq(&ws.input.proc_macro_source, source))
        }) {
            return Ok(false);
        }
        if response.workspaces.is_empty() {
            return Ok(true);
        }
        for (index, _, proc_macros) in response.workspaces {
            let Some(workspace) = self.loaded_workspaces.get_mut(&index) else {
                continue;
            };
            workspace.input.proc_macros = proc_macros;
            workspace.input.proc_macros_loaded = true;
        }

        self.apply_base_inputs(Vec::new(), Default::default())?;
        Ok(true)
    }

    fn inputs_changed(&mut self, affected: impl Fn(&Self, &WorkspaceUpdate) -> bool) {
        ide_db::gc::changed();
        for overlay in self.session_overlays.values_mut() {
            overlay.view.take();
        }
        for view in self
            .workspace_updates
            .values()
            .filter(|view| affected(self, view))
        {
            view.generation.fetch_add(1, Ordering::SeqCst);
            _ = view.sender.try_send(());
        }
    }

    pub(super) fn access(&self) -> Arc<SharedWorldAccess> {
        Arc::clone(&self.access)
    }

    pub(super) fn base_file_access(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.base_file_access)
    }

    pub(super) fn load_workspace(
        source: SharedAnalyzerWorkspaceLoadSource,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<ProjectWorkspace> {
        match source {
            SharedAnalyzerWorkspaceLoadSource::Project(project) => match project {
                crate::config::LinkedProject::ProjectManifest(manifest) => {
                    ProjectWorkspace::load(manifest, &config.load.cargo, progress)
                }
                crate::config::LinkedProject::InlineProjectJson(project) => Ok(
                    ProjectWorkspace::load_inline(project, &config.load.cargo, progress),
                ),
            },
            SharedAnalyzerWorkspaceLoadSource::DetachedFile(file) => {
                ProjectWorkspace::load_detached_file(&file, &config.load.cargo)
            }
        }
    }

    pub(super) fn prepare_loaded_workspace(
        id: WorkspaceId,
        workspace: ProjectWorkspace,
        config: &SharedAnalyzerConfig,
        rejected_proc_macro_clients: &[Arc<ProcMacroClient>],
        proc_macro_state: ProcMacroLoadState,
        base_file_ids: &SharedBaseFileIds,
    ) -> anyhow::Result<PreparedWorkspaceLoad> {
        let manifest_path = workspace
            .manifest()
            .map(ToString::to_string)
            .unwrap_or_else(|| workspace.workspace_root().to_string());
        let summary_root = workspace.workspace_root().to_string();
        let packages = workspace.n_packages();
        let load_config = config.load.to_load_cargo_config();
        let mut source = ProcMacroSource {
            key: proc_macro_spawn_key(&workspace, &config.load.cargo, &load_config),
            client: None,
            paths: ProcMacroPaths::default(),
        };
        source.bind(config.load.processes, rejected_proc_macro_clients);
        let session_workspace = workspace.clone();
        let loaded = load_workspace_change(
            workspace,
            &config.load.cargo.extra_env,
            &load_config,
            &config.load.key.ignored_proc_macros,
            source.server(),
            proc_macro_state,
            |_, path| base_file_ids.resolve(path_key(path)),
        )?;
        let files = loaded.vfs.iter().count();
        let line_endings = loaded
            .file_id_map
            .iter()
            .filter_map(|(&local, &shared)| {
                loaded
                    .vfs
                    .line_endings(local)
                    .map(|endings| (shared, endings))
            })
            .collect();
        let proc_macro_server = loaded.proc_macro_server.as_ref().is_some_and(Result::is_ok);
        let proc_macros_loaded = proc_macro_state != ProcMacroLoadState::NotYetBuilt
            || loaded.proc_macro_paths.is_empty();

        source.paths = loaded.proc_macro_paths;
        Ok(PreparedWorkspaceLoad {
            id,
            scope: Arc::new(scan::ScanScope::new(loaded.entries, loaded.graph_roots)),
            texts: loaded.file_texts.into_iter().collect(),
            workspace: LoadedWorkspace {
                load: config.load.clone(),
                summary: WorkspaceSummary {
                    root: summary_root,
                    manifest: manifest_path,
                    packages,
                    files,
                    proc_macro_server,
                },
                root_path: path_key(&VfsPath::from(
                    session_workspace.workspace_root().to_path_buf(),
                )),
                workspace: session_workspace,
                input: LoadedWorkspaceInput {
                    source_root_config: loaded.source_root_config,
                    crate_graph: loaded.crate_graph,
                    proc_macro_source: Arc::new(source),
                    proc_macros: loaded.proc_macros,
                    proc_macros_loaded,
                    build_data_loaded: !config.load.key.load_out_dirs_from_check,
                },
                _vfs: Arc::new(LoadedWorkspaceFiles::from_vfs(
                    &loaded.vfs,
                    &loaded.file_id_map,
                )),
                line_endings: Arc::new(line_endings),
                build_inputs: Arc::new(()),
                immutable: loaded.immutable,
                crates: Default::default(),
                source_root_parent_map: Default::default(),
            },
        })
    }

    fn invalidate_proc_macro_groups(&mut self, ids: &[WorkspaceId], keys: &[ProcMacroSpawnKey]) {
        for (id, workspace) in &mut self.loaded_workspaces {
            let source = &mut workspace.input.proc_macro_source;
            if ids.contains(id) || !source.key().is_some_and(|key| keys.contains(key)) {
                continue;
            }
            Arc::make_mut(source).client = None;
            workspace.input.proc_macros = source.pending(&workspace.load);
            workspace.input.proc_macros_loaded = source.paths.is_empty();
            workspace.summary.proc_macro_server = false;
        }
    }

    pub(super) fn commit_workspace_batch(
        &mut self,
        loaded: Vec<PreparedWorkspaceLoad>,
        reload_keys: Option<&[ProcMacroSpawnKey]>,
    ) -> anyhow::Result<()> {
        let mut changed_files = rustc_hash::FxHashSet::default();
        let mut indexes = Vec::with_capacity(loaded.len());
        let mut file_texts = Vec::new();
        for loaded in loaded {
            let index = &loaded.id;
            if self.loaded_workspaces.contains_key(index) {
                let old_files = Arc::clone(&self.loaded_workspaces[index]._vfs);
                let old_line_endings = Arc::clone(&self.loaded_workspaces[index].line_endings);
                let mut workspace = loaded.workspace;
                self.preserve_workspace_files(&mut workspace, &old_files, &old_line_endings);
                let old = &mut self.loaded_workspaces[index];
                if old.line_endings != workspace.line_endings {
                    changed_files.extend(
                        old.line_endings
                            .keys()
                            .chain(workspace.line_endings.keys())
                            .filter(|id| old.line_endings.get(id) != workspace.line_endings.get(id))
                            .copied(),
                    );
                }
                workspace.crates = std::mem::take(&mut old.crates);
                workspace.source_root_parent_map = std::mem::take(&mut old.source_root_parent_map);
                *old = workspace;
            } else {
                self.loaded_workspaces
                    .insert(index.clone(), loaded.workspace);
            }
            file_texts.extend(loaded.texts);
            indexes.push(loaded.id);
        }

        if let Some(keys) = reload_keys {
            self.invalidate_proc_macro_groups(&indexes, keys);
        }
        self.apply_base_inputs(file_texts, changed_files)
    }

    fn preserve_workspace_files(
        &self,
        workspace: &mut LoadedWorkspace,
        old_files: &LoadedWorkspaceFiles,
        old_line_endings: &BTreeMap<FileId, LineEndings>,
    ) {
        let files = Arc::make_mut(&mut workspace._vfs);
        let line_endings = Arc::make_mut(&mut workspace.line_endings);
        for (&file_id, file) in &old_files.files_by_id {
            if !files.contains_file(file_id) {
                files.insert(file_id, file.key.clone(), file.path.clone(), file.exists);
                if let Some(&endings) = old_line_endings.get(&file_id) {
                    line_endings.insert(file_id, endings);
                }
            }
        }

        workspace.summary.files = files.files_by_id.len();
    }

    pub(super) fn apply_base_inputs(
        &mut self,
        file_texts: Vec<(FileId, Option<String>)>,
        mut changed_files: rustc_hash::FxHashSet<FileId>,
    ) -> anyhow::Result<()> {
        let mut change = ChangeWithProcMacros::default();
        let mut crate_graph = CrateGraphBuilder::default();
        let mut proc_macros = ProcMacrosBuilder::default();
        let mut workspace_crates = Vec::with_capacity(self.loaded_workspaces.len());

        for ws in self.loaded_workspaces.values() {
            let input = &ws.input;
            let mut graph = input.crate_graph.clone();
            let source = &input.proc_macro_source;
            for (id, result) in &input.proc_macros {
                let artifact = result.as_ref().map_err(Clone::clone).map(|macros| {
                    let client = source
                        .client
                        .as_ref()
                        .and_then(|c| c.as_ref().ok())
                        .expect("loaded macros have a server");
                    let (_, path) = source.paths[id]
                        .as_ref()
                        .expect("loaded macros have a library");
                    let attributes = ws.load.key.expand_proc_attr_macros
                        || !macros
                            .iter()
                            .any(|it| it.kind == load_cargo::ProcMacroKind::Attr);
                    let disabled = macros
                        .iter()
                        .filter(|it| it.disabled)
                        .map(|it| it.name.as_str().into())
                        .collect();
                    ide_db::base_db::ProcMacroLibrary {
                        path: path.clone(),
                        attributes,
                        disabled,
                        server: ide_db::base_db::ProcMacroServer::new(client),
                    }
                });
                graph.set_proc_macro(*id, Some(triomphe::Arc::new(artifact)));
            }
            let crate_id_map = crate_graph.extend(graph, &mut ProcMacroPaths::default());
            for (crate_id, proc_macro) in &input.proc_macros {
                if let Some(crate_id) = crate_id_map.get(crate_id).copied() {
                    proc_macros.insert(crate_id, proc_macro.clone());
                }
            }
            workspace_crates.push(crate_id_map);
        }

        change.set_crate_graph(crate_graph);
        change.set_proc_macros(proc_macros);
        let db = self.host.raw_database();
        for (file_id, text) in file_texts {
            let known = self
                .loaded_workspaces
                .values()
                .find_map(|ws| ws._vfs.path(file_id))
                .is_some_and(|p| {
                    self.applied_source_roots
                        .get(self.roots.slot(p).0 as usize)
                        .is_some_and(|r| r.path_for_file(&file_id).is_some())
                });
            if !known
                || db.file_text(file_id).text(db).as_ref() != text.as_deref().unwrap_or_default()
            {
                changed_files.insert(file_id);
                change.change_file(file_id, text);
            }
        }

        let mut parents_changed = rustc_hash::FxHashSet::default();
        let roots = self
            .roots
            .configure(&mut self.loaded_workspaces, &mut parents_changed);
        self.base_root_count = roots.len();
        self.apply_source_roots(roots);
        let ids = self.apply_crate_graph(change);
        let db = self.host.raw_database();
        let mut dirty = FxHashMap::<WorkspaceId, rustc_hash::FxHashSet<FileId>>::default();
        for ((idx, workspace), builders) in self.loaded_workspaces.iter_mut().zip(workspace_crates)
        {
            let crates: FxHashMap<_, _> = builders
                .values()
                .map(|id| {
                    let krate = ids[id];
                    (krate, db.crate_revision(krate))
                })
                .collect();
            if crates != workspace.crates {
                for krate in crates.keys().chain(workspace.crates.keys()) {
                    if crates.get(krate) != workspace.crates.get(krate) {
                        dirty
                            .entry(idx.clone())
                            .or_default()
                            .insert(krate.data(db).root_file_id);
                    }
                }
                workspace.crates = crates;
            }
            for &id in &changed_files {
                if workspace._vfs.contains_file(id) {
                    dirty.entry(idx.clone()).or_default().insert(id);
                }
            }
        }
        self.refresh_base_inputs();
        self.recone_session_overlays()?;
        self.inputs_changed(|world, view| {
            view.workspaces.iter().map(WorkspaceId::new).any(|i| {
                parents_changed.contains(&i)
                    || dirty.get(&i).is_some_and(|files| {
                        files
                            .iter()
                            .any(|&id| !world.file_is_excluded(id, &view.excluded_paths))
                    })
            })
        });
        Ok(())
    }

    pub(super) fn apply_crate_graph(&mut self, change: ChangeWithProcMacros) -> CratesIdMap {
        let db = self.host.raw_database_mut();
        ide_db::base_db::salsa::Database::trigger_cancellation(db);
        change
            .apply(db)
            .expect("shared graph change contains a crate graph")
    }

    pub(super) fn base_file_workspaces(
        &self,
        workspaces: &[WorkspaceId],
        path: &VfsPath,
        normalized: &VfsPath,
        key: &str,
    ) -> Vec<WorkspaceId> {
        self.loaded_workspaces
            .iter()
            .filter(|(index, workspace)| {
                workspace._vfs.file_id(key).is_some()
                    || source_root_for_path(&workspace.input.source_root_config, path).is_some()
                    || source_root_for_path(&workspace.input.source_root_config, normalized)
                        .is_some()
                    || (workspaces.contains(*index)
                        && common_path_prefix_len(key, &workspace.root_path)
                            == workspace.root_path.len())
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(super) fn apply_base_file_changes(
        &mut self,
        workspaces: &[WorkspaceId],
        files: Vec<(VfsPath, SharedBaseFileChange)>,
    ) -> anyhow::Result<()> {
        let revision = self.host.raw_database().nonce_and_revision().1;
        let mut change = ChangeWithProcMacros::default();
        let mut applied = false;
        let mut line_endings_changed = false;
        let mut membership = BTreeMap::<SourceRootId, BTreeMap<FileId, Option<VfsPath>>>::new();
        let mut changed_workspaces = rustc_hash::FxHashSet::default();

        for (normalized_path, file) in files {
            let path = &file.path;
            let file_key = normalized_path.to_string();
            let workspace_ids =
                self.base_file_workspaces(workspaces, path, &normalized_path, &file_key);
            let file_id = workspace_ids
                .iter()
                .find_map(|idx| self.loaded_workspaces[idx]._vfs.file_id(&file_key));
            if workspace_ids.is_empty() || (file_id.is_none() && !file.exists) {
                continue;
            }
            let db = self.host.raw_database();
            let text_changed = file_id.is_none_or(|id| {
                db.file_text(id).text(db).as_ref() != file.text.as_deref().unwrap_or_default()
            });
            let file_id = file_id.unwrap_or_else(|| self.base_file_ids.resolve(file_key.clone()));

            for index in workspace_ids {
                let workspace = &mut self.loaded_workspaces[&index];
                if text_changed
                    || workspace._vfs.exists(file_id) != file.exists
                    || workspace.line_endings.get(&file_id).copied() != file.line_endings
                {
                    changed_workspaces.insert(index);
                }
                if workspace._vfs.exists(file_id) != file.exists {
                    membership
                        .entry(self.roots.slot(&normalized_path))
                        .or_default()
                        .insert(file_id, file.exists.then(|| path.clone()));
                }
                if workspace.line_endings.get(&file_id).copied() != file.line_endings {
                    line_endings_changed = true;
                }
                workspace.set_disk_file(file_id, &file_key, &file);
            }
            change.change_file(file_id, file.text);
            applied = true;
        }

        for (root_id, files) in membership {
            let current = &self.applied_source_roots[root_id.0 as usize];
            let mut set = FileSet::default();
            for id in current.iter().filter(|id| !files.contains_key(id)) {
                set.insert(id, current.path_for_file(&id).unwrap().clone());
            }
            for (id, path) in files {
                if let Some(path) = path {
                    set.insert(id, path);
                }
            }
            let root = if current.is_library {
                SourceRoot::new_library(set)
            } else {
                SourceRoot::new_local(set)
            };
            self.apply_source_root(root_id.0 as usize, root);
        }
        if applied {
            self.host.apply_change(change);
        }
        let changed =
            line_endings_changed || self.host.raw_database().nonce_and_revision().1 != revision;
        if changed {
            for i in &changed_workspaces {
                self.loaded_workspaces[i].build_inputs = Arc::new(());
            }
            if self
                .session_overlays
                .values()
                .any(|overlay| !overlay.files_by_path.is_empty())
            {
                self.recone_session_overlays()?;
            }
            self.inputs_changed(|_, view| {
                view.workspaces
                    .iter()
                    .any(|ws| changed_workspaces.contains(&WorkspaceId::new(ws)))
            });
        }
        Ok(())
    }

    pub(super) fn apply_source_roots(&mut self, roots: Vec<SourceRoot>) {
        let db = self.host.raw_database_mut();
        while self.applied_source_roots.len() > roots.len() {
            let old = self.applied_source_roots.pop().unwrap();
            let id = SourceRootId(self.applied_source_roots.len() as u32);
            let (empty, durability) = if old.is_library {
                (
                    SourceRoot::new_library(FileSet::default()),
                    Durability::MEDIUM,
                )
            } else {
                (SourceRoot::new_local(FileSet::default()), Durability::LOW)
            };
            db.set_source_root_with_durability(id, triomphe::Arc::new(empty), durability);
        }
        let mut local_roots = rustc_hash::FxHashSet::default();
        let mut library_roots = rustc_hash::FxHashSet::default();
        for (index, root) in roots.iter().enumerate() {
            let root_id = SourceRootId(index as u32);
            if root.is_library {
                library_roots.insert(root_id);
            } else {
                local_roots.insert(root_id);
            }
        }

        for (index, root) in roots.into_iter().enumerate() {
            self.apply_source_root(index, root);
        }

        let db = self.host.raw_database_mut();
        if self.applied_local_roots != local_roots {
            LocalRoots::get(db).set_roots(db).to(local_roots.clone());
            self.applied_local_roots = local_roots;
        }
        if self.applied_library_roots != library_roots {
            LibraryRoots::get(db)
                .set_roots(db)
                .to(library_roots.clone());
            self.applied_library_roots = library_roots;
        }
    }

    fn apply_source_root(&mut self, index: usize, root: SourceRoot) {
        let db = self.host.raw_database_mut();
        let root_id = SourceRootId(index as u32);
        let previous = self.applied_source_roots.get(index);
        if previous == Some(&root) {
            return;
        }

        let durability = if root.is_library {
            Durability::MEDIUM
        } else {
            Durability::LOW
        };
        for file_id in root.iter() {
            if previous.is_none_or(|previous| previous.path_for_file(&file_id).is_none()) {
                db.set_file_source_root_with_durability(file_id, root_id, durability);
            }
        }
        db.set_source_root_with_durability(root_id, triomphe::Arc::new(root.clone()), durability);
        if index < self.applied_source_roots.len() {
            self.applied_source_roots[index] = root;
        } else {
            self.applied_source_roots.push(root);
        }
    }
}
