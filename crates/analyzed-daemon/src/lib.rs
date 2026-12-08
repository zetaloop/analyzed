use std::{
    env,
    io::{self, BufReader, Write},
    path::PathBuf,
    process::{self, Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use analyzed_ipc::{
    BackendKey, BackendSnapshot, BackendSnapshotState, CargoConfigKey, DaemonRequest,
    DaemonResponse, DaemonSnapshot, DatabaseConfigKey, Hello, IpcStream, LSP_SESSION_FINISHED,
    LspSession, ProcMacroServerKey, RuntimePaths, SharedWorldKey, SharedWorldLoadKey, StartupLock,
    Stop, WorkspaceSnapshot, WorkspaceViewKey, accept_client, bind_listener, read_json_line,
    write_json_line,
};
use crossbeam_channel::unbounded;
use lsp_server::{Connection, Message};
use ra_ap_rust_analyzer::shared_analyzer_registry;
use serde::Serialize;

pub fn version() -> String {
    format!(
        "{} (rust-analyzer {})",
        env!("CARGO_PKG_VERSION"),
        *ra_ap_rust_analyzer::RUST_ANALYZER_VERSION
    )
}

#[derive(Debug, Serialize)]
pub struct DaemonStatus {
    running: bool,
    pid: Option<u32>,
    started_at_unix_seconds: Option<u64>,
    client_sessions: usize,
    backend_sessions: Vec<BackendSnapshot>,
    workspaces: Option<usize>,
    paths: RuntimePaths,
    hello: Option<Hello>,
    connection_error: Option<String>,
}

pub fn offline_status(paths: RuntimePaths) -> DaemonStatus {
    DaemonStatus {
        running: false,
        pid: None,
        started_at_unix_seconds: None,
        client_sessions: 0,
        backend_sessions: Vec::new(),
        workspaces: Some(0),
        paths,
        hello: None,
        connection_error: None,
    }
}

pub fn status(paths: RuntimePaths) -> DaemonStatus {
    match analyzed_ipc::connect_hello(&paths) {
        Ok(hello) => online_status(paths, hello),
        Err(error) => DaemonStatus {
            connection_error: Some(error.to_string()),
            ..offline_status(paths)
        },
    }
}

pub fn online_status(paths: RuntimePaths, hello: Hello) -> DaemonStatus {
    let snapshot = hello.state.as_ref();

    DaemonStatus {
        running: true,
        pid: Some(snapshot.map_or(hello.pid, |state| state.pid)),
        started_at_unix_seconds: snapshot.map(|state| state.started_at_unix_seconds),
        client_sessions: snapshot.map_or(0, |state| state.client_sessions),
        backend_sessions: snapshot.map_or_else(Vec::new, |state| state.backend_sessions.clone()),
        workspaces: snapshot.and_then(|state| state.workspaces),
        paths,
        hello: Some(hello),
        connection_error: None,
    }
}

pub fn stop(paths: RuntimePaths) -> analyzed_ipc::Result<Stop> {
    analyzed_ipc::request_stop(&paths)
}

pub fn connect_lsp_session(
    paths: RuntimePaths,
    log_file: Option<PathBuf>,
) -> anyhow::Result<IpcStream> {
    ensure_daemon(paths.clone(), log_file)?;
    Ok(analyzed_ipc::connect_lsp_session(&paths)?)
}

pub fn ensure_daemon(paths: RuntimePaths, log_file: Option<PathBuf>) -> anyhow::Result<Hello> {
    if let Ok(hello) = analyzed_ipc::connect_hello(&paths) {
        return Ok(hello);
    }

    let _lock = StartupLock::acquire(&paths)?;

    if let Ok(hello) = analyzed_ipc::connect_hello(&paths) {
        return Ok(hello);
    }

    let mut command = Command::new(env::current_exe()?);
    command
        .arg("daemon")
        .arg("--foreground")
        .arg("--startup-lock-owned")
        .current_dir(daemon_working_directory()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = env::var("RA_LOG_FILE").ok().map(PathBuf::from).or(log_file) {
        command.env("RA_LOG_FILE", std::path::absolute(path)?);
    }

    let mut child = spawn_daemon_command(command)?;
    let mut child_exited = false;
    let start = Instant::now();
    let mut delay = Duration::from_millis(10);

    while start.elapsed() < Duration::from_secs(5) {
        if let Ok(hello) = analyzed_ipc::connect_hello(&paths) {
            return Ok(hello);
        }

        if !child_exited && let Some(status) = child.try_wait()? {
            if !status.success() {
                anyhow::bail!("daemon exited before accepting connections: {status}");
            }

            child_exited = true;
        }

        thread::sleep(delay);
        delay = delay.saturating_mul(2).min(Duration::from_millis(100));
    }

    if child_exited {
        anyhow::bail!("daemon exited before accepting connections")
    } else {
        anyhow::bail!("daemon did not accept connections before the startup timeout")
    }
}

#[cfg(unix)]
fn daemon_working_directory() -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from("/"))
}

#[cfg(windows)]
fn daemon_working_directory() -> anyhow::Result<PathBuf> {
    env::var_os("SystemRoot")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("SystemRoot is not set"))
}

