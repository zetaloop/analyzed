#[path = "shared_analyzer/overlay.rs"]
mod overlay;
#[path = "shared_analyzer/registry.rs"]
mod registry;
#[path = "shared_analyzer/workspace.rs"]
mod workspace;
use overlay::ActiveSessionOverlay;
use registry::SharedAnalyzerWorkspaceLoad;
pub use registry::{
    BackendSnapshotState, SharedAnalyzerBackendSnapshot, SharedAnalyzerRegistry,
    shared_analyzer_registry,
};
#[path = "shared_analyzer/build.rs"]
mod build;
pub(crate) use build::BuildRequest;
#[path = "shared_analyzer/loader.rs"]
mod loader;
#[path = "shared_analyzer/roots.rs"]
mod roots;
#[path = "shared_analyzer/scan.rs"]
mod scan;
pub(crate) use loader::{ChangedPath, DiskEvent, LoaderHandle};

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, hash_map::Entry},
    env, fmt,
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{
        Arc, Condvar, LazyLock, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

use hir::{ChangeWithProcMacros, ProcMacrosBuilder};
use ide::{Analysis, AnalysisHost, FileId};
use ide_db::{
    FxHashMap,
    base_db::{
        CrateBuilderId, CrateGraphBuilder, CratesIdMap, DependencyBuilder, FileSet, LibraryRoots,
        LocalRoots, ProcMacroLoadingError, ProcMacroPaths, SourceDatabase, SourceRoot,
        SourceRootId, all_crates,
        salsa::{Durability, Revision, Setter as _},
    },
};
use load_cargo::{
    LoadCargoConfig, ProcMacroLoad, ProcMacroLoadState, ProcMacroServerChoice, SourceRootConfig,
    collect_proc_macros, load_workspace_change, source_root_for_path, workspace_source_root_config,
};
use lsp_types::Uri;
use proc_macro_api::client::ProcMacroClient;
pub use project_model::CargoConfig;
use project_model::{
    CargoFeatures, InvocationStrategy, ManifestPath, ProjectWorkspace, ProjectWorkspaceKind,
    WorkspaceBuildScripts,
};
use vfs::{AbsPathBuf, LineEndings, Vfs, VfsPath};

pub static RUST_ANALYZER_VERSION: LazyLock<String> =
    LazyLock::new(|| include_str!("upstream-version").to_owned());

pub fn run_shared_rust_analyzer_lsp_session(
    connection: lsp_server::Connection,
) -> anyhow::Result<()> {
    crate::session::run_session(connection, crate::session::IoThreads::External, None)
}

pub fn run_shared_rust_analyzer_lsp_session_with_config(
    mut config: crate::config::Config,
    connection: lsp_server::Connection,
) -> anyhow::Result<()> {
    crate::session::discover_workspaces(&mut config);
    crate::session::main_loop(config, connection)
}

#[derive(Default)]
struct SharedBaseFileIds(Mutex<BTreeMap<String, FileId>>);

impl SharedBaseFileIds {
    fn resolve(&self, key: String) -> FileId {
        *self
            .0
            .lock()
            .expect("shared base file ID map is poisoned")
            .entry(key)
            .or_insert_with(allocate_shared_file_id)
    }
}

pub(crate) struct SharedAnalyzerReload {
    pending_loads: Vec<Arc<SharedAnalyzerWorkspaceLoad>>,
    pending_normal_operations: Vec<Arc<SharedAnalyzerReload>>,
    phase: Mutex<()>,
    keys: Mutex<Vec<ProcMacroSpawnKey>>,
    generation: AtomicU64,
    turn_ready: AtomicBool,
    result: Mutex<Option<Result<Vec<usize>, String>>>,
    ready: Condvar,
}

#[derive(Clone)]
pub(crate) struct SharedAnalyzerOperationToken {
    session_id: u64,
    operation: Option<Arc<SharedAnalyzerReload>>,
    generation: u64,
}

impl fmt::Debug for SharedAnalyzerOperationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SharedAnalyzerOperationToken")
            .field("session_id", &self.session_id)
            .field("active", &self.operation.is_some())
            .field("generation", &self.generation)
            .finish()
    }
}

pub(crate) struct SharedAnalyzerOperationWaiter {
    registry: Weak<SharedAnalyzerRegistry>,
    world: SharedAnalyzerWorldKey,
    operation: Arc<SharedAnalyzerReload>,
    kind: SharedAnalyzerOperationKind,
}

#[derive(Clone, Copy)]
enum SharedAnalyzerOperationKind {
    Explicit,
    Normal,
}

struct SharedAnalyzerRegistryLease {
    registry: Weak<SharedAnalyzerRegistry>,
    key: SharedAnalyzerBackendKey,
}

struct WorldLifetime;

impl Drop for WorldLifetime {
    fn drop(&mut self) {
        ide_db::gc::request();
    }
}

#[derive(Default)]
struct SharedWorldAccess {
    state: Mutex<SharedWorldAccessState>,
    ready: Condvar,
    overlay_update: Mutex<()>,
}

#[derive(Default)]
struct SharedWorldAccessState {
    readers: BTreeMap<u64, usize>,
    foreground: usize,
    pending_writers: BTreeMap<Option<u64>, usize>,
    foreign_epochs: BTreeMap<u64, u64>,
}

pub(crate) struct SharedAnalyzerReadPermit {
    access: Arc<SharedWorldAccess>,
    session_id: u64,
    foreign_epoch: u64,
    foreground: bool,
}

struct SharedAnalyzerWritePermit {
    access: Arc<SharedWorldAccess>,
    owner: Option<u64>,
}

impl SharedWorldAccess {
    fn read(self: &Arc<Self>, session_id: u64, foreground: bool) -> SharedAnalyzerReadPermit {
        let mut state = self
            .state
            .lock()
            .expect("shared world access mutex poisoned");
        while state.read_is_blocked(session_id) || (foreground && !state.pending_writers.is_empty())
        {
            state = self
                .ready
                .wait(state)
                .expect("shared world access mutex poisoned");
        }
        *state.readers.entry(session_id).or_default() += 1;
        state.foreground += usize::from(foreground);
        let foreign_epoch = *state.foreign_epochs.entry(session_id).or_default();
        SharedAnalyzerReadPermit {
            access: Arc::clone(self),
            session_id,
            foreign_epoch,
            foreground,
        }
    }

    fn write(
        self: &Arc<Self>,
        world: &Mutex<SharedWorld>,
        owner: Option<u64>,
    ) -> SharedAnalyzerWritePermit {
        let mut state = self
            .state
            .lock()
            .expect("shared world access mutex poisoned");
        *state.pending_writers.entry(owner).or_default() += 1;
        let permit = SharedAnalyzerWritePermit {
            access: Arc::clone(self),
            owner,
        };
        // Synchronous handlers run in the main loop and have no cancellation response.
        while state.foreground != 0 {
            state = self
                .ready
                .wait(state)
                .expect("shared world access mutex poisoned");
        }
        let has_foreign_readers = state
            .readers
            .iter()
            .any(|(&reader, &count)| Some(reader) != owner && count > 0);
        for (&session, epoch) in &mut state.foreign_epochs {
            if Some(session) != owner {
                *epoch += 1;
            }
        }
        if has_foreign_readers {
            drop(state);
            world
                .lock()
                .expect("shared world mutex poisoned")
                .host
                .trigger_cancellation();
            state = self
                .state
                .lock()
                .expect("shared world access mutex poisoned");
        }
        while state.write_is_blocked(owner) {
            state = self
                .ready
                .wait(state)
                .expect("shared world access mutex poisoned");
        }
        permit
    }

    fn unregister_session(&self, session_id: u64) {
        self.state
            .lock()
            .expect("shared world access mutex poisoned")
            .foreign_epochs
            .remove(&session_id);
    }
}

impl SharedWorldAccessState {
    fn read_is_blocked(&self, session_id: u64) -> bool {
        self.pending_writers
            .iter()
            .any(|(owner, count)| *count > 0 && *owner != Some(session_id))
    }

    fn write_is_blocked(&self, owner: Option<u64>) -> bool {
        self.readers
            .iter()
            .any(|(reader, count)| *count > 0 && owner != Some(*reader))
    }
}

impl Drop for SharedAnalyzerReadPermit {
    fn drop(&mut self) {
        let mut state = self.state();
        state.foreground -= usize::from(self.foreground);
        let count = state
            .readers
            .get_mut(&self.session_id)
            .expect("shared world reader was registered");
        *count -= 1;
        if *count == 0 {
            state.readers.remove(&self.session_id);
        }
        self.access.ready.notify_all();
    }
}

impl SharedAnalyzerReadPermit {
    fn state(&self) -> std::sync::MutexGuard<'_, SharedWorldAccessState> {
        self.access
            .state
            .lock()
            .expect("shared world access mutex poisoned")
    }

    fn foreign_epoch(&self) -> u64 {
        self.foreign_epoch
    }
}

impl Drop for SharedAnalyzerWritePermit {
    fn drop(&mut self) {
        let mut state = self.state();
        let count = state
            .pending_writers
            .get_mut(&self.owner)
            .expect("shared world writer was registered");
        *count -= 1;
        if *count == 0 {
            state.pending_writers.remove(&self.owner);
        }
        self.access.ready.notify_all();
    }
}

