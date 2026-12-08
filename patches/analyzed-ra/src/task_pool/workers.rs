use std::{
    collections::BTreeMap,
    panic::UnwindSafe,
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};
use stdx::thread::{Pool, ThreadIntent};

static POOLS: LazyLock<Mutex<BTreeMap<(bool, usize), Weak<Pool>>>> = LazyLock::new(Mutex::default);

pub(super) struct Workers {
    pool: Arc<Pool>,
    active: Arc<AtomicUsize>,
}

struct Job(Arc<AtomicUsize>);

impl Drop for Job {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Workers {
    pub(super) fn new(count: usize, formatting: bool) -> Self {
        let mut pools = POOLS.lock().unwrap();
        pools.retain(|_, pool| pool.strong_count() != 0);
        let entry = pools.entry((formatting, count)).or_default();
        let pool = entry.upgrade().unwrap_or_else(|| {
            let pool = Arc::new(Pool::new(count));
            *entry = Arc::downgrade(&pool);
            pool
        });
        Self {
            pool,
            active: Default::default(),
        }
    }
    pub(super) fn spawn(
        &self,
        intent: ThreadIntent,
        f: impl FnOnce() + Send + UnwindSafe + 'static,
    ) {
        self.active.fetch_add(1, Ordering::SeqCst);
        let job = Job(self.active.clone());
        self.pool.spawn(intent, move || {
            let _job = job;
            f();
        });
    }
    pub(super) fn is_empty(&self) -> bool {
        self.active.load(Ordering::SeqCst) == 0
    }
}
