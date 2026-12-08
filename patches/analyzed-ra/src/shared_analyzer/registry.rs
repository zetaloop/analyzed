use super::*;

pub fn shared_analyzer_registry() -> Arc<SharedAnalyzerRegistry> {
    static REGISTRY: OnceLock<Arc<SharedAnalyzerRegistry>> = OnceLock::new();
    Arc::clone(REGISTRY.get_or_init(|| Arc::new(SharedAnalyzerRegistry::new())))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackendSnapshotState {
    Ready,
    Busy,
    Poisoned,
}

#[derive(Debug)]
pub struct SharedAnalyzerBackendSnapshot {
    pub key: SharedAnalyzerBackendKey,
    pub state: BackendSnapshotState,
    pub client_sessions: usize,
    pub overlay_sessions: Option<usize>,
    pub overlay_files: Option<usize>,
    pub workspace_loads: Option<Vec<WorkspaceSummary>>,
}

pub struct SharedAnalyzerRegistry {
    state: Mutex<SharedAnalyzerRegistryState>,
}

#[derive(Default)]
struct SharedAnalyzerRegistryState {
    waiters: Vec<ReadyNotification>,
    worlds: FxHashMap<SharedAnalyzerWorldKey, SharedAnalyzerWorldEntry>,
    views: FxHashMap<SharedAnalyzerBackendKey, SharedAnalyzerViewEntry>,
    loads: FxHashMap<SharedAnalyzerWorkspaceLoadKey, Arc<SharedAnalyzerWorkspaceLoad>>,
    operations: FxHashMap<
        SharedAnalyzerWorldKey,
        VecDeque<(SharedAnalyzerBackendKey, Arc<SharedAnalyzerReload>)>,
    >,
    normal_operations: FxHashMap<SharedAnalyzerWorldKey, Vec<Arc<SharedAnalyzerReload>>>,
}

struct SharedAnalyzerWorldEntry {
    client_sessions: usize,
    world: Arc<Mutex<SharedWorld>>,
}

struct SharedAnalyzerViewEntry {
    client_sessions: usize,
    view: WorkspaceView,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SharedAnalyzerWorkspaceLoadKey {
    world: SharedAnalyzerWorldKey,
    project: String,
}

pub(super) enum SharedAnalyzerWorkspaceLoadEvent {
    Progress(String),
    Finished,
}

pub(super) struct SharedAnalyzerWorkspaceLoad<T = usize> {
    result: Mutex<Option<Result<T, String>>>,
    listeners: Mutex<Vec<crossbeam_channel::Sender<SharedAnalyzerWorkspaceLoadEvent>>>,
    ready: Condvar,
}

struct SharedAnalyzerWorkspaceLoadGuard<'a> {
    registry: &'a SharedAnalyzerRegistry,
    key: &'a SharedAnalyzerWorkspaceLoadKey,
    load: &'a SharedAnalyzerWorkspaceLoad,
    completed: bool,
}

impl SharedAnalyzerRegistry {
    pub(super) fn new() -> Self {
        ide_db::gc::install(|| shared_analyzer_registry().collect_garbage());
        Self {
            state: Mutex::new(SharedAnalyzerRegistryState::default()),
        }
    }

    fn state(&self) -> anyhow::Result<std::sync::MutexGuard<'_, SharedAnalyzerRegistryState>> {
        self.state.lock().map_err(|error| {
            anyhow::format_err!("shared analyzer registry mutex is poisoned: {error}")
        })
    }

    pub(crate) fn register(
        self: &Arc<Self>,
        key: SharedAnalyzerBackendKey,
        config: Arc<SharedAnalyzerConfig>,
        reload_path: Option<AbsPathBuf>,
        reload: bool,
        load: bool,
        continuation: Option<SharedAnalyzerOperationToken>,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<SharedAnalyzerSession> {
        let world = self.retain_world(&key.shared_world)?;

        let reload = reload || reload_path.is_some() || continuation.is_some();
        let result = (|| {
            let (workspaces, reload_operation) = if !load {
                (Vec::new(), None)
            } else if reload {
                let (workspaces, operation) = self.reload_workspaces(
                    key.clone(),
                    Arc::clone(&world),
                    &config,
                    continuation.as_ref(),
                    progress,
                )?;
                (workspaces.into_iter().map(Ok).collect(), operation)
            } else {
                (
                    self.load_workspaces(
                        key.shared_world.clone(),
                        Arc::clone(&world),
                        &config,
                        progress,
                    ),
                    None,
                )
            };
            let view = WorkspaceView::new(
                workspaces
                    .iter()
                    .filter_map(|workspace| workspace.as_ref().ok().copied())
                    .collect(),
                config.excluded_paths().to_vec(),
            );
            {
                let mut state = self.state()?;
                match state.views.entry(key.clone()) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().client_sessions += 1;
                        entry.get_mut().view = view.clone();
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(SharedAnalyzerViewEntry {
                            client_sessions: 1,
                            view: view.clone(),
                        });
                    }
                }
            }

            Ok(SharedAnalyzerSession::new(
                world,
                view,
                Arc::downgrade(self),
                key.clone(),
                Arc::clone(&config),
                reload_operation,
                workspaces,
            ))
        })();

        if result.is_err() {
            self.release_world(&key.shared_world);
        }

        result
    }

    fn load_workspaces(
        &self,
        world_key: SharedAnalyzerWorldKey,
        world: Arc<Mutex<SharedWorld>>,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> Vec<SharedWorkspaceResult> {
        let mut workspaces = Vec::new();

        for (load_key, source) in config.workspace_sources() {
            workspaces.push(
                self.ensure_workspace_loaded(
                    world_key.clone(),
                    Arc::clone(&world),
                    load_key,
                    source,
                    config,
                    progress,
                )
                .map_err(|error| format!("{error:#}")),
            );
        }

        workspaces
    }

    fn prepare_reload_workspaces(
        &self,
        world: &Arc<Mutex<SharedWorld>>,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<(Vec<PreparedWorkspaceLoad>, Vec<ProcMacroSpawnKey>)> {
        let sources = config.workspace_sources().collect::<Vec<_>>();
        let load_keys = sources
            .iter()
            .map(|(load_key, _)| load_key.clone())
            .collect::<Vec<_>>();
        let (mut keys, clients, base_file_ids) = {
            let world = world
                .lock()
                .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?;
            (
                world.proc_macro_reload_keys(&load_keys, config),
                world.proc_macro_clients(),
                Arc::clone(&world.base_file_ids),
            )
        };
        let mut rejected = clients
            .iter()
            .filter(|(key, _)| keys.iter().any(|reload| reload == key))
            .map(|(_, client)| Arc::clone(client))
            .collect::<Vec<_>>();
        let mut loaded = Vec::new();
        for (_, source) in sources {
            let (load_key, workspace) = SharedWorld::load_workspace(source, config, progress)?;
            if let Some(Ok(key)) = proc_macro_spawn_key(
                &workspace,
                &config.cargo_config.extra_env,
                &config.load.to_load_cargo_config(),
            ) && !keys.iter().any(|old| old == &key)
            {
                rejected.extend(
                    clients
                        .iter()
                        .filter(|(client_key, _)| client_key == &key)
                        .map(|(_, client)| Arc::clone(client)),
                );
                keys.push(key);
            }
            loaded.push(SharedWorld::prepare_loaded_workspace(
                load_key,
                workspace,
                config,
                &rejected,
                metadata_proc_macro_state(config),
                &base_file_ids,
            )?);
        }
        Ok((loaded, keys))
    }

    fn reload_continuation(
        &self,
        key: &SharedAnalyzerBackendKey,
        token: Option<&SharedAnalyzerOperationToken>,
    ) -> anyhow::Result<Option<Arc<SharedAnalyzerReload>>> {
        let Some(token) = token else {
            return Ok(None);
        };
        let Some(operation) = token
            .operation
            .as_ref()
            .filter(|operation| !operation.finished())
        else {
            return Ok(None);
        };
        self.continue_operation(key, operation, token.generation)
            .map(|continued| continued.then(|| Arc::clone(operation)))
    }

    fn reload_workspaces(
        &self,
        key: SharedAnalyzerBackendKey,
        world: Arc<Mutex<SharedWorld>>,
        config: &SharedAnalyzerConfig,
        continuation: Option<&SharedAnalyzerOperationToken>,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<(Vec<usize>, Option<Arc<SharedAnalyzerReload>>)> {
        let continuation = self.reload_continuation(&key, continuation)?;
        let continued = continuation.is_some();
        let reload = match continuation {
            Some(reload) => reload,
            None => self.enqueue_operation(key.clone())?,
        };
        if let Err(error) = self.wait_operation_ready(&key.shared_world, &reload) {
            self.cancel_operation(&key, &reload, &error);
            return Err(error);
        }
        reload.turn_ready.store(true, Ordering::SeqCst);

        let result = (|| {
            let (access, base_file_access) = {
                let world = world.lock().map_err(|error| {
                    anyhow::format_err!("shared world mutex is poisoned: {error}")
                })?;
                (world.access(), world.base_file_access())
            };
            let _base_files = base_file_access.lock().map_err(|error| {
                anyhow::format_err!("shared base-file mutex is poisoned: {error}")
            })?;
            let (loaded, keys) = self.prepare_reload_workspaces(&world, config, progress)?;
            let _phase = self.begin_operation_phase(&key, &reload)?;
            reload.set_keys(keys.clone());
            self.commit_workspace_batch_load(&world, &access, loaded, &keys, config)
        })();
        if let Err(error) = &result {
            if !continued {
                self.finish_operation(&key, &reload, &Err(anyhow::format_err!("{error:#}")));
            }
            return Err(anyhow::format_err!("{error:#}"));
        }
        Ok((result?, (!continued).then_some(reload)))
    }

    pub(super) fn enqueue_operation(
        &self,
        key: SharedAnalyzerBackendKey,
    ) -> anyhow::Result<Arc<SharedAnalyzerReload>> {
        let mut state = self.state()?;
        let world_key = key.shared_world.clone();
        let pending_loads = state
            .loads
            .iter()
            .filter(|(load_key, _)| load_key.world == world_key)
            .map(|(_, load)| Arc::clone(load))
            .collect();
        let pending_normal_operations = state
            .normal_operations
            .get(&world_key)
            .cloned()
            .unwrap_or_default();
        let operation = Arc::new(SharedAnalyzerReload::new(
            pending_loads,
            pending_normal_operations,
        ));
        state
            .operations
            .entry(world_key)
            .or_default()
            .push_back((key, Arc::clone(&operation)));
        Ok(operation)
    }

    fn wait_operation_ready(
        &self,
        world_key: &SharedAnalyzerWorldKey,
        operation: &Arc<SharedAnalyzerReload>,
    ) -> anyhow::Result<()> {
        for load in &operation.pending_loads {
            let _ = load.wait();
        }
        for normal_operation in &operation.pending_normal_operations {
            let _ = normal_operation.wait();
        }
        loop {
            let predecessor = {
                let state = self.state()?;
                let queue = state.operations.get(world_key).ok_or_else(|| {
                    anyhow::format_err!("shared operation is no longer registered")
                })?;
                if queue
                    .front()
                    .is_some_and(|(_, active)| Arc::ptr_eq(active, operation))
                {
                    return Ok(());
                }
                if !queue
                    .iter()
                    .any(|(_, queued)| Arc::ptr_eq(queued, operation))
                {
                    anyhow::bail!("shared operation is no longer registered");
                }
                queue.front().map(|(_, active)| Arc::clone(active))
            };
            let predecessor = predecessor
                .ok_or_else(|| anyhow::format_err!("shared operation queue is empty"))?;
            let _ = predecessor.wait();
        }
    }

    fn continue_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
        generation: u64,
    ) -> anyhow::Result<bool> {
        let _phase = operation.phase.lock().map_err(|error| {
            anyhow::format_err!("shared operation phase mutex is poisoned: {error}")
        })?;
        let state = self.state()?;
        let active = state
            .operations
            .get(&key.shared_world)
            .is_some_and(|queue| {
                queue.front().is_some_and(|(active_key, active)| {
                    active_key == key && Arc::ptr_eq(active, operation)
                })
            });
        Ok(active && operation.continue_from(generation))
    }

    pub(super) fn begin_operation_phase<'a>(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &'a Arc<SharedAnalyzerReload>,
    ) -> anyhow::Result<std::sync::MutexGuard<'a, ()>> {
        let phase = operation.phase.lock().map_err(|error| {
            anyhow::format_err!("shared operation phase mutex is poisoned: {error}")
        })?;
        let state = self.state()?;
        if !state
            .operations
            .get(&key.shared_world)
            .is_some_and(|queue| {
                queue.front().is_some_and(|(active_key, active)| {
                    active_key == key && Arc::ptr_eq(active, operation)
                })
            })
        {
            anyhow::bail!("shared operation is no longer registered");
        }
        drop(state);
        Ok(phase)
    }

    pub(super) fn begin_normal_operation(
        &self,
        key: SharedAnalyzerBackendKey,
    ) -> anyhow::Result<Arc<SharedAnalyzerReload>> {
        let mut state = self.state()?;
        let operation = Arc::new(SharedAnalyzerReload::new(Vec::new(), Vec::new()));
        state
            .normal_operations
            .entry(key.shared_world)
            .or_default()
            .push(Arc::clone(&operation));
        Ok(operation)
    }

    pub(super) fn normal_operation_ready(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
    ) -> anyhow::Result<bool> {
        let state = self.state()?;
        let Some(active) = state
            .operations
            .get(&key.shared_world)
            .and_then(|queue| queue.front())
            .map(|(_, operation)| operation)
        else {
            return Ok(true);
        };
        Ok(active
            .pending_normal_operations
            .iter()
            .any(|pending| Arc::ptr_eq(pending, operation)))
    }

    pub(super) fn finish_normal_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
        result: &anyhow::Result<Vec<usize>>,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(operations) = state.normal_operations.get_mut(&key.shared_world) else {
            return false;
        };
        let Some(index) = operations
            .iter()
            .position(|active| Arc::ptr_eq(active, operation))
        else {
            return false;
        };
        operation.finish(result);
        operations.remove(index);
        if operations.is_empty() {
            state.normal_operations.remove(&key.shared_world);
        }
        state.wake_waiters();
        true
    }

    pub(super) fn active_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
    ) -> anyhow::Result<Option<Arc<SharedAnalyzerReload>>> {
        let state = self.state()?;
        Ok(state
            .operations
            .get(&key.shared_world)
            .and_then(|queue| queue.front())
            .map(|(_, operation)| Arc::clone(operation)))
    }

    pub(super) fn finish_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
        result: &anyhow::Result<Vec<usize>>,
    ) -> bool {
        let Ok(_phase) = operation.phase.lock() else {
            return false;
        };
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(queue) = state.operations.get_mut(&key.shared_world) else {
            return false;
        };
        if !queue
            .front()
            .is_some_and(|(active_key, active)| active_key == key && Arc::ptr_eq(active, operation))
        {
            return false;
        }
        operation.finish(result);
        queue.pop_front();
        if queue.is_empty() {
            state.operations.remove(&key.shared_world);
        }
        state.wake_waiters();
        true
    }

    pub(super) fn cancel_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
        error: &anyhow::Error,
    ) {
        let Ok(_phase) = operation.phase.lock() else {
            return;
        };
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(queue) = state.operations.get_mut(&key.shared_world) else {
            return;
        };
        let Some(index) = queue
            .iter()
            .position(|(active_key, active)| active_key == key && Arc::ptr_eq(active, operation))
        else {
            return;
        };
        operation.finish(&Err(anyhow::format_err!("{error:#}")));
        queue.remove(index);
        if queue.is_empty() {
            state.operations.remove(&key.shared_world);
        }
        state.wake_waiters();
    }

    fn release_world(&self, key: &SharedAnalyzerWorldKey) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let removed = release_world_state(&mut state, key);
        drop(state);
        drop(removed);
    }

    fn retain_world(
        &self,
        key: &SharedAnalyzerWorldKey,
    ) -> anyhow::Result<Arc<Mutex<SharedWorld>>> {
        let mut state = self.state()?;
        let entry = match state.worlds.entry(key.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let world = SharedWorld::new(&key.database);
                entry.insert(SharedAnalyzerWorldEntry {
                    client_sessions: 0,
                    world: Arc::new(Mutex::new(world)),
                })
            }
        };

        entry.client_sessions += 1;
        Ok(Arc::clone(&entry.world))
    }

    fn commit_workspace_load(
        &self,
        world: &Arc<Mutex<SharedWorld>>,
        access: &Arc<SharedWorldAccess>,
        loaded: PreparedWorkspaceLoad,
    ) -> anyhow::Result<usize> {
        if let Some(&index) = world
            .lock()
            .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?
            .workspace_indexes
            .get(&loaded.root_key)
        {
            return Ok(index);
        }
        let _write = access.write(world, None);
        let mut world = world
            .lock()
            .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?;
        let generation = world.input_generation.load(Ordering::SeqCst);
        let result = world.commit_workspace(loaded);
        if world.input_generation.load(Ordering::SeqCst) != generation {
            ide_db::gc::changed();
        }
        result
    }

    fn commit_workspace_batch_load(
        &self,
        world: &Arc<Mutex<SharedWorld>>,
        access: &Arc<SharedWorldAccess>,
        loaded: Vec<PreparedWorkspaceLoad>,
        reload_keys: &[ProcMacroSpawnKey],
        config: &SharedAnalyzerConfig,
    ) -> anyhow::Result<Vec<usize>> {
        let _write = access.write(world, None);
        let mut world = world
            .lock()
            .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?;
        let generation = world.input_generation.load(Ordering::SeqCst);
        let result = world.commit_workspace_batch(loaded, reload_keys, config);
        if world.input_generation.load(Ordering::SeqCst) != generation {
            ide_db::gc::changed();
        }
        result
    }

    fn ensure_workspace_loaded(
        &self,
        world_key: SharedAnalyzerWorldKey,
        world: Arc<Mutex<SharedWorld>>,
        load_key: String,
        source: SharedAnalyzerWorkspaceLoadSource,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<usize> {
        let registry_load_key = SharedAnalyzerWorkspaceLoadKey {
            world: world_key,
            project: load_key,
        };
        loop {
            let (load, leader, active_operation) = {
                let mut state = self.state()?;
                let active_operation = state
                    .operations
                    .get(&registry_load_key.world)
                    .and_then(|queue| queue.front())
                    .map(|(_, operation)| Arc::clone(operation));
                if let Some(active_operation) = active_operation {
                    (None, false, Some(active_operation))
                } else {
                    let (load, leader) = match state.loads.entry(registry_load_key.clone()) {
                        Entry::Occupied(entry) => (Arc::clone(entry.get()), false),
                        Entry::Vacant(entry) => {
                            let load = Arc::new(SharedAnalyzerWorkspaceLoad::new());
                            entry.insert(Arc::clone(&load));
                            (load, true)
                        }
                    };
                    (Some(load), leader, None)
                }
            };

            if let Some(active_operation) = active_operation {
                let _ = active_operation.wait();
                continue;
            }
            let load = load.expect("shared analyzer load was registered");
            let listener = if leader { None } else { load.subscribe()? };
            if leader {
                let guard = SharedAnalyzerWorkspaceLoadGuard {
                    registry: self,
                    key: &registry_load_key,
                    load: &load,
                    completed: false,
                };
                let existing = world
                    .lock()
                    .map_err(|error| {
                        anyhow::format_err!("shared world mutex is poisoned: {error}")
                    })?
                    .workspace_index(&registry_load_key.project);
                let result = if let Some(index) = existing {
                    Ok(index)
                } else {
                    let access = world
                        .lock()
                        .map_err(|error| {
                            anyhow::format_err!("shared world mutex is poisoned: {error}")
                        })?
                        .access();
                    world
                        .lock()
                        .map_err(|error| {
                            anyhow::format_err!("shared world mutex is poisoned: {error}")
                        })
                        .map(|world| Arc::clone(&world.base_file_ids))
                        .and_then(|base_file_ids| {
                            let report = |message: String| {
                                progress(message.clone());
                                load.report(message);
                            };
                            SharedWorld::prepare_workspace_load(
                                source.clone(),
                                config,
                                &base_file_ids,
                                &report,
                            )
                        })
                        .and_then(|loaded| self.commit_workspace_load(&world, &access, loaded))
                };
                guard.complete(result);
            }
            let result = match listener {
                Some(listener) => load.wait_with_progress(listener, progress),
                None => load.wait(),
            };
            if leader || result.is_ok() {
                return result;
            }
        }
    }

    pub fn unregister(&self, key: &SharedAnalyzerBackendKey) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };

        if let Some(entry) = state.views.get_mut(key) {
            entry.client_sessions = entry.client_sessions.saturating_sub(1);
            if entry.client_sessions == 0 {
                state.views.remove(key);
            }
        }

        let removed = release_world_state(&mut state, &key.shared_world);
        drop(state);
        drop(removed);
    }

    pub fn backend_snapshots(&self) -> Vec<SharedAnalyzerBackendSnapshot> {
        let entries = {
            let Ok(state) = self.state.lock() else {
                return Vec::new();
            };
            state
                .views
                .iter()
                .filter_map(|(key, entry)| {
                    let world = state.worlds.get(&key.shared_world)?;
                    Some((
                        key.clone(),
                        entry.client_sessions,
                        Arc::clone(&world.world),
                        entry.view.clone(),
                    ))
                })
                .collect::<Vec<_>>()
        };

        entries
            .into_iter()
            .map(|(key, client_sessions, world, view)| {
                let (state, overlay_sessions, overlay_files, workspace_loads) =
                    match world.try_lock() {
                        Ok(world) => (
                            BackendSnapshotState::Ready,
                            Some(world.active_overlay_sessions()),
                            Some(world.overlay_files()),
                            Some(world.workspace_summaries(&view)),
                        ),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            (BackendSnapshotState::Busy, None, None, None)
                        }
                        Err(std::sync::TryLockError::Poisoned(_)) => {
                            (BackendSnapshotState::Poisoned, None, None, None)
                        }
                    };

                SharedAnalyzerBackendSnapshot {
                    key,
                    state,
                    client_sessions,
                    overlay_sessions,
                    overlay_files,
                    workspace_loads,
                }
            })
            .collect()
    }

    pub(crate) fn request_gc(&self) {
        ide_db::gc::request();
    }

    fn collect_garbage(&self) {
        let state = self
            .state
            .lock()
            .expect("shared analyzer registry mutex poisoned");
        let worlds = state
            .worlds
            .values()
            .map(|entry| Arc::clone(&entry.world))
            .collect::<Vec<_>>();
        let mut worlds = worlds
            .iter()
            .map(|world| world.lock().expect("shared world mutex poisoned"))
            .collect::<Vec<_>>();

        for world in &mut worlds {
            world.host.trigger_cancellation();
        }
        // Every managed host is locked and advanced; no other database is analyzing.
        unsafe { hir::collect_ty_garbage() };
    }
}

