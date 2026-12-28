//! What the dashboard asks for that root does at a terminal. Going to another release, or back:
//! `forkrail upgrade` takes only a release that Forkrail's key signed, and runs as a service of its
//! own, since the helper and the others are restarted by it. And `forkrail server doctor`, which only
//! looks.

use forkrail_common::boxes::{valid_by, valid_version};

use crate::run::run;

const UNIT: &str = "forkrail-upgrade.service";
const FORKRAIL: &str = "/usr/local/bin/forkrail";

pub fn start(back: bool, to: Option<&str>, by: &str) -> Result<(), String> {
    let args = args(back, to, by)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run("systemd-run", &args, "").map(|_| ()).map_err(|e| if e.contains("already") { "an upgrade is running".to_owned() } else { e })
}

/// What it finds, as JSON.
pub fn doctor() -> Result<String, String> {
    run("systemd-run", &["--quiet", "--collect", "--pipe", "--wait", "--property=RuntimeMaxSec=90", "--description", "Forkrail: a look at the server", "--setenv=HOME=/root", "--", FORKRAIL, "--json", "server", "doctor"], "")
}

fn args(back: bool, to: Option<&str>, by: &str) -> Result<Vec<String>, String> {
    if to.is_some_and(|to| !valid_version(to)) {
        return Err("not a version".to_owned());
    }
    if !valid_by(by) {
        return Err("not a name".to_owned());
    }
    // --collect: one that failed doesn't stand in the next one's way.
    let mut args = vec!["--quiet", "--collect", "--unit", UNIT, "--description", "Forkrail: another release", "--setenv=HOME=/root", "--", FORKRAIL, "upgrade", "--yes"];
    if back {
        args.push("--back");
    }
    if let Some(to) = to {
        args.extend(["--to", to]);
    }
    args.extend(["--by", by]);
    Ok(args.into_iter().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_version_and_a_name_are_passed_on() {
        let to = args(false, Some("0.5.0"), "ana@example.com").unwrap();
        assert_eq!(to[to.len() - 6..], ["upgrade", "--yes", "--to", "0.5.0", "--by", "ana@example.com"]);
        let back = args(true, None, "Ana López").unwrap();
        assert_eq!(back[back.len() - 5..], ["upgrade", "--yes", "--back", "--by", "Ana López"]);
        for to in ["", "--check", "0.5.0;id", "../0.5.0", "v0.5.0", "0.5.0 --back"] {
            assert!(args(false, Some(to), "ana").is_err(), "{to:?}");
        }
        for by in ["", "--release=/tmp/x", "ana\nb", "a'b", "$(id)"] {
            assert!(args(true, None, by).is_err(), "{by:?}");
        }
    }
}