impl SharedAnalyzerWritePermit {
    fn state(&self) -> std::sync::MutexGuard<'_, SharedWorldAccessState> {
        self.access
            .state
            .lock()
            .expect("shared world access mutex poisoned")
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SharedAnalyzerBackendKey {
    pub shared_world: SharedAnalyzerWorldKey,
    pub workspace_view: SharedAnalyzerViewKey,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SharedAnalyzerWorldKey {
    pub cargo: SharedAnalyzerCargoConfigKey,
    pub database: SharedAnalyzerDatabaseConfigKey,
    pub load: SharedAnalyzerLoadKey,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SharedAnalyzerDatabaseConfigKey {
    pub expand_proc_attr_macros: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SharedAnalyzerCargoConfigKey(pub CargoConfig);

impl Hash for SharedAnalyzerCargoConfigKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.config_path.hash(state);
        self.0.target.hash(state);
        self.0.extra_args.hash(state);
        self.0.run_build_script_command.hash(state);
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SharedAnalyzerLoadKey {
    pub load_out_dirs_from_check: bool,
    pub proc_macro_server: SharedAnalyzerProcMacroServerKey,
    pub ignored_proc_macros: Vec<(Box<str>, Vec<Box<str>>)>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum SharedAnalyzerProcMacroServerKey {
    None,
    Sysroot,
    Explicit(String),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SharedAnalyzerViewKey {
    pub projects: Vec<String>,
    pub excluded_paths: Vec<String>,
}

#[derive(Clone)]
enum SharedAnalyzerWorkspaceLoadSource {
    Project(crate::config::LinkedProject),
    DetachedFile(ManifestPath),
}

pub(crate) fn shared_database_config_key(
    config: &crate::config::Config,
) -> SharedAnalyzerDatabaseConfigKey {
    SharedAnalyzerDatabaseConfigKey {
        expand_proc_attr_macros: config.expand_proc_attr_macros(),
    }
}

pub(crate) fn shared_analyzer_context_from_config(
    config: &crate::config::Config,
) -> anyhow::Result<(SharedAnalyzerBackendKey, Arc<SharedAnalyzerConfig>)> {
    let mut excluded_paths = config
        .excluded()
        .map(|path| path_key(&VfsPath::from(path)))
        .collect::<Vec<_>>();
    excluded_paths.sort();
    excluded_paths.dedup();
    let projects = config.linked_or_discovered_projects();
    let detached_files = config
        .detached_files()
        .iter()
        .cloned()
        .map(ManifestPath::try_from)
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    let mut project_keys = projects.iter().map(shared_project_key).collect::<Vec<_>>();
    project_keys.extend(detached_files.iter().map(shared_detached_file_key));
    project_keys.sort();
    project_keys.dedup();
    let cargo_config = config.cargo(None);
    let load = shared_load_config_from_config(config)?;
    let backend_key = SharedAnalyzerBackendKey {
        shared_world: SharedAnalyzerWorldKey {
            cargo: cargo_config_key(&cargo_config),
            database: shared_database_config_key(config),
            load: load.key.clone(),
        },
        workspace_view: SharedAnalyzerViewKey {
            projects: project_keys,
            excluded_paths: excluded_paths.clone(),
        },
    };

    Ok((
        backend_key,
        Arc::new(SharedAnalyzerConfig {
            excluded_paths,
            projects,
            detached_files,
            cargo_config,
            load,
        }),
    ))
}

pub struct SharedAnalyzerConfig {
    excluded_paths: Vec<String>,
    projects: Vec<crate::config::LinkedProject>,
    detached_files: Vec<ManifestPath>,
    pub(crate) cargo_config: CargoConfig,
    pub(crate) load: SharedLoadConfig,
}

impl SharedAnalyzerConfig {
    pub fn excluded_paths(&self) -> &[String] {
        &self.excluded_paths
    }

    fn workspace_sources(
        &self,
    ) -> impl Iterator<Item = (String, SharedAnalyzerWorkspaceLoadSource)> + '_ {
        self.projects
            .iter()
            .map(|project| {
                (
                    shared_project_key(project),
                    SharedAnalyzerWorkspaceLoadSource::Project(project.clone()),
                )
            })
            .chain(self.detached_files.iter().map(|file| {
                (
                    shared_detached_file_key(file),
                    SharedAnalyzerWorkspaceLoadSource::DetachedFile(file.clone()),
                )
            }))
    }
}

fn shared_project_key(project: &crate::config::LinkedProject) -> String {
    match project {
        crate::config::LinkedProject::ProjectManifest(manifest) => format!("manifest:{manifest}"),
        crate::config::LinkedProject::InlineProjectJson(project) => format!("json:{project:?}"),
    }
}

fn shared_detached_file_key(file: &ManifestPath) -> String {
    format!("detached:{file}")
}

#[derive(Clone)]
pub(crate) struct SharedLoadConfig {
    processes: usize,
    key: SharedAnalyzerLoadKey,
    prefill_caches: bool,
    num_worker_threads: usize,
}

impl SharedLoadConfig {
    pub(crate) fn to_load_cargo_config(&self) -> LoadCargoConfig {
        LoadCargoConfig {
            load_out_dirs_from_check: self.key.load_out_dirs_from_check,
            with_proc_macro_server: match &self.key.proc_macro_server {
                SharedAnalyzerProcMacroServerKey::None => ProcMacroServerChoice::None,
                SharedAnalyzerProcMacroServerKey::Sysroot => ProcMacroServerChoice::Sysroot,
                SharedAnalyzerProcMacroServerKey::Explicit(path) => {
                    ProcMacroServerChoice::Explicit(AbsPathBuf::assert_utf8(PathBuf::from(path)))
                }
            },
            prefill_caches: self.prefill_caches,
            num_worker_threads: self.num_worker_threads,
            proc_macro_processes: self.processes,
        }
    }
}

fn shared_load_config_from_config(
    config: &crate::config::Config,
) -> anyhow::Result<SharedLoadConfig> {
    let mut ignored_proc_macros = Vec::new();
    if config.expand_proc_macros() {
        ignored_proc_macros.extend(config.ignored_proc_macros(None).iter().map(
            |(name, macros)| {
                let mut macros = macros.to_vec();
                macros.sort();
                macros.dedup();
                (name.clone(), macros)
            },
        ));
    }
    ignored_proc_macros.sort();

    Ok(SharedLoadConfig {
        processes: config.proc_macro_num_processes(),
        key: SharedAnalyzerLoadKey {
            load_out_dirs_from_check: config.run_build_scripts(None),
            proc_macro_server: if config.expand_proc_macros() {
                config
                    .proc_macro_srv()
                    .map(|path| SharedAnalyzerProcMacroServerKey::Explicit(path.to_string()))
                    .unwrap_or(SharedAnalyzerProcMacroServerKey::Sysroot)
            } else {
                SharedAnalyzerProcMacroServerKey::None
            },
            ignored_proc_macros,
        },
        prefill_caches: config.prefill_caches(),
        num_worker_threads: config.prime_caches_num_threads(),
    })
}

fn cargo_config_key(config: &CargoConfig) -> SharedAnalyzerCargoConfigKey {
    let mut config = config.clone();
    let CargoConfig {
        features,
        invocation_strategy,
        run_build_script_command,
        config_path: _,
        all_targets: _,
        target: _,
        sysroot: _,
        sysroot_src: _,
        rustc_source: _,
        extra_includes: _,
        cfg_overrides: _,
        wrap_rustc_in_build_scripts: _,
        extra_args: _,
        extra_env: _,
        target_dir_config: _,
        set_test: _,
        no_deps: _,
        metadata_extra_args: _,
    } = &mut config;
    if let CargoFeatures::Selected { features, .. } = features {
        features.sort_unstable();
        features.dedup();
    }
    if run_build_script_command.is_none() {
        *invocation_strategy = InvocationStrategy::PerWorkspace;
    }
    SharedAnalyzerCargoConfigKey(config)
}

#[derive(Clone, Debug)]
pub struct WorkspaceSummary {
    pub root: String,
    pub manifest: String,
    pub packages: usize,
    pub files: usize,
    pub proc_macro_server: bool,
}

type SharedWorkspaceResult = Result<usize, String>;

pub(crate) struct SharedAnalyzerSession {
    runtime: SharedAnalyzerRuntime,
    workspaces: Vec<SharedWorkspaceResult>,
}

impl SharedAnalyzerSession {
    fn new(
        world: Arc<Mutex<SharedWorld>>,
        view: WorkspaceView,
        registry: Weak<SharedAnalyzerRegistry>,
        key: SharedAnalyzerBackendKey,
        config: Arc<SharedAnalyzerConfig>,
        reload: Option<Arc<SharedAnalyzerReload>>,
        workspaces: Vec<SharedWorkspaceResult>,
    ) -> Self {
        let runtime =
            SharedAnalyzerRuntime::new(Arc::clone(&world), &view, registry, key, config, reload);

        Self {
            runtime,
            workspaces,
        }
    }

    pub(crate) fn workspaces(
        &self,
    ) -> anyhow::Result<(Vec<anyhow::Result<ProjectWorkspace>>, bool)> {
        let world = self
            .runtime
            .session
            .world
            .lock()
            .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?;
        let build_data_loaded = self.workspaces.iter().all(|workspace| {
            workspace.as_ref().map_or(true, |index| {
                world.loaded_workspaces[*index].input.build_data_loaded
            })
        });
        let workspaces = self
            .workspaces
            .iter()
            .map(|workspace| match workspace.as_ref() {
                Ok(index) => Ok(world.loaded_workspaces[*index].workspace.clone()),
                Err(error) => Err(anyhow::format_err!("{error}")),
            })
            .collect();

        Ok((workspaces, build_data_loaded))
    }

    pub(crate) fn runtime(&self) -> SharedAnalyzerRuntime {
        self.runtime.clone()
    }
}

#[derive(Clone)]
pub(crate) struct SharedAnalyzerRuntime {
    session: Arc<SharedAnalyzerRuntimeSession>,
}

pub(crate) struct SharedAnalyzerRuntimeWeak {
    session: Weak<SharedAnalyzerRuntimeSession>,
}

struct SharedAnalyzerRuntimeSession {
    world: Arc<Mutex<SharedWorld>>,
    config: Arc<SharedAnalyzerConfig>,
    access: Arc<SharedWorldAccess>,
    id: u64,
    active: AtomicBool,
    processes: std::sync::atomic::AtomicUsize,

    input_generation: Arc<AtomicU64>,
    view_generation: Arc<AtomicU64>,
    overlay_generation: AtomicU64,
    config_generation_seen: AtomicU64,
    workspace_updates: crossbeam_channel::Receiver<()>,
    workspace_update_pending: Arc<AtomicBool>,
    workspace_indexes: Vec<usize>,
    excluded_paths: Vec<String>,
    file_mappings: Mutex<SharedFileMappings>,
    analysis_cache: Mutex<SharedAnalysisCache>,
    registry_lease: SharedAnalyzerRegistryLease,
    reload: Mutex<Option<Arc<SharedAnalyzerReload>>>,
    next_reload: Mutex<Option<Arc<SharedAnalyzerReload>>>,
    rebuild: Mutex<Option<Arc<SharedAnalyzerReload>>>,
    normal: Mutex<Option<Arc<SharedAnalyzerReload>>>,
    activity: ide_db::gc::Session,
}

#[derive(Clone)]
pub(crate) struct SharedAnalyzerSnapshotToken {
    session: Arc<SharedAnalyzerRuntimeSession>,
    base_generation: u64,
    overlay_generation: u64,
    foreign_epoch: u64,
}

struct SharedAnalyzerAnalysisGuard {
    _world: SharedAnalyzerReadPermit,
    _gc: Arc<ide_db::gc::Activity>,
    snapshot: SharedAnalyzerSnapshotToken,
}

#[derive(Clone)]
pub(crate) struct SharedAnalyzerPendingAnalysis {
    runtime: SharedAnalyzerRuntime,
}

impl SharedAnalyzerPendingAnalysis {
    pub(crate) fn activate(&self) -> ide::Cancellable<Analysis> {
        self.runtime.try_analysis(false)
    }

    pub(crate) fn activate_snapshot(
        &self,
    ) -> ide::Cancellable<(Analysis, SharedAnalyzerSnapshotToken)> {
        let analysis = self.activate()?;
        let snapshot = self.runtime.snapshot_token(&analysis);
        Ok((analysis, snapshot))
    }
}

impl SharedAnalyzerSnapshotToken {
    pub(crate) fn can_replay(&self, next: &Self) -> bool {
        self.session.active.load(Ordering::SeqCst)
            && Arc::ptr_eq(&self.session, &next.session)
            && self.base_generation == next.base_generation
            && self.overlay_generation == next.overlay_generation
            && self.foreign_epoch < next.foreign_epoch
    }

    pub(crate) fn replayable(&self) -> bool {
        self.session.active.load(Ordering::SeqCst)
            && self.base_generation == self.session.view_generation.load(Ordering::SeqCst)
            && self.overlay_generation == self.session.overlay_generation.load(Ordering::SeqCst)
            && self
                .session
                .access
                .state
                .lock()
                .expect("shared world access mutex poisoned")
                .foreign_epochs
                .get(&self.session.id)
                .is_some_and(|epoch| *epoch > self.foreign_epoch)
    }

    pub(crate) fn active(&self) -> bool {
        self.session.active.load(Ordering::SeqCst)
    }

    pub(crate) fn replay_after_write(&self) -> bool {
        if !self.replayable() {
            return false;
        }
        let _read = self.session.access.read(self.session.id, false);
        self.replayable()
    }
}

// The crate view and session mappings only move when the world's
// inputs move. Recomputing them on every snapshot walks every crate in the
// merged world and re-verifies it against the current salsa revision, which
// under cross-session write traffic turns each snapshot into seconds of
// revalidation and starves the session's main loop.
#[derive(Default)]
struct SharedAnalysisCache {
    generation: Option<u64>,
    view: Arc<ide_db::base_db::CrateView>,
}

impl SharedAnalyzerRuntimeSession {
    fn retire(&self) {
        if self.active.swap(false, Ordering::SeqCst) {
            self.activity.set_busy(true);
            let mut world = self.world.lock().expect("shared world mutex poisoned");
            if let Ok(mut pools) = POOLS.lock() {
                for p in pools.iter_mut() {
                    if p.users.remove(&self.id).is_some()
                        && let Err(e) = p.resize()
                    {
                        tracing::error!(%e,"failed to resize proc-macro pool");
                    }
                }
            }
            world.active_sessions -= 1;
            if world.active_sessions == 0 {
                world.host.trigger_cancellation();
            }
        }
    }

    fn cancel_operations(&self, registry: &SharedAnalyzerRegistry, error: &anyhow::Error) {
        for slot in [&self.reload, &self.next_reload, &self.rebuild] {
            if let Ok(mut slot) = slot.lock()
                && let Some(operation) = slot.take()
                && !operation.finished()
            {
                registry.cancel_operation(&self.registry_lease.key, &operation, error);
            }
        }
        if let Ok(mut normal) = self.normal.lock()
            && let Some(operation) = normal.take()
            && !operation.finished()
        {
            registry.finish_normal_operation(
                &self.registry_lease.key,
                &operation,
                &Err(anyhow::format_err!("{error:#}")),
            );
        }
    }
}

impl Drop for SharedAnalyzerRuntimeSession {
    fn drop(&mut self) {
        self.retire();
        let lease = &self.registry_lease;
        if let Some(registry) = lease.registry.upgrade() {
            self.cancel_operations(
                &registry,
                &anyhow::format_err!("shared analyzer session dropped"),
            );
        }
        let removed = self.world.lock().is_ok_and(|mut world| {
            if world
                .session_overlays
                .get(&self.id)
                .is_some_and(|o| !o.files_by_path.is_empty())
            {
                return false;
            }
            world.unregister_session(self.id);
            true
        });
        if !removed {
            let _write = self.access.write(&self.world, Some(self.id));
            if let Ok(mut world) = self.world.lock()
                && world.unregister_session(self.id)
            {
                ide_db::gc::changed();
            }
        }
        self.access.unregister_session(self.id);
        if let Some(registry) = lease.registry.upgrade() {
            registry.unregister(&lease.key);
        }
    }
}

impl std::fmt::Debug for SharedAnalyzerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedAnalyzerRuntime")
            .field("session", &self.session_id())
            .finish_non_exhaustive()
    }
}

impl SharedAnalyzerRuntimeWeak {
    pub(crate) fn upgrade(&self) -> Option<SharedAnalyzerRuntime> {
        let session = self.session.upgrade()?;
        Some(SharedAnalyzerRuntime { session })
    }
}

impl SharedAnalyzerRuntime {
    pub(crate) fn priming_scope(
        &self,
        state: &crate::global_state::GlobalState,
    ) -> triomphe::Arc<[ide::Crate]> {
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        let roots = self.crate_view(&world);
        world.priming_scope(self.session_id(), self.workspace_indexes(), &roots, state)
    }

    fn new(
        world: Arc<Mutex<SharedWorld>>,
        view: &WorkspaceView,
        registry: Weak<SharedAnalyzerRegistry>,
        key: SharedAnalyzerBackendKey,
        config: Arc<SharedAnalyzerConfig>,
        reload: Option<Arc<SharedAnalyzerReload>>,
    ) -> Self {
        let activity = ide_db::gc::Session::enter();
        let view_generation = Arc::new(AtomicU64::default());
        let workspace_indexes = view.workspace_indexes().collect::<Vec<_>>();
        let excluded_paths = view.excluded_paths().to_vec();
        let (id, input_generation, access, workspace_updates, workspace_update_pending) = world
            .lock()
            .expect("shared world mutex poisoned")
            .register_session(view, Arc::clone(&view_generation));
        let session = Arc::new(SharedAnalyzerRuntimeSession {
            world: Arc::clone(&world),
            processes: std::sync::atomic::AtomicUsize::new(config.load.processes),
            config,
            access,
            activity,
            id,
            active: AtomicBool::new(true),

            input_generation,
            view_generation,
            overlay_generation: AtomicU64::new(0),
            config_generation_seen: AtomicU64::new(u64::MAX),
            workspace_updates,
            workspace_update_pending,
            workspace_indexes,
            excluded_paths,
            file_mappings: Mutex::new(SharedFileMappings::default()),
            analysis_cache: Mutex::new(SharedAnalysisCache::default()),
            registry_lease: SharedAnalyzerRegistryLease { registry, key },
            reload: Mutex::new(reload),
            next_reload: Mutex::new(None),
            rebuild: Mutex::new(None),
            normal: Mutex::new(None),
        });

        let runtime = Self { session };
        runtime.refresh_session_cache_from_world();
        runtime
    }

    pub(crate) fn session_id(&self) -> u64 {
        self.session.id
    }

    pub(crate) fn is_same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.session, &other.session)
    }

    pub(crate) fn retire(&self) {
        self.session.retire();
    }

    pub(crate) fn downgrade(&self) -> SharedAnalyzerRuntimeWeak {
        SharedAnalyzerRuntimeWeak {
            session: Arc::downgrade(&self.session),
        }
    }

    pub(crate) fn begin_reload(
        &self,
    ) -> anyhow::Result<Option<(SharedAnalyzerOperationToken, SharedAnalyzerOperationWaiter)>> {
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return Ok(None);
        };
        let operation = registry.enqueue_operation(lease.key.clone())?;
        let mut reload = self
            .session
            .reload
            .lock()
            .map_err(|error| anyhow::format_err!("shared reload mutex is poisoned: {error}"))?;
        let slot = if reload.is_none() {
            &mut *reload
        } else {
            drop(reload);
            let mut next =
                self.session.next_reload.lock().map_err(|error| {
                    anyhow::format_err!("shared reload mutex is poisoned: {error}")
                })?;
            if next.is_some() {
                registry.cancel_operation(
                    &lease.key,
                    &operation,
                    &anyhow::format_err!("shared reload request was coalesced"),
                );
                return Ok(None);
            }
            *next = Some(Arc::clone(&operation));
            let token = SharedAnalyzerOperationToken {
                session_id: self.session_id(),
                operation: Some(Arc::clone(&operation)),
                generation: operation.generation(),
            };
            let waiter = SharedAnalyzerOperationWaiter {
                registry: lease.registry.clone(),
                world: lease.key.shared_world.clone(),
                operation,
                kind: SharedAnalyzerOperationKind::Explicit,
            };
            return Ok(Some((token, waiter)));
        };
        *slot = Some(Arc::clone(&operation));
        let token = SharedAnalyzerOperationToken {
            session_id: self.session_id(),
            operation: Some(Arc::clone(&operation)),
            generation: operation.generation(),
        };
        let waiter = SharedAnalyzerOperationWaiter {
            registry: lease.registry.clone(),
            world: lease.key.shared_world.clone(),
            operation,
            kind: SharedAnalyzerOperationKind::Explicit,
        };
        Ok(Some((token, waiter)))
    }