fn release_world_state(
    state: &mut SharedAnalyzerRegistryState,
    key: &SharedAnalyzerWorldKey,
) -> Option<SharedAnalyzerWorldEntry> {
    let entry = state.worlds.get_mut(key)?;
    entry.client_sessions = entry.client_sessions.saturating_sub(1);
    (entry.client_sessions == 0)
        .then(|| state.worlds.remove(key))
        .flatten()
}

impl<T: Clone> SharedAnalyzerWorkspaceLoad<T> {
    pub(super) fn new() -> Self {
        Self {
            result: Mutex::new(None),
            listeners: Mutex::new(Vec::new()),
            ready: Condvar::new(),
        }
    }

    pub(super) fn subscribe(
        &self,
    ) -> anyhow::Result<Option<crossbeam_channel::Receiver<SharedAnalyzerWorkspaceLoadEvent>>> {
        let slot = self.result.lock().map_err(|error| {
            anyhow::format_err!("shared analyzer load mutex is poisoned: {error}")
        })?;
        if slot.is_some() {
            return Ok(None);
        }
        let (sender, receiver) = crossbeam_channel::unbounded();
        self.listeners
            .lock()
            .map_err(|error| {
                anyhow::format_err!("shared analyzer load listener mutex is poisoned: {error}")
            })?
            .push(sender);
        Ok(Some(receiver))
    }

