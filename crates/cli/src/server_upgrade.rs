//! `forkrail upgrade` on a server of one's own, as root, or its dashboard's Upgrade and Go back
//! buttons, for which the helper runs the same command. What changes the server is the release's own
//! setup.sh, through install.sh; here the release is found and its signature checked, and how it
//! goes is written where the dashboard shows it (state/upgrade.json, as an install on AWS has it).
//!
//! A server keeps the files of the release it runs and of the one before (setup.sh). Going back sets
//! that one up again; a new one that doesn't start is undone the same way, by setup.sh itself.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use forkrail_common::install::{REFUSED_KEY, UPGRADE_KEY};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::deploy::Ctx;
use crate::install::now_ms;
use crate::install::upgrade::{self, Parts, Run, Stopped, StepView, newer};
use crate::package::TempDir;
use crate::server_install::{SCRIPT, private_folder};

/// Where setup.sh keeps them, each in a folder of its own that `current` and `previous` point to.
const RELEASES: &str = "/var/lib/forkrail/releases";
/// What setup.sh says once the server runs the release, and only its dashboard is left.
const RUNS: &str = "==> Forkrail runs";
/// What it says before the link that signs in, which is nobody's but the terminal's.
const LINK: &str = "==> Open your dashboard";
/// What it says as it sets up the release that ran again.
const UNDONE: &str = "==> This release ";
const LINES: usize = 60;
const BEAT: Duration = Duration::from_secs(20);

pub struct Options {
    pub check_only: bool,
    pub back: bool,
    /// A release's file, in place of a published one.
    pub release: Option<PathBuf>,
    /// The published release to go to; the newest without one. With `back`, which kept one.
    pub to: Option<String>,
    /// Who asked, when it was in the dashboard.
    pub by: Option<String>,
}

/// The version of the release that `link` (`current`, `previous`) points to.
pub fn kept(link: &str) -> Option<String> {
    let version = std::fs::read_to_string(Path::new(RELEASES).join(link).join("version")).ok()?;
    Some(version.trim().to_owned()).filter(|v| upgrade::is_version(v))
}

/// This processor's release file, as it's published, and as its signed checksum names it (pack.sh):
/// with the version, so that an older release's can't be passed off as a newer one's.
fn file_names(version: &str) -> (String, String) {
    let arch = std::env::consts::ARCH;
    (format!("forkrail-server-linux-{arch}.tar.gz"), format!("forkrail-server-{version}-linux-{arch}.tar.gz"))
}

pub async fn upgrade(ctx: Option<&Ctx>, options: &Options) -> Result<()> {
    let refused = match prepare(ctx, options).await {
        Ok(None) => return Ok(()),
        Ok(Some((command, run, _folder))) => return follow(ctx, command, run).await,
        Err(refused) => refused,
    };
    // Whoever asked in the dashboard reads there why nothing began.
    if let (Some(ctx), Some(by)) = (ctx, &options.by) {
        let to = options.to.clone().unwrap_or_default();
        let why = json!({"op": if options.back { "back" } else { "start" }, "to": to, "by": by, "at_ms": now_ms(), "why": format!("{refused:#}").chars().take(600).collect::<String>()});
        let _ = ctx.store.put_bytes(REFUSED_KEY, serde_json::to_vec(&why)?, "application/json").await;
    }
    Err(refused)
}