    pub(crate) fn activate_reload(&self, token: &SharedAnalyzerOperationToken) -> bool {
        let Some(expected) = &token.operation else {
            return false;
        };
        let mut reload = self
            .session
            .reload
            .lock()
            .expect("shared reload mutex poisoned");
        if reload
            .as_ref()
            .is_some_and(|operation| Arc::ptr_eq(operation, expected) && operation.turn_ready())
        {
            return true;
        }
        if reload.is_some() {
            return false;
        }
        let mut next = self
            .session
            .next_reload
            .lock()
            .expect("shared reload mutex poisoned");
        if next
            .as_ref()
            .is_some_and(|operation| Arc::ptr_eq(operation, expected) && operation.turn_ready())
        {
            *reload = next.take();
            return true;
        }
        false
    }

    pub(crate) fn reload_registered(&self) -> bool {
        self.session
            .reload
            .lock()
            .expect("shared reload mutex poisoned")
            .is_some()
            || self
                .session
                .next_reload
                .lock()
                .expect("shared reload mutex poisoned")
                .is_some()
    }

    pub(crate) fn rebuild_registered(&self) -> bool {
        self.session
            .rebuild
            .lock()
            .expect("shared rebuild mutex poisoned")
            .is_some()
    }

    pub(crate) fn begin_rebuild(&self) -> anyhow::Result<bool> {
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return Ok(false);
        };
        let mut rebuild =
            self.session.rebuild.lock().map_err(|error| {
                anyhow::format_err!("shared rebuild mutex is poisoned: {error}")
            })?;
        if rebuild.is_some() {
            return Ok(false);
        }
        *rebuild = Some(registry.enqueue_operation(lease.key.clone())?);
        Ok(true)
    }

    pub(crate) fn rebuild_waiter(&self) -> Option<SharedAnalyzerOperationWaiter> {
        let lease = &self.session.registry_lease;
        let operation = self
            .session
            .rebuild
            .lock()
            .expect("shared rebuild mutex poisoned")
            .clone()?;
        Some(SharedAnalyzerOperationWaiter {
            registry: lease.registry.clone(),
            world: lease.key.shared_world.clone(),
            operation,
            kind: SharedAnalyzerOperationKind::Explicit,
        })
    }

    pub(crate) fn begin_normal_operation(&self) -> anyhow::Result<bool> {
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return Ok(true);
        };
        let mut normal = self.session.normal.lock().map_err(|error| {
            anyhow::format_err!("shared normal operation mutex is poisoned: {error}")
        })?;
        if normal.is_some() {
            return Ok(true);
        }
        let operation = registry.begin_normal_operation(lease.key.clone())?;
        let ready = registry.normal_operation_ready(&lease.key, &operation)?;
        *normal = Some(operation);
        Ok(ready)
    }

    pub(crate) fn normal_waiter(&self) -> Option<SharedAnalyzerOperationWaiter> {
        let lease = &self.session.registry_lease;
        let operation = self
            .session
            .normal
            .lock()
            .expect("shared normal operation mutex poisoned")
            .clone()?;
        Some(SharedAnalyzerOperationWaiter {
            registry: lease.registry.clone(),
            world: lease.key.shared_world.clone(),
            operation,
            kind: SharedAnalyzerOperationKind::Normal,
        })
    }

    pub(crate) fn finish_normal_operation(&self, result: anyhow::Result<()>) -> bool {
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return false;
        };
        let Ok(mut normal) = self.session.normal.lock() else {
            return false;
        };
        let Some(operation) = normal.take() else {
            return false;
        };
        let notify = result.is_ok();
        let result = result.map(|_| self.session.workspace_indexes.clone());
        let finished = registry.finish_normal_operation(&lease.key, &operation, &result);
        if !finished && !operation.finished() {
            *normal = Some(operation);
        } else if finished && notify {
            self.notify_workspace_updates();
        }
        finished
    }

    fn reload_keys(&self) -> Option<Vec<ProcMacroSpawnKey>> {
        self.session
            .reload
            .lock()
            .expect("shared reload mutex poisoned")
            .as_ref()
            .and_then(|reload| reload.active_keys())
    }

    fn rebuild_keys(&self) -> Option<Vec<ProcMacroSpawnKey>> {
        self.session
            .rebuild
            .lock()
            .expect("shared rebuild mutex poisoned")
            .as_ref()
            .and_then(|rebuild| rebuild.active_keys())
    }

    fn operation_keys(&self) -> Option<Vec<ProcMacroSpawnKey>> {
        self.reload_keys().or_else(|| self.rebuild_keys())
    }

    fn set_operation_keys(&self, rebuild: bool, keys: Vec<ProcMacroSpawnKey>) {
        let operation = if rebuild {
            &self.session.rebuild
        } else {
            &self.session.reload
        };
        if let Some(operation) = operation
            .lock()
            .expect("shared operation mutex poisoned")
            .as_ref()
        {
            operation.set_keys(keys);
        }
    }

    pub(crate) fn reload_operation_token(&self) -> Option<SharedAnalyzerOperationToken> {
        let operation = self
            .session
            .reload
            .lock()
            .expect("shared reload mutex poisoned")
            .clone()
            .filter(|operation| operation.turn_ready() && !operation.finished())?;
        let generation = operation.generation();
        Some(SharedAnalyzerOperationToken {
            session_id: self.session_id(),
            operation: Some(operation),
            generation,
        })
    }

    pub(crate) fn rebuild_operation_token(&self) -> Option<SharedAnalyzerOperationToken> {
        let operation = self
            .session
            .rebuild
            .lock()
            .expect("shared rebuild mutex poisoned")
            .clone()
            .filter(|operation| !operation.finished())?;
        let generation = operation.generation();
        Some(SharedAnalyzerOperationToken {
            session_id: self.session_id(),
            operation: Some(operation),
            generation,
        })
    }

    pub(crate) fn operation_scope_matches(&self, target: &Self) -> bool {
        self.session.registry_lease.key == target.session.registry_lease.key
    }

    pub(crate) fn operation_token(&self) -> SharedAnalyzerOperationToken {
        let operation = self
            .session
            .normal
            .lock()
            .expect("shared operation mutex poisoned")
            .clone()
            .or_else(|| {
                [&self.session.reload, &self.session.rebuild]
                    .into_iter()
                    .find_map(|slot| {
                        slot.lock()
                            .expect("shared operation mutex poisoned")
                            .clone()
                            .filter(|operation| operation.turn_ready())
                    })
            });
        let generation = operation
            .as_ref()
            .map_or(0, |operation| operation.generation());
        SharedAnalyzerOperationToken {
            session_id: self.session.id,
            operation,
            generation,
        }
    }

    pub(crate) fn operation_token_matches(&self, token: &SharedAnalyzerOperationToken) -> bool {
        let current = self.operation_token();
        match (&token.operation, &current.operation) {
            (Some(expected), Some(actual)) => {
                Arc::ptr_eq(expected, actual)
                    && token.generation == current.generation
                    && !expected.finished()
            }
            (None, None) => token.session_id == current.session_id,
            _ => false,
        }
    }

    pub(crate) fn normal_operation_matches(&self, token: &SharedAnalyzerOperationToken) -> bool {
        let normal = self
            .session
            .normal
            .lock()
            .expect("shared normal operation mutex poisoned")
            .clone();
        token
            .operation
            .as_ref()
            .zip(normal.as_ref())
            .is_some_and(|(expected, current)| {
                Arc::ptr_eq(expected, current)
                    && token.generation == current.generation()
                    && !expected.finished()
            })
    }

    pub(crate) fn cancel_operations(&self, reason: &str) {
        let Some(registry) = self.session.registry_lease.registry.upgrade() else {
            return;
        };
        self.session
            .cancel_operations(&registry, &anyhow::format_err!("{reason}"));
    }

    pub(crate) fn transfer_operations(&self, target: &Self) {
        if Arc::ptr_eq(&self.session, &target.session) {
            return;
        }
        Self::transfer_operation(&self.session.reload, &target.session.reload, "reload");
        Self::transfer_operation(
            &self.session.next_reload,
            &target.session.next_reload,
            "next reload",
        );
        Self::transfer_operation(&self.session.rebuild, &target.session.rebuild, "rebuild");
        Self::transfer_operation(&self.session.normal, &target.session.normal, "normal");
    }

    fn transfer_operation(
        source: &Mutex<Option<Arc<SharedAnalyzerReload>>>,
        target: &Mutex<Option<Arc<SharedAnalyzerReload>>>,
        name: &str,
    ) {
        let mut source = source
            .lock()
            .unwrap_or_else(|_| panic!("shared {name} operation mutex poisoned"));
        if source
            .as_ref()
            .is_some_and(|operation| operation.finished())
        {
            source.take();
        } else if source.is_some() {
            let mut target = target
                .lock()
                .unwrap_or_else(|_| panic!("shared {name} operation mutex poisoned"));
            assert!(
                target.is_none(),
                "shared {name} operation already transferred"
            );
            *target = source.take();
        }
    }

    fn operation_ready(&self) -> anyhow::Result<bool> {
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return Ok(true);
        };
        let reload = self
            .session
            .reload
            .lock()
            .expect("shared reload mutex poisoned")
            .clone();
        let rebuild = self
            .session
            .rebuild
            .lock()
            .expect("shared rebuild mutex poisoned")
            .clone();
        let normal = self
            .session
            .normal
            .lock()
            .expect("shared normal operation mutex poisoned")
            .clone();
        let Some(active) = registry.active_operation(&lease.key)? else {
            return Ok(reload.is_none() && rebuild.is_none());
        };
        Ok(reload.as_ref().is_some_and(|own| Arc::ptr_eq(own, &active))
            || rebuild
                .as_ref()
                .is_some_and(|own| Arc::ptr_eq(own, &active))
            || normal.as_ref().is_some_and(|own| {
                active
                    .pending_normal_operations
                    .iter()
                    .any(|pending| Arc::ptr_eq(pending, own))
            }))
    }

    fn commit_operation<T>(
        &self,
        expected: &SharedAnalyzerOperationToken,
        commit: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        if self
            .session
            .normal
            .lock()
            .expect("shared normal operation mutex poisoned")
            .is_some()
        {
            return self
                .operation_token_matches(expected)
                .then(commit)
                .transpose();
        }
        let reload = self
            .session
            .reload
            .lock()
            .expect("shared reload mutex poisoned")
            .clone();
        let rebuild = self
            .session
            .rebuild
            .lock()
            .expect("shared rebuild mutex poisoned")
            .clone();
        if reload.is_none() && rebuild.is_none() {
            return self
                .operation_token_matches(expected)
                .then(commit)
                .transpose();
        }
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return Ok(None);
        };
        let Some(active) = registry.active_operation(&lease.key)? else {
            return Ok(None);
        };
        let Some(operation) = [reload, rebuild]
            .into_iter()
            .flatten()
            .find(|operation| Arc::ptr_eq(operation, &active))
        else {
            return Ok(None);
        };
        let _phase = registry.begin_operation_phase(&lease.key, &operation)?;
        self.operation_token_matches(expected)
            .then(commit)
            .transpose()
    }

    pub(crate) fn finish_rebuild(&self, result: anyhow::Result<()>) -> bool {
        self.finish_explicit_operation(&self.session.rebuild, result, false)
    }

    fn finish_explicit_operation(
        &self,
        slot: &Mutex<Option<Arc<SharedAnalyzerReload>>>,
        result: anyhow::Result<()>,
        notify: bool,
    ) -> bool {
        let lease = &self.session.registry_lease;
        let Some(registry) = lease.registry.upgrade() else {
            return false;
        };
        let Ok(mut slot) = slot.lock() else {
            return false;
        };
        let Some(operation) = slot.take() else {
            return false;
        };
        let succeeded = result.is_ok();
        let result = result.map(|_| self.session.workspace_indexes.clone());
        let finished = registry.finish_operation(&lease.key, &operation, &result);
        if !finished && !operation.finished() {
            *slot = Some(operation);
        } else if finished && succeeded && notify {
            self.notify_workspace_updates();
        }
        finished
    }

    pub(crate) fn set_busy(&self, busy: bool) {
        self.session.activity.set_busy(busy);
    }

    pub(crate) fn config_generation_changed(&self) -> bool {
        let generation = self.session.view_generation.load(Ordering::SeqCst);
        self.session
            .config_generation_seen
            .swap(generation, Ordering::SeqCst)
            != generation
    }

    pub(crate) fn workspace_updates(&self) -> crossbeam_channel::Receiver<()> {
        self.session.workspace_updates.clone()
    }

    pub(crate) fn workspace_update_pending(&self) -> bool {
        self.session.workspace_update_pending.load(Ordering::SeqCst)
    }

    pub(crate) fn take_workspace_update(&self, key: &SharedAnalyzerBackendKey) -> bool {
        self.session.registry_lease.key == *key
            && self
                .session
                .workspace_update_pending
                .swap(false, Ordering::SeqCst)
    }

    fn notify_workspace_updates(&self) {
        if let Ok(world) = self.session.world.lock() {
            world.notify_workspace_updates(self.session_id(), &self.session.workspace_indexes);
        }
    }

    pub(crate) fn set_proc_macro_processes(&self, n: usize) {
        self.session.processes.store(n, Ordering::Relaxed);
    }
    pub(crate) fn proc_macro_clients(
        &self,
    ) -> triomphe::Arc<[Option<anyhow::Result<ProcMacroClient>>]> {
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        let clients = world
            .loaded_workspaces_in(self.workspace_indexes())
            .filter_map(|ws| ws.proc_macro_client.as_ref()?.as_ref().ok().map(|(_, c)| c))
            .collect::<Vec<_>>();
        let n = self.session.processes.load(Ordering::Relaxed);
        let mut pools = POOLS.lock().unwrap();
        for pool in pools.iter_mut() {
            let using = clients
                .iter()
                .any(|c| std::ptr::eq(Arc::as_ptr(c), pool.client.as_ptr()));
            let previous = if using {
                pool.users.insert(self.session_id(), n)
            } else {
                pool.users.remove(&self.session_id())
            };
            if previous != using.then_some(n)
                && let Err(e) = pool.resize()
            {
                tracing::error!(%e,"failed to resize proc-macro pool");
            }
        }
        triomphe::Arc::from_iter(world.proc_macro_clients_for(&self.session.workspace_indexes))
    }

    pub(crate) fn finish_reload(&self, result: anyhow::Result<()>) -> bool {
        self.finish_explicit_operation(&self.session.reload, result, true)
    }

    pub(crate) fn update_build_data(
        &self,
        workspaces: &[ProjectWorkspace],
        build_scripts: &[anyhow::Result<WorkspaceBuildScripts>],
        expected_generation: u64,
        operation: &SharedAnalyzerOperationToken,
    ) -> anyhow::Result<bool> {
        let scope = self
            .reload_keys()
            .map_or(BuildDataScope::Normal, BuildDataScope::Reload);
        self.apply_build_data(
            workspaces,
            build_scripts,
            expected_generation,
            operation,
            scope,
        )
    }

    pub(crate) fn reload_active(&self) -> bool {
        self.session
            .reload
            .lock()
            .expect("shared reload mutex poisoned")
            .as_ref()
            .is_some_and(|reload| reload.turn_ready() && !reload.finished())
    }

    pub(crate) fn workspace_generation(&self) -> u64 {
        self.session
            .world
            .lock()
            .expect("shared world mutex poisoned")
            .workspace_generation()
    }

    pub(crate) fn build_data_pending(&self) -> bool {
        if !self.operation_ready().unwrap_or(false) {
            return false;
        }
        self.session
            .world
            .lock()
            .expect("shared world mutex poisoned")
            .build_data_pending(&self.session.workspace_indexes)
    }

    pub(crate) fn proc_macros_pending(&self) -> bool {
        if !self.operation_ready().unwrap_or(false) {
            return false;
        }
        let config = Some(self.session.config.as_ref());
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        let operation_keys = self.operation_keys();
        world.proc_macros_pending(
            &self.session.workspace_indexes,
            operation_keys.as_deref(),
            config,
        )
    }

    pub(crate) fn proc_macro_load_request(&self) -> Option<SharedProcMacroLoadRequest> {
        if !self.operation_ready().unwrap_or(false) {
            return None;
        }
        let config = self.session.config.as_ref();
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        let operation_keys = self.operation_keys();
        world.proc_macro_load_request(
            &self.session.workspace_indexes,
            &config.load.key.ignored_proc_macros,
            operation_keys.as_deref(),
            Some(config),
        )
    }

    pub(crate) fn commit_proc_macro_load(
        &self,
        response: SharedProcMacroLoadResponse,
        operation: &SharedAnalyzerOperationToken,
    ) -> anyhow::Result<bool> {
        self.commit_operation(operation, || {
            let _write = self.session.access.write(&self.session.world, None);
            let mut world =
                self.session.world.lock().map_err(|error| {
                    anyhow::format_err!("shared world mutex is poisoned: {error}")
                })?;
            let generation = world.input_generation.load(Ordering::SeqCst);
            let result = world.commit_proc_macro_load(response);
            if world.input_generation.load(Ordering::SeqCst) != generation {
                ide_db::gc::changed();
            }
            result
        })
        .map(|result| result.unwrap_or(false))
    }

    pub(crate) fn update_rebuild_build_data(
        &self,
        workspaces: &[ProjectWorkspace],
        build_scripts: &[anyhow::Result<WorkspaceBuildScripts>],
        expected_generation: u64,
        operation: &SharedAnalyzerOperationToken,
    ) -> anyhow::Result<bool> {
        self.apply_build_data(
            workspaces,
            build_scripts,
            expected_generation,
            operation,
            BuildDataScope::Rebuild,
        )
    }

    fn apply_build_data(
        &self,
        workspaces: &[ProjectWorkspace],
        build_scripts: &[anyhow::Result<WorkspaceBuildScripts>],
        expected_generation: u64,
        operation: &SharedAnalyzerOperationToken,
        scope: BuildDataScope,
    ) -> anyhow::Result<bool> {
        let config = &self.session.config;
        if !self.operation_ready()? {
            return Ok(false);
        }
        let snapshot = self
            .session
            .world
            .lock()
            .map_err(|error| anyhow::format_err!("shared world mutex is poisoned: {error}"))?
            .build_data_snapshot(
                &self.session.workspace_indexes,
                workspaces,
                build_scripts,
                config,
                expected_generation,
                scope,
            )?;
        let Some(snapshot) = snapshot else {
            return Ok(false);
        };
        let mut prepared = snapshot.prepare(config);
        let Some(committed) = self.commit_operation(operation, || {
            let _write = self.session.access.write(&self.session.world, None);
            let mut world =
                self.session.world.lock().map_err(|error| {
                    anyhow::format_err!("shared world mutex is poisoned: {error}")
                })?;
            let generation = world.input_generation.load(Ordering::SeqCst);
            let result = world.commit_build_data(&mut prepared);
            if world.input_generation.load(Ordering::SeqCst) != generation {
                ide_db::gc::changed();
            }
            result
        })?
        else {
            return Ok(false);
        };
        if committed && let Some((rebuild, keys)) = prepared.operation_keys {
            self.set_operation_keys(rebuild, keys);
        }
        Ok(committed)
    }

    fn workspace_indexes(&self) -> &[usize] {
        &self.session.workspace_indexes
    }

    fn refresh_session_cache_from_world(&self) {
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        self.refresh_session_cache(&world);
    }

    fn refresh_session_cache(&self, world: &SharedWorld) {
        let mut mappings = self
            .session
            .file_mappings
            .lock()
            .expect("shared analyzer file mappings mutex poisoned");
        mappings.refresh(world, self.session_id(), self.workspace_indexes());
    }

    fn analysis_snapshot(
        &self,
        foreign_epoch: u64,
        activity: Arc<ide_db::gc::Activity>,
    ) -> ide::Cancellable<(Analysis, SharedAnalyzerSnapshotToken)> {
        let snapshot = SharedAnalyzerSnapshotToken {
            session: Arc::clone(&self.session),
            base_generation: self.session.view_generation.load(Ordering::SeqCst),
            overlay_generation: self.session.overlay_generation.load(Ordering::SeqCst),
            foreign_epoch,
        };
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        if !self.session.active.load(Ordering::SeqCst) {
            return Err(ide_db::base_db::salsa::Cancelled::Local);
        }
        let view = self.crate_view(&world);
        Ok((world.host.analysis_with_view(view, activity), snapshot))
    }

    fn crate_view(&self, world: &SharedWorld) -> Arc<ide_db::base_db::CrateView> {
        let generation = self.session.input_generation.load(Ordering::SeqCst);
        let mut cache = self
            .session
            .analysis_cache
            .lock()
            .expect("shared analyzer analysis cache mutex poisoned");
        if cache.generation != Some(generation) {
            cache.view = Arc::new(world.session_crate_view(
                self.session_id(),
                self.workspace_indexes(),
                &self.session.excluded_paths,
            ));
            self.refresh_session_cache(world);
            cache.generation = Some(generation);
        }
        Arc::clone(&cache.view)
    }

    pub(crate) fn analysis(&self) -> Analysis {
        self.try_analysis(true)
            .expect("main loop must own an active session")
    }

    pub(crate) fn try_analysis(&self, foreground: bool) -> ide::Cancellable<Analysis> {
        if !self.session.active.load(Ordering::SeqCst) {
            return Err(ide_db::base_db::salsa::Cancelled::Local);
        }
        let gc = ide_db::gc::Activity::enter();
        let read = self.session.access.read(self.session_id(), foreground);
        let (analysis, snapshot) = self.analysis_snapshot(read.foreign_epoch(), gc.clone())?;
        Ok(analysis.with_guard(SharedAnalyzerAnalysisGuard {
            _world: read,
            _gc: gc,
            snapshot,
        }))
    }

    pub(crate) fn pending_analysis(&self) -> SharedAnalyzerPendingAnalysis {
        SharedAnalyzerPendingAnalysis {
            runtime: self.clone(),
        }
    }

    pub(crate) fn snapshot_token(&self, analysis: &Analysis) -> SharedAnalyzerSnapshotToken {
        let snapshot = &analysis
            .guard::<SharedAnalyzerAnalysisGuard>()
            .expect("shared analyzer analysis must retain its access permits")
            .snapshot;
        assert!(Arc::ptr_eq(&self.session, &snapshot.session));
        snapshot.clone()
    }

    pub(crate) fn url_to_file_id(&self, url: &Uri) -> anyhow::Result<Option<FileId>> {
        let path = crate::lsp::from_proto::vfs_path(url)?;
        self.vfs_path_to_file_id(&path)
    }

    pub(crate) fn base_url_to_file_id(&self, url: &Uri) -> anyhow::Result<Option<FileId>> {
        let path = crate::lsp::from_proto::vfs_path(url)?;
        self.base_vfs_path_to_file_id(&path)
    }

    pub(crate) fn vfs_path_to_file_id(&self, path: &VfsPath) -> anyhow::Result<Option<FileId>> {
        let key = path_key(path);
        Ok(self
            .session
            .file_mappings
            .lock()
            .expect("shared analyzer file mappings mutex poisoned")
            .file_id(&key))
    }

    pub(crate) fn base_vfs_path_to_file_id(
        &self,
        path: &VfsPath,
    ) -> anyhow::Result<Option<FileId>> {
        let key = path_key(path);
        Ok(self
            .session
            .file_mappings
            .lock()
            .expect("shared analyzer file mappings mutex poisoned")
            .base_file_id(&key))
    }

    pub(crate) fn file_id_to_url(&self, file_id: FileId) -> Option<Uri> {
        let path = self.file_id_to_vfs_path(file_id)?;
        let path = path.as_path()?;
        Some(crate::lsp::to_proto::url_from_abs_path(path))
    }

    pub(crate) fn file_id_to_vfs_path(&self, file_id: FileId) -> Option<VfsPath> {
        self.session
            .file_mappings
            .lock()
            .expect("shared analyzer file mappings mutex poisoned")
            .path(file_id)
    }

    pub(crate) fn line_endings(&self, file_id: FileId) -> Option<LineEndings> {
        self.session
            .file_mappings
            .lock()
            .expect("shared analyzer file mappings mutex poisoned")
            .line_endings(file_id)
    }

    pub(crate) fn file_exists(&self, file_id: FileId) -> Option<bool> {
        self.session
            .file_mappings
            .lock()
            .expect("shared analyzer file mappings mutex poisoned")
            .exists(file_id)
    }

    pub(crate) fn ratoml_files(&self) -> Vec<(VfsPath, SourceRootId, bool, String)> {
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        let db = world.host.raw_database();
        let mut files = Vec::new();

        for workspace in world.loaded_workspaces_in(self.workspace_indexes()) {
            for (file_id, path) in workspace._vfs.iter() {
                if !workspace._vfs.exists(file_id)
                    || path.name_and_extension() != Some(("rust-analyzer", Some("toml")))
                {
                    continue;
                }
                let source_root_id = db.file_source_root(file_id).source_root_id(db);
                let source_root = db.source_root(source_root_id).source_root(db);
                let text = db.file_text(file_id).text(db).to_string();
                files.push((path.clone(), source_root_id, source_root.is_library, text));
            }
        }

        if let Some(overlay) = world.session_overlays.get(&self.session_id()) {
            for key in &overlay.open_files {
                let Some(file) = overlay.files_by_path.get(key) else {
                    continue;
                };
                if file.display_path.name_and_extension() == Some(("rust-analyzer", Some("toml"))) {
                    files.push((
                        file.display_path.clone(),
                        file.base_source_root,
                        false,
                        file.text.to_string(),
                    ));
                }
            }
        }

        files
    }

    pub(crate) fn minicore(&self) -> Option<triomphe::Arc<str>> {
        let world = self
            .session
            .world
            .lock()
            .expect("shared world mutex poisoned");
        let db = world.host.raw_database();
        world
            .loaded_workspaces_in(self.workspace_indexes())
            .find_map(|workspace| {
                workspace._vfs.minicore_files.iter().rev().find_map(|&id| {
                    let file = &workspace._vfs.files_by_id[&id];
                    (file.exists
                        && workspace.line_endings.contains_key(&id)
                        && !self
                            .session
                            .excluded_paths
                            .iter()
                            .any(|p| common_path_prefix_len(p, &file.key) == p.len()))
                    .then(|| db.file_text(id).text(db).clone())
                })
            })
    }

    pub(crate) fn source_root_parent_map(&self) -> FxHashMap<SourceRootId, SourceRootId> {
        self.session
            .world
            .lock()
            .expect("shared world mutex poisoned")
            .source_root_parent_map(self.workspace_indexes())
    }

    pub(crate) fn source_root_for_path(&self, path: &VfsPath) -> Option<(SourceRootId, bool)> {
        self.session
            .world
            .lock()
            .expect("shared world mutex poisoned")
            .source_root_for_path(self.workspace_indexes(), path)
    }
}

