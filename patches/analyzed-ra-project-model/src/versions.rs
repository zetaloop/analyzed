use super::*;

pub(super) fn sysroot_cargo(sysroot: &Sysroot, config: &CargoConfig) -> Option<Version> {
    let manifest = ManifestPath::try_from(sysroot.rust_lib_src_root()?.join("Cargo.toml")).ok()?;
    let query = QueryConfig::Cargo(sysroot, &manifest, &None);
    version::get(query, &config.extra_env).ok().flatten()
}

impl CargoWorkspace {
    pub(super) fn with_toolchain(
        mut self,
        version: Option<Version>,
        sysroot: &Sysroot,
        config: &CargoConfig,
    ) -> Self {
        self.version = version;
        let cargo = sysroot.program(&config.extra_env, Tool::Cargo);
        let mut rustup = sysroot.tool(Tool::Rustup, self.workspace_root(), &config.extra_env);
        rustup.args(["which", "cargo"]);
        // Keep invoking the proxy, but expose the toolchain executable to env!("CARGO").
        self.cargo_path = if same_file::is_same_file(&cargo, rustup.get_program()).unwrap_or(false)
            && let Ok(path) = utf8_stdout(&mut rustup)
            && !path.is_empty()
        {
            path.into()
        } else {
            cargo
        };
        self
    }
}

impl ProjectWorkspace {
    pub fn cargo_version(&self) -> Option<&Version> {
        match &self.kind {
            ProjectWorkspaceKind::Cargo { cargo, .. }
            | ProjectWorkspaceKind::DetachedFile {
                cargo: Some((cargo, _, _)),
                ..
            } => cargo.version.as_ref(),
            _ => None,
        }
    }
}