/// What to run for `options`, with the folder it's in, once it's known that it may; None when
/// there's nothing to do.
async fn prepare(ctx: Option<&Ctx>, options: &Options) -> Result<Option<(Command, Run, TempDir)>> {
    let from = crate::install::download::version();
    let folder = private_folder()?;
    let script = folder.path().join("install.sh");
    std::fs::write(&script, SCRIPT)?;
    let mut run = Command::new(if options.back { "bash" } else { "sh" });
    let to;
    if options.check_only {
        run.arg(&script).env("FORKRAIL_CHECK", "1");
        if !run.status().await.context("running install.sh")?.success() {
            bail!("this server can't be upgraded: what's wrong is above");
        }
        match kept("previous") {
            Some(before) => println!("It runs forkrail {from}, and `forkrail upgrade --back` goes back to {before}."),
            None => println!("It runs forkrail {from}."),
        }
        return Ok(None);
    } else if options.back {
        // One that a return which didn't finish has made the current one is still to be set up.
        let link = match &options.to {
            // What an upgrade that stopped halfway left runs under no link: back to the one that did.
            None if kept("current").is_some_and(|ran| ran != from) => "current",
            None => "previous",
            Some(to) => ["previous", "current"].into_iter().find(|link| kept(link).as_ref() == Some(to)).with_context(|| format!("forkrail {to} isn't kept here"))?,
        };
        let before = Path::new(RELEASES).join(link).canonicalize().map_err(|_| anyhow::anyhow!("there's nothing to go back to: this server has had one release"))?;
        to = kept(link).context("the release from before doesn't say which it is")?;
        run.arg(before.join("setup.sh")).arg(&before);
        eprintln!("Going back from forkrail {from} to {to}…");
    } else if let Some(release) = &options.release {
        if !release.is_file() {
            bail!("{} isn't a release's file (forkrail-server-linux-….tar.gz)", release.display());
        }
        to = "a file's".to_owned();
        run.arg(&script).env("FORKRAIL_SERVER_RELEASE", release.canonicalize()?);
    } else {
        let ctx = ctx.context("asking which release is the newest")?;
        let source = upgrade::ReleaseSource::configured(&ctx.store.bucket)?;
        to = match &options.to {
            Some(to) if upgrade::is_version(to) => to.clone(),
            Some(to) => bail!("{to:?} isn't a version"),
            None => match upgrade::newest(&ctx.config, &source).await? {
                Some(latest) => latest.version,
                None => {
                    println!("This server runs forkrail {from}, and no newer release is out for servers.");
                    return Ok(None);
                }
            },
        };
        if !newer(&to, from) {
            // Whoever asked for no version in particular has what they want.
            if options.to.is_none() {
                println!("This server runs forkrail {from}, the newest release.");
                return Ok(None);
            }
            bail!("forkrail {from} runs here already: {to} isn't newer");
        }
        // Before anything changes.
        let (file, named) = file_names(&to);
        let release = source.signed(&ctx.config, &to, &file, &named).await?;
        run.arg(&script).env("FORKRAIL_RELEASE_URL", release.url).env("FORKRAIL_SHA256", release.sha256);
        eprintln!("Upgrading forkrail {from} to {to}…");
    }

    let steps: &[(&str, &str)] = match options.back {
        true => &[("server", "The router, builds and settings"), ("dashboard", "Your dashboard")],
        false => &[("release", "Get the new version and check it"), ("server", "The router, builds and settings"), ("dashboard", "Your dashboard")],
    };
    let (by, place) = options.by.clone().map_or_else(|| ("terminal (root)".to_owned(), "terminal"), |by| (by, "account"));
    let progress = Run {
        id: forkrail_common::random_hex(6),
        op: if options.back { "back" } else { "upgrade" }.into(),
        from: from.into(),
        to,
        state: "running".into(),
        by,
        place: place.into(),
        started_ms: now_ms(),
        beat_ms: now_ms(),
        steps: steps.iter().map(|(id, title)| StepView { id: (*id).into(), title: (*title).into(), state: "waiting".into(), secs: None }).collect(),
        before: Parts { version: from.into(), ..Parts::default() },
        ..Run::default()
    };
    Ok(Some((run, progress, folder)))
}