#[cfg(unix)]
fn spawn_daemon_command(mut command: Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;

    unsafe extern "C" {
        fn setsid() -> i32;
    }

    unsafe {
        command.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }

            Ok(())
        });
    }

    command.spawn()
}

#[cfg(windows)]
fn spawn_daemon_command(mut command: Command) -> io::Result<Child> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | breakaway_flag());
    command.spawn()
}

// Editors commonly place LSP servers in a kill-on-close job object. The
// daemon outlives any single editor, so it must break away when the job
// permits it. Whether breakaway is possible is decided by querying the job
// up front; silent breakaway needs no flag, and a job that forbids breakaway
// would reject the flag at spawn time.
#[cfg(windows)]
fn breakaway_flag() -> u32 {
    use std::ptr;

    use windows_sys::Win32::System::{
        JobObjects::{
            IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, QueryInformationJobObject,
        },
        Threading::{CREATE_BREAKAWAY_FROM_JOB, GetCurrentProcess},
    };

    unsafe {
        let mut in_job = 0;
        if IsProcessInJob(GetCurrentProcess(), ptr::null_mut(), &mut in_job) == 0 || in_job == 0 {
            return 0;
        }

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let queried = QueryInformationJobObject(
            ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ptr::null_mut(),
        );
        if queried != 0
            && info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_BREAKAWAY_OK != 0
        {
            CREATE_BREAKAWAY_FROM_JOB
        } else {
            0
        }
    }
}

pub fn run_foreground(paths: RuntimePaths, startup_lock_owned: bool) -> anyhow::Result<()> {
    let state = ServiceState::load();
    let mut listener = {
        let _lock = (!startup_lock_owned)
            .then(|| StartupLock::acquire(&paths))
            .transpose()?;
        if !startup_lock_owned && let Ok(hello) = analyzed_ipc::connect_hello(&paths) {
            anyhow::bail!("daemon is already running with pid {}", hello.pid);
        }
        bind_listener(&paths)?
    };

    loop {
        let stream = accept_client(&mut listener)?;
        let state = Arc::clone(&state);
        stdx::thread::Builder::new(stdx::thread::ThreadIntent::LatencySensitive, "LspServer")
            .allow_leak(true)
            .spawn(move || {
                state.client_sessions.fetch_add(1, Ordering::SeqCst);
                let session_id = state.next_session_id.fetch_add(1, Ordering::SeqCst);
                let result = handle_client(stream, state.clone(), session_id);
                state.client_sessions.fetch_sub(1, Ordering::SeqCst);

                if let Err(error) = result {
                    eprintln!("{error}");
                }
            })
            .expect("failed to spawn LSP session");
    }
}

struct ServiceState {
    pid: u32,
    started_at_unix_seconds: u64,
    client_sessions: AtomicUsize,
    next_session_id: AtomicUsize,
}

impl ServiceState {
    fn load() -> Arc<Self> {
        Arc::new(Self {
            pid: process::id(),
            started_at_unix_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs()),
            client_sessions: AtomicUsize::new(0),
            next_session_id: AtomicUsize::new(1),
        })
    }

    fn snapshot(&self) -> DaemonSnapshot {
        let registry = shared_analyzer_registry();
        let mut backend_sessions = registry
            .backend_snapshots()
            .into_iter()
            .map(backend_snapshot_from_shared)
            .collect::<Vec<_>>();
        backend_sessions.sort_by(|a, b| a.key.cmp(&b.key));
        let workspaces = backend_sessions
            .iter()
            .map(|backend| backend.workspace_loads.as_ref().map(Vec::len))
            .sum();

        DaemonSnapshot {
            pid: self.pid,
            started_at_unix_seconds: self.started_at_unix_seconds,
            client_sessions: self
                .client_sessions
                .load(Ordering::SeqCst)
                .saturating_sub(1),
            backend_sessions,
            workspaces,
        }
    }
}

