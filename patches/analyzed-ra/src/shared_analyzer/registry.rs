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
    world: Weak<Mutex<SharedWorld>>,
    views: FxHashMap<SharedAnalyzerBackendKey, BTreeSet<u64>>,
    workspaces: FxHashMap<WorkspaceKey, Weak<Workspace>>,
    operations: FxHashMap<
        Arc<SharedAnalyzerLoadKey>,
        VecDeque<(SharedAnalyzerBackendKey, Arc<SharedAnalyzerReload>)>,
    >,
    normal_operations: FxHashMap<Arc<SharedAnalyzerLoadKey>, Vec<Arc<SharedAnalyzerReload>>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct WorkspaceKey {
    load: Arc<SharedAnalyzerLoadKey>,
    project: String,
}

pub(super) struct SharedAnalyzerWorkspaceLoad<T> {
    result: OnceLock<Result<T, String>>,
    listeners: Mutex<Vec<crossbeam_channel::Sender<String>>>,
    done: Completion,
}

struct SharedAnalyzerWorkspaceLoadGuard<'a> {
    registry: &'a SharedAnalyzerRegistry,
    key: &'a WorkspaceKey,
    load: &'a Workspace,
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
        let world = {
            let mut state = self.state()?;
            state.world.upgrade().unwrap_or_else(|| {
                let world = Arc::new(Mutex::new(SharedWorld::new()));
                state.world = Arc::downgrade(&world);
                world
            })
        };
        let reload = reload || reload_path.is_some() || continuation.is_some();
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
                self.load_workspaces(key.load.clone(), Arc::clone(&world), &config, progress),
                None,
            )
        };
        let view = WorkspaceView::new(
            workspaces
                .iter()
                .filter_map(|workspace| workspace.as_ref().ok().map(WorkspaceId::new))
                .collect(),
            config.excluded_paths().to_vec(),
        );
        let session = SharedAnalyzerSession::new(
            world,
            view,
            Arc::downgrade(self),
            key.clone(),
            config,
            reload_operation,
            workspaces,
        );
        self.state()?
            .views
            .entry(key)
            .or_default()
            .insert(session.runtime.session_id());
        Ok(session)
    }

    fn load_workspaces(
        &self,
        load: Arc<SharedAnalyzerLoadKey>,
        world: Arc<Mutex<SharedWorld>>,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> Vec<SharedWorkspaceResult> {
        let mut workspaces = Vec::new();

        for (load_key, source) in config.workspace_sources() {
            workspaces.push(
                self.ensure_workspace_loaded(
                    load.clone(),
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
        world: &Mutex<SharedWorld>,
        config: &SharedAnalyzerConfig,
        sources: Vec<(WorkspaceId, ProjectWorkspace)>,
    ) -> anyhow::Result<(Vec<PreparedWorkspaceLoad>, Vec<ProcMacroSpawnKey>)> {
        let load_keys = sources
            .iter()
            .map(|(load_key, _)| load_key.clone())
            .collect::<Vec<_>>();
        let (mut keys, clients, base_file_ids) = {
            let world = world
                .lock()
                .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?;
            (
                world.proc_macro_reload_keys(&load_keys),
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
        for (load_key, workspace) in sources {
            if let Some(Ok(key)) = proc_macro_spawn_key(
                &workspace,
                &config.load.cargo,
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
                config.load.macro_state(),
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
    ) -> anyhow::Result<(Vec<Arc<Workspace>>, Option<Arc<SharedAnalyzerReload>>)> {
        let continuation = self.reload_continuation(&key, continuation)?;
        let continued = continuation.is_some();
        let reload = match continuation {
            Some(reload) => reload,
            None => self.enqueue_operation(key.clone())?,
        };
        if let Err(error) = self.wait_operation_ready(&key.load, &reload) {
            self.cancel_operation(&key, &reload);
            return Err(error);
        }
        reload.turn_ready.store(true, Ordering::SeqCst);

        let result = (|| {
            let mut owners = Vec::new();
            let mut sources = Vec::new();
            for (project, source) in config.workspace_sources() {
                let load_key = WorkspaceKey {
                    load: key.load.clone(),
                    project,
                };
                let owner = self
                    .state()?
                    .workspaces
                    .get(&load_key)
                    .and_then(Weak::upgrade)
                    .unwrap_or_else(|| Arc::new(Workspace::new()));
                sources.push((
                    WorkspaceId::new(&owner),
                    SharedWorld::load_workspace(source, config, progress)?,
                ));
                owners.push((load_key, owner));
            }
            let scan = scan::Scan::start(&world)?;
            let (loaded, keys) = self.prepare_reload_workspaces(&world, config, sources)?;
            let _phase = self.begin_operation_phase(&key, &reload)?;
            reload.set_keys(keys.clone());
            scan.commit(loaded, Some(&keys))?;
            let mut state = self.state()?;
            Ok::<_, anyhow::Error>(
                owners
                    .into_iter()
                    .map(|(key, owner)| {
                        if owner.result.get().is_none() {
                            owner.finish(Ok(()));
                            state.workspaces.insert(key, Arc::downgrade(&owner));
                        }
                        owner
                    })
                    .collect::<Vec<_>>(),
            )
        })();
        if let Err(error) = &result {
            if !continued {
                self.finish_operation(&key, &reload);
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
        let load_key = key.load.clone();
        let pending = state
            .workspaces
            .iter()
            .filter(|(key, _)| key.load == load_key)
            .filter_map(|(_, load)| load.upgrade())
            .filter(|load| load.done.get().is_none())
            .map(|load| load.done.clone())
            .chain(
                state
                    .normal_operations
                    .get(&load_key)
                    .into_iter()
                    .flatten()
                    .map(|op| op.done.clone()),
            )
            .collect();
        let operation = Arc::new(SharedAnalyzerReload {
            pending,
            ..Default::default()
        });
        state
            .operations
            .entry(load_key)
            .or_default()
            .push_back((key, Arc::clone(&operation)));
        Ok(operation)
    }

    fn wait_operation_ready(
        &self,
        load_key: &Arc<SharedAnalyzerLoadKey>,
        operation: &Arc<SharedAnalyzerReload>,
    ) -> anyhow::Result<()> {
        for done in &operation.pending {
            done.wait();
        }
        loop {
            let predecessor = {
                let state = self.state()?;
                let queue = state.operations.get(load_key).ok_or_else(|| {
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
            predecessor.done.wait();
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
        let active = state.operations.get(&key.load).is_some_and(|queue| {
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
        if !state.operations.get(&key.load).is_some_and(|queue| {
            queue.front().is_some_and(|(active_key, active)| {
                active_key == key && Arc::ptr_eq(active, operation)
            })
        }) {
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
        let operation = Arc::new(SharedAnalyzerReload::default());
        state
            .normal_operations
            .entry(key.load)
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
            .get(&key.load)
            .and_then(|queue| queue.front())
            .map(|(_, operation)| operation)
        else {
            return Ok(true);
        };
        Ok(active.follows(operation))
    }

    pub(super) fn finish_normal_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(operations) = state.normal_operations.get_mut(&key.load) else {
            return false;
        };
        let Some(index) = operations
            .iter()
            .position(|active| Arc::ptr_eq(active, operation))
        else {
            return false;
        };
        operation.done.set(()).unwrap();
        operations.remove(index);
        if operations.is_empty() {
            state.normal_operations.remove(&key.load);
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
            .get(&key.load)
            .and_then(|queue| queue.front())
            .map(|(_, operation)| Arc::clone(operation)))
    }

    pub(super) fn finish_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
    ) -> bool {
        let Ok(_phase) = operation.phase.lock() else {
            return false;
        };
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(queue) = state.operations.get_mut(&key.load) else {
            return false;
        };
        if !queue
            .front()
            .is_some_and(|(active_key, active)| active_key == key && Arc::ptr_eq(active, operation))
        {
            return false;
        }
        operation.done.set(()).unwrap();
        queue.pop_front();
        if queue.is_empty() {
            state.operations.remove(&key.load);
        }
        state.wake_waiters();
        true
    }

    pub(super) fn cancel_operation(
        &self,
        key: &SharedAnalyzerBackendKey,
        operation: &Arc<SharedAnalyzerReload>,
    ) {
        let Ok(_phase) = operation.phase.lock() else {
            return;
        };
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(queue) = state.operations.get_mut(&key.load) else {
            return;
        };
        let Some(index) = queue
            .iter()
            .position(|(active_key, active)| active_key == key && Arc::ptr_eq(active, operation))
        else {
            return;
        };
        operation.done.set(()).unwrap();
        queue.remove(index);
        if queue.is_empty() {
            state.operations.remove(&key.load);
        }
        state.wake_waiters();
    }

    fn ensure_workspace_loaded(
        &self,
        load: Arc<SharedAnalyzerLoadKey>,
        world: Arc<Mutex<SharedWorld>>,
        project: String,
        source: SharedAnalyzerWorkspaceLoadSource,
        config: &SharedAnalyzerConfig,
        progress: &(dyn Fn(String) + Sync),
    ) -> anyhow::Result<Arc<Workspace>> {
        let registry_load_key = WorkspaceKey { load, project };
        loop {
            let (load, leader, active_operation) = {
                let mut state = self.state()?;
                let active_operation = state
                    .operations
                    .get(&registry_load_key.load)
                    .and_then(|queue| queue.front())
                    .map(|(_, operation)| Arc::clone(operation));
                if let Some(active_operation) = active_operation {
                    (None, false, Some(active_operation))
                } else {
                    let (load, leader) = if let Some(load) = state
                        .workspaces
                        .get(&registry_load_key)
                        .and_then(Weak::upgrade)
                    {
                        (load, false)
                    } else {
                        let load = Arc::new(Workspace::new());
                        state
                            .workspaces
                            .insert(registry_load_key.clone(), Arc::downgrade(&load));
                        (load, true)
                    };
                    (Some(load), leader, None)
                }
            };

            if let Some(active_operation) = active_operation {
                active_operation.done.wait();
                continue;
            }
            let load = load.expect("shared analyzer load was registered");
            if leader {
                let guard = SharedAnalyzerWorkspaceLoadGuard {
                    registry: self,
                    key: &registry_load_key,
                    load: &load,
                    completed: false,
                };
                let report = |message: String| {
                    progress(message.clone());
                    load.report(message);
                };
                let result =
                    SharedWorld::load_workspace(source.clone(), config, &report).and_then(|ws| {
                        let scan = scan::Scan::start(&world)?;
                        let loaded = SharedWorld::prepare_loaded_workspace(
                            WorkspaceId::new(&load),
                            ws,
                            config,
                            &[],
                            config.load.macro_state(),
                            &scan.file_ids,
                        )?;
                        scan.commit(vec![loaded], None)
                    });
                guard.complete(result);
            }
            let result = load.wait(progress);
            if leader || result.is_ok() {
                return result.map(|()| load);
            }
        }
    }

    pub(super) fn unregister(&self, key: &SharedAnalyzerBackendKey, id: u64) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.workspaces.retain(|_, ws| ws.strong_count() != 0);
        if let Some(sessions) = state.views.get_mut(key) {
            sessions.remove(&id);
            if sessions.is_empty() {
                state.views.remove(key);
            }
        }
    }

    pub fn backend_snapshots(&self) -> (Vec<SharedAnalyzerBackendSnapshot>, Option<usize>) {
        let (world, views) = {
            let Ok(state) = self.state.lock() else {
                return (Vec::new(), None);
            };
            let Some(world) = state.world.upgrade() else {
                return (Vec::new(), Some(0));
            };
            (world, state.views.clone())
        };
        let guard = world.try_lock();
        let state = match &guard {
            Ok(_) => BackendSnapshotState::Ready,
            Err(std::sync::TryLockError::WouldBlock) => BackendSnapshotState::Busy,
            Err(std::sync::TryLockError::Poisoned(_)) => BackendSnapshotState::Poisoned,
        };
        let world = guard.as_deref().ok();
        let snapshots = views
            .into_iter()
            .map(|(key, sessions)| {
                let overlays = world.map(|world| {
                    sessions
                        .iter()
                        .filter_map(|id| world.session_overlays.get(id))
                });
                let workspace_loads = world.map(|world| {
                    let mut seen = rustc_hash::FxHashSet::default();
                    sessions
                        .iter()
                        .filter_map(|id| world.workspace_updates.get(id))
                        .flat_map(|view| &view.workspaces)
                        .map(WorkspaceId::new)
                        .filter(|id| seen.insert(id.clone()))
                        .filter_map(|id| world.loaded_workspaces.get(&id))
                        .map(|ws| ws.summary.clone())
                        .collect()
                });
                SharedAnalyzerBackendSnapshot {
                    key,
                    state,
                    client_sessions: sessions.len(),
                    overlay_sessions: overlays.clone().map(Iterator::count),
                    overlay_files: overlays
                        .map(|overlays| overlays.flat_map(ActiveSessionOverlay::file_ids).count()),
                    workspace_loads,
                }
            })
            .collect();
        (snapshots, world.map(|w| w.loaded_workspaces.len()))
    }

    pub(crate) fn request_gc(&self) {
        ide_db::gc::request();
    }

    fn collect_garbage(&self) {
        let state = self
            .state
            .lock()
            .expect("shared analyzer registry mutex poisoned");
        let world = state.world.upgrade();
        let mut host = world
            .as_ref()
            .map(|world| world.lock().expect("shared world mutex poisoned"));
        if let Some(host) = &mut host {
            host.host.trigger_cancellation();
        }
        // Registration is locked and every snapshot and standalone database is idle.
        unsafe { hir::collect_ty_garbage() };
        drop(host);
        drop(state);
    }
}

impl<T: Clone> SharedAnalyzerWorkspaceLoad<T> {
    pub(super) fn new() -> Self {
        Self {
            result: OnceLock::new(),
            listeners: Mutex::default(),
            done: Completion::default(),
        }
    }

    pub(super) fn report(&self, message: String) {
        self.listeners
            .lock()
            .unwrap()
            .retain(|listener| listener.send(message.clone()).is_ok());
    }

    pub(super) fn finish(&self, result: anyhow::Result<T>) {
        assert!(
            self.result
                .set(result.map_err(|error| format!("{error:#}")))
                .is_ok()
        );
        self.listeners.lock().unwrap().clear();
        self.done.set(()).unwrap();
    }

    pub(super) fn wait(&self, progress: &dyn Fn(String)) -> anyhow::Result<T> {
        let mut listeners = self.listeners.lock().unwrap();
        if self.result.get().is_none() {
            let (sender, receiver) = crossbeam_channel::unbounded();
            listeners.push(sender);
            drop(listeners);
            for message in receiver {
                progress(message);
            }
        }
        self.result.wait().clone().map_err(anyhow::Error::msg)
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
                .get(&waiter.load)
                .and_then(|q| q.front())
                .map(|(_, op)| op);
            let ready = match waiter.kind {
                SharedAnalyzerOperationKind::Explicit => {
                    head.is_some_and(|h| Arc::ptr_eq(h, op))
                        && op.pending.iter().all(|done| done.get().is_some())
                }
                SharedAnalyzerOperationKind::Normal => head.is_none_or(|h| h.follows(op)),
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
    pub(super) fn follows(&self, other: &Self) -> bool {
        self.pending
            .iter()
            .any(|done| Arc::ptr_eq(done, &other.done))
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
        (self.turn_ready() && !self.finished()).then(|| {
            self.keys
                .lock()
                .expect("shared operation keys mutex poisoned")
                .clone()
        })
    }

    pub(super) fn finished(&self) -> bool {
        self.done.get().is_some()
    }
}

impl SharedAnalyzerWorkspaceLoadGuard<'_> {
    fn complete(mut self, result: anyhow::Result<()>) {
        self.finish(result);
        self.completed = true;
    }

    fn finish(&self, result: anyhow::Result<()>) {
        let mut state = self.registry.state.lock().unwrap();
        if result.is_err() {
            state.workspaces.remove(self.key);
        }
        self.load.finish(result);
        state.wake_waiters();
    }
}

impl Drop for SharedAnalyzerWorkspaceLoadGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.finish(Err(anyhow::format_err!("workspace load was abandoned")));
    }
}
