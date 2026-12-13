use super::{CheckMessage, CheckParser, CommandHandle};
use crossbeam_channel::{Sender, unbounded};
use paths::Utf8PathBuf;
use std::{
    ffi::OsString,
    fmt, io,
    path::PathBuf,
    process::Command,
    sync::{Arc, LazyLock, Mutex, Weak},
};

#[derive(PartialEq, Eq)]
struct CommandKey {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, Option<OsString>)>,
    directory: Option<PathBuf>,
    output: Option<Utf8PathBuf>,
}

struct Running {
    key: CommandKey,
    inputs: Vec<Arc<()>>,
    state: Mutex<State>,
}

struct State {
    child: Option<CommandHandle<CheckMessage>>,
    listeners: std::collections::BTreeMap<u64, Sender<CheckMessage>>,
    next: u64,
    messages: Vec<CheckMessage>,
    result: Option<Result<(), Arc<io::Error>>>,
}

static RUNNING: LazyLock<Mutex<Vec<Weak<Running>>>> = LazyLock::new(Mutex::default);

pub(super) struct Subscription {
    run: Arc<Running>,
    id: u64,
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("program", &self.run.key.program)
            .field("args", &self.run.key.args)
            .finish()
    }
}

impl Subscription {
    pub(super) fn spawn(
        environment: &project_model::Environment,
        inputs: Vec<Arc<()>>,
        mut command: Command,
        parser: CheckParser,
        sender: Sender<CheckMessage>,
        output: Option<Utf8PathBuf>,
    ) -> anyhow::Result<Self> {
        environment.apply(&mut command);
        let key = CommandKey {
            program: command.get_program().into(),
            args: command.get_args().map(Into::into).collect(),
            env: command
                .get_envs()
                .map(|(k, v)| (k.into(), v.map(Into::into)))
                .collect(),
            directory: command.get_current_dir().map(ToOwned::to_owned),
            output,
        };
        let mut active = RUNNING.lock().unwrap();
        active.retain(|r| r.strong_count() != 0);
        for run in active.iter().filter_map(Weak::upgrade) {
            if run.key == key
                && inputs.len() == run.inputs.len()
                && inputs
                    .iter()
                    .zip(&run.inputs)
                    .all(|(a, b)| Arc::ptr_eq(a, b))
            {
                let mut state = run.state.lock().unwrap();
                if state.child.is_some() && !state.listeners.is_empty() {
                    for message in &state.messages {
                        sender.send(message.clone())?;
                    }
                    let id = state.next;
                    state.next += 1;
                    state.listeners.insert(id, sender);
                    drop(state);
                    return Ok(Self { run, id });
                }
            }
        }
        let (tx, rx) = unbounded();
        let child = CommandHandle::spawn(command, parser, tx, key.output.clone())?;
        let run = Arc::new(Running {
            key,
            inputs,
            state: Mutex::new(State {
                child: Some(child),
                listeners: [(0, sender)].into(),
                next: 1,
                messages: Vec::new(),
                result: None,
            }),
        });
        let worker = run.clone();
        std::thread::Builder::new()
            .name("shared-flycheck".into())
            .spawn(move || {
                for message in rx {
                    let mut state = worker.state.lock().unwrap();
                    state
                        .listeners
                        .retain(|_, out| out.send(message.clone()).is_ok());
                    state.messages.push(message);
                }
                let child = worker.state.lock().unwrap().child.take();
                let result = child.map_or(Ok(()), CommandHandle::join);
                let mut state = worker.state.lock().unwrap();
                state.result = Some(result.map_err(Arc::new));
                state.listeners.clear();
            })?;
        active.push(Arc::downgrade(&run));
        Ok(Self { run, id: 0 })
    }

    pub(super) fn cancel(self) {}

    pub(super) fn join(self) -> io::Result<()> {
        self.run
            .state
            .lock()
            .unwrap()
            .result
            .clone()
            .expect("flycheck output completed")
            .map_err(|e| io::Error::new(e.kind(), e))
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut state = self.run.state.lock().unwrap();
        state.listeners.remove(&self.id);
        if state.listeners.is_empty()
            && let Some(child) = state.child.take()
        {
            drop(state);
            child.cancel();
        }
    }
}
