pub(crate) fn skip_slow_tests() -> bool {
    if std::env::var_os("SKIP_SLOW_TESTS").is_some() {
        return true;
    }

    std::env::var_os("RUN_SLOW_TESTS").is_none() && std::env::var_os("CI").is_none()
}

pub(crate) fn lines_match(expected: &str, actual: &str) -> bool {
    let expected = normalize_uri(expected.to_owned());
    crate::support::_original_lines_match(&expected, actual)
}

pub(crate) struct SsrOutput {
    pub(crate) status: SsrStatus,
    pub(crate) stderr: Vec<u8>,
}

pub(crate) struct SsrStatus(bool);

impl SsrStatus {
    pub(crate) fn success(&self) -> bool {
        self.0
    }
}

pub(crate) fn ssr_output(cmd: &std::process::Command) -> anyhow::Result<SsrOutput> {
    use ra_ap_rust_analyzer::cli::flags::{RustAnalyzer, RustAnalyzerCmd};

    let args = cmd.get_args().map(ToOwned::to_owned).collect();
    let RustAnalyzerCmd::Ssr(command) = RustAnalyzer::from_vec(args)?.subcommand else {
        anyhow::bail!("expected ssr command")
    };
    let path = cmd
        .get_current_dir()
        .ok_or_else(|| anyhow::anyhow!("missing SSR working directory"))?;
    let result = command.run_in(path);
    Ok(SsrOutput {
        status: SsrStatus(result.is_ok()),
        stderr: result
            .err()
            .map(|error| format!("{error:#}").into_bytes())
            .unwrap_or_default(),
    })
}

pub(crate) fn normalize_uri(mut uri: String) -> String {
    let Some(path_start) = uri.find("file://").map(|index| index + "file://".len()) else {
        return uri;
    };
    let mut path = uri[path_start..].chars();
    let (Some(drive), Some(':')) = (path.next(), path.next()) else {
        return uri;
    };
    if drive.is_ascii_alphabetic() {
        uri.replace_range(
            path_start..path_start + 2,
            &format!("/{}:", drive.to_ascii_lowercase()),
        );
    }
    uri
}
