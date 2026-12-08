use super::*;
use crossbeam_channel::{Receiver, Sender, unbounded};
use vfs::{
    ChangeKind,
    loader::{Config, Entry, Handle as _, LoadingProgress, Message},
};
use vfs_notify::NotifyHandle;

pub(crate) type LoaderHandle = crate::global_state::Handle<SessionLoader, Receiver<DiskEvent>>;
#[derive(Clone, Debug)]
pub(crate) struct ChangedPath {
    pub(crate) path: VfsPath,
    pub(crate) kind: ChangeKind,
    pub(crate) id: Option<FileId>,
}
#[derive(Debug)]
pub(crate) enum DiskEvent {
    Files(Vec<ChangedPath>),
    Progress {
        n_total: usize,
        n_done: LoadingProgress,
        dir: Option<AbsPathBuf>,
        config_version: u32,
    },
}
struct Subscriber {
    sender: Sender<DiskEvent>,
    config: Option<Config>,
    server: bool,
}
#[derive(Default)]
struct Subscriptions {
    sessions: BTreeMap<u64, Subscriber>,
    requests: BTreeMap<u32, (u64, u32)>,
    version: u32,
}
pub(super) struct Disk {
    watcher: NotifyHandle,
    subscriptions: Arc<Mutex<Subscriptions>>,
}
pub(crate) struct SessionLoader {
    disk: Arc<Disk>,
    id: u64,
}
impl Disk {
    fn new(world: &Arc<Mutex<SharedWorld>>) -> Self {
        let (sender, receiver) = unbounded();
        let watcher = NotifyHandle::spawn(sender);
        let subscriptions = Arc::new(Mutex::new(Subscriptions::default()));
        let state = Arc::clone(&subscriptions);
        let weak = Arc::downgrade(world);
        std::thread::Builder::new()
            .name("workspace-files".into())
            .spawn(move || {
                for message in receiver {
                    match message {
                        Message::Progress {
                            n_total,
                            n_done,
                            dir,
                            config_version,
                        } => {
                            let mut state = state.lock().unwrap();
                            let target = if n_done == LoadingProgress::Finished {
                                state.requests.remove(&config_version)
                            } else {
                                state.requests.get(&config_version).copied()
                            };
                            if let Some((id, version)) = target
                                && let Some(session) = state.sessions.get(&id)
                            {
                                _ = session.sender.send(DiskEvent::Progress {
                                    n_total,
                                    n_done,
                                    dir,
                                    config_version: version,
                                });
                            }
                        }
                        Message::Loaded { files } | Message::Changed { files } => {
                            let Some(world) = weak.upgrade() else {
                                continue;
                            };
                            let files = files
                                .into_iter()
                                .map(|(path, bytes)| {
                                    let exists = bytes.is_some();
                                    let (text, line_endings) = bytes
                                        .and_then(|b| String::from_utf8(b).ok())
                                        .map(LineEndings::normalize)
                                        .unzip();
                                    SharedBaseFileChange {
                                        path: VfsPath::from(path),
                                        exists,
                                        text,
                                        line_endings,
                                    }
                                })
                                .collect();
                            if let Err(error) = Self::apply(&world, &state, &[], None, files) {
                                tracing::error!(%error,"failed to apply disk changes");
                            }
                        }
                    }
                }
            })
            .expect("failed to spawn workspace file receiver");
        Self {
            watcher,
            subscriptions,
        }
    }
    fn apply(
        world: &Mutex<SharedWorld>,
        subscriptions: &Mutex<Subscriptions>,
        workspaces: &[usize],
        owner: Option<u64>,
        files: Vec<SharedBaseFileChange>,
    ) -> anyhow::Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let (gate, access) = {
            let world = world.lock().unwrap();
            (world.base_file_access(), world.access())
        };
        let _files = gate.lock().unwrap();
        let mut events = Vec::new();
        let mut changes = Vec::new();
        {
            let mut w = world.lock().unwrap();
            for file in files {
                let logical = normalize_vfs_path(&file.path);
                let key = logical.to_string();
                let indexes = w.base_file_workspaces(workspaces, &file.path, &logical, &key);
                if indexes.is_empty() {
                    let kind = if file.exists {
                        let value = (file.text, file.line_endings);
                        match w.external_files.entry(logical.clone()) {
                            std::collections::btree_map::Entry::Occupied(mut old)
                                if old.get() != &value =>
                            {
                                old.insert(value);
                                ChangeKind::Modify
                            }
                            std::collections::btree_map::Entry::Vacant(slot) => {
                                slot.insert(value);
                                ChangeKind::Create
                            }
                            _ => continue,
                        }
                    } else if w.external_files.remove(&logical).is_some() {
                        ChangeKind::Delete
                    } else {
                        continue;
                    };
                    events.push(ChangedPath {
                        path: logical,
                        kind,
                        id: None,
                    });
                    continue;
                }
                let db = w.host.raw_database();
                let existing = indexes.iter().find_map(|&i| {
                    let v = &w.loaded_workspaces[i]._vfs;
                    v.file_id(&key).filter(|&id| v.exists(id))
                });
                let kind = match (existing, file.exists) {
                    (_, false) => ChangeKind::Delete,
                    (None, true) => ChangeKind::Create,
                    (Some(_), true) => ChangeKind::Modify,
                };
                let differs = indexes.iter().any(|&i| {
                    let ws = &w.loaded_workspaces[i];
                    let id = ws._vfs.file_id(&key);
                    id.is_some_and(|id| ws._vfs.exists(id)) != file.exists
                        || id.and_then(|id| ws.line_endings.get(&id).copied()) != file.line_endings
                }) || existing.is_some_and(|id| {
                    db.file_text(id).text(db).as_ref() != file.text.as_deref().unwrap_or_default()
                });
                if !differs {
                    continue;
                }
                changes.push((logical.clone(), file));
                events.push(ChangedPath {
                    path: logical,
                    kind,
                    id: existing,
                });
            }
        }
        if !changes.is_empty() {
            let _writer = access.write(world, owner);
            if world
                .lock()
                .unwrap()
                .apply_base_file_changes(workspaces, changes)?
            {
                ide_db::gc::changed();
            }
        }
        subscriptions.lock().unwrap().broadcast(&events);
        Ok(())
    }
}
impl Subscriptions {
    fn broadcast(&self, changes: &[ChangedPath]) {
        for session in self.sessions.values() {
            if let Some(config) = &session.config {
                let files = changes
                    .iter()
                    .filter(|change| {
                        change
                            .path
                            .as_path()
                            .is_some_and(|p| config.load.iter().any(|e| e.contains_file(p)))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !files.is_empty() {
                    _ = session.sender.send(DiskEvent::Files(files));
                }
            }
        }
    }
    fn watched(&self) -> Vec<Entry> {
        self.sessions
            .values()
            .filter(|s| s.server)
            .filter_map(|s| s.config.as_ref())
            .flat_map(|c| c.watch.iter().map(|&i| c.load[i].clone()))
            .collect()
    }
}
impl SharedAnalyzerRuntime {
    fn watcher(&self) -> Arc<Disk> {
        self.session
            .world
            .lock()
            .unwrap()
            .watcher
            .get_or_init(|| Arc::new(Disk::new(&self.session.world)))
            .clone()
    }
    pub(crate) fn apply_base_file_changes(
        &self,
        files: Vec<SharedBaseFileChange>,
    ) -> anyhow::Result<()> {
        Disk::apply(
            &self.session.world,
            &self.watcher().subscriptions,
            self.workspace_indexes(),
            Some(self.session_id()),
            files,
        )
    }
    pub(crate) fn loader(&self) -> LoaderHandle {
        let disk = self.watcher();
        let id = self.session_id();
        let (sender, receiver) = unbounded();
        disk.subscriptions.lock().unwrap().sessions.insert(
            id,
            Subscriber {
                sender,
                config: None,
                server: false,
            },
        );
        LoaderHandle {
            handle: SessionLoader { disk, id },
            receiver,
        }
    }
    pub(crate) fn bind_loader(&self, loader: &mut LoaderHandle) {
        let disk = self.watcher();
        if Arc::ptr_eq(&disk, &loader.handle.disk) {
            return;
        }
        let old = loader
            .handle
            .disk
            .subscriptions
            .lock()
            .unwrap()
            .sessions
            .get_mut(&loader.handle.id)
            .and_then(|s| s.config.take().map(|c| (c, s.server)));
        *loader = self.loader();
        if let Some((cfg, server)) = old {
            loader.handle.set_config(cfg, server, self);
        }
    }
}
impl SessionLoader {
    pub(crate) fn invalidate(&self, path: AbsPathBuf) {
        self.disk.watcher.refresh(path);
    }
    pub(crate) fn set_config(
        &mut self,
        config: Config,
        server: bool,
        shared: &SharedAnalyzerRuntime,
    ) {
        let world = shared.session.world.lock().unwrap();
        let immutable = world
            .loaded_workspaces_in(shared.workspace_indexes())
            .flat_map(|ws| ws.immutable.iter().cloned())
            .collect();
        let mut seen = rustc_hash::FxHashSet::default();
        let existing = world
            .loaded_workspaces_in(shared.workspace_indexes())
            .flat_map(|ws| ws._vfs.files_by_id.iter())
            .filter(|(id, f)| f.exists && seen.insert(**id))
            .filter_map(|(_, f)| f.path.as_path().map(ToOwned::to_owned))
            .collect();
        drop(world);
        let mut subscriptions = self.disk.subscriptions.lock().unwrap();
        subscriptions.version += 1;
        let seq = subscriptions.version;
        subscriptions
            .requests
            .insert(seq, (self.id, config.version));
        let load = config.load.clone();
        let sess = subscriptions.sessions.get_mut(&self.id).unwrap();
        sess.config = Some(config);
        sess.server = server;
        self.disk
            .watcher
            .update(load, subscriptions.watched(), immutable, existing, seq);
    }
}
impl Drop for SessionLoader {
    fn drop(&mut self) {
        let mut state = self.disk.subscriptions.lock().unwrap();
        if state
            .sessions
            .remove(&self.id)
            .is_some_and(|s| s.server && s.config.is_some())
        {
            state.version += 1;
            self.disk.watcher.update(
                Vec::new(),
                state.watched(),
                Vec::new(),
                Vec::new(),
                state.version,
            );
        }
    }
}
