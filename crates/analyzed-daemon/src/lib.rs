use std::{
    collections::BTreeMap,
    env,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use analyzed_ipc::{
    BackendKey, BackendSnapshot, BackendSnapshotState, CargoConfigKey, DaemonRequest,
    DaemonResponse, DaemonSnapshot, Hello, IpcError, LSP_SESSION_FINISHED, LspSession,
    ProcMacroServerKey, Stop, WorkspaceLoadKey, WorkspaceSnapshot, WorkspaceViewKey,
    read_json_line, write_json_line,
};
use crossbeam_channel::unbounded;
use daemn::{Daemon, Listener, ReadHalf, Stream, User, WriteHalf};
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
    endpoint: String,
    hello: Option<Hello>,
    connection_error: Option<String>,
}

fn endpoint(user: &User) -> String {
    format!("analyzed.{user}")
}

pub fn status() -> analyzed_ipc::Result<DaemonStatus> {
    let endpoint = endpoint(&User::current()?);
    let hello = match daemn::connect(&endpoint)
        .map_err(IpcError::from)
        .and_then(hello)
    {
        Ok(hello) => hello,
        Err(error) => {
            return Ok(DaemonStatus {
                running: false,
                pid: None,
                started_at_unix_seconds: None,
                client_sessions: 0,
                backend_sessions: Vec::new(),
                workspaces: Some(0),
                endpoint,
                hello: None,
                connection_error: Some(error.to_string()),
            });
        }
    };
    let snapshot = hello.state.as_ref();
    Ok(DaemonStatus {
        running: true,
        pid: Some(snapshot.map_or(hello.pid, |state| state.pid)),
        started_at_unix_seconds: snapshot.map(|state| state.started_at_unix_seconds),
        client_sessions: snapshot.map_or(0, |state| state.client_sessions),
        backend_sessions: snapshot.map_or_else(Vec::new, |state| state.backend_sessions.clone()),
        workspaces: snapshot.and_then(|state| state.workspaces),
        endpoint,
        hello: Some(hello),
        connection_error: None,
    })
}

fn hello(stream: Stream) -> analyzed_ipc::Result<Hello> {
    write_json_line(&mut &stream, &DaemonRequest::Hello)?;
    match read_json_line(&mut BufReader::new(&stream))? {
        DaemonResponse::Hello(hello) => Ok(hello),
        response => Err(IpcError::Protocol(format!(
            "unexpected daemon response: {response:?}"
        ))),
    }
}

pub fn stop() -> analyzed_ipc::Result<Stop> {
    let stream = daemn::connect(&endpoint(&User::current()?))?;
    write_json_line(&mut &stream, &DaemonRequest::Stop)?;
    let mut reader = BufReader::new(&stream);
    match read_json_line(&mut reader)? {
        DaemonResponse::Stop(stop) => {
            io::copy(&mut reader, &mut io::sink())?;
            Ok(stop)
        }
        response => Err(IpcError::Protocol(format!(
            "unexpected daemon response: {response:?}"
        ))),
    }
}

pub fn connect_lsp_session(
    log_file: Option<PathBuf>,
) -> anyhow::Result<(BufReader<ReadHalf>, WriteHalf)> {
    let (reader, mut writer) = activate(log_file)?.split();
    let mut reader = BufReader::new(reader);
    let user_config_dir = ra_ap_rust_analyzer::config::Config::user_config_dir_path();
    write_json_line(
        &mut writer,
        &DaemonRequest::lsp(user_config_dir.map(|path| path.to_string()))?,
    )?;
    match read_json_line(&mut reader)? {
        DaemonResponse::Lsp(session) if session.accepted => Ok((reader, writer)),
        response => anyhow::bail!("unexpected daemon response: {response:?}"),
    }
}

pub fn ensure_daemon() -> anyhow::Result<Hello> {
    Ok(hello(activate(None)?)?)
}

fn activate(log_file: Option<PathBuf>) -> anyhow::Result<Stream> {
    let name = endpoint(&User::current()?);
    let mut daemon = Daemon::new(env::current_exe()?)
        .args(["daemon", "--foreground"])
        .current_dir(daemon_working_directory()?);
    if let Some(path) = env::var("RA_LOG_FILE").ok().map(PathBuf::from).or(log_file) {
        daemon = daemon.env("RA_LOG_FILE", std::path::absolute(path)?);
    }
    Ok(daemn::activate(&name, daemon)?)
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

pub fn run_foreground() -> anyhow::Result<()> {
    let user = User::current()?;
    let state = Arc::new(ServiceState::new(daemn::listen(&endpoint(&user))?));
    for stream in state.listener.incoming() {
        let stream = stream?;
        if !stream.peer_user().is_ok_and(|peer| peer == user) {
            continue;
        }
        let stream = Arc::new(stream);
        let id = state.next_connection_id.fetch_add(1, Ordering::Relaxed);
        state
            .connections
            .lock()
            .unwrap()
            .active
            .insert(id, Arc::clone(&stream));
        let state = Arc::clone(&state);
        stdx::thread::Builder::new(stdx::thread::ThreadIntent::LatencySensitive, "LspServer")
            .allow_leak(true)
            .spawn(move || {
                if let Err(error) = handle_client(&stream, &state, id) {
                    eprintln!("{error}");
                }
                state.connections.lock().unwrap().active.remove(&id);
            })
            .expect("failed to spawn LSP session");
    }
    let Connections { active, stop } = std::mem::take(&mut *state.connections.lock().unwrap());
    for stream in active.into_values() {
        let _ = stream.shutdown();
    }
    if let Some(stream) = stop {
        write_json_line(
            &mut &*stream,
            &DaemonResponse::Stop(Stop {
                accepted: true,
                pid: state.pid,
            }),
        )?;
    }
    Ok(())
}

#[derive(Default)]
struct Connections {
    active: BTreeMap<usize, Arc<Stream>>,
    stop: Option<Arc<Stream>>,
}

struct ServiceState {
    pid: u32,
    started_at_unix_seconds: u64,
    client_sessions: AtomicUsize,
    next_connection_id: AtomicUsize,
    listener: Listener,
    connections: Mutex<Connections>,
}

impl ServiceState {
    fn new(listener: Listener) -> Self {
        Self {
            pid: process::id(),
            started_at_unix_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs()),
            client_sessions: AtomicUsize::new(0),
            next_connection_id: AtomicUsize::new(1),
            listener,
            connections: Mutex::default(),
        }
    }

    fn snapshot(&self) -> DaemonSnapshot {
        let registry = shared_analyzer_registry();
        let (views, workspaces) = registry.backend_snapshots();
        let mut backend_sessions = views
            .into_iter()
            .map(backend_snapshot_from_shared)
            .collect::<Vec<_>>();
        backend_sessions.sort_by(|a, b| a.key.cmp(&b.key));
        DaemonSnapshot {
            pid: self.pid,
            started_at_unix_seconds: self.started_at_unix_seconds,
            client_sessions: self.client_sessions.load(Ordering::SeqCst),
            backend_sessions,
            workspaces,
        }
    }
}

