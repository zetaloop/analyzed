use std::env;

use crate::{CargoConfig, Environment, Sysroot, environment::Command};
use paths::{AbsPath, Utf8PathBuf};
use rustc_hash::FxHashMap;
use toolchain::Tool;

impl Environment {
    pub fn cargo_version(
        &self,
        manifest: &crate::ManifestPath,
        root: Option<paths::AbsPathBuf>,
        overrides: &FxHashMap<String, Option<String>>,
    ) -> anyhow::Result<Option<semver::Version>> {
        use crate::toolchain_info::{QueryConfig, version};

        let mut sysroot = Sysroot::empty();
        sysroot.root = root;
        sysroot.environment = self.clone();
        version::get(QueryConfig::Cargo(&sysroot, manifest, &None), overrides)
    }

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

    pub(crate) fn with_environment(mut self, config: &CargoConfig) -> Self {
        self.environment = config.environment.clone();
        self.cargo = Some(self.environment.tool_path(&config.extra_env, Tool::Cargo));
        self
    }

    pub(crate) fn program(
        &self,
        envs: &FxHashMap<String, Option<String>>,
        tool: Tool,
    ) -> Utf8PathBuf {
        if let Tool::Cargo = tool
            && let Some(path) = &self.cargo
        {
            return path.clone();
        }
        self.environment.tool_path(envs, tool)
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
