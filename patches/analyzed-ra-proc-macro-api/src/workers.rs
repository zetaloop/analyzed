use super::*;

impl ProcMacroClient {
    pub fn resize<'a>(
        &self,
        count: std::num::NonZeroUsize,
        env: impl IntoIterator<
            Item = (
                impl AsRef<std::ffi::OsStr>,
                &'a Option<impl 'a + AsRef<std::ffi::OsStr>>,
            ),
        > + Clone,
        version: Option<&Version>,
    ) -> io::Result<()> {
        self.pool.resize(count.get(), || {
            ProcMacroServerProcess::spawn(&self.path, env.clone(), version)
        })
    }
}