#[cfg(not(windows))]
pub(crate) fn normalize_vfs_path(path: &VfsPath) -> VfsPath {
    // VfsPath::from has already normalized the components of a real path.
    path.clone()
}

#[cfg(windows)]
pub(crate) fn normalize_vfs_path(path: &VfsPath) -> VfsPath {
    let Some(real) = path.as_path() else {
        return path.clone();
    };
    let raw = real.as_str();
    let mut text = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_owned()
    };
    if text.as_bytes().get(1) == Some(&b':') {
        text[..1].make_ascii_uppercase();
    }
    VfsPath::new_real_path(text)
}

pub(crate) fn path_key(path: &VfsPath) -> String {
    normalize_vfs_path(path).to_string()
}

fn allocate_shared_file_id() -> FileId {
    const MAX_ANALYZED_FILE_ID: u32 = 0x007F_FFFF;
    static NEXT_FILE_ID: AtomicU32 = AtomicU32::new(0);

    let file_id = NEXT_FILE_ID.fetch_add(1, Ordering::Relaxed);
    assert!(
        file_id <= MAX_ANALYZED_FILE_ID,
        "shared analyzer file id overflowed"
    );

    FileId::from_raw(file_id)
}

type FileLayer = (
    Arc<LoadedWorkspaceFiles>,
    Arc<BTreeMap<FileId, LineEndings>>,
);

