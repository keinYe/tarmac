//! The environment an adapter reads: injected, never taken from the running process, so tests and
//! sessions with their own launch environment stay isolated.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentEnv {
    /// The user's home directory (absolute).
    pub home: PathBuf,
    /// Working directory that relative agent settings resolve against (absolute).
    pub cwd: PathBuf,
    /// The session's launch environment variables.
    pub vars: BTreeMap<String, String>,
}

impl AgentEnv {
    pub fn new(home: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            cwd: cwd.into(),
            vars: BTreeMap::new(),
        }
    }

    pub fn with_var(mut self, name: &str, value: &str) -> Self {
        self.vars.insert(name.to_owned(), value.to_owned());
        self
    }

    /// A variable's value, treating an empty value as unset (as the v3 `env.X || default` did).
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// A directory from `name`, resolved against `cwd` when relative, else `home/default`.
    pub fn dir(&self, name: &str, default: &str) -> PathBuf {
        match self.var(name) {
            Some(value) => self.cwd.join(value),
            None => self.home.join(default),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }
}
