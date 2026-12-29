//! The setup page's way to a server of one's own: `forkrail install` with a browser, and the Mac app.
//!
//! It asks for the server's address and goes there over the person's own `ssh`, whose questions (a
//! password, a passphrase, whether it's the right server) the page asks (askpass.rs). Then it shows
//! what deploy/server/install.sh says of the server, asks for a domain, which can wait, and runs the same
//! script for good, with its `::` lines as the page's steps. In the end it looks whether the server answers
//! from this computer: a provider's firewall in front of it can't be seen from inside.
//!
//! Nothing is changed on the server before "Install". No password is kept: `ssh`'s go straight to `ssh`,
//! and the one `sudo` there needs is held until this ends.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::install::page::{self, Page};
use crate::install::now_ms;
use crate::package::TempDir;
use crate::server_install::{self as terminal, Ssh, word};

/// What the page shows, all of it.
#[derive(Debug, Clone, Default, Serialize)]
struct View {
    stage: Stage,
    /// On this computer, not over SSH.
    here: bool,
    server: String,
    /// Something is under way.
    busy: bool,
    problem: Option<Problem>,
    checks: Vec<Check>,
    /// Forkrail is there already.
    has: Option<Has>,
    steps: Vec<Step>,
    /// Everything the setup said, for whoever wants to read it.
    log: Vec<String>,
    ready: Option<Ready>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Stage {
    #[default]
    Connect,
    Checks,
    Install,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Problem {
    what: String,
    fix: String,
    /// Its own words.
    said: String,
    /// The way over the provider's console, with one command, helps here.
    by_hand: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Check {
    verdict: &'static str,
    name: String,
    detail: String,
    fix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Has {
    version: String,
    domain: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct Step {
    id: &'static str,
    title: &'static str,
    about: &'static str,
    /// About how long it takes, in seconds.
    est: u32,
    state: &'static str,
    started: Option<u64>,
    secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
struct Ready {
    /// Signs in to the dashboard, once.
    link: String,
    /// The dashboard at the server's domain, once its DNS is there.
    home: Option<String>,
    dns: Vec<[String; 3]>,
    /// Ports that don't answer from this computer.
    closed: Vec<u16>,
    /// What must be open.
    open: &'static str,
}

const STEPS: [(&str, &str, &str, u32); 7] = [
    ("copy", "Copying forkrail to the server", "The release you gave, from this computer.", 60),
    ("download", "Downloading forkrail", "The server downloads it itself (about 260 MB) and checks that it's the right file.", 40),
    ("files", "Putting it in place", "Forkrail's programs, and the system that your apps run on.", 20),
    ("services", "Starting it", "The router that answers your visitors, the builds and the store.", 15),
    ("dashboard", "Your dashboard", "Puts the dashboard online and gets its certificate.", 25),
    ("cloud", "Connecting it to Forkrail Cloud", "Cloud gives the server an address of its own and looks whether it answers there.", 20),
    ("reach", "Can visitors get to it?", "Looks from this computer whether the server answers.", 5),
];

impl View {
    fn begin(&mut self, id: &str) {
        self.end("done");
        if let Some(step) = self.steps.iter_mut().find(|s| s.id == id) {
            (step.state, step.started) = ("running", Some(now_ms()));
        }
    }

    /// Whatever runs has ended.
    fn end(&mut self, how: &'static str) {
        for step in self.steps.iter_mut().filter(|s| s.state == "running") {
            step.state = how;
            step.secs = step.started.map(|at| now_ms().saturating_sub(at).div_ceil(1000));
        }
    }

    /// One line of the scripts.
    fn hear(&mut self, line: &str) {
        let Some(mark) = line.strip_prefix("::") else {
            self.log.push(line.to_owned());
            return self.check(line);
        };
        let mut words = mark.split(' ');
        let ready = |view: &mut Self, set: &dyn Fn(&mut Ready)| set(view.ready.get_or_insert_with(|| Ready { open: terminal::open(false), ..Ready::default() }));
        match (words.next(), words.next(), words.next(), words.next()) {
            (Some("step"), Some(id), ..) => self.begin(id),
            (Some("here"), Some(version), domain, _) => {
                let domain = domain.filter(|d| !d.is_empty() && !forkrail_common::routes::private_base(d)).map(str::to_owned);
                self.has = Some(Has { version: version.to_owned(), domain });
            }
            (Some("dns"), Some(name), Some(kind), Some(value)) => ready(self, &|r| r.dns.push([name, kind, value].map(str::to_owned))),
            (Some("link"), Some(link), ..) if link.starts_with("https://") => ready(self, &|r| link.clone_into(&mut r.link)),
            (Some("home"), Some(home), ..) if home.starts_with("https://") => ready(self, &|r| {
                r.home = Some(home.to_owned());
                r.open = terminal::open(true);
            }),
            _ => {}
        }
    }

    /// `[ok  ] Name: what's so`, and what to do about it on the line below.
    fn check(&mut self, line: &str) {
        let verdict = [("[ok  ] ", "pass"), ("[note] ", "warn"), ("[FAIL] ", "fail")].into_iter().find_map(|(mark, verdict)| Some((line.strip_prefix(mark)?, verdict)));
        if let Some((said, verdict)) = verdict {
            let (name, detail) = said.split_once(": ").unwrap_or((said, ""));
            self.checks.push(Check { verdict, name: name.to_owned(), detail: detail.to_owned(), fix: None });
        } else if let Some(fix) = line.strip_prefix("       ")
            && let Some(last) = self.checks.last_mut().filter(|c| c.fix.is_none() && c.verdict != "pass")
        {
            last.fix = Some(fix.to_owned());
        }
    }

    fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.verdict == "fail")
    }
}

/// Where to go, from what was typed: `203.0.113.7`, `ada@example.com:2222`, a name from `~/.ssh/config`,
/// or the whole `ssh root@203.0.113.7` that a provider's page shows.
fn target(address: &str, user: &str, port: &str) -> Result<(String, Option<u16>), String> {
    let typed = address.trim();
    let typed = typed.strip_prefix("ssh://").or_else(|| typed.strip_prefix("ssh ")).unwrap_or(typed).trim().trim_end_matches('/');
    let (user, host) = match typed.split_once('@') {
        Some((user, host)) => (user, host),
        None => (user.trim(), typed),
    };
    let (host, with) = match host.rsplit_once(':') {
        // Not an IPv6 address.
        Some((name, port)) if !name.contains(':') || name.ends_with(']') => (name, port),
        _ => (host, port.trim()),
    };
    if host.is_empty() {
        return Err("Give the server's address, such as 203.0.113.7.".into());
    }
    let port = match with {
        "" => None,
        port => Some(port.parse::<u16>().ok().filter(|p| *p > 0).ok_or("The SSH port is a number, 22 on most servers.")?),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let server = if user.is_empty() { host.to_owned() } else { format!("{user}@{host}") };
    if !terminal::valid_server(&server) {
        return Err(format!("{typed} isn't a server's address. It looks like 203.0.113.7 or server.example.com."));
    }
    Ok((server, port))
}

/// What to say of an `ssh` that didn't get there, from its own words.
fn no_way(said: &str, server: &str) -> Problem {
    let host = server.rsplit('@').next().unwrap_or(server);
    let has = |what: &str| said.contains(what);
    let (what, fix, by_hand) = if has("REMOTE HOST IDENTIFICATION HAS CHANGED") || has("Host key verification failed") && has("has changed") {
        (format!("{host} answers with another key than the last time this computer was there."), format!("If the server was installed again since, that's why: run `ssh-keygen -R {host}` in a terminal, then connect again. If it wasn't, find out why first."), false)
    } else if has("Host key verification failed") {
        ("You said it isn't your server, so nothing was sent to it.".to_owned(), "Check the address, and connect again.".to_owned(), false)
    } else if has("Could not resolve hostname") {
        (format!("There's no server by the name {host}."), "Check the address for a typo.".to_owned(), false)
    } else if has("timed out") || has("No route to host") || has("Network is unreachable") {
        (
            format!("Nothing answers at {host}."),
            "Check that the address is right, that the server is on, and that its provider's firewall lets in SSH (port 22). Some home networks and internet providers block that port: another network, such as a phone's hotspot, gets through then.".to_owned(),
            true,
        )
    } else if has("Connection refused") {
        (format!("{host} is there, but doesn't take SSH at this port."), "If its SSH is at another port, give that one. A server that was just made may need a minute.".to_owned(), true)
    } else if has("Permission denied") {
        let keys_only = !said.lines().any(|l| l.contains("Permission denied (") && (l.contains("password") || l.contains("keyboard-interactive")));
        let fix = if keys_only {
            "It takes only an SSH key, and none on this computer fits. Check the user's name, or add this computer's key to the server at your provider."
        } else {
            "Check the user's name (root on most new servers) and the password."
        };
        (format!("{server} didn't let you in."), fix.to_owned(), true)
    } else if has("Connection closed") || has("Connection reset") || has("Broken pipe") {
        (format!("{host} ended the connection."), "That happens when an answer takes more than two minutes, or after many tries in a row. Connect again in a minute.".to_owned(), true)
    } else {
        (format!("SSH didn't get to {host}."), "What it says is below.".to_owned(), true)
    };
    Problem { what, fix, said: tail(said), by_hand }
}

/// The last lines, without what's only noise.
fn tail(said: &str) -> String {
    let lines: Vec<&str> = said.lines().map(str::trim_end).filter(|l| !l.is_empty() && !l.starts_with("::") && !l.starts_with("Warning: Permanently added")).collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

/// How something runs as root there.
enum Root {
    /// It's who signed in.
    Is,
    /// `sudo` asks for nothing.
    Free,
    /// `sudo` reads this from its input.
    Password(String),
    /// `sudo` asks on the page: on this computer.
    Asks,
}

/// The machine forkrail goes on, with the script on it.
struct There<'a> {
    /// None: this computer.
    ssh: Option<Ssh<'a>>,
    folder: String,
    root: Root,
    /// The setup may be at work there, with what's in the folder.
    runs: AtomicBool,
    /// This computer's folder of it.
    _kept: Option<TempDir>,
}

/// Run `command`, and give `hear` each line it says, whichever way it says it. How it ended.
async fn lines(command: &mut Command, input: Stdio, first: Option<&str>, mut hear: impl FnMut(&str)) -> Result<Option<i32>> {
    let mut child = command.stdin(if first.is_some() { Stdio::piped() } else { input }).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn().context("running it")?;
    if let (Some(first), Some(mut stdin)) = (first, child.stdin.take()) {
        let _ = stdin.write_all(first.as_bytes()).await;
    }
    let mut out = BufReader::new(child.stdout.take().context("its output")?).lines();
    let mut err = BufReader::new(child.stderr.take().context("its output")?).lines();
    let (mut out_ended, mut err_ended) = (false, false);
    while !(out_ended && err_ended) {
        tokio::select! {
            line = out.next_line(), if !out_ended => match line { Ok(Some(line)) => hear(&line), _ => out_ended = true },
            line = err.next_line(), if !err_ended => match line { Ok(Some(line)) => hear(&line), _ => err_ended = true },
        }
    }
    Ok(child.wait().await.context("running it")?.code())
}

impl<'a> There<'a> {
    fn command(&self, line: &str) -> Command {
        match &self.ssh {
            Some(ssh) => {
                let mut command = ssh.command(false);
                command.arg(line);
                command
            }
            None => {
                let mut command = Command::new("sh");
                command.args(["-c", line]);
                command
            }
        }
    }

    /// Go to `server`: the script is there after this, and it's known how to be root.
    async fn go(server: &'a str, port: Option<u16>, page: &Page) -> Result<Self, Problem> {
        let failed = |e: anyhow::Error| Problem { what: "SSH couldn't be run on this computer.".into(), fix: "What it says is below.".into(), said: format!("{e:#}"), by_hand: true };
        let ssh = Ssh::asking(server, port, page.asker()).map_err(failed)?;
        let script = ssh.shared.path().join("install.sh");
        let input = std::fs::write(&script, terminal::SCRIPT).and_then(|()| std::fs::File::open(&script)).map_err(|e| failed(e.into()))?;
        let mut said = Vec::new();
        let look = format!("{} && uname -s && id -u && if sudo -n true 2>/dev/null; then echo free; else echo asks; fi", terminal::FOLDER);
        let ended = lines(ssh.command(false).arg(look), input.into(), None, |line| said.push(line.to_owned())).await;
        page.unask();
        let ended = ended.map_err(failed)?;
        let folder = said.iter().position(|l| terminal::is_folder(l));
        let (Some(0), Some(at)) = (ended, folder) else {
            return Err(if ended == Some(terminal::LOST) {
                no_way(&said.join("\n"), server)
            } else {
                Problem { what: format!("{server} answered something unexpected."), fix: "It has to be a Linux server with an ordinary shell.".into(), said: tail(&said.join("\n")), by_hand: true }
            });
        };
        ssh.made();
        page.keep_answers();
        let mut there = Self { folder: said[at].clone(), ssh: Some(ssh), root: Root::Is, runs: AtomicBool::new(false), _kept: None };
        // Before anybody is asked for one more password there.
        if let Some(system) = said.get(at + 1).filter(|s| *s != "Linux") {
            let system = if system == "Darwin" { "is a Mac" } else { "doesn't run Linux" };
            return Err(Problem { what: format!("{server} {system}."), fix: "Forkrail needs a server with Linux: Ubuntu 24.04 or Debian 12, or newer.".into(), said: String::new(), by_hand: false });
        }
        there.root = match (said.get(at + 2).map(String::as_str), said.get(at + 3).map(String::as_str)) {
            (Some("0"), _) => Root::Is,
            (_, Some("free")) => Root::Free,
            _ => Root::Password(there.password(server, page).await?),
        };
        Ok(there)
    }

    /// On this computer.
    async fn here() -> Result<Self, Problem> {
        let failed = |e: anyhow::Error| Problem { what: "The setup couldn't be started here.".into(), fix: "What went wrong is below.".into(), said: format!("{e:#}"), by_hand: true };
        let kept = terminal::private_folder().map_err(failed)?;
        std::fs::write(kept.path().join("install.sh"), terminal::SCRIPT).map_err(|e| failed(e.into()))?;
        let mut there = Self { ssh: None, folder: kept.path().display().to_string(), root: Root::Asks, runs: AtomicBool::new(false), _kept: Some(kept) };
        let mut said = Vec::new();
        let look = "id -u; if sudo -n true 2>/dev/null; then echo free; else echo asks; fi";
        lines(&mut there.command(look), Stdio::null(), None, |line| said.push(line.to_owned())).await.map_err(failed)?;
        there.root = match said.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["0", ..] => Root::Is,
            [_, "free"] => Root::Free,
            _ => Root::Asks,
        };
        Ok(there)
    }

    /// What `sudo` asks of who signed in, tried there.
    async fn password(&self, server: &str, page: &Page) -> Result<String, Problem> {
        let refused = |what: &str| Problem { what: what.to_owned(), fix: "Forkrail is set up as root. Sign in as root, or as a user who may use sudo.".into(), said: String::new(), by_hand: true };
        let mut asks = format!("sudo on {server} asks for that user's password:");
        for _ in 0..3 {
            let Some(password) = page.question(&asks).await else { return Err(refused("Without the password, sudo there doesn't work.")) };
            let mut said = String::new();
            let ended = lines(&mut self.command("sudo -S -p '' true"), Stdio::null(), Some(&format!("{password}\n")), |line| said.push_str(line)).await;
            if matches!(ended, Ok(Some(0))) {
                return Ok(password);
            }
            if said.contains("not in the sudoers") || said.contains("may not run sudo") || said.contains("not found") {
                return Err(refused(&format!("{server} can't become root.")));
            }
            asks = format!("That wasn't it. sudo on {server} asks for that user's password:");
        }
        Err(refused("sudo didn't take the password."))
    }

    /// Run the script there as root, with what it's told.
    async fn run(&self, o: &terminal::Options, page: &Page, hear: impl FnMut(&str)) -> Result<Option<i32>> {
        let told = |name: &str| if name == terminal::MARKS { Some("1".to_owned()) } else { std::env::var(name).ok() };
        let script = terminal::script(o, &self.folder, told);
        let (line, first) = match &self.root {
            Root::Is => (script, None),
            Root::Free => (format!("sudo -n {script}"), None),
            Root::Password(password) => (format!("sudo -S -p '' {script}"), Some(format!("{password}\n"))),
            Root::Asks => (format!("sudo -A -p {} {script}", word("Your password on this computer, for sudo:")), None),
        };
        let mut command = self.command(&line);
        if self.ssh.is_none() {
            page.asker().answers(&mut command);
        }
        self.runs.store(!o.check_only, Ordering::Relaxed);
        let ended = lines(&mut command, Stdio::null(), first.as_deref(), hear).await;
        page.unask();
        // Lost isn't ended: it may still be at work.
        self.runs.store(!o.check_only && !matches!(ended, Ok(code) if code != Some(terminal::LOST)), Ordering::Relaxed);
        ended
    }

}

/// However it ends (it's done, somebody wants another server, or stops this): the script goes from the
/// server with the connection.
impl Drop for There<'_> {
    fn drop(&mut self) {
        if let Some(ssh) = &self.ssh
            && !self.runs.load(Ordering::Relaxed)
        {
            ssh.last(&format!("rm -rf {}", word(&self.folder)));
        }
    }
}

pub struct Options {
    /// The domain apps get names under, if the page isn't told another.
    pub domain: Option<String>,
    /// A release's file, in place of the published one.
    pub release: Option<PathBuf>,
    /// A code from Forkrail Cloud, which the server is connected to afterwards.
    pub cloud: Option<String>,
}

/// The link stays good for 15 minutes; who still waits for a firewall to open by then makes another.
const WAITS: Duration = Duration::from_secs(20 * 60);

/// Show the server's side of the page until forkrail runs somewhere.
pub async fn on_page(page: &Page, o: Options) -> Result<()> {
    let mut commands = page.commands();
    let mut view = View::default();
    let mut next = None;
    loop {
        page.show(&view);
        let command = match next.take() {
            Some(command) => command,
            None => commands.recv().await.context("the page closed")?,
        };
        let page::Command::Connect { address, user, port, here } = command else { continue };
        view = View { here, server: address.trim().to_owned(), ..View::default() };
        let (server, port) = if here {
            (String::new(), None)
        } else {
            match target(&address, &user, &port) {
                Ok(target) => target,
                Err(what) => {
                    view.problem = Some(Problem { what, fix: String::new(), said: String::new(), by_hand: false });
                    continue;
                }
            }
        };
        view.busy = true;
        page.show(&view);
        page.forget_answers();
        let went = if here { There::here().await } else { There::go(&server, port, page).await };
        view.busy = false;
        let there = match went {
            Ok(there) => there,
            Err(problem) => {
                eprintln!("{}\n{}", problem.what, problem.said);
                view.problem = Some(problem);
                continue;
            }
        };
        if !here {
            view.server.clone_from(&server);
        }
        match at(page, &mut view, &there, &server, &mut commands, &o).await? {
            Some(command) => {
                view = View::default();
                next = Some(command).filter(|c| matches!(c, page::Command::Connect { .. }));
            }
            None => return Ok(()),
        }
    }
}

/// The checks there, and then the install. What the person wants instead, or None once it runs.
async fn at(page: &Page, view: &mut View, there: &There<'_>, server: &str, commands: &mut mpsc::UnboundedReceiver<page::Command>, o: &Options) -> Result<Option<page::Command>> {
    let mut run = terminal::Options { server: server.to_owned(), domain: None, check_only: true, release: o.release.clone(), for_move: false, cloud: o.cloud.clone() };
    loop {
        *view = View { stage: Stage::Checks, busy: true, here: view.here, server: std::mem::take(&mut view.server), ..View::default() };
        page.show(view);
        run.check_only = true;
        let ended = heard(page, view, there, &run).await?;
        view.busy = false;
        if ended != Some(0) && !view.failed() {
            view.problem = Some(stopped(&view.log, ended));
        }
        page.show(view);
        let domain = loop {
            match commands.recv().await.context("the page closed")? {
                page::Command::Check => break None,
                page::Command::Install { domain } if !view.busy && !view.failed() && view.problem.is_none() => break Some(domain),
                page::Command::Install { .. } => {}
                command => return Ok(Some(command)),
            }
        };
        let Some(domain) = domain else { continue };
        run.domain = Some(domain).filter(|d| !d.is_empty()).or_else(|| o.domain.clone());
        run.check_only = false;
        page.stay();
        if set_up(page, view, there, &run).await? {
            return Ok(None);
        }
        // Stopped: what's wrong is on the page, and so is the way to try again.
        loop {
            match commands.recv().await.context("the page closed")? {
                page::Command::Check => break,
                page::Command::Install { .. } => {}
                command => return Ok(Some(command)),
            }
        }
    }
}

/// Run the script, with every line on the page as it comes.
async fn heard(page: &Page, view: &mut View, there: &There<'_>, run: &terminal::Options) -> Result<Option<i32>> {
    there
        .run(run, page, |line| {
            if !line.starts_with("::") {
                eprintln!("{line}");
            }
            view.hear(line);
            page.show(view);
        })
        .await
}

fn stopped(log: &[String], ended: Option<i32>) -> Problem {
    let said = tail(&log.join("\n"));
    if ended == Some(terminal::LOST) {
        return Problem { what: "The connection to the server was lost.".into(), fix: "Try again in a minute: it carries on from what's there.".into(), said, by_hand: false };
    }
    // What the scripts end with when they know why.
    let why = log.iter().rev().filter_map(|l| l.strip_prefix("forkrail: ")).find(|why| !why.starts_with("setup stopped at"));
    let fix = match why {
        Some(why) => format!("{}{}. Once that's put right, try again: it carries on from what's there.", why[..1].to_uppercase(), why[1..].trim_end_matches('.')),
        None => "What it says is below. Once that's put right, try again: it carries on from what's there.".to_owned(),
    };
    Problem { what: "The setup stopped.".into(), fix, said, by_hand: false }
}

/// Install it, and look whether visitors get to it. Whether it runs.
async fn set_up(page: &Page, view: &mut View, there: &There<'_>, run: &terminal::Options) -> Result<bool> {
    let wanted = |id: &str| match id {
        "copy" => run.release.is_some() && there.ssh.is_some(),
        "download" => run.release.is_none(),
        "cloud" => run.cloud.is_some(),
        "reach" => there.ssh.is_some(),
        _ => true,
    };
    view.stage = Stage::Install;
    view.busy = true;
    view.log.clear();
    view.ready = None;
    view.steps = STEPS.iter().filter(|(id, ..)| wanted(id)).map(|&(id, title, about, est)| Step { id, title, about, est, state: "todo", started: None, secs: None }).collect();
    if let Some(release) = &run.release {
        let copied = match &there.ssh {
            Some(ssh) => {
                view.begin("copy");
                page.show(view);
                terminal::copy(ssh, release, &there.folder).await
            }
            None => std::fs::canonicalize(release).and_then(|release| terminal::link(&release, &PathBuf::from(&there.folder).join("release.tar.gz"))).map_err(Into::into),
        };
        if let Err(e) = copied {
            view.log.push(format!("{e:#}"));
            return Ok(not_set_up(page, view, Some(terminal::LOST)));
        }
    }
    // Its checks run once more, and are shown already.
    let checks = std::mem::take(&mut view.checks);
    let ended = heard(page, view, there, run).await?;
    if !view.failed() {
        view.checks = checks;
    }
    let link = view.ready.as_ref().map(|r| r.link.clone()).unwrap_or_default();
    if ended != Some(0) || link.is_empty() {
        return Ok(not_set_up(page, view, ended));
    }
    if there.ssh.is_some() {
        view.begin("reach");
        page.show(view);
        let address = link.trim_start_matches("https://").split([':', '/']).next().unwrap_or_default().to_owned();
        let until = Instant::now() + WAITS;
        let mut said = false;
        loop {
            let closed = terminal::closed(&address).await;
            let open = closed.is_empty();
            view.end(if open { "done" } else { "warn" });
            view.stage = Stage::Ready;
            view.busy = false;
            if let Some(ready) = &mut view.ready {
                ready.closed = closed;
            }
            page.show(view);
            if !open && !said {
                said = true;
                page.over();
                eprintln!("From this computer, {address} doesn't answer yet. If your provider has a firewall in front of the server, let in {}. The page notices when it's open; Ctrl+C ends this, and forkrail runs on.", view.ready.as_ref().map_or("", |r| r.open));
            }
            if open || Instant::now() > until {
                break;
            }
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
    }
    view.end("done");
    view.stage = Stage::Ready;
    view.busy = false;
    page.show(view);
    Ok(true)
}

fn not_set_up(page: &Page, view: &mut View, ended: Option<i32>) -> bool {
    view.end("fail");
    view.busy = false;
    view.problem = Some(stopped(&view.log, ended));
    page.show(view);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_read_from_what_people_type() {
        let at = |address: &str, user: &str, port: &str| target(address, user, port).map(|(s, p)| (s, p.unwrap_or(0)));
        for (typed, wants) in [
            (("203.0.113.7", "root", ""), ("root@203.0.113.7", 0)),
            ((" ssh root@203.0.113.7 ", "", ""), ("root@203.0.113.7", 0)),
            (("ssh://ada@example.com:2222/", "root", ""), ("ada@example.com", 2222)),
            (("example.com", "ada", "2222"), ("ada@example.com", 2222)),
            (("my-server", "", ""), ("my-server", 0)),
            (("2001:db8::1", "root", ""), ("root@2001:db8::1", 0)),
            (("[2001:db8::1]:2222", "root", ""), ("root@2001:db8::1", 2222)),
        ] {
            assert_eq!(at(typed.0, typed.1, typed.2), Ok((wants.0.to_owned(), wants.1)), "{typed:?}");
        }
        for typed in [("", "root", ""), ("-oProxyCommand=x", "", ""), ("a b", "root", ""), ("example.com", "root", "x"), ("example.com", "root", "0"), ("example.com", "ro;ot", "")] {
            assert!(at(typed.0, typed.1, typed.2).is_err(), "{typed:?}");
        }
    }

    #[test]
    fn a_setup_that_stops_says_why() {
        let log = |lines: &[&str]| lines.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>();
        let why = stopped(&log(&["Downloading forkrail (about 260 MB)...", "forkrail: couldn't download https://example.com/x", "forkrail: setup stopped at its line 12"]), Some(1));
        assert!(why.fix.starts_with("Couldn't download https://example.com/x. Once"), "{}", why.fix);
        assert!(stopped(&log(&["cp: no space left"]), Some(1)).fix.contains("is below"), "the page opens what it said then");
        assert!(stopped(&[], Some(terminal::LOST)).what.contains("lost"));
    }

    #[test]
    fn what_the_scripts_say_becomes_the_page() {
        let mut view = View { steps: STEPS.iter().map(|&(id, title, about, est)| Step { id, title, about, est, state: "todo", started: None, secs: None }).collect(), ..View::default() };
        for line in [
            "::here 0.5.0 apps.example.com",
            "[ok  ] Memory: 3819 MB",
            "[note] Disk: 7 GB free",
            "       Builds and old versions like 10 GB.",
            "::step download",
            "Downloading forkrail (about 260 MB)...",
            "::step files",
            "::dns apps.example.com A 203.0.113.7",
            "::link https://203.0.113.7:4747/sign-in#abc",
            "::home https://apps.example.com",
            "::link javascript:alert(1)",
        ] {
            view.hear(line);
        }
        assert_eq!(view.has, Some(Has { version: "0.5.0".into(), domain: Some("apps.example.com".into()) }));
        assert_eq!(view.checks.iter().map(|c| (c.verdict, c.fix.is_some())).collect::<Vec<_>>(), [("pass", false), ("warn", true)]);
        let states: Vec<_> = view.steps.iter().map(|s| s.state).collect();
        assert_eq!(states, ["todo", "done", "running", "todo", "todo", "todo", "todo"]);
        let ready = view.ready.clone().unwrap();
        assert_eq!((ready.link.as_str(), ready.home.as_deref(), ready.dns.len()), ("https://203.0.113.7:4747/sign-in#abc", Some("https://apps.example.com"), 1));
        assert!(!view.failed() && view.log.iter().all(|l| !l.starts_with("::")));
        view.hear("[FAIL] Memory: 480 MB");
        assert!(view.failed());
        // A server without a domain has a name for itself alone.
        view.hear("::here 0.5.0 forkrail.internal");
        assert_eq!(view.has.unwrap().domain, None);
    }

    #[test]
    fn a_way_that_fails_says_what_to_do() {
        for (said, wants, by_hand) in [
            ("ssh: connect to host 203.0.113.7 port 22: Operation timed out", "Nothing answers", true),
            ("ssh: connect to host 203.0.113.7 port 22: Connection refused", "doesn't take SSH", true),
            ("ssh: Could not resolve hostname a.example: Name or service not known", "no server by the name", false),
            ("root@203.0.113.7: Permission denied (publickey).", "didn't let you in", true),
            ("No ED25519 host key is known for a and you have requested strict checking.\nHost key verification failed.", "isn't your server", false),
        ] {
            let problem = no_way(said, "root@203.0.113.7");
            assert!(problem.what.contains(wants) && problem.by_hand == by_hand, "{said}: {problem:?}");
        }
        assert!(no_way("a: Permission denied (publickey).", "a").fix.contains("only an SSH key"));
        assert!(no_way("a: Permission denied (publickey,password).", "a").fix.contains("password"));
    }
}