/// Run `command`, show what it says, and write down how far it is.
async fn follow(ctx: Option<&Ctx>, mut command: Command, mut run: Run) -> Result<()> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running the release's setup")?;
    let (lines, mut said) = mpsc::unbounded_channel();
    for (output, error) in [(child.stdout.take().map(|o| Box::new(o) as Box<dyn AsyncRead + Send + Unpin>), false), (child.stderr.take().map(|o| Box::new(o) as _), true)] {
        let (Some(output), lines) = (output, lines.clone()) else { continue };
        tokio::spawn(async move {
            let mut output = BufReader::new(output).lines();
            while let Ok(Some(line)) = output.next_line().await {
                if lines.send((line, error)).is_err() {
                    break;
                }
            }
        });
    }
    drop(lines);
    let mut progress = Progress { step: 0, since: now_ms(), last: VecDeque::new(), whole: true, undone: false };
    progress.start(&mut run);
    note(ctx, &mut run, &progress).await;
    let mut beat = tokio::time::interval(BEAT);
    beat.tick().await;
    loop {
        tokio::select! {
            line = said.recv() => {
                let Some((line, error)) = line else { break };
                if error { eprintln!("{line}") } else { println!("{line}") }
                if progress.said(&mut run, &line) {
                    note(ctx, &mut run, &progress).await;
                }
            }
            _ = beat.tick() => note(ctx, &mut run, &progress).await,
        }
    }
    let ended = child.wait().await?;
    if ended.success() {
        progress.finished(&mut run);
        run.state = "done".into();
        if let Some(now) = kept("current") {
            run.to = now;
        }
    } else {
        progress.failed(&mut run);
    }
    run.finished_ms = Some(now_ms());
    note(ctx, &mut run, &progress).await;
    if !ended.success() {
        bail!("this server wasn't {}: what's wrong is above", if run.op == "back" { "taken back" } else { "upgraded" });
    }
    Ok(())
}

struct Progress {
    step: usize,
    since: u64,
    last: VecDeque<String>,
    /// Whether what's said is still for the dashboard.
    whole: bool,
    /// Whether the release that ran is being set up again: its steps aren't this one's.
    undone: bool,
}

impl Progress {
    fn start(&mut self, run: &mut Run) {
        self.since = now_ms();
        if let Some(step) = run.steps.get_mut(self.step) {
            step.state = "running".into();
        }
    }

    fn next(&mut self, run: &mut Run) {
        if let Some(step) = run.steps.get_mut(self.step) {
            step.state = "done".into();
            step.secs = Some(now_ms().saturating_sub(self.since) / 1000);
        }
        self.step += 1;
        self.start(run);
    }

    /// All of it is done, also a step that nothing was said about.
    fn finished(&mut self, run: &mut Run) {
        while self.step < run.steps.len() {
            self.next(run);
        }
    }

    /// Whether `line` says that a step is done.
    fn said(&mut self, run: &mut Run, line: &str) -> bool {
        self.whole &= !line.starts_with(LINK);
        if self.whole && !line.trim().is_empty() {
            self.last.push_back(line.chars().take(500).collect());
            if self.last.len() > LINES {
                self.last.pop_front();
            }
        }
        let at = run.steps.get(self.step).map(|s| s.id.clone());
        self.undone |= line.starts_with(UNDONE);
        // The first line of setup.sh's own is the first after the checks and the download. That one may be
        // `RUNS` already, when nothing had to be unpacked.
        if !self.undone && at.as_deref() == Some("release") && line.starts_with(RUNS) {
            self.next(run);
            self.next(run);
            return true;
        }
        let done = match at.as_deref() {
            _ if self.undone => false,
            Some("release") => line.starts_with("==> "),
            Some("server") => line.starts_with(RUNS),
            _ => false,
        };
        if done {
            self.next(run);
        }
        done
    }

    fn failed(&self, run: &mut Run) {
        run.state = "failed".into();
        let step = run.steps.get_mut(self.step).map(|step| {
            step.state = "failed".into();
            (step.id.clone(), step.title.clone())
        });
        let (id, title) = step.unwrap_or_default();
        let why = self.last.iter().rev().find_map(|l| l.strip_prefix("forkrail: ")).unwrap_or("it stopped without saying why");
        run.problem = Some(Stopped {
            step: id,
            action: format!("on \"{title}\""),
            cause: why.to_owned(),
            fix: "`sudo forkrail upgrade` on the server shows all of what it says.".into(),
            said: self.last.iter().rev().take(6).rev().cloned().collect::<Vec<_>>().join("\n"),
        });
    }
}