#[derive(Default)]
struct SharedFileMappings {
    workspaces: Vec<FileLayer>,
    overlay: Option<FileLayer>,
}

impl SharedFileMappings {
    fn refresh(&mut self, world: &SharedWorld, session_id: u64, workspaces: &[usize]) {
        let layers = || {
            world
                .loaded_workspaces_in(workspaces)
                .map(|ws| (&ws._vfs, &ws.line_endings))
        };
        if !layers()
            .map(|(a, b)| (Arc::as_ptr(a), Arc::as_ptr(b)))
            .eq(self
                .workspaces
                .iter()
                .map(|(a, b)| (Arc::as_ptr(a), Arc::as_ptr(b))))
        {
            self.workspaces.clear();
            self.workspaces
                .extend(layers().map(|(files, endings)| (files.clone(), endings.clone())));
        }
        self.overlay = world
            .session_overlays
            .get(&session_id)
            .filter(|o| !o.files_by_path.is_empty())
            .map(|o| o.layer.clone());
    }

    fn layers(&self) -> impl Iterator<Item = &FileLayer> {
        self.overlay.iter().chain(&self.workspaces)
    }

    fn line_endings(&self, id: FileId) -> Option<LineEndings> {
        self.layers()
            .find(|(files, _)| files.exists(id))
            .map(|(_, endings)| endings.get(&id).copied().unwrap_or(LineEndings::Unix))
    }

