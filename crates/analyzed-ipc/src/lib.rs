use std::{
    env,
    ffi::OsString,
    io::{BufRead, Write},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, IpcError>;

/// Marks a successfully completed LSP session after its final frame.
pub const LSP_SESSION_FINISHED: u8 = 0;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Protocol(String),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum DaemonRequest {
    Hello,
    Lsp {
        environment: Vec<(OsString, OsString)>,
    },
    Stop,
}

impl DaemonRequest {
    pub fn hello() -> Self {
        Self::Hello
    }

    pub fn stop() -> Self {
        Self::Stop
    }

    pub fn lsp() -> Self {
        Self::Lsp {
            environment: env::vars_os().collect(),
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BackendKey {
    pub shared_world: SharedWorldKey,
    pub workspace_view: WorkspaceViewKey,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SharedWorldKey {
    pub cargo: CargoConfigKey,
    pub database: DatabaseConfigKey,
    pub load: SharedWorldLoadKey,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct DatabaseConfigKey {
    pub expand_proc_attr_macros: bool,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct CargoConfigKey {
    pub config_path: Option<String>,
    pub all_targets: bool,
    pub features: String,
    pub target: Option<String>,
    pub sysroot: Option<String>,
    pub sysroot_src: Option<String>,
    pub rustc_source: Option<String>,
    pub extra_includes: Vec<String>,
    pub cfg_overrides: String,
    pub wrap_rustc_in_build_scripts: bool,
    pub invocation_strategy: String,
    pub run_build_script_command: String,
    pub extra_args: Vec<String>,
    pub extra_env: Vec<(String, Option<String>)>,
    pub target_dir_config: String,
    pub set_test: bool,
    pub no_deps: bool,
    pub metadata_extra_args: Vec<String>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SharedWorldLoadKey {
    pub load_out_dirs_from_check: bool,
    pub proc_macro_server: ProcMacroServerKey,
    pub ignored_proc_macros: Vec<(Box<str>, Vec<Box<str>>)>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum ProcMacroServerKey {
    None,
    Sysroot,
    Explicit(String),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct WorkspaceViewKey {
    pub projects: Vec<String>,
    pub excluded_paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendSnapshotState {
    Ready,
    Busy,
    Poisoned,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackendSnapshot {
    pub key: BackendKey,
    pub state: BackendSnapshotState,
    pub client_sessions: usize,
    pub overlay_sessions: Option<usize>,
    pub overlay_files: Option<usize>,
    pub workspace_loads: Option<Vec<WorkspaceSnapshot>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub root: String,
    pub manifest: String,
    pub packages: usize,
    pub files: usize,
    pub proc_macro_server: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub pid: u32,
    pub started_at_unix_seconds: u64,
    pub client_sessions: usize,
    pub backend_sessions: Vec<BackendSnapshot>,
    pub workspaces: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub ok: bool,
    pub pid: u32,
    pub daemon_version: String,
    pub rust_analyzer_version: String,
    pub capabilities: Vec<String>,
    pub state: Option<DaemonSnapshot>,
}

impl Hello {
    pub fn with_state(state: DaemonSnapshot, rust_analyzer_version: String) -> Self {
        Self {
            ok: true,
            pid: state.pid,
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            rust_analyzer_version,
            capabilities: vec!["lsp".to_owned()],
            state: Some(state),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Stop {
    pub accepted: bool,
    pub pid: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LspSession {
    pub accepted: bool,
    pub pid: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum DaemonResponse {
    Hello(Hello),
    Lsp(LspSession),
    Stop(Stop),
}

pub fn read_json_line<T>(reader: &mut impl BufRead) -> Result<T>
where
    T: DeserializeOwned,
{
    let mut line = String::new();
    reader.read_line(&mut line)?;

    Ok(serde_json::from_str(&line)?)
}

pub fn write_json_line<T>(stream: &mut impl Write, value: &T) -> Result<()>
where
    T: Serialize,
{
    serde_json::to_writer(&mut *stream, value)?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    Ok(())
}
