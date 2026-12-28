//! What the terminal shows while a deployment builds in the install's builder, as Vercel's CLI
//! shows one: a line for each step of the build (`buildlog::PREPARING` and the rest) with how long
//! it took, a spinner on the one running now, and the deployment's addresses once it's ready.
//!
//! The project's own output (the install, the framework's build) and forkrail's notes stay in the
//! build log, which the dashboard and `forkrail inspect ID --logs` show. Only a failed step's last
//! lines are printed here, before the error, so the reason is in the terminal too. `--logs` prints
//! every line here as it's written instead, as a deploy always did before.
//!
//! All of it goes to stderr. Stdout gets only the deployment's URLs (`print_urls`), for scripts.

use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::buildlog::{self, Stream};
use crate::state::Target;

/// How many of a failed step's last lines are printed with its error.
pub const TAIL_LINES: usize = 30;
/// How often the spinner turns.
const SPIN_EVERY: Duration = Duration::from_millis(80);
#[cfg(not(windows))]
const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Older Windows consoles' fonts have no braille.
#[cfg(windows)]
const FRAMES: &[&str] = &["|", "/", "-", "\\"];

/// A deployment's progress in this terminal, from its upload to its addresses.
pub struct Progress {
    shared: Arc<Shared>,
    ticker: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    /// Every line of the build log is printed as it comes (`--logs`).
    logs: bool,
    /// A terminal: what's running now is one line, redrawn in place.
    live: bool,
    stop: AtomicBool,
    state: Mutex<State>,
}

struct State {
    out: Box<dyn Write + Send>,
    began: Instant,
    /// What's running now, shown with the spinner.
    doing: Option<Doing>,
    /// The step the build is in.
    step: Option<Step>,
    /// The current step's last lines, for when it fails.
    tail: VecDeque<(Stream, String)>,
    /// How wide the spinner's line is on screen; 0 when there's none.
    drawn: usize,
    frame: usize,
    /// The build stands in line on a server (`queued`).
    queued: bool,
}

struct Doing {
    label: String,
    since: Instant,
}

struct Step {
    name: String,
    /// When it began by the log's clock (Unix milliseconds), if the line said.
    at: Option<u64>,
    /// When it was seen here.
    seen: Instant,
}

/// What's said until the build's first step.
const WAITING: &str = "Waiting for the builder";
/// More than `TAIL_LINES`: the tail leaves some of a step's lines out (`show_tail`).
const TAIL_KEEP: usize = TAIL_LINES * 4;

impl Progress {
    /// On this process's stderr: `logs` prints every line of the build log.
    pub fn new(logs: bool) -> Self {
        let live = std::io::stderr().is_terminal() && std::env::var("TERM").map_or(true, |t| t != "dumb");
        Self::with(Box::new(std::io::stderr()), logs, live, live)
    }

    /// Nowhere: for a deploy a coding agent started (agent.rs), which reports how it went itself,
    /// and whose stdout and stderr may be its own channel (`forkrail mcp`).
    pub fn silent() -> Self {
        Self::with(Box::new(std::io::sink()), false, false, false)
    }

    /// Each line on stderr as it comes, plain, never redrawn: for `--json`, where stdout is the
    /// answer and stderr is read by a program, not a person.
    pub fn plain(logs: bool) -> Self {
        Self::with(Box::new(std::io::stderr()), logs, false, false)
    }

