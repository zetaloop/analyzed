use std::env;

use crate::{Environment, Sysroot, environment::Command};
use paths::{AbsPath, Utf8PathBuf};
use rustc_hash::FxHashMap;
use toolchain::Tool;

pub fn tool_path(extra_env: &FxHashMap<String, Option<String>>, tool: Tool) -> Utf8PathBuf {
    Environment::INHERIT.tool_path(extra_env, tool)
}

impl Environment {
    pub fn tool_path(
        &self,
        extra_env: &FxHashMap<String, Option<String>>,
        tool: Tool,
    ) -> Utf8PathBuf {
        let name = tool.name().to_ascii_uppercase();
        let value = |key: &str| self.get(extra_env, key);
        if let Some(path) = value(&name).and_then(|path| path.into_string().ok()) {
            return path.into();
        }
        let path = value("PATH").unwrap_or_default();
        let home = value("CARGO_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                value(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                    .map(std::path::PathBuf::from)
                    .or_else(env::home_dir)
                    .map(|home| home.join(".cargo"))
            });
        env::split_paths(&path)
            .chain(home.map(|dir| dir.join("bin")))
            .filter_map(|dir| Utf8PathBuf::try_from(dir).ok())
            .find_map(|dir| tool.path_in(&dir))
            .unwrap_or_else(|| tool.name().into())
    }
}

impl Sysroot {
    pub fn discover(dir: &AbsPath, extra_env: &FxHashMap<String, Option<String>>) -> Self {
        Self::discover_in(dir, extra_env, &Environment::INHERIT)
    }

    pub(crate) fn with_environment(mut self, environment: &Environment) -> Self {
        self.environment = environment.clone();
        self
    }

    pub fn tool(
        &self,
        tool: Tool,
        current_dir: impl AsRef<std::path::Path>,
        envs: &FxHashMap<String, Option<String>>,
    ) -> Command {
        self.environment
            .command(self.tool_command(tool, current_dir, envs))
    }
}