    pub(super) fn report(&self, message: String) {
        if let Ok(mut listeners) = self.listeners.lock() {
            listeners.retain(|listener| {
                listener
                    .send(SharedAnalyzerWorkspaceLoadEvent::Progress(message.clone()))
                    .is_ok()
            });
        }
    }

    pub(super) fn finish(&self, result: anyhow::Result<T>) {
        if let Ok(mut slot) = self.result.lock() {
            *slot = Some(result.map_err(|error| format!("{error:#}")));
            if let Ok(mut listeners) = self.listeners.lock() {
                for listener in listeners.drain(..) {
                    _ = listener.send(SharedAnalyzerWorkspaceLoadEvent::Finished);
                }
            }
            self.ready.notify_all();
        }
    }

    pub(super) fn wait(&self) -> anyhow::Result<T> {
        let mut slot = self.result.lock().map_err(|error| {
            anyhow::format_err!("shared analyzer load mutex is poisoned: {error}")
        })?;

        loop {
            if let Some(result) = &*slot {
                return result
                    .as_ref()
                    .cloned()
                    .map_err(|error| anyhow::format_err!("{error}"));
            }
            slot = self.ready.wait(slot).map_err(|error| {
                anyhow::format_err!("shared analyzer load mutex is poisoned: {error}")
            })?;
        }
    }

