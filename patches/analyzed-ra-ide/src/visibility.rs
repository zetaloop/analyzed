use std::{any::Any, fmt, panic::RefUnwindSafe, sync::Arc};

use ide_db::base_db::CrateView;

use crate::{Analysis, AnalysisHost};

pub(crate) struct AnalysisGuard {
    _guard: Box<dyn Any + Send + Sync + RefUnwindSafe>,
}

impl fmt::Debug for AnalysisGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AnalysisGuard")
    }
}

impl Analysis {
    pub fn with_guard(
        mut self,
        guard: impl Any + Send + Sync + RefUnwindSafe + 'static,
    ) -> Analysis {
        self.guard = Some(AnalysisGuard {
            _guard: Box::new(guard),
        });
        self
    }

    pub fn guard<T: Any>(&self) -> Option<&T> {
        let guard: &dyn Any = self.guard.as_ref()?._guard.as_ref();
        guard.downcast_ref()
    }
}

impl AnalysisHost {
    pub fn analysis_with_view(
        &self,
        view: Arc<CrateView>,
        activity: Arc<ide_db::gc::Activity>,
    ) -> Analysis {
        Analysis {
            db: self
                .db
                .clone()
                .with_snapshot_activity(activity)
                .with_crate_view(view),
            guard: None,
        }
    }
}
