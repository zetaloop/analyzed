use super::*;

#[derive(Clone, Debug)]
pub(crate) enum Pool {
    Owned(Arc<ProcMacroServerPool>),
    Shared(std::sync::Weak<ProcMacroServerPool>),
}

impl Pool {
    pub(crate) fn as_ptr(&self) -> *const ProcMacroServerPool {
        match self {
            Self::Owned(pool) => Arc::as_ptr(pool),
            Self::Shared(pool) => pool.as_ptr(),
        }
    }

    pub(crate) fn pick_process(&self) -> Result<Arc<ProcMacroServerProcess>, ServerError> {
        match self {
            Self::Owned(pool) => pool.pick_process(),
            Self::Shared(pool) => pool
                .upgrade()
                .ok_or_else(|| ServerError {
                    message: "proc-macro server pool has been released".into(),
                    io: None,
                })?
                .pick_process(),
        }
    }
}

impl ProcMacroClient {
    /// Let the workspace own the pool while cached macro descriptors refer to it weakly.
    pub fn scoped(mut self) -> Self {
        self.scoped = true;
        self
    }

    pub(crate) fn handle(&self) -> Pool {
        if self.scoped {
            Pool::Shared(Arc::downgrade(&self.pool))
        } else {
            Pool::Owned(self.pool.clone())
        }
    }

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