fn handle_client(
    mut stream: IpcStream,
    state: Arc<ServiceState>,
    session_id: usize,
) -> analyzed_ipc::Result<()> {
    let request: DaemonRequest = read_json_line(&mut stream)?;

    match request {
        DaemonRequest::Hello => {
            write_json_line(
                &mut stream,
                &DaemonResponse::Hello(Hello::with_state(
                    state.snapshot(),
                    ra_ap_rust_analyzer::RUST_ANALYZER_VERSION.to_owned(),
                )),
            )?;
        }
        DaemonRequest::Lsp => {
            write_json_line(
                &mut stream,
                &DaemonResponse::Lsp(LspSession {
                    accepted: true,
                    pid: state.pid,
                }),
            )?;
            handle_lsp_session(stream.try_clone()?, state, session_id).map_err(|error| {
                analyzed_ipc::IpcError::Protocol(format!("lsp session failed: {error}"))
            })?;
            stream.write_all(&[LSP_SESSION_FINISHED])?;
        }
        DaemonRequest::Stop => {
            write_json_line(
                &mut stream,
                &DaemonResponse::Stop(Stop {
                    accepted: true,
                    pid: state.pid,
                }),
            )?;
            process::exit(0);
        }
    }

    Ok(())
}

struct LspStreamThreads {
    reader: JoinHandle<anyhow::Result<()>>,
    writer: JoinHandle<anyhow::Result<()>>,
}

impl LspStreamThreads {
    fn join(self) -> anyhow::Result<()> {
        match (self.reader.join(), self.writer.join()) {
            (Ok(Ok(())), Ok(Ok(()))) => Ok(()),
            (Ok(Err(reader)), Ok(Err(writer))) => anyhow::bail!("{reader}\n{writer}"),
            (Ok(Err(error)), _) | (_, Ok(Err(error))) => Err(error),
            (Err(_), _) | (_, Err(_)) => anyhow::bail!("lsp stream thread panicked"),
        }
    }
}

