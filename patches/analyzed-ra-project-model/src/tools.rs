use std::env;

use paths::Utf8PathBuf;
use rustc_hash::FxHashMap;
use toolchain::Tool;

pub fn tool_path(extra_env: &FxHashMap<String, Option<String>>, tool: Tool) -> Utf8PathBuf {
    let name = tool.name().to_ascii_uppercase();
    if ![&*name, "PATH", "CARGO_HOME"]
        .iter()
        .any(|key| extra_env.contains_key(*key))
    {
        return tool.path();
    }

    let value = |key: &str| match extra_env.get(key) {
        Some(value) => value.as_deref().map(std::ffi::OsString::from),
        None => env::var_os(key),
    };
    if let Some(path) = value(&name).and_then(|path| path.into_string().ok()) {
        return path.into();
    }
    let path = value("PATH").unwrap_or_default();
    let home = value("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")));
    env::split_paths(&path)
        .chain(home.map(|dir| dir.join("bin")))
        .filter_map(|dir| Utf8PathBuf::try_from(dir).ok())
        .find_map(|dir| tool.path_in(&dir))
        .unwrap_or_else(|| tool.name().into())
}