    /// On `out`; `spin` turns the spinner on a thread of its own.
    fn with(out: Box<dyn Write + Send>, logs: bool, live: bool, spin: bool) -> Self {
        let state = State { out, began: Instant::now(), doing: None, step: None, tail: VecDeque::new(), drawn: 0, frame: 0, queued: false };
        let shared = Arc::new(Shared { logs, live, stop: AtomicBool::new(false), state: Mutex::new(state) });
        let ticker = spin.then(|| {
            let shared = shared.clone();
            std::thread::spawn(move || {
                while !shared.stop.load(Ordering::Relaxed) {
                    std::thread::sleep(SPIN_EVERY);
                    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.doing.is_some() && !shared.stop.load(Ordering::Relaxed) {
                        state.draw();
                    }
                }
            })
        });
        Progress { shared, ticker }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether every line of the log is printed (`--logs`).
    pub fn logs(&self) -> bool {
        self.shared.logs
    }

    /// A line of its own.
    pub fn say(&self, text: &str) {
        self.state().print(text);
    }

    /// A note that only matters with the whole log shown (`--logs`).
    pub fn note(&self, text: &str) {
        if self.shared.logs {
            self.say(text);
        }
    }

    /// Something that takes a while begins: on a terminal it spins until `done`.
    pub fn begin(&self, label: &str) {
        let mut state = self.state();
        state.doing = Some(Doing { label: label.to_owned(), since: Instant::now() });
        if self.shared.live {
            state.draw();
        }
    }

    /// What's running is called something else now; its time goes on.
    pub fn relabel(&self, label: &str) {
        if let Some(doing) = self.state().doing.as_mut() {
            doing.label = label.to_owned();
        }
    }

    /// What `begin` began is done: `✓  text [how long it took]`.
    pub fn done(&self, text: &str) {
        let mut state = self.state();
        let took = state.doing.take().map(|d| format!(" [{}]", short(d.since.elapsed()))).unwrap_or_default();
        state.print(&format!("✓  {text}{took}"));
    }

    /// The deployment is building: where to watch it, then a spinner until its first step.
    pub fn building(&self, id: &str, page: Option<&str>) {
        match page {
            Some(page) => self.say(&format!("   Inspect: {page}")),
            None => self.say(&format!("   Deployment {id}")),
        }
        self.begin(WAITING);
    }

    /// Whether the build stands in line on a server that has others to do first: said once, and
    /// how long it has waited until it's let in.
    pub fn queued(&self, queued: bool) {
        let mut state = self.state();
        if state.queued == queued || queued && state.step.is_some() {
            return;
        }
        state.queued = queued;
        if queued {
            state.print("   The server has other builds to do first: this one starts as soon as there's room");
        }
        if state.step.is_none() {
            state.doing = Some(Doing { label: if queued { "Waiting for its turn" } else { WAITING }.to_owned(), since: Instant::now() });
        }
    }

    /// One line of the build log, written at `at` (Unix milliseconds) if the line says.
    pub fn line(&self, stream: Stream, text: &str, at: Option<u64>) {
        // Its code is anyone's who can push: never its control characters, and no colors.
        let text = buildlog::plain(text);
        let mut state = self.state();
        if self.shared.logs {
            // The lines say what's running.
            state.doing = None;
            state.print(&buildlog::as_printed(stream, &text));
            return;
        }
        match stream {
            // A step already begun isn't begun again.
            Stream::Step if state.step.as_ref().is_some_and(|s| s.name == text) => {}
            Stream::Step => {
                state.close_step("✓", at);
                state.step = Some(Step { name: text.to_string(), at, seen: Instant::now() });
                state.doing = Some(Doing { label: text.to_string(), since: Instant::now() });
                state.tail.clear();
            }
            // A build sent again on the large builder takes twice as long: the terminal says why.
            Stream::Forkrail if text == crate::remote::AGAIN => state.print(&format!("!  {text}")),
            // And one that waits for a compiler to be fetched.
            _ if text.starts_with("Fetching ") && text.ends_with(crate::remote::FIRST_FETCH) => state.print(&format!("   {text}")),
            _ => {
                state.tail.push_back((stream, text.into_owned()));
                if state.tail.len() > TAIL_KEEP {
                    state.tail.pop_front();
                }
            }
        }
    }

    /// The build ended at `at` (Unix milliseconds) if the record says: its last step is closed,
    /// with ✓ if `ok`, ✗ if it failed or was canceled.
    pub fn ended(&self, ok: bool, at: Option<u64>) {
        let mut state = self.state();
        if !self.shared.logs {
            state.close_step(if ok { "✓" } else { "✗" }, at);
        }
        state.doing = None;
        state.clear();
    }

    /// The last lines of the step that failed, which usually say why, between blank lines. With
    /// `--logs` they were all printed already.
    pub fn show_tail(&self) {
        if self.shared.logs {
            return;
        }
        let mut state = self.state();
        let lines = tail(&state.tail);
        if lines.is_empty() {
            return;
        }
        state.print("");
        for line in lines {
            state.print(&line);
        }
        state.print("");
    }

    /// Where the whole log is, for an error's last line: the deployment's page, or the command that
    /// prints it. Nothing with `--logs`, which printed it.
    pub fn whole_log(&self, id: &str, page: Option<&str>) -> String {
        match (self.shared.logs, page) {
            (true, _) => String::new(),
            (false, Some(page)) => format!("\nthe whole build log: {page}, or `forkrail inspect {id} --logs`"),
            (false, None) => format!("\nthe whole build log: `forkrail inspect {id} --logs`"),
        }
    }

    /// The deployment is ready at `urls` (its own first, as its record lists its hosts): the one
    /// people visit, with how long the whole deploy took, then the others.
    pub fn ready(&self, project: &str, target: Option<Target>, urls: &[String]) {
        let mut state = self.state();
        state.doing = None;
        let took = short(state.began.elapsed());
        let named = name_urls(project, target, urls);
        let Some(((what, first), rest)) = named.split_first() else {
            state.print(&format!("✓  Ready [{took}]"));
            return;
        };
        state.print(&format!("✓  {what}: {first} [{took}]"));
        for (what, url) in rest {
            state.print(&format!("   {what}: {url}"));
        }
    }

    /// Ctrl-C: the terminal stops watching, the build goes on.
    pub fn left(&self, id: &str) {
        let mut state = self.state();
        state.doing = None;
        state.print(&format!("\nStopped watching: deployment {id} goes on building (`forkrail cancel {id}` stops it)"));
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
        self.state().clear();
    }
}

impl State {
    /// Take the spinner's line off the screen.
    fn clear(&mut self) {
        if self.drawn > 0 {
            let _ = write!(self.out, "\r{}\r", " ".repeat(self.drawn));
            let _ = self.out.flush();
            self.drawn = 0;
        }
    }