    pub(super) fn wait_with_progress(
        &self,
        receiver: crossbeam_channel::Receiver<SharedAnalyzerWorkspaceLoadEvent>,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<T> {
        while let Ok(event) = receiver.recv() {
            match event {
                SharedAnalyzerWorkspaceLoadEvent::Progress(message) => progress(message),
                SharedAnalyzerWorkspaceLoadEvent::Finished => break,
            }
        }
        self.wait()
    }
}

struct ReadyNotification {
    waiter: SharedAnalyzerOperationWaiter,
    sender: crossbeam_channel::Sender<crate::main_loop::Task>,
    task: crate::main_loop::Task,
}

impl SharedAnalyzerOperationWaiter {
    pub(crate) fn notify(
        self,
        sender: &crossbeam_channel::Sender<crate::main_loop::Task>,
        task: crate::main_loop::Task,
    ) {
        if let Some(registry) = self.registry.upgrade() {
            let mut state = registry.state.lock().unwrap();
            state.waiters.push(ReadyNotification {
                waiter: self,
                sender: sender.clone(),
                task,
            });
            state.wake_waiters();
        }
    }
}
impl SharedAnalyzerRegistryState {
    fn wake_waiters(&mut self) {
        let deferred = std::mem::take(&mut self.waiters);
        for notification in deferred {
            let waiter = &notification.waiter;
            let op = &waiter.operation;
            if op.finished() {
                continue;
            }
            let head = self
                .operations
                .get(&waiter.world)
                .and_then(|q| q.front())
                .map(|(_, op)| op);
            let ready = match waiter.kind {
                SharedAnalyzerOperationKind::Explicit => {
                    head.is_some_and(|h| Arc::ptr_eq(h, op))
                        && op
                            .pending_loads
                            .iter()
                            .all(|l| l.result.lock().unwrap().is_some())
                        && op.pending_normal_operations.iter().all(|o| o.finished())
                }
                SharedAnalyzerOperationKind::Normal => head.is_none_or(|h| {
                    h.pending_normal_operations
                        .iter()
                        .any(|o| Arc::ptr_eq(o, op))
                }),
            };
            if ready {
                op.turn_ready.store(true, Ordering::SeqCst);
                _ = notification.sender.send(notification.task);
            } else {
                self.waiters.push(notification);
            }
        }
    }
}

impl SharedAnalyzerReload {
    pub(super) fn new(
        pending_loads: Vec<Arc<SharedAnalyzerWorkspaceLoad>>,
        pending_normal_operations: Vec<Arc<SharedAnalyzerReload>>,
    ) -> Self {
        Self {
            pending_loads,
            pending_normal_operations,
            phase: Mutex::new(()),
            keys: Mutex::new(Vec::new()),
            generation: AtomicU64::new(0),
            turn_ready: AtomicBool::new(false),
            result: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(super) fn turn_ready(&self) -> bool {
        self.turn_ready.load(Ordering::SeqCst)
    }

    pub(super) fn continue_from(&self, generation: u64) -> bool {
        self.generation
            .compare_exchange(
                generation,
                generation + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    pub(super) fn set_keys(&self, keys: Vec<ProcMacroSpawnKey>) {
        *self
            .keys
            .lock()
            .expect("shared analyzer reload mutex poisoned") = keys;
    }

    pub(super) fn active_keys(&self) -> Option<Vec<ProcMacroSpawnKey>> {
        if !self.turn_ready() {
            return None;
        }
        let result = self
            .result
            .lock()
            .expect("shared analyzer reload mutex poisoned");
        if result.is_some() {
            return None;
        }
        Some(
            self.keys
                .lock()
                .expect("shared analyzer reload mutex poisoned")
                .clone(),
        )
    }

    pub(super) fn finished(&self) -> bool {
        self.result
            .lock()
            .expect("shared analyzer reload mutex poisoned")
            .is_some()
    }

    pub(super) fn finish(&self, result: &anyhow::Result<Vec<usize>>) {
        if let Ok(mut slot) = self.result.lock() {
            *slot = Some(
                result
                    .as_ref()
                    .map(Vec::clone)
                    .map_err(|error| format!("{error:#}")),
            );
            self.ready.notify_all();
        }
    }

    pub(super) fn wait(&self) -> anyhow::Result<Vec<usize>> {
        let mut slot = self.result.lock().map_err(|error| {
            anyhow::format_err!("shared analyzer reload mutex is poisoned: {error}")
        })?;

        loop {
            if let Some(result) = &*slot {
                return result
                    .as_ref()
                    .cloned()
                    .map_err(|error| anyhow::format_err!("{error}"));
            }
            slot = self.ready.wait(slot).map_err(|error| {
                anyhow::format_err!("shared analyzer reload mutex is poisoned: {error}")
            })?;
        }
    }
}

impl SharedAnalyzerWorkspaceLoadGuard<'_> {
    fn complete(mut self, result: anyhow::Result<usize>) {
        self.load.finish(result);
        self.remove();
        self.completed = true;
    }

    fn remove(&self) {
        if let Ok(mut state) = self.registry.state.lock() {
            state.loads.remove(self.key);
            state.wake_waiters();
        }
    }
}

impl Drop for SharedAnalyzerWorkspaceLoadGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.load
            .finish(Err(anyhow::format_err!("workspace load was abandoned")));
        self.remove();
    }
}
