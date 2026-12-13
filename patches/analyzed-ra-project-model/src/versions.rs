use super::*;

pub(super) fn sysroot_cargo(sysroot: &Sysroot, config: &CargoConfig) -> Option<Version> {
    let manifest = ManifestPath::try_from(sysroot.rust_lib_src_root()?.join("Cargo.toml")).ok()?;
    let query = QueryConfig::Cargo(sysroot, &manifest, &None);
    version::get(query, &config.extra_env).ok().flatten()
}

impl CargoWorkspace {
    pub(super) fn with_version(mut self, version: Option<Version>) -> Self {
        self.version = version;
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