    fn file_id(&self, key: &str) -> Option<FileId> {
        self.layers().find_map(|(files, _)| files.file_id(key))
    }

    fn base_file_id(&self, key: &str) -> Option<FileId> {
        self.workspaces
            .iter()
            .find_map(|(files, _)| files.file_id(key))
    }

    fn path(&self, id: FileId) -> Option<VfsPath> {
        self.layers().find_map(|(files, _)| files.path(id).cloned())
    }

    fn exists(&self, id: FileId) -> Option<bool> {
        let mut found = false;
        for (files, _) in self.layers() {
            if files.contains_file(id) {
                found = true;
                if files.exists(id) {
                    return Some(true);
                }
            }
        }
        found.then_some(false)
    }
}

fn common_path_prefix_len(left: &str, right: &str) -> usize {
    fn is_path_separator(byte: u8) -> bool {
        matches!(byte, b'/' | b'\\')
    }

    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut index = 0;
    let mut last_separator = 0;
    let end = left.len().min(right.len());

    while index < end && left[index] == right[index] {
        if is_path_separator(left[index]) {
            last_separator = index + 1;
        }
        index += 1;
    }

    if index == end
        && (left.len() == right.len()
            || left.get(index).is_some_and(|byte| is_path_separator(*byte))
            || right
                .get(index)
                .is_some_and(|byte| is_path_separator(*byte)))
    {
        return index;
    }

    last_separator
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SharedOverlaySync {
    pub(crate) changed: bool,
    pub(crate) removed_files: Vec<FileId>,
}

#[derive(Clone)]
pub(crate) struct SharedBaseFileChange {
    pub(crate) path: VfsPath,
    pub(crate) text: Option<String>,
    pub(crate) exists: bool,
    pub(crate) line_endings: Option<LineEndings>,
}

struct WorkspaceUpdate {
    excluded_paths: Vec<String>,
    workspace_indexes: Vec<usize>,
    generation: Arc<AtomicU64>,
    pending: Arc<AtomicBool>,
    sender: crossbeam_channel::Sender<()>,
}

struct LoadedWorkspaceInput {
    source_root_config: SourceRootConfig,
    crate_graph: CrateGraphBuilder,
    proc_macro_paths: ProcMacroPaths,
    proc_macros: Vec<ProcMacroLoad>,
    proc_macros_loaded: bool,
    build_data_loaded: bool,
}

#[derive(Clone, Debug)]
struct LoadedWorkspaceFile {
    path: VfsPath,
    key: Arc<str>,
    exists: bool,
}

#[derive(Clone, Debug, Default)]
struct LoadedWorkspaceFiles {
    files_by_id: BTreeMap<FileId, LoadedWorkspaceFile>,
    file_ids_by_path: BTreeMap<Arc<str>, FileId>,
    minicore_files: Vec<FileId>,
}

impl LoadedWorkspaceFiles {
    fn from_vfs(vfs: &Vfs, file_id_map: &FxHashMap<FileId, FileId>) -> Self {
        let mut files = Self::default();

        for (old_file_id, path) in vfs.iter() {
            let Some(&file_id) = file_id_map.get(&old_file_id) else {
                continue;
            };
            files.insert(file_id, path_key(path).into(), path.clone(), true);
        }

        files
    }

    fn iter(&self) -> impl Iterator<Item = (FileId, &VfsPath)> {
        self.files_by_id
            .iter()
            .map(|(&file_id, file)| (file_id, &file.path))
    }

    fn insert(&mut self, file_id: FileId, key: Arc<str>, path: VfsPath, exists: bool) {
        if path.name_and_extension() == Some(("minicore", Some("rs"))) {
            self.minicore_files.push(file_id);
        }
        self.file_ids_by_path.insert(key.clone(), file_id);
        self.files_by_id
            .insert(file_id, LoadedWorkspaceFile { path, key, exists });
    }

    fn set_exists(&mut self, file_id: FileId, exists: bool) {
        if let Some(file) = self.files_by_id.get_mut(&file_id) {
            file.exists = exists;
        }
    }

    fn file_id(&self, key: &str) -> Option<FileId> {
        self.file_ids_by_path.get(key).copied()
    }

    fn existing_file_id(&self, path: &vfs::AbsPath) -> Option<FileId> {
        let id = self.file_id(&path_key(&VfsPath::from(path.to_path_buf())))?;
        self.exists(id).then_some(id)
    }

    fn exists(&self, file_id: FileId) -> bool {
        self.files_by_id
            .get(&file_id)
            .is_some_and(|file| file.exists)
    }

    fn contains_file(&self, file_id: FileId) -> bool {
        self.files_by_id.contains_key(&file_id)
    }

    fn path(&self, file_id: FileId) -> Option<&VfsPath> {
        self.files_by_id.get(&file_id).map(|file| &file.path)
    }
}

type ProcMacroSpawnKey = (
    AbsPathBuf,
    Option<semver::Version>,
    FxHashMap<String, Option<String>>,
);
type SharedProcMacroClient = (ProcMacroSpawnKey, Arc<ProcMacroClient>);
static POOLS: LazyLock<Mutex<Vec<MacroPool>>> = LazyLock::new(Mutex::default);

struct MacroPool {
    key: ProcMacroSpawnKey,
    client: Weak<ProcMacroClient>,
    users: BTreeMap<u64, usize>,
}

impl MacroPool {
    fn resize(&self) -> std::io::Result<()> {
        if let Some(client) = self.client.upgrade() {
            let count = self.users.values().copied().max().unwrap_or(1);
            client.resize(
                count.try_into().expect("nonzero macro process count"),
                &self.key.2,
                self.key.1.as_ref(),
            )?;
        }
        Ok(())
    }
    fn client(
        key: &ProcMacroSpawnKey,
        processes: usize,
        rejected: &[Arc<ProcMacroClient>],
    ) -> Result<Arc<ProcMacroClient>, ProcMacroLoadingError> {
        let mut pools = POOLS.lock().map_err(proc_macro_loading_error)?;
        pools.retain(|p| p.client.strong_count() != 0);
        if let Some(client) = pools
            .iter()
            .rev()
            .filter(|p| &p.key == key)
            .filter_map(|p| p.client.upgrade())
            .find(|c| c.exited().is_none() && !rejected.iter().any(|old| Arc::ptr_eq(old, c)))
        {
            return Ok(client);
        }
        let (path, toolchain, env) = key;
        let client = Arc::new(
            ProcMacroClient::spawn(path, env, toolchain.as_ref(), processes)
                .map_err(proc_macro_loading_error)?,
        );
        pools.push(Self {
            key: key.clone(),
            client: Arc::downgrade(&client),
            users: BTreeMap::new(),
        });
        Ok(client)
    }
}
struct LoadedWorkspace {
    build_inputs: Arc<()>,
    immutable: Vec<vfs::loader::Entry>,
    crates: FxHashMap<ide::Crate, Revision>,
    summary: WorkspaceSummary,
    root_path: String,
    workspace: ProjectWorkspace,
    input: LoadedWorkspaceInput,
    _vfs: Arc<LoadedWorkspaceFiles>,
    line_endings: Arc<BTreeMap<FileId, LineEndings>>,
    source_root_parent_map: FxHashMap<SourceRootId, SourceRootId>,
    proc_macro_client: Option<Result<SharedProcMacroClient, ProcMacroLoadingError>>,
}

impl LoadedWorkspace {
    fn set_disk_file(&mut self, id: FileId, key: &str, file: &SharedBaseFileChange) {
        if !self._vfs.contains_file(id) || self._vfs.exists(id) != file.exists {
            let files = Arc::make_mut(&mut self._vfs);
            if files.contains_file(id) {
                files.set_exists(id, file.exists);
            } else {
                files.insert(id, key.into(), file.path.clone(), file.exists);
            }
            self.summary.files = files.files_by_id.len();
        }
        if self.line_endings.get(&id).copied() != file.line_endings {
            let endings = Arc::make_mut(&mut self.line_endings);
            if let Some(value) = file.line_endings {
                endings.insert(id, value);
            } else {
                endings.remove(&id);
            }
        }
    }

    fn summary(&self) -> &WorkspaceSummary {
        &self.summary
    }
}

struct PreparedWorkspaceLoad {
    root_key: String,
    workspace: LoadedWorkspace,
    texts: FxHashMap<FileId, Option<String>>,
    scope: Arc<scan::ScanScope>,
}

struct BuildDataWorkspace {
    index: usize,
    workspace: ProjectWorkspace,
    files: Arc<LoadedWorkspaceFiles>,
    build_data_loaded: bool,
    proc_macro_client: Option<Result<SharedProcMacroClient, ProcMacroLoadingError>>,
}

struct BuildDataSnapshot {
    generation: u64,
    workspaces: Vec<BuildDataWorkspace>,
    operation_keys: Option<(bool, Vec<ProcMacroSpawnKey>)>,
}

struct PreparedBuildDataWorkspace {
    index: usize,
    workspace: ProjectWorkspace,
    files: Arc<LoadedWorkspaceFiles>,
    source_root_config: SourceRootConfig,
    crate_graph: CrateGraphBuilder,
    proc_macro_paths: ProcMacroPaths,
    proc_macros: Vec<ProcMacroLoad>,
    proc_macros_loaded: bool,
    build_data_loaded: bool,
    proc_macro_client: Option<Result<SharedProcMacroClient, ProcMacroLoadingError>>,
}

struct PreparedBuildData {
    generation: u64,
    workspaces: Vec<PreparedBuildDataWorkspace>,
    operation_keys: Option<(bool, Vec<ProcMacroSpawnKey>)>,
}

enum BuildDataScope {
    Normal,
    Reload(Vec<ProcMacroSpawnKey>),
    Rebuild,
}

#[derive(Debug)]
pub(crate) struct SharedProcMacroLoadResponse {
    pub(crate) generation: u64,
    pub(crate) workspaces: Vec<(usize, Vec<ProcMacroLoad>)>,
}

struct SharedProcMacroWorkspace {
    index: usize,
    client: Option<Result<ProcMacroClient, ProcMacroLoadingError>>,
    paths: ProcMacroPaths,
}

pub(crate) struct SharedProcMacroLoadRequest {
    generation: u64,
    workspaces: Vec<SharedProcMacroWorkspace>,
    ignored_proc_macros: Vec<(Box<str>, Vec<Box<str>>)>,
}

impl SharedProcMacroLoadRequest {
    pub(crate) fn load(self, progress: impl Fn(String)) -> SharedProcMacroLoadResponse {
        let workspaces = self
            .workspaces
            .into_iter()
            .map(|workspace| {
                let proc_macros = collect_proc_macros(
                    &workspace.client,
                    workspace.paths,
                    &self.ignored_proc_macros,
                    ProcMacroLoadState::Ready,
                    &|path| progress(path.to_string()),
                );
                (workspace.index, proc_macros)
            })
            .collect();
        SharedProcMacroLoadResponse {
            generation: self.generation,
            workspaces,
        }
    }
}

impl BuildDataSnapshot {
    fn prepare(self, config: &SharedAnalyzerConfig) -> PreparedBuildData {
        let load_config = config.load.to_load_cargo_config();
        let rebuild = self
            .operation_keys
            .as_ref()
            .is_some_and(|(rebuild, _)| *rebuild);
        let rejected = if rebuild {
            self.workspaces
                .iter()
                .filter_map(|workspace| {
                    workspace
                        .proc_macro_client
                        .as_ref()?
                        .as_ref()
                        .ok()
                        .map(|(_, client)| Arc::clone(client))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let workspaces = self
            .workspaces
            .into_iter()
            .map(|snapshot| {
                let source_root_config = workspace_source_root_config(&snapshot.workspace);
                let existing_client = (!rebuild).then_some(snapshot.proc_macro_client).flatten();
                let (client_state, proc_macro_server) = match existing_client {
                    Some(Ok((key, client))) => (
                        Some(Ok((key, Arc::clone(&client)))),
                        Some(Ok(client.as_ref().clone())),
                    ),
                    Some(Err(error)) => (Some(Err(error.clone())), Some(Err(error))),
                    None => match spawn_proc_macro_server(
                        &snapshot.workspace,
                        &config.cargo_config.extra_env,
                        &load_config,
                        &rejected,
                    ) {
                        Some(Ok((key, client))) => (
                            Some(Ok((key, Arc::clone(&client)))),
                            Some(Ok(client.as_ref().clone())),
                        ),
                        Some(Err(error)) => (Some(Err(error.clone())), Some(Err(error))),
                        None => (None, None),
                    },
                };
                let (crate_graph, proc_macro_paths) = snapshot.workspace.to_crate_graph(
                    &mut |path| snapshot.files.existing_file_id(path),
                    &config.cargo_config.extra_env,
                );
                let proc_macro_state = metadata_proc_macro_state(config);
                let proc_macros = collect_proc_macros(
                    &proc_macro_server,
                    proc_macro_paths.clone(),
                    &config.load.key.ignored_proc_macros,
                    proc_macro_state,
                    &|_| {},
                );
                let proc_macros_loaded = proc_macro_state != ProcMacroLoadState::NotYetBuilt
                    || proc_macro_paths.is_empty();
                PreparedBuildDataWorkspace {
                    index: snapshot.index,
                    workspace: snapshot.workspace,
                    files: snapshot.files,
                    source_root_config,
                    crate_graph,
                    proc_macro_paths,
                    proc_macros,
                    proc_macros_loaded,
                    build_data_loaded: snapshot.build_data_loaded,
                    proc_macro_client: client_state,
                }
            })
            .collect();
        PreparedBuildData {
            generation: self.generation,
            workspaces,
            operation_keys: self.operation_keys,
        }
    }
}

// Workspaces referring to the same proc-macro server executable (i.e. the same
// sysroot) with an identical spawn environment share a single client, and thereby
// a single set of server processes.
fn metadata_proc_macro_state(config: &SharedAnalyzerConfig) -> ProcMacroLoadState {
    match &config.load.key.proc_macro_server {
        SharedAnalyzerProcMacroServerKey::None => ProcMacroLoadState::Disabled,
        SharedAnalyzerProcMacroServerKey::Sysroot
        | SharedAnalyzerProcMacroServerKey::Explicit(_) => ProcMacroLoadState::NotYetBuilt,
    }
}

fn proc_macro_spawn_key(
    workspace: &ProjectWorkspace,
    extra_env: &FxHashMap<String, Option<String>>,
    load_config: &LoadCargoConfig,
) -> Option<Result<ProcMacroSpawnKey, ProcMacroLoadingError>> {
    let path = match &load_config.with_proc_macro_server {
        ProcMacroServerChoice::Sysroot => match workspace.find_sysroot_proc_macro_srv()? {
            Ok(path) => path,
            Err(error) => return Some(Err(proc_macro_loading_error(error))),
        },
        ProcMacroServerChoice::Explicit(path) => path.clone(),
        ProcMacroServerChoice::None => return None,
    };

    let env: FxHashMap<_, _> = match &workspace.kind {
        ProjectWorkspaceKind::Cargo { cargo, .. }
        | ProjectWorkspaceKind::DetachedFile {
            cargo: Some((cargo, ..)),
            ..
        } => cargo
            .env()
            .into_iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .chain(extra_env.iter().map(|(k, v)| (k.clone(), v.clone())))
            .chain(
                workspace
                    .sysroot
                    .root()
                    .filter(|_| {
                        !extra_env.contains_key("RUSTUP_TOOLCHAIN")
                            && env::var_os("RUSTUP_TOOLCHAIN").is_none()
                    })
                    .map(|it| ("RUSTUP_TOOLCHAIN".to_owned(), Some(it.to_string()))),
            )
            .collect(),

        _ => Default::default(),
    };

    Some(Ok((path, workspace.toolchain.clone(), env)))
}

fn spawn_proc_macro_server(
    workspace: &ProjectWorkspace,
    extra_env: &FxHashMap<String, Option<String>>,
    load_config: &LoadCargoConfig,
    rejected: &[Arc<ProcMacroClient>],
) -> Option<Result<SharedProcMacroClient, ProcMacroLoadingError>> {
    let key = match proc_macro_spawn_key(workspace, extra_env, load_config)? {
        Ok(key) => key,
        Err(error) => return Some(Err(error)),
    };

    Some(
        MacroPool::client(&key, load_config.proc_macro_processes, rejected)
            .map(|client| (key, client)),
    )
}

fn proc_macro_loading_error(error: impl ToString) -> ProcMacroLoadingError {
    ProcMacroLoadingError::ProcMacroSrvError(error.to_string().into_boxed_str())
}

struct SharedWorld {
    build_scripts: build::BuildScripts,
    watcher: OnceLock<Arc<loader::Disk>>,
    external_files: BTreeMap<VfsPath, (Option<String>, Option<LineEndings>)>,
    access: Arc<SharedWorldAccess>,
    base_file_access: Arc<Mutex<()>>,
    scans: scan::Scans,
    base_file_ids: Arc<SharedBaseFileIds>,
    host: AnalysisHost,
    loaded_workspaces: Vec<LoadedWorkspace>,
    workspace_indexes: BTreeMap<String, usize>,
    base_crates: Vec<ide::Crate>,
    roots: roots::WorldRoots,
    base_root_count: usize,
    session_overlays: BTreeMap<u64, ActiveSessionOverlay>,
    free_overlay_files: BTreeMap<String, Vec<FileId>>,
    workspace_updates: BTreeMap<u64, WorkspaceUpdate>,
    input_generation: Arc<AtomicU64>,
    workspace_generation: u64,
    applied_source_roots: Vec<SourceRoot>,
    applied_local_roots: rustc_hash::FxHashSet<SourceRootId>,
    applied_library_roots: rustc_hash::FxHashSet<SourceRootId>,
    applied_overlay_files: rustc_hash::FxHashSet<FileId>,
    active_sessions: usize,
    _lifetime: WorldLifetime,
}

impl SharedWorld {
    fn new(config: &SharedAnalyzerDatabaseConfigKey) -> Self {
        let mut host = AnalysisHost::with_database(unsafe { ide_db::RootDatabase::shared_host() });
        hir::db::set_expand_proc_attr_macros(
            host.raw_database_mut(),
            config.expand_proc_attr_macros,
        );

        Self {
            build_scripts: Default::default(),
            watcher: OnceLock::new(),
            external_files: Default::default(),
            access: Arc::new(SharedWorldAccess::default()),
            base_file_access: Arc::new(Mutex::new(())),
            scans: Default::default(),
            base_file_ids: Arc::new(SharedBaseFileIds::default()),
            host,
            loaded_workspaces: Vec::new(),
            workspace_indexes: BTreeMap::new(),
            base_crates: Vec::new(),
            roots: Default::default(),
            base_root_count: 0,
            session_overlays: BTreeMap::new(),
            free_overlay_files: BTreeMap::new(),
            workspace_updates: BTreeMap::new(),
            input_generation: Arc::new(AtomicU64::new(0)),
            workspace_generation: 0,
            applied_source_roots: Vec::new(),
            applied_local_roots: rustc_hash::FxHashSet::default(),
            applied_library_roots: rustc_hash::FxHashSet::default(),
            applied_overlay_files: rustc_hash::FxHashSet::default(),
            active_sessions: 0,
            _lifetime: WorldLifetime,
        }
    }

    fn register_session(
        &mut self,
        view: &WorkspaceView,
        generation: Arc<AtomicU64>,
    ) -> (
        u64,
        Arc<AtomicU64>,
        Arc<SharedWorldAccess>,
        crossbeam_channel::Receiver<()>,
        Arc<AtomicBool>,
    ) {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        self.active_sessions += 1;
        let (sender, receiver) = crossbeam_channel::bounded(1);
        let pending = Arc::new(AtomicBool::new(false));
        self.session_overlays
            .insert(id, ActiveSessionOverlay::default());
        self.workspace_updates.insert(
            id,
            WorkspaceUpdate {
                workspace_indexes: view.workspaces.clone(),
                excluded_paths: view.excluded_paths.clone(),
                generation,
                pending: Arc::clone(&pending),
                sender,
            },
        );
        (
            id,
            Arc::clone(&self.input_generation),
            self.access(),
            receiver,
            pending,
        )
    }

    fn notify_workspace_updates(&self, session_id: u64, workspace_indexes: &[usize]) {
        for (&id, update) in &self.workspace_updates {
            if id != session_id
                && update
                    .workspace_indexes
                    .iter()
                    .any(|index| workspace_indexes.contains(index))
                && !update.pending.swap(true, Ordering::SeqCst)
            {
                _ = update.sender.try_send(());
            }
        }
    }

    fn unregister_session(&mut self, session_id: u64) -> bool {
        self.workspace_updates.remove(&session_id);
        let old_files = self
            .session_overlays
            .remove(&session_id)
            .into_iter()
            .flat_map(|overlay| {
                overlay
                    .files_by_path
                    .into_iter()
                    .map(|(key, file)| (key, file.overlay_file))
            })
            .collect::<Vec<_>>();
        if old_files.is_empty() {
            return false;
        }
        if let Err(error) = self.rebuild_overlay_inputs(old_files) {
            tracing::error!("failed to unregister shared analyzer session {session_id}: {error}");
            return false;
        }
        true
    }

    fn workspace_summaries(&self, view: &WorkspaceView) -> Vec<WorkspaceSummary> {
        view.workspace_indexes()
            .filter_map(|index| self.loaded_workspaces.get(index))
            .map(|workspace| workspace.summary().clone())
            .collect()
    }

    fn priming_scope(
        &self,
        session_id: u64,
        workspaces: &[usize],
        view: &ide_db::base_db::CrateView,
        state: &crate::global_state::GlobalState,
    ) -> triomphe::Arc<[ide::Crate]> {
        let db = self.host.raw_database();
        let mut mappings = SharedFileMappings::default();
        mappings.refresh(self, session_id, workspaces);
        let root_to_crates: FxHashMap<AbsPathBuf, Vec<ide::Crate>> = {
            let mut root_to_crates: FxHashMap<AbsPathBuf, Vec<ide::Crate>> = FxHashMap::default();
            for &krate in &*view.crates {
                let root_file = krate.data(db).root_file_id;
                let Some(path) = mappings
                    .path(root_file)
                    .and_then(|path| path.as_path().map(ToOwned::to_owned))
                else {
                    continue;
                };
                root_to_crates.entry(path).or_default().push(krate);
            }
            root_to_crates
        };

        let seed = state.priming_seeds(&root_to_crates);

        crate::priming_scope::compute(db, seed)
    }

    fn loaded_workspaces_in<'a>(
        &'a self,
        workspaces: &'a [usize],
    ) -> impl Iterator<Item = &'a LoadedWorkspace> + 'a {
        workspaces
            .iter()
            .filter_map(|&index| self.loaded_workspaces.get(index))
    }

    pub(crate) fn source_root_parent_map(
        &self,
        workspaces: &[usize],
    ) -> FxHashMap<SourceRootId, SourceRootId> {
        self.loaded_workspaces_in(workspaces)
            .flat_map(|ws| ws.source_root_parent_map.iter().map(|(&a, &b)| (a, b)))
            .collect()
    }

    pub(crate) fn source_root_for_path(
        &self,
        workspaces: &[usize],
        path: &VfsPath,
    ) -> Option<(SourceRootId, bool)> {
        let path = normalize_vfs_path(path);
        self.loaded_workspaces_in(workspaces).find_map(|workspace| {
            source_root_for_path(&workspace.input.source_root_config, &path)
                .or_else(|| {
                    let file = workspace._vfs.file_id(&path.to_string())?;
                    workspace._vfs.exists(file).then(|| {
                        self.applied_source_roots[self.roots.slot(&path).0 as usize].is_library
                    })
                })
                .map(|library| (self.roots.slot(&path), library))
        })
    }

    fn refresh_base_inputs(&mut self) {
        let db = self.host.raw_database();
        let overlay_files = self
            .session_overlays
            .values()
            .flat_map(ActiveSessionOverlay::file_ids)
            .collect::<BTreeSet<_>>();

        self.base_crates = all_crates(db)
            .iter()
            .copied()
            .filter(|krate| !overlay_files.contains(&krate.data(db).root_file_id))
            .collect();
    }

    fn session_crate_view(
        &self,
        session_id: u64,
        workspaces: &[usize],
        excluded_paths: &[String],
    ) -> ide_db::base_db::CrateView {
        let db = self.host.raw_database();
        let overlay = self.session_overlays.get(&session_id);
        let mut visible = self
            .loaded_workspaces_in(workspaces)
            .flat_map(|ws| ws.crates.keys().copied())
            .filter(|krate| !self.file_is_excluded(krate.data(db).root_file_id, excluded_paths))
            .collect::<rustc_hash::FxHashSet<_>>();
        if let Some(overlay) = overlay {
            visible.retain(|krate| !overlay.crates.contains_key(krate));
            visible.extend(overlay.visible_crates.iter().copied());
        }
        ide_db::base_db::CrateView::new(db, &visible)
    }

    fn file_is_excluded(&self, file_id: FileId, excluded_paths: &[String]) -> bool {
        if excluded_paths.is_empty() {
            return false;
        }

        let Some(path) = self
            .loaded_workspaces
            .iter()
            .find_map(|workspace| workspace._vfs.path(file_id))
        else {
            return false;
        };
        let path = path_key(path);
        excluded_paths
            .iter()
            .any(|excluded| path.starts_with(excluded))
    }

    fn base_file(&self, workspaces: &[usize], path: &VfsPath) -> Option<FileId> {
        let key = path.to_string();
        self.loaded_workspaces_in(workspaces)
            .find_map(|workspace| workspace._vfs.file_id(&key))
    }

    fn base_file_exists(&self, workspaces: &[usize], file_id: FileId) -> bool {
        self.loaded_workspaces_in(workspaces)
            .any(|workspace| workspace._vfs.exists(file_id))
    }

    fn base_line_endings(&self, workspaces: &[usize], file_id: FileId) -> Option<LineEndings> {
        self.loaded_workspaces_in(workspaces).find_map(|workspace| {
            workspace
                ._vfs
                .exists(file_id)
                .then(|| workspace.line_endings.get(&file_id).copied())
                .flatten()
        })
    }

    fn source_root_for_file(&self, file_id: FileId) -> anyhow::Result<SourceRootId> {
        Ok(self
            .host
            .raw_database()
            .file_source_root(file_id)
            .source_root_id(self.host.raw_database()))
    }

    fn active_overlay_sessions(&self) -> usize {
        self.session_overlays.len()
    }

    fn overlay_files(&self) -> usize {
        self.session_overlays
            .values()
            .flat_map(ActiveSessionOverlay::file_ids)
            .count()
    }
}

#[derive(Clone, Debug)]
struct WorkspaceView {
    workspaces: Vec<usize>,
    excluded_paths: Vec<String>,
}

impl WorkspaceView {
    fn new(workspaces: Vec<usize>, excluded_paths: Vec<String>) -> Self {
        Self {
            workspaces,
            excluded_paths,
        }
    }

    fn workspace_indexes(&self) -> impl Iterator<Item = usize> + '_ {
        self.workspaces.iter().copied()
    }

    fn excluded_paths(&self) -> &[String] {
        &self.excluded_paths
    }
}