/// Where the dashboard reads it. The store restarts while the server is set up, and may be what's
/// broken: then it stays unwritten.
async fn note(ctx: Option<&Ctx>, run: &mut Run, progress: &Progress) {
    let Some(ctx) = ctx else { return };
    run.beat_ms = now_ms();
    run.lines = progress.last.iter().cloned().collect();
    let Ok(text) = serde_json::to_vec_pretty(run) else { return };
    let _ = tokio::time::timeout(Duration::from_secs(15), ctx.store.put_bytes(UPGRADE_KEY, text, "application/json")).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(steps: &[&str]) -> Run {
        Run { op: "upgrade".into(), steps: steps.iter().map(|id| StepView { id: (*id).into(), title: (*id).into(), state: "waiting".into(), secs: None }).collect(), ..Run::default() }
    }

    #[test]
    fn its_steps_follow_what_setup_says() {
        let mut run = run(&["release", "server", "dashboard"]);
        let mut p = Progress { step: 0, since: now_ms(), last: VecDeque::new(), whole: true, undone: false };
        p.start(&mut run);
        let states = |run: &Run| run.steps.iter().map(|s| s.state.clone()).collect::<Vec<_>>();
        for line in ["[ok  ] Memory: 1967 MB", "Downloading forkrail (about 260 MB)..."] {
            assert!(!p.said(&mut run, line));
        }
        assert_eq!(states(&run), ["running", "waiting", "waiting"]);
        assert!(p.said(&mut run, "==> unpacking what apps and builds run on"));
        assert!(!p.said(&mut run, "==> adding 2048 MB of swap"));
        assert_eq!(states(&run), ["done", "running", "waiting"]);
        assert!(p.said(&mut run, "==> Forkrail runs"));
        assert!(!p.said(&mut run, "==> Open your dashboard with this link, within 15 minutes. It signs you in, and works once:"));
        assert!(!p.said(&mut run, "    https://203.0.113.7:4747/sign-in#secret"));
        assert!(!p.last.iter().any(|l| l.contains("secret")), "the link isn't the dashboard's to show");
        assert_eq!(states(&run), ["done", "done", "running"]);
        p.finished(&mut run);
        assert_eq!(states(&run), ["done", "done", "done"]);
    }

    /// An upgrade that has nothing to unpack: its first line is that Forkrail runs.
    #[test]
    fn a_short_one_is_done_with_every_step_too() {
        let mut run = run(&["release", "server", "dashboard"]);
        let mut p = Progress { step: 0, since: now_ms(), last: VecDeque::new(), whole: true, undone: false };
        p.start(&mut run);
        assert!(p.said(&mut run, "==> Forkrail runs"));
        assert_eq!(run.steps.iter().map(|s| s.state.as_str()).collect::<Vec<_>>(), ["done", "done", "running"]);
        p.finished(&mut run);
        assert!(run.steps.iter().all(|s| s.state == "done" && s.secs.is_some()));
    }

    #[test]
    fn a_failed_one_says_why() {
        let mut run = run(&["server", "dashboard"]);
        let mut p = Progress { step: 0, since: now_ms(), last: VecDeque::new(), whole: true, undone: false };
        p.start(&mut run);
        p.said(&mut run, "==> This release didn't start here (why is above), so the one from before comes back");
        p.said(&mut run, "==> Forkrail runs");
        p.said(&mut run, "forkrail: this release didn't start here, and the one from before runs again");
        p.failed(&mut run);
        assert_eq!((run.state.as_str(), run.steps[0].state.as_str()), ("failed", "failed"));
        assert!(run.problem.unwrap().cause.contains("the one from before runs again"));
    }
}
