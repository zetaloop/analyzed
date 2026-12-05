use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::RootDatabase;

static STATE: Mutex<State> = Mutex::new(State {
    readers: 0,
    busy: 0,
    dirty: false,
    collecting: false,
    sweep: None,
});
static READY: Condvar = Condvar::new();

struct State {
    readers: usize,
    busy: usize,
    dirty: bool,
    collecting: bool,
    sweep: Option<fn()>,
}

pub struct Activity(());

impl Activity {
    pub fn enter() -> Arc<Self> {
        let state = STATE.lock().unwrap();
        let mut state = READY.wait_while(state, |state| state.collecting).unwrap();
        state.readers += 1;
        Arc::new(Self(()))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        update(0, |state| state.readers -= 1);
    }
}

pub fn install(sweep: fn()) {
    let state = STATE.lock().unwrap();
    let mut state = READY.wait_while(state, |state| state.collecting).unwrap();
    state.sweep = Some(sweep);
}

pub struct Session(AtomicBool);

impl Session {
    pub fn enter() -> Self {
        update(0, |state| state.busy += 1);
        Self(AtomicBool::new(true))
    }

    pub fn set_busy(&self, busy: bool) {
        if self.0.load(Ordering::Acquire) != busy {
            update(0, |state| {
                if self.0.swap(busy, Ordering::AcqRel) != busy {
                    if busy {
                        state.busy += 1
                    } else {
                        state.busy -= 1
                    }
                }
            });
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.set_busy(false);
    }
}

pub fn changed() {
    STATE.lock().unwrap().dirty = true;
}

pub fn request() {
    update(0, |state| state.dirty = true);
}

fn update(exempt: usize, change: impl FnOnce(&mut State)) {
    let mut state = STATE.lock().unwrap();
    change(&mut state);
    while state.dirty && !state.collecting && state.busy == 0 && state.readers == exempt {
        state.collecting = true;
        state.dirty = false;
        let sweep = state.sweep;
        drop(state);
        if let Some(sweep) = sweep {
            sweep();
        } else {
            // Standalone databases hold an activity until their storage is dropped.
            unsafe { hir::collect_ty_garbage() };
        }
        state = STATE.lock().unwrap();
        state.collecting = false;
        READY.notify_all();
    }
}

impl RootDatabase {
    pub fn new(capacity: Option<u16>) -> Self {
        Self::with_activity(capacity, Some(Activity::enter()))
    }

    /// # Safety
    ///
    /// The owner must register the host with the process-wide collector and admit snapshot reads
    /// before locking the host. The collector needs exclusive access to every such database.
    pub unsafe fn shared_host() -> Self {
        Self::with_activity(None, None)
    }

    pub fn with_snapshot_activity(mut self, activity: Arc<Activity>) -> Self {
        self.activity = Some(activity);
        self
    }

    /// # Safety
    ///
    /// The caller must advance this database's revision before exempting its own lease, so
    /// solver caches on other threads cannot reuse values from before this collection.
    pub unsafe fn request_garbage_collection(&mut self) {
        hir::clear_tls_solver_cache();
        // An exclusively borrowed database can collect without waiting for its own lease.
        let exempt = usize::from(
            self.activity
                .as_ref()
                .is_some_and(|a| Arc::strong_count(a) == 1),
        );
        update(exempt, |state| state.dirty = true);
    }
}