    /// A line above the spinner's, which the next turn draws again.
    fn print(&mut self, text: &str) {
        self.clear();
        let _ = writeln!(self.out, "{text}");
        let _ = self.out.flush();
    }

    /// The spinner's line, in place of the last one.
    fn draw(&mut self) {
        let Some(doing) = &self.doing else { return self.clear() };
        let frame = FRAMES[self.frame % FRAMES.len()];
        self.frame += 1;
        let text = format!("{frame}  {} [{}]", doing.label, whole(doing.since.elapsed()));
        let width = text.chars().count();
        let _ = write!(self.out, "\r{text}{}", " ".repeat(self.drawn.saturating_sub(width)));
        let _ = self.out.flush();
        self.drawn = width;
    }

    /// The step the build was in ended at `at`: `mark  name [how long]`, by the log's clock when
    /// both ends have a time, else by this one's.
    fn close_step(&mut self, mark: &str, at: Option<u64>) {
        let Some(step) = self.step.take() else { return };
        let took = match (step.at, at) {
            (Some(from), Some(to)) if to >= from => Duration::from_millis(to - from),
            _ => step.seen.elapsed(),
        };
        self.doing = None;
        self.print(&format!("{mark}  {} [{}]", step.name, short(took)));
    }
}

/// A failed step's lines worth showing: its last `TAIL_LINES`, less forkrail's own `Error:` line
/// (the error that follows says it), with one blank line at most in a row and none at either end.
fn tail(lines: &VecDeque<(Stream, String)>) -> Vec<String> {
    let blank = |l: &str| l.trim().is_empty();
    let mut kept: Vec<&str> = Vec::new();
    for (stream, text) in lines {
        if (*stream == Stream::Forkrail && text.starts_with("Error: ")) || (blank(text) && kept.last().is_none_or(|l| blank(l))) {
            continue;
        }
        kept.push(text);
    }
    while kept.last().is_some_and(|l| blank(l)) {
        kept.pop();
    }
    kept[kept.len().saturating_sub(TAIL_LINES)..].iter().map(|l| (*l).to_owned()).collect()
}

/// The host in a deployment's URL.
fn host_of(url: &str) -> &str {
    url.split_once("://").map_or(url, |(_, rest)| rest).split('/').next().unwrap_or("")
}

/// Whether a production deployment with `urls`, as its record lists its hosts, went live as it was
/// published: production's domain is among them. It isn't with `--skip-domain`, "Auto-assign custom
/// domains" off, or the dashboard's while forkrail was upgraded (install/upgrade.rs `dashboard_taken`).
pub fn went_live(project: &str, urls: &[String]) -> bool {
    urls.iter().skip(1).any(|url| is_productions(project, url))
}

/// Whether `url` is where production is: `<project>.<base>`, or on a server without a domain one
/// of the ports for it.
fn is_productions(project: &str, url: &str) -> bool {
    let host = host_of(url);
    match port_of(host) {
        Some(port) => forkrail_common::ports::is_productions(port),
        None => host.strip_prefix(project).is_some_and(|rest| rest.starts_with('.')),
    }
}

/// The port of a server's address, where that's how its apps are told apart.
fn port_of(host: &str) -> Option<u16> {
    let (address, port) = host.rsplit_once(':')?;
    address.parse::<std::net::IpAddr>().ok()?;
    port.parse().ok()
}

/// A deployment's URLs as the terminal names them, the one people visit first: production's own
/// domain for a production deployment that has it, else the deployment's own address, which is only
/// "Ready" for a production one that didn't go live. A host is told by its name: `<project>.<base>`
/// is production's, `<project>-git-<branch>.<base>` a branch's, and the first is the deployment's own
/// (`deploy::hosts_for`).
fn name_urls(project: &str, target: Option<Target>, urls: &[String]) -> Vec<(&'static str, String)> {
    let branch = format!("{project}{}", crate::deploy::BRANCH_INFIX);
    let mut named: Vec<(&'static str, String)> = urls
        .iter()
        .enumerate()
        .map(|(i, url)| {
            let host = host_of(url);
            let what = if i > 0 && is_productions(project, url) {
                "Production"
            } else if i > 0 && (host.starts_with(&branch) || port_of(host).is_some()) {
                "Branch"
            } else {
                match target {
                    Some(Target::Preview) => "Preview",
                    Some(Target::Production) | None => "Ready",
                }
            };
            (what, url.clone())
        })
        .collect();
    // Production's domain first, then this deployment's own address.
    if let Some(i) = named.iter().skip(1).position(|(what, _)| *what == "Production") {
        let domain = named.remove(i + 1);
        named[0].0 = "Deployment";
        named.insert(0, domain);
    }
    named
}

/// The deployment's URLs on stdout, one a line, for a script that reads them. A terminal that
/// shows both stdout and stderr has them from `ready` already.
pub fn print_urls(urls: &[String]) {
    if std::io::stdout().is_terminal() && std::io::stderr().is_terminal() {
        return;
    }
    for url in urls {
        println!("{url}");
    }
}

/// A time as the spinner counts it: `12s`, `1m 5s`.
fn whole(took: Duration) -> String {
    let secs = took.as_secs();
    if secs < 60 { format!("{secs}s") } else { format!("{}m {}s", secs / 60, secs % 60) }
}

/// A time as a finished step shows it: `0.8s`, `24s`, `1m 43s`, `2m`.
fn short(took: Duration) -> String {
    let ms = took.as_millis();
    match ms {
        0..10_000 => format!("{:.1}s", ms as f64 / 1000.0),
        10_000..60_000 => format!("{}s", ms / 1000),
        _ => match (ms / 1000) % 60 {
            0 => format!("{}m", ms / 60_000),
            secs => format!("{}m {secs}s", ms / 60_000),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a progress printed, kept to read back.
    #[derive(Clone, Default)]
    struct Screen(Arc<Mutex<Vec<u8>>>);

    impl Write for Screen {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Screen {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    fn progress(logs: bool) -> (Progress, Screen) {
        let screen = Screen::default();
        (Progress::with(Box::new(screen.clone()), logs, false, false), screen)
    }

    /// A build's log, as the builder and publishing write it: steps, forkrail's notes, the project's
    /// output; `at` seconds from the start.
    fn build(p: &Progress, fail_at_building: bool) {
        let t0 = 1_764_000_000_000u64;
        let line = |stream, text: &str, at: f64| p.line(stream, text, Some(t0 + (at * 1000.0) as u64));
        line(Stream::Step, buildlog::PREPARING, 0.0);
        line(Stream::Forkrail, "source: 14.2 MB, read in 0.4 s", 0.4);
        line(Stream::Forkrail, "build cache: restored 312 MB in 3.1 s", 1.2);
        line(Stream::Step, buildlog::INSTALLING, 1.2);
        line(Stream::Stdout, "added 1203 packages in 21s", 23.0);
        line(Stream::Stderr, "npm warn deprecated inflight@1.0.6: This module is not supported", 23.1);
        line(Stream::Step, buildlog::BUILDING, 24.5);
        line(Stream::Stdout, "> next build", 24.6);
        if fail_at_building {
            line(Stream::Stdout, "", 30.0);
            line(Stream::Stdout, "Failed to compile.", 30.1);
            line(Stream::Stdout, "./app/page.tsx:12:5", 30.1);
            line(Stream::Stdout, "Type error: Property 'user' does not exist on type 'Session'.", 30.1);
            line(Stream::Stdout, "", 30.2);
            line(Stream::Forkrail, "Error: `npm run build` failed (exit status: 1)", 30.3);
            return;
        }
        line(Stream::Stdout, "✓ Compiled successfully", 70.0);
        line(Stream::Step, buildlog::PACKAGING, 82.5);
        line(Stream::Forkrail, "functions: 14 routes in one function", 85.0);
        line(Stream::Step, buildlog::PUBLISHING, 90.9);
        line(Stream::Forkrail, "published in us-east-1", 99.0);
    }

    #[test]
    fn a_build_shows_its_steps_and_their_times_not_its_output() {
        let (p, screen) = progress(false);
        build(&p, false);
        p.ended(true, Some(1_764_000_000_000 + 103_400));
        let urls = ["https://shop-ab12cd34.example.com".to_owned(), "https://shop.example.com".to_owned()];
        p.ready("shop", Some(Target::Production), &urls);
        let text = screen.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[..5],
            ["✓  Preparing [1.2s]", "✓  Installing dependencies [23s]", "✓  Building [58s]", "✓  Packaging [8.4s]", "✓  Publishing [12s]"],
            "{text}"
        );
        assert!(lines[5].starts_with("✓  Production: https://shop.example.com ["), "{text}");
        assert_eq!(lines[6], "   Deployment: https://shop-ab12cd34.example.com", "{text}");
        assert_eq!(lines.len(), 7, "{text}");
        for hidden in ["npm warn", "next build", "build cache", "functions:", "published in"] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
    }

    #[test]
    fn a_failed_step_shows_its_last_lines() {
        let (p, screen) = progress(false);
        build(&p, true);
        p.ended(false, Some(1_764_000_000_000 + 31_000));
        p.show_tail();
        let text = screen.text();
        assert!(text.contains("✓  Installing dependencies [23s]\n✗  Building [6.5s]\n\n> next build\n\nFailed to compile.\n"), "{text}");
        assert!(text.ends_with("Type error: Property 'user' does not exist on type 'Session'.\n\n"), "{text}");
        assert!(!text.contains("npm warn") && !text.contains("Error: `npm run build`"), "{text}");
        assert!(p.whole_log("ab12cd34", Some("https://dash.example.com/projects/shop/deployments/ab12cd34")).contains("https://dash.example.com/projects/shop/deployments/ab12cd34"));
    }

    #[test]
    fn a_long_failure_shows_its_end() {
        let mut lines: VecDeque<(Stream, String)> = (1..=100).map(|i| (Stream::Stderr, format!("line {i}"))).collect();
        lines.push_back((Stream::Forkrail, "Error: it failed".into()));
        let shown = tail(&lines);
        assert_eq!(shown.len(), TAIL_LINES);
        assert_eq!(shown.first().map(String::as_str), Some("line 71"));
        assert_eq!(shown.last().map(String::as_str), Some("line 100"));
        assert!(tail(&VecDeque::from([(Stream::Stdout, " ".to_owned())])).is_empty());
        let spaced: VecDeque<(Stream, String)> = ["", "a", "", "", " ", "b", "", ""].into_iter().map(|t| (Stream::Stdout, t.to_owned())).collect();
        assert_eq!(tail(&spaced), ["a", "", "b"]);
    }

    #[test]
    fn with_logs_every_line_is_printed_as_before() {
        let (p, screen) = progress(true);
        build(&p, true);
        p.ended(false, None);
        p.show_tail();
        let text = screen.text();
        assert!(text.starts_with("==> preparing\n==> source: 14.2 MB, read in 0.4 s\n"), "{text}");
        assert!(text.contains("\nnpm warn deprecated inflight@1.0.6: This module is not supported\n"), "{text}");
        assert!(text.ends_with("==> Error: `npm run build` failed (exit status: 1)\n"), "{text}");
        assert!(!text.contains('✓') && !text.contains('✗'), "{text}");
        assert_eq!(p.whole_log("ab12cd34", None), "");
    }

    #[test]
    fn a_line_from_the_builder_prints_without_its_control_characters() {
        let (p, screen) = progress(true);
        p.line(Stream::Stdout, "\x1b]52;c;ZWNobyBoaQ==\x07ok", None);
        p.line(Stream::Stderr, "\x1b[31mError:\x1b[0m Module not found", None);
        assert_eq!(screen.text(), "\\x1b]52;c;ZWNobyBoaQ==\\x07ok\nError: Module not found\n");
    }

    #[test]
    fn urls_are_named_by_their_hosts() {
        let own = "https://shop-ab12cd34.example.com".to_owned();
        let live = "https://shop.example.com".to_owned();
        let branch = "https://shop-git-feature-logs.example.com".to_owned();
        assert_eq!(name_urls("shop", Some(Target::Production), &[own.clone(), live.clone()]), [("Production", live.clone()), ("Deployment", own.clone())]);
        // --skip-domain: production's domain stays where it was.
        assert_eq!(name_urls("shop", Some(Target::Production), std::slice::from_ref(&own)), [("Ready", own.clone())]);
        assert_eq!(name_urls("shop", Some(Target::Preview), &[own.clone(), branch.clone()]), [("Preview", own.clone()), ("Branch", branch)]);
        assert!(went_live("shop", &[own.clone(), live]) && !went_live("shop", std::slice::from_ref(&own)));
        // On a server without a domain, the port says it.
        let at = |port: u16| format!("https://203.0.113.7:{port}");
        assert!(went_live("shop", &[at(20_000), at(5001)]) && !went_live("shop", &[at(20_000), at(20_001)]) && !went_live("shop", &[at(20_000)]));
        assert_eq!(name_urls("shop", Some(Target::Production), &[at(20_000), at(5001)])[0], ("Production", at(5001)));
        assert_eq!(name_urls("shop", Some(Target::Preview), &[at(20_000), at(20_001)])[1].0, "Branch");
        assert_eq!(name_urls("shop", None, std::slice::from_ref(&own)), [("Ready", own)]);
        // A project whose name starts another's isn't taken for it.
        let other = "https://shop-api-ffff0000.example.com".to_owned();
        assert_eq!(name_urls("shop-api", Some(Target::Preview), std::slice::from_ref(&other)), [("Preview", other)]);
    }

    #[test]
    fn the_spinner_redraws_one_line() {
        let screen = Screen::default();
        let p = Progress::with(Box::new(screen.clone()), false, true, false);
        p.begin("Uploading");
        p.relabel("Uploading 812 files (14.2 MB)");
        p.state().draw();
        p.done("Uploaded 812 files (14.2 MB)");
        let text = screen.text();
        assert!(text.starts_with(&format!("\r{}  Uploading [0s]\r{}  Uploading 812 files (14.2 MB) [0s]\r", FRAMES[0], FRAMES[1])), "{text:?}");
        assert!(text.contains("\r✓  Uploaded 812 files (14.2 MB) [") && text.ends_with("s]\n"), "{text:?}");
        drop(p);
        assert!(!screen.text().ends_with(' '), "nothing left drawn");
    }

    #[test]
    fn a_build_that_stands_in_line_says_so_once() {
        let screen = Screen::default();
        let p = Progress::with(Box::new(screen.clone()), false, false, false);
        p.building("1a2b3c4d", None);
        for queued in [false, true, true, false, false] {
            p.queued(queued);
        }
        assert_eq!(p.state().doing.as_ref().unwrap().label, WAITING);
        p.line(Stream::Step, "Preparing", None);
        p.queued(true);
        assert_eq!(p.state().doing.as_ref().unwrap().label, "Preparing");
        assert_eq!(screen.text().matches("other builds to do first").count(), 1, "{:?}", screen.text());
    }

    #[test]
    fn times_read_as_vercel_writes_them() {
        assert_eq!(short(Duration::from_millis(840)), "0.8s");
        assert_eq!(short(Duration::from_millis(24_400)), "24s");
        assert_eq!(short(Duration::from_millis(103_400)), "1m 43s");
        assert_eq!(short(Duration::from_secs(120)), "2m");
        assert_eq!(whole(Duration::from_millis(65_900)), "1m 5s");
    }
}
