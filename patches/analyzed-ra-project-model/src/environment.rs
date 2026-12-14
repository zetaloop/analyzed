use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fmt,
    ops::{Deref, DerefMut},
    process,
    sync::Arc,
};

use rustc_hash::FxHashMap;

type Changes = BTreeMap<OsString, Option<OsString>>;
type Overrides = FxHashMap<String, Option<String>>;

// Keep the difference from the daemon's environment. None removes a variable,
// including from commands rebuilt by cargo_metadata.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Environment(Option<Arc<Changes>>);

fn name(key: &OsStr) -> std::borrow::Cow<'_, OsStr> {
    if cfg!(windows) {
        key.to_ascii_uppercase().into()
    } else {
        key.into()
    }
}

impl Environment {
    pub const INHERIT: Self = Self(None);

    pub fn new(vars: Vec<(OsString, OsString)>) -> Self {
        let mut changes: Changes = vars
            .into_iter()
            .map(|(k, v)| (name(&k).into_owned(), Some(v)))
            .collect();
        for (k, v) in env::vars_os() {
            let key = name(&k);
            match changes.get(&*key) {
                Some(Some(value)) if *value == v => {
                    changes.remove(&*key);
                }
                None => {
                    changes.insert(key.into_owned(), None);
                }
                _ => {}
            }
        }
        Self((!changes.is_empty()).then(|| Arc::new(changes)))
    }

    pub fn changes(&self) -> impl Iterator<Item = (&OsString, &Option<OsString>)> + Clone {
        self.0.iter().flat_map(|map| map.iter())
    }

    pub fn with_overrides(&self, overrides: &Overrides) -> Self {
        let mut env = self.clone();
        for (key, value) in overrides {
            env.set(key, value.as_deref());
        }
        env
    }

    pub fn set(&mut self, key: &str, value: Option<&str>) {
        let key = name(key.as_ref());
        let value = value.map(OsString::from);
        if env::var_os(&*key) == value {
            if let Some(changes) = &mut self.0 {
                Arc::make_mut(changes).remove(&*key);
                if changes.is_empty() {
                    self.0 = None;
                }
            }
        } else {
            Arc::make_mut(self.0.get_or_insert_default()).insert(key.into_owned(), value);
        }
    }

    pub fn var_os(&self, key: &str) -> Option<OsString> {
        match self.0.as_ref().and_then(|m| m.get(&*name(key.as_ref()))) {
            Some(v) => v.clone(),
            None => env::var_os(key),
        }
    }

    pub(crate) fn lookup<'a>(overrides: &'a Overrides, key: &str) -> Option<&'a Option<String>> {
        if cfg!(windows) {
            overrides
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v)
        } else {
            overrides.get(key)
        }
    }

    pub fn contains_key(overrides: &Overrides, key: &str) -> bool {
        Self::lookup(overrides, key).is_some()
    }

    pub fn extend(base: &mut Overrides, overrides: &Overrides) {
        if cfg!(windows) {
            base.retain(|key, _| !Self::contains_key(overrides, key));
        }
        base.extend(overrides.clone());
    }

    pub fn get(&self, overrides: &Overrides, key: &str) -> Option<OsString> {
        match Self::lookup(overrides, key) {
            Some(v) => v.as_ref().map(OsString::from),
            None => self.var_os(key),
        }
    }

    pub(crate) fn var(&self, overrides: &Overrides, key: &str) -> Result<String, env::VarError> {
        self.get(overrides, key)
            .ok_or(env::VarError::NotPresent)?
            .into_string()
            .map_err(env::VarError::NotUnicode)
    }

    pub fn apply(&self, cmd: &mut process::Command) {
        if self.0.is_none() {
            return;
        }
        let explicit: rustc_hash::FxHashSet<_> =
            cmd.get_envs().map(|(k, _)| name(k).into_owned()).collect();
        for (key, value) in self.changes() {
            if explicit.contains(key) {
                continue;
            }
            match value {
                Some(v) => cmd.env(key, v),
                None => cmd.env_remove(key),
            };
        }
    }

    pub fn command(&self, mut cmd: process::Command) -> Command {
        self.apply(&mut cmd);
        Command(cmd)
    }
}

impl fmt::Debug for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment").finish_non_exhaustive()
    }
}

// Command diagnostics should describe the invocation without printing the
// editor's inherited environment.
#[derive(Clone)]
pub struct Command<T = process::Command>(pub T);

impl<T> Deref for Command<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for Command<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.get_program())?;
        for arg in self.get_args() {
            write!(f, " {arg:?}")?;
        }
        Ok(())
    }
}

impl Command<cargo_metadata::MetadataCommand> {
    pub(crate) fn cargo_command(&self) -> Command {
        Command(self.0.cargo_command())
    }
}