fn handle_client(stream: &Stream, state: &ServiceState, id: usize) -> analyzed_ipc::Result<()> {
    let mut reader = BufReader::new(stream);
    match read_json_line(&mut reader)? {
        DaemonRequest::Hello => {
            write_json_line(
                &mut &*stream,
                &DaemonResponse::Hello(Hello::with_state(
                    state.snapshot(),
                    ra_ap_rust_analyzer::RUST_ANALYZER_VERSION.to_owned(),
                )),
            )?;
        }
        DaemonRequest::Lsp {
            environment,
            current_dir,
            user_config_dir,
        } => {
            write_json_line(
                &mut &*stream,
                &DaemonResponse::Lsp(LspSession {
                    accepted: true,
                    pid: state.pid,
                }),
            )?;
            state.client_sessions.fetch_add(1, Ordering::SeqCst);
            let result = handle_lsp_session(
                reader,
                stream,
                environment,
                current_dir.into(),
                user_config_dir,
            );
            state.client_sessions.fetch_sub(1, Ordering::SeqCst);
            result.map_err(|error| IpcError::Protocol(format!("lsp session failed: {error}")))?;
            (&*stream).write_all(&[LSP_SESSION_FINISHED])?;
        }
        DaemonRequest::Stop => {
            let mut connections = state.connections.lock().unwrap();
            if connections.stop.is_none() {
                state.listener.shutdown()?;
                connections.stop = connections.active.remove(&id);
            }
        }
    }
    Ok(())
}

fn handle_lsp_session(
    mut reader: impl BufRead + Send,
    stream: &Stream,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    current_dir: PathBuf,
    user_config_dir: Option<String>,
) -> anyhow::Result<()> {
    let initialize = Message::read(&mut reader)?.ok_or_else(|| {
        anyhow::anyhow!("lsp client disconnected before sending initialize request")
    })?;
    validate_initialize(&initialize)?;
    let (writer_sender, writer_receiver) = unbounded::<Message>();
    let (reader_sender, reader_receiver) = unbounded::<Message>();
    reader_sender.send(initialize)?;

    thread::scope(|scope| {
        let reader = scope.spawn(move || {
            while let Some(message) = Message::read(&mut reader)? {
                let exit = matches!(&message, Message::Notification(notification) if notification.method == "exit");
                if reader_sender.send(message).is_err() || exit {
                    break;
                }
            }
            Ok::<_, io::Error>(())
        });
        let writer = scope.spawn(move || {
            let mut writer = stream;
            for message in writer_receiver {
                if let Err(error) = message.write(&mut writer) {
                    let _ = stream.shutdown();
                    return Err(error);
                }
            }
            Ok(())
        });
        let result = ra_ap_rust_analyzer::run_shared_rust_analyzer_lsp_session(
            Connection {
                sender: writer_sender,
                receiver: reader_receiver,
            },
            environment,
            current_dir,
            user_config_dir,
        );
        if result.is_err() {
            let _ = stream.shutdown();
        }
        match (result, reader.join(), writer.join()) {
            (Ok(()), Ok(Ok(())), Ok(Ok(()))) => Ok(()),
            (Err(error), _, _) => Err(error),
            (_, Ok(Err(error)), _) | (_, _, Ok(Err(error))) => Err(error.into()),
            _ => anyhow::bail!("lsp stream thread panicked"),
        }
    })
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
        load: load_key_from_shared(Arc::unwrap_or_clone(key.load)),
        workspace_view: WorkspaceViewKey {
            expand_proc_attr_macros: key.workspace_view.macros.expand_proc_attr_macros,
            ignored_proc_macros: key.workspace_view.macros.ignored_proc_macros,
            projects: key.workspace_view.projects,
            excluded_paths: key.workspace_view.excluded_paths,
        },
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
        environment: _,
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

fn load_key_from_shared(key: ra_ap_rust_analyzer::SharedAnalyzerLoadKey) -> WorkspaceLoadKey {
    WorkspaceLoadKey {
        cargo: cargo_config_key_from_shared(key.cargo),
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
    }
}