fn handle_lsp_session(
    stream: IpcStream,
    _state: Arc<ServiceState>,
    _session_id: usize,
) -> anyhow::Result<()> {
    let (connection, threads) = lsp_stream_connection(stream)?;
    let result = ra_ap_rust_analyzer::run_shared_rust_analyzer_lsp_session(connection);
    let join_result = threads.join();

    match (result, join_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(session), Err(threads)) => anyhow::bail!("{session}\n{threads}"),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

fn lsp_stream_connection(stream: IpcStream) -> anyhow::Result<(Connection, LspStreamThreads)> {
    let reader_stream = stream.try_clone()?;
    let mut reader = BufReader::new(reader_stream);
    let initialize = Message::read(&mut reader)?.ok_or_else(|| {
        anyhow::anyhow!("lsp client disconnected before sending initialize request")
    })?;
    validate_initialize(&initialize)?;
    let (writer_sender, writer_receiver) = unbounded::<Message>();
    let (reader_sender, reader_receiver) = unbounded::<Message>();
    reader_sender.send(initialize)?;

    let reader = thread::spawn(move || {
        while let Some(message) = Message::read(&mut reader)? {
            let exit = matches!(&message, Message::Notification(notification) if notification.method == "exit");
            if reader_sender.send(message).is_err() {
                break;
            }
            if exit {
                break;
            }
        }

        Ok(())
    });
    let writer = thread::spawn(move || {
        let mut writer = stream;
        for message in writer_receiver {
            message.write(&mut writer)?;
        }

        Ok(())
    });

    Ok((
        Connection {
            sender: writer_sender,
            receiver: reader_receiver,
        },
        LspStreamThreads { reader, writer },
    ))
}

fn validate_initialize(message: &Message) -> anyhow::Result<()> {
    let Message::Request(request) = message else {
        anyhow::bail!("lsp client sent a non-request message before initialize");
    };
    if request.method != "initialize" {
        anyhow::bail!(
            "lsp client sent {} before initialize request",
            request.method
        );
    }

    Ok(())
}

fn backend_snapshot_from_shared(
    snapshot: ra_ap_rust_analyzer::SharedAnalyzerBackendSnapshot,
) -> BackendSnapshot {
    BackendSnapshot {
        key: backend_key_from_shared(snapshot.key),
        state: match snapshot.state {
            ra_ap_rust_analyzer::shared_analyzer::BackendSnapshotState::Ready => {
                BackendSnapshotState::Ready
            }
            ra_ap_rust_analyzer::shared_analyzer::BackendSnapshotState::Busy => {
                BackendSnapshotState::Busy
            }
            ra_ap_rust_analyzer::shared_analyzer::BackendSnapshotState::Poisoned => {
                BackendSnapshotState::Poisoned
            }
        },
        client_sessions: snapshot.client_sessions,
        overlay_sessions: snapshot.overlay_sessions,
        overlay_files: snapshot.overlay_files,
        workspace_loads: snapshot.workspace_loads.map(|workspaces| {
            workspaces
                .into_iter()
                .map(workspace_snapshot_from_shared)
                .collect()
        }),
    }
}

fn workspace_snapshot_from_shared(
    summary: ra_ap_rust_analyzer::WorkspaceSummary,
) -> WorkspaceSnapshot {
    WorkspaceSnapshot {
        root: summary.root,
        manifest: summary.manifest,
        packages: summary.packages,
        files: summary.files,
        proc_macro_server: summary.proc_macro_server,
    }
}

fn backend_key_from_shared(key: ra_ap_rust_analyzer::SharedAnalyzerBackendKey) -> BackendKey {
    BackendKey {
        shared_world: SharedWorldKey {
            cargo: cargo_config_key_from_shared(key.shared_world.cargo),
            database: database_config_key_from_shared(key.shared_world.database),
            load: load_key_from_shared(key.shared_world.load),
        },
        workspace_view: WorkspaceViewKey {
            projects: key.workspace_view.projects,
            excluded_paths: key.workspace_view.excluded_paths,
        },
    }
}

fn database_config_key_from_shared(
    key: ra_ap_rust_analyzer::SharedAnalyzerDatabaseConfigKey,
) -> DatabaseConfigKey {
    DatabaseConfigKey {
        expand_proc_attr_macros: key.expand_proc_attr_macros,
    }
}

fn cargo_config_key_from_shared(
    key: ra_ap_rust_analyzer::SharedAnalyzerCargoConfigKey,
) -> CargoConfigKey {
    let ra_ap_rust_analyzer::shared_analyzer::CargoConfig {
        config_path,
        all_targets,
        features,
        target,
        sysroot,
        sysroot_src,
        rustc_source,
        extra_includes,
        cfg_overrides,
        wrap_rustc_in_build_scripts,
        invocation_strategy,
        run_build_script_command,
        extra_args,
        extra_env,
        target_dir_config,
        set_test,
        no_deps,
        metadata_extra_args,
    } = key.0;
    let mut extra_env: Vec<_> = extra_env.into_iter().collect();
    extra_env.sort_unstable();
    CargoConfigKey {
        config_path: config_path.map(|path| path.to_string()),
        all_targets,
        features: format!("{features:?}"),
        target,
        sysroot: sysroot.map(|it| format!("{it:?}")),
        sysroot_src: sysroot_src.map(|it| it.to_string()),
        rustc_source: rustc_source.map(|it| format!("{it:?}")),
        extra_includes: extra_includes
            .into_iter()
            .map(|it| it.to_string())
            .collect(),
        cfg_overrides: format!("{cfg_overrides:?}"),
        wrap_rustc_in_build_scripts,
        invocation_strategy: format!("{invocation_strategy:?}"),
        run_build_script_command: format!("{run_build_script_command:?}"),
        extra_args,
        extra_env,
        target_dir_config: format!("{target_dir_config:?}"),
        set_test,
        no_deps,
        metadata_extra_args,
    }
}

fn load_key_from_shared(key: ra_ap_rust_analyzer::SharedAnalyzerLoadKey) -> SharedWorldLoadKey {
    SharedWorldLoadKey {
        load_out_dirs_from_check: key.load_out_dirs_from_check,
        proc_macro_server: match key.proc_macro_server {
            ra_ap_rust_analyzer::SharedAnalyzerProcMacroServerKey::None => ProcMacroServerKey::None,
            ra_ap_rust_analyzer::SharedAnalyzerProcMacroServerKey::Sysroot => {
                ProcMacroServerKey::Sysroot
            }
            ra_ap_rust_analyzer::SharedAnalyzerProcMacroServerKey::Explicit(path) => {
                ProcMacroServerKey::Explicit(path)
            }
        },
        ignored_proc_macros: key.ignored_proc_macros,
    }
}
