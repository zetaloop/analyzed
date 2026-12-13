use super::*;
use semver::Version;

pub(super) fn release(stdout: &str) -> Option<Version> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("release: "))?
        .parse()
        .ok()
}

pub fn get(
    config: QueryConfig<'_>,
    target: Option<&str>,
    extra_env: &FxHashMap<String, Option<String>>,
) -> anyhow::Result<Vec<String>> {
    _get(config, target, extra_env, &mut None)
}

pub(crate) fn cargo_targets(
    config: QueryConfig<'_>,
    target: Option<&str>,
    extra_env: &FxHashMap<String, Option<String>>,
) -> anyhow::Result<(Vec<String>, Option<Version>)> {
    let mut release = None;
    let targets = _get(config, target, extra_env, &mut release)?;
    // An explicit target skips the host query that normally supplies the release.
    if release.is_none()
        && let QueryConfig::Cargo(sysroot, manifest, _) = config
    {
        let rustc = QueryConfig::Rustc(sysroot, manifest.parent().as_ref());
        release = crate::toolchain_info::version::get(rustc, extra_env)
            .ok()
            .flatten();
    }
    Ok((targets, release))
}
