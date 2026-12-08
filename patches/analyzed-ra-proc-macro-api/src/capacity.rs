use super::*;

impl ProcMacroServerPool {
    pub(crate) fn resize(
        &self,
        count: usize,
        mut spawn: impl FnMut() -> std::io::Result<ProcMacroServerProcess>,
    ) -> std::io::Result<()> {
        let mut workers = self.workers.write().unwrap();
        let current = workers.len();
        let added = (current..count)
            .map(|_| spawn().map(Arc::new))
            .collect::<std::io::Result<Vec<_>>>()?;
        workers.truncate(count);
        workers.extend(added);
        Ok(())
    }
}
