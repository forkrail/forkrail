//! Programs a deployment keeps running beside its app: a queue's worker, a chat bot, anything that
//! listens to something else. They're `daemons` in `vercel.json`, as Vercel has them (beta, December
//! 2026), and need a server of one's own: Lambda runs a program only while it answers a request.
//!
//! They run while their deployment is production and its project isn't paused, each in a box of its
//! own, from the deployment's package (`FOLDER`; a Python project's is its app's own). One that ends
//! starts again. The router keeps them running (its `daemons.rs`), and the runtime in the box runs
//! the command (its `daemon.rs`).

use serde::{Deserialize, Serialize};

/// Between a deployment's id and a daemon's name, where one names both: its workers' ids in the
/// router and the logs (`3f2a91bc~worker.<hex>`). In no deployment's id and no daemon's name.
pub const SEPARATOR: char = '~';
/// Tells the runtime which one its box is for: a `Run`, as JSON.
pub const RUN_ENV: &str = "FORKRAIL_DAEMON";
/// The project as its build left it, in a package whose app has only what it was found to read.
pub const FOLDER: &str = "daemons";
/// What the router asks a daemon's runtime for at its end: SIGTERM, and after `Daemon::grace_s`
/// SIGKILL. Answered once the program has ended.
pub const STOP_PATH: &str = "/_forkrail/stop";

pub const MAX_DAEMONS: usize = 100;
pub const MAX_INSTANCES: u32 = 100;
pub const MAX_NAME: usize = 64;
pub const DEFAULT_GRACE_S: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Daemon {
    pub name: String,
    /// The program and its arguments. No shell reads them.
    pub command: Vec<String>,
    /// The folder it starts in, in the project; empty for the project's own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub root: String,
    /// How many run at once.
    pub instances: u32,
    /// What each may have, in MB.
    pub memory_mb: u32,
    /// How long it has to end by itself when it's told to, in seconds.
    pub grace_s: u32,
}

/// A deployment's daemons, in the routing table: the function version their boxes are made from (a
/// deployment without a function that answers requests has one for them alone), and what they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Daemons {
    pub function: String,
    pub qualifier: String,
    pub run: Vec<Daemon>,
}

/// What the runtime needs to know of the one it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub command: Vec<String>,
    pub root: String,
    pub grace_s: u32,
}

impl Daemon {
    pub fn run(&self) -> Run {
        Run { command: self.command.clone(), root: self.root.clone(), grace_s: self.grace_s }
    }
}

/// Lowercase letters and digits, with `-` or `_` between them.
pub fn valid_name(name: &str) -> bool {
    let inner = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (1..=MAX_NAME).contains(&name.len()) && name.bytes().all(|b| inner(b) || b == b'-' || b == b'_') && name.bytes().next().is_some_and(inner) && name.bytes().last().is_some_and(inner)
}

/// The deployment a pool or a worker belongs to, and the daemon if it's one's:
/// `3f2a91bc~worker` is `("3f2a91bc", Some("worker"))`.
pub fn split(id: &str) -> (&str, Option<&str>) {
    match id.split_once(SEPARATOR) {
        Some((deployment, name)) => (deployment, Some(name)),
        None => (id, None),
    }
}

/// What a hand edit or another tool could get wrong in a table's entry.
pub fn check(daemons: &Daemons) -> Result<(), String> {
    if daemons.function.is_empty() || daemons.qualifier.is_empty() {
        return Err("daemons need a function's version".to_owned());
    }
    let mut names = std::collections::BTreeSet::new();
    for d in &daemons.run {
        if !valid_name(&d.name) || !names.insert(&d.name) {
            return Err(format!("bad or repeated daemon {:?}", d.name));
        }
        if d.command.first().is_none_or(String::is_empty) || d.instances > MAX_INSTANCES || d.root.starts_with('/') || d.root.split('/').any(|part| part == "..") {
            return Err(format!("daemon {:?} can't be run", d.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_ids() {
        for name in ["worker", "a", "mail-queue", "b_2", "7"] {
            assert!(valid_name(name), "{name}");
        }
        for name in ["", "-a", "a-", "Worker", "a b", "a~b", "a.b", &"a".repeat(65)] {
            assert!(!valid_name(name), "{name}");
        }
        assert_eq!(split("3f2a91bc~worker"), ("3f2a91bc", Some("worker")));
        assert_eq!(split("3f2a91bc"), ("3f2a91bc", None));
    }

    #[test]
    fn a_table_with_one_that_leaves_the_project_is_refused() {
        let one = |root: &str| Daemons { function: "f".into(), qualifier: "1".into(), run: vec![Daemon { name: "worker".into(), command: vec!["node".into()], root: root.into(), instances: 1, memory_mb: 512, grace_s: 30 }] };
        assert!(check(&one("jobs")).is_ok());
        assert!(check(&one("../other")).is_err());
        assert!(check(&one("/etc")).is_err());
        assert!(check(&Daemons { function: String::new(), ..one("") }).is_err());
    }
}
