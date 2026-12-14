use crate::{
    global_state::GlobalStateSnapshot, main_loop::Task,
    shared_global_state::PendingGlobalStateSnapshot,
};

pub(crate) fn on_with_thread_intent<const RUSTFMT: bool>(
    world: PendingGlobalStateSnapshot,
    request: lsp_server::Request,
    f: impl FnOnce(ide::Cancellable<GlobalStateSnapshot>) -> Task,
) -> impl FnOnce() -> Task {
    move || {
        let world = world.activate(RUSTFMT);
        if RUSTFMT {
            return f(world);
        }
        let snapshot = world
            .as_ref()
            .ok()
            .map(|world| world.shared.snapshot_token(&world.analysis));
        let task = f(world);
        if snapshot.is_some_and(|snapshot| snapshot.replay_after_write()) {
            Task::Retry(request)
        } else {
            task
        }
    }
}
