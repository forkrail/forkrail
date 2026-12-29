//! `forkrail server doctor`, as root on a server of one's own: what a person would look at when
//! something seems wrong, or before it does, each with what to do about it. It reads and tries, and
//! changes nothing. The dashboard's Usage page asks for the same through the helper.

use std::net::IpAddr;
use std::ops::RangeInclusive;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};
use forkrail_common::boxes::{self, DiskUse, Fills, HOST_ADDRESS, Job, POSTGRES_DATA, RUNTIME_API_PORT};
use forkrail_common::domains::{CertState, CertStatus, STATUS_FILE};
use forkrail_common::drains::is_public;
use forkrail_common::install::CERTS_PREFIX;
use forkrail_common::ports;
use forkrail_common::routes::Routes;
use serde::Serialize;
use serde_json::json;
use tokio::process::Command;

use crate::deploy::Ctx;
use crate::install::upgrade::{self, ReleaseSource, newer};
use crate::server_care::{BEFORE_RESTORE, DATA};
use crate::state::{ROUTES_KEY, now_secs};

/// No one program that's asked something here may keep the rest waiting.
const LONGEST: Duration = Duration::from_secs(20);
/// What a build needs free, and what an app may still write meanwhile (the helper's `scratch.rs`).
const FOR_A_BUILD_MB: u64 = 4096;
/// A backup is due every night: older than this, one was missed and the next as well.
const BACKUP_SECS: u64 = 50 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    /// Works, and could be better.
    Note,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    pub level: Level,
    pub name: &'static str,
    pub said: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub todo: Option<String>,
}

fn ok(name: &'static str, said: impl Into<String>) -> Found {
    Found { level: Level::Ok, name, said: said.into(), todo: None }
}

fn note(name: &'static str, said: impl Into<String>, todo: impl Into<String>) -> Found {
    Found { level: Level::Note, name, said: said.into(), todo: Some(todo.into()) }
}

fn fail(name: &'static str, said: impl Into<String>, todo: impl Into<String>) -> Found {
    Found { level: Level::Fail, name, said: said.into(), todo: Some(todo.into()) }
}

/// Look at everything and print it: as lines for a person, or with `report` as JSON.
pub async fn doctor(ctx: Option<&Ctx>, report: bool) -> Result<()> {
    let found = look(ctx).await;
    let failed = found.iter().filter(|f| f.level == Level::Fail).count();
    if report {
        println!("{}", json!({"at": now_secs(), "version": crate::install::download::version(), "found": found}));
        return Ok(());
    }
    for f in &found {
        println!("{} {}: {}", ["[ok  ]", "[note]", "[FAIL]"][f.level as usize], f.name, f.said);
        for line in f.todo.iter().flat_map(|t| t.lines()) {
            println!("       {line}");
        }
    }
    match failed {
        0 => Ok(()),
        1 => bail!("one thing is wrong: it's marked FAIL"),
        n => bail!("{n} things are wrong: they're marked FAIL"),
    }
}

async fn look(ctx: Option<&Ctx>) -> Vec<Found> {
    #[cfg(unix)]
    if let Some(to) = crate::server_move::moved_to() {
        return vec![note("Forkrail", format!("this server's apps have moved to {to}, and visitors who still come here are passed on"), "Delete this server once DNS points there. `forkrail server move --undo` starts its apps here again.")];
    }
    // The dashboard starts if it was asleep, and its box is what the network is tried from.
    let (parts, dashboard) = tokio::join!(parts(), dashboard());
    let (network, firewall, taken, certificates, github, backups, postgres, release, system) =
        tokio::join!(network(), firewall(ctx), taken_ports(ctx), certificates(ctx), github(ctx), backups(ctx), postgres(), release(ctx), system());
    let mut found = parts;
    found.push(dashboard);
    found.extend(memory(&read("/proc/meminfo"), ended_for_memory().await));
    found.push(processor(&read("/proc/loadavg"), std::thread::available_parallelism().map_or(1, usize::from)));
    found.extend(disk().await);
    found.extend(network);
    found.extend(firewall);
    found.extend(taken);
    found.extend(certificates);
    found.extend(github);
    found.extend(backups);
    found.extend(postgres);
    found.extend(release);
    found.extend(system);
    found
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// What `program` says, if it's there, ends in time and doesn't fail.
async fn said(program: &str, args: &[&str]) -> Option<String> {
    let run = Command::new(program).args(args).env("LC_ALL", "C").stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(LONGEST, run).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Forkrail's own services: whether they run, and for how long without a break.
async fn parts() -> Vec<Found> {
    let shown = said("systemctl", &["show", "forkrail-helper.service", "forkrail-server.service", "forkrail-router.service", "-p", "Id,ActiveState,NRestarts"]).await;
    let Some(shown) = shown else {
        return vec![fail("Forkrail", "systemd doesn't answer", "Look at `systemctl status`.")];
    };
    services(&shown)
}

fn services(shown: &str) -> Vec<Found> {
    let mut found = Vec::new();
    let mut again = Vec::new();
    for unit in shown.split("\n\n") {
        let value = |name: &str| unit.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix('=')).unwrap_or_default();
        let name = value("Id");
        match (value("ActiveState"), value("NRestarts").parse::<u32>().unwrap_or(0)) {
            ("active", 0) => {}
            ("active", n) => again.push(format!("{name} {n} times")),
            (state, _) => found.push(fail("Forkrail", format!("{name} doesn't run ({state})"), format!("Its last words: journalctl -u {name} -n 50"))),
        }
    }
    if found.is_empty() {
        found.push(match again.is_empty() {
            true => ok("Forkrail", "its three services run"),
            // systemd starts them again within a second, and visitors wait for it.
            false => note("Forkrail", format!("runs, and was started again after a stop: {}", again.join(", ")), "Why: journalctl -u forkrail-server -u forkrail-router -u forkrail-helper -p warning"),
        });
    }
    found
}

async fn dashboard() -> Found {
    let address = format!("https://127.0.0.1:{}/", ports::DASHBOARD);
    // Its certificate has the name visitors use.
    match said("curl", &["-ks", "-o", "/dev/null", "-m", "18", "-w", "%{http_code}", &address]).await.and_then(|code| code.parse::<u16>().ok()) {
        Some(200..=499) => ok("Dashboard", "answers"),
        Some(code) => fail("Dashboard", format!("answers with an error ({code})"), "Put it there again: forkrail upgrade, or run the installer once more. Its logs: forkrail logs forkrail-web"),
        None => fail("Dashboard", "doesn't answer", "Look at `journalctl -u forkrail-router -n 50`."),
    }
}

/// How often the kernel ended an app or a build in the last day because there was no memory for it.
async fn ended_for_memory() -> Ended {
    said("journalctl", &["-k", "-q", "--since", "-24h", "-o", "cat", "-g", "^oom-kill:"]).await.map_or_else(Ended::default, |lines| ended(&lines))
}

/// For its own limit, and because all of them together had used what there is.
#[derive(Debug, Default, PartialEq)]
struct Ended {
    own: usize,
    all: usize,
}

/// The kernel's lines for it, one each time: `oom-kill:constraint=CONSTRAINT_MEMCG,…,
/// oom_memcg=/forkrail.slice/….service,task_memcg=…`. What had reached its limit is `oom_memcg`, with
/// `global_oom` in its place when it was the server.
fn ended(lines: &str) -> Ended {
    let own = |line: &str| line.split(',').any(|f| f.strip_prefix("oom_memcg=").is_some_and(|group| group.contains(".service") || group.contains(".scope")));
    let all = lines.lines().filter(|l| l.starts_with("oom-kill:")).count();
    let own = lines.lines().filter(|l| own(l)).count();
    Ended { own, all: all - own }
}

fn memory(meminfo: &str, ended: Ended) -> Vec<Found> {
    let mb = |name: &str| meminfo.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()).map(|kb| kb / 1024);
    let (Some(total), Some(free)) = (mb("MemTotal"), mb("MemAvailable")) else { return Vec::new() };
    let (swap, swap_free) = (mb("SwapTotal").unwrap_or(0), mb("SwapFree").unwrap_or(0));
    let what = format!("{free} of {total} MB is free");
    let more = "The apps need more than there is: give the server more memory, or lower what they may use in their settings.";
    let mut found = vec![match () {
        () if free * 100 < total * 7 => fail("Memory", what, more),
        () if swap == 0 => note("Memory", format!("{what}, and there's no swap"), "Apps that sleep can't leave the memory without it. The installer makes some: run it again."),
        () if swap_free * 4 < swap => note("Memory", format!("{what}; of the swap where sleeping apps are, {swap_free} of {swap} MB"), "Those unused longest are ended to make room, and start anew with their next visitor."),
        () => ok("Memory", what),
    }];
    let times = |n: usize| if n == 1 { "once".to_owned() } else { format!("{n} times") };
    if ended.own > 0 {
        found.push(note("Memory", format!("{} in the last day an app or a build was ended because it used more than it may", times(ended.own)), "Which: journalctl -k -g 'oom-kill:'. An app's limit is in its project's settings."));
    }
    if ended.all > 0 {
        found.push(note("Memory", format!("{} in the last day the server had none left, and the app that used the most was ended", times(ended.all)), more));
    }
    found
}

fn processor(loadavg: &str, processors: usize) -> Found {
    let load = loadavg.split_whitespace().nth(2).and_then(|l| l.parse::<f64>().ok()).unwrap_or(0.0);
    let what = format!("{processors}, with {load:.1} programs at work on average in the last 15 minutes");
    if load > 2.0 * processors as f64 {
        return note("Processors", what, "They're waiting for each other. The Usage page shows which project is busy; builds only get what the apps leave.");
    }
    ok("Processors", what)
}

async fn disk() -> Vec<Found> {
    let shown = said("df", &["-Pk", "/var/lib/forkrail"]).await.unwrap_or_default();
    let numbers: Vec<u64> = shown.lines().nth(1).unwrap_or_default().split_whitespace().filter_map(|n| n.parse().ok()).collect();
    let mut found = Vec::new();
    if let [total, _, free, ..] = numbers[..] {
        found.push(room(free / 1024, total / 1024));
    }
    found.extend(before_restore().await);
    let (disks, room_gb) = crate::disks::all_and_room().await.unwrap_or_default();
    found.extend(disks.iter().filter_map(|disk| filling(disk, room_gb)));
    found
}

/// A project's own disk, once it fills up.
fn filling(disk: &DiskUse, room_gb: u64) -> Option<Found> {
    let how = match disk.fills()? {
        Fills::Nearly => "nearly full",
        Fills::Full => "full",
    };
    let (project, production) = disk.project();
    let left = format!("{how}: {} of {} MB is left", disk.left_mb(), u64::from(disk.gb) << 10);
    if !production {
        return Some(note("Disk", format!("the one that {project}'s previews share is {left}"), "It doesn't get larger: delete what they no longer need there. Production has its own."));
    }
    let todo = match disk.larger(room_gb) {
        Some(gb) => format!("Make it larger, its files stay: forkrail project {project} --disk {gb}"),
        None => "The server's own disk has no room to make it larger: delete files the app no longer needs, keep fewer old versions, or give the server a larger disk.".to_owned(),
    };
    let what = format!("the one of {project} is {left}");
    Some(if how == "full" { fail("Disk", what, todo) } else { note("Disk", what, todo) })
}

/// What a restore kept of what was there before it.
async fn before_restore() -> Option<Found> {
    let kept: Vec<String> = std::fs::read_dir(DATA).ok()?.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|name| name.contains(BEFORE_RESTORE)).map(|name| format!("{DATA}/{name}")).collect();
    if kept.is_empty() {
        return None;
    }
    let args: Vec<&str> = ["-xsck"].into_iter().chain(kept.iter().map(String::as_str)).collect();
    let size = said("du", &args).await.and_then(|all| all.lines().last()?.split_whitespace().next()?.parse::<u64>().ok());
    let size = size.map_or(String::new(), |kb| format!(", {} MB", kb / 1024));
    Some(note("Disk", format!("what was here before a restore is still kept{size}"), format!("Once you don't need it: rm -rf {DATA}/*{BEFORE_RESTORE}*")))
}

fn room(free: u64, total: u64) -> Found {
    let what = format!("{} of {} GB is free", free / 1024, total / 1024);
    let less = "Old versions take room (each project's Settings, Functions, says how many are kept), and so do logs and files. `du -xh -d2 /var/lib/forkrail | sort -h | tail` shows what's largest.";
    match free {
        0..FOR_A_BUILD_MB => fail("Disk", format!("{free} MB is free, and a build needs {FOR_A_BUILD_MB}"), less),
        _ if free * 10 < total => note("Disk", what, less),
        _ => ok("Disk", what),
    }
}

/// Whether an app gets out, and to the router, from inside a box: what a firewall that somebody
/// added breaks first.
async fn network() -> Vec<Found> {
    let boxes = boxes::ask(Path::new(boxes::SOCKET), &Job::List {}).await;
    let running = match boxes {
        Ok(answer) => answer.boxes,
        Err(e) => return vec![fail("Boxes", format!("the helper doesn't answer: {e}"), "journalctl -u forkrail-helper -n 50")],
    };
    let Some(slot) = running.iter().map(|b| b.slot).max_by_key(|slot| boxes::OWN_SLOTS.contains(slot)) else { return Vec::new() };
    let from = format!("frb{slot}");
    let reach = async |address: &str, port: u16| {
        let script = format!("exec 3<>/dev/tcp/{address}/{port}");
        said("ip", &["netns", "exec", &from, "timeout", "5", "bash", "-c", &script]).await.is_some()
    };
    let here = HOST_ADDRESS.to_string();
    let (inside, one, other) = tokio::join!(reach(&here, RUNTIME_API_PORT), reach("1.1.1.1", 443), reach("8.8.8.8", 443));
    vec![match (inside, one || other) {
        (true, true) => ok("Apps' network", "apps reach the internet"),
        (true, false) => fail("Apps' network", "apps don't reach the internet", "Another firewall on this server may drop what it passes on: look at `nft list ruleset` and `iptables -S FORWARD`. `systemctl restart forkrail-helper` puts Forkrail's own rules back."),
        (false, _) => fail("Apps' network", "apps don't reach Forkrail itself", "Another firewall on this server may drop it: look at `iptables -S INPUT`. `systemctl restart forkrail-helper` puts Forkrail's own rules back."),
    }]
}

/// Whether Ubuntu's own firewall is on, and lets visitors in.
async fn firewall(ctx: Option<&Ctx>) -> Vec<Found> {
    let status = said("ufw", &["status"]).await.unwrap_or_default();
    if !status.contains("Status: active") {
        return Vec::new();
    }
    let mut needed = vec![80..=80, 443..=443, ports::DASHBOARD..=ports::DASHBOARD, ports::STORAGE..=ports::STORAGE];
    if let Some(ctx) = ctx
        && ctx.store.settings().await.is_ok_and(|s| s.ports.is_some())
    {
        needed.extend([5001..=5999, 20000..=29999]);
    }
    let open = ufw_open(&status);
    let closed: Vec<String> = needed.iter().filter(|n| !open.iter().any(|o| o.contains(n.start()) && o.contains(n.end()))).map(|n| if n.start() == n.end() { n.start().to_string() } else { format!("{}:{}", n.start(), n.end()) }).collect();
    vec![match closed.is_empty() {
        true => ok("Firewall", "ufw lets visitors in"),
        false => fail("Firewall", format!("ufw doesn't let visitors in on {}", closed.join(", ")), format!("ufw allow {}/tcp", closed.join(","))),
    }]
}

/// Ports of apps that another program listens on: it came after the app had the port, or was first
/// when the server started.
async fn taken_ports(ctx: Option<&Ctx>) -> Vec<Found> {
    let Some(ctx) = ctx else { return Vec::new() };
    let Ok(Some(routes)) = ctx.store.get_value::<Routes>(ROUTES_KEY).await else { return Vec::new() };
    let others = ports::taken_by_others();
    let mut found = Vec::new();
    for (host, port) in routes.ports.iter().filter(|(_, port)| others.contains(port)) {
        let listens = said("ss", &["-Hltnp", &format!("sport = :{port}")]).await.unwrap_or_default();
        let program = listens.split("((\"").nth(1).and_then(|l| l.split('"').next()).unwrap_or("another program");
        let app = host.split('.').next().unwrap_or(host);
        found.push(fail("Ports", format!("{program} listens on {port}, which is where {app} is: visitors don't get there"), format!("Let {program} listen on another port, outside 5001-5999 and 20000-29999. The app is back within a minute.")));
    }
    found
}

/// The ports `ufw status` says anyone may reach.
fn ufw_open(status: &str) -> Vec<RangeInclusive<u16>> {
    let mut open = Vec::new();
    for line in status.lines().filter(|l| l.contains("ALLOW") && l.contains("Anywhere") && !l.contains("(v6)")) {
        let to = line.split("ALLOW").next().unwrap_or_default().trim();
        if to == "Anywhere" {
            open.push(0..=u16::MAX);
            continue;
        }
        let (to, protocol) = to.split_once('/').unwrap_or((to, "tcp"));
        if !protocol.starts_with("tcp") {
            continue;
        }
        for part in to.split(',') {
            let (from, until) = part.split_once(':').unwrap_or((part, part));
            if let (Ok(from), Ok(until)) = (from.trim().parse(), until.trim().parse()) {
                open.push(from..=until);
            }
        }
    }
    open
}

/// Every certificate the router keeps, by what it last said of it.
async fn certificates(ctx: Option<&Ctx>) -> Vec<Found> {
    let Some(ctx) = ctx else {
        return vec![fail("Store", "doesn't answer", "journalctl -u forkrail-server -n 50")];
    };
    let (mut found, mut good, here) = (Vec::new(), 0, address());
    for key in ctx.store.list(CERTS_PREFIX).await.unwrap_or_default() {
        let Some(name) = key.strip_prefix(CERTS_PREFIX).and_then(|k| k.strip_suffix(STATUS_FILE)?.strip_suffix('/')) else { continue };
        let Ok(Some(status)) = ctx.store.get_value::<CertStatus>(&key).await else { continue };
        // An address that isn't this server's any more, or that was another one's before a move.
        if name.parse::<IpAddr>().is_ok_and(|a| Some(a) != here) {
            continue;
        }
        match certificate(name, &status) {
            Some(wrong) => found.push(wrong),
            None => good += 1,
        }
    }
    if good > 0 {
        found.insert(0, ok("Certificates", if good == 1 { "one, and it's valid".to_owned() } else { format!("{good}, all valid") }));
    }
    found
}

fn certificate(name: &str, status: &CertStatus) -> Option<Found> {
    let why = status.error.as_deref().map_or(String::new(), |e| format!(": {e}"));
    let retried = status.next_check_at.as_deref().map_or("It's tried again by itself.".to_owned(), |at| format!("It's tried again by itself, at {at}."));
    match status.state {
        CertState::Issued => None,
        _ if name.parse().is_ok_and(|a: IpAddr| !is_public(a)) => {
            Some(note("Certificates", format!("{name} isn't an address on the internet, so its certificate is one this server made"), "A browser warns about it once. That's as it is on a home's or an office's network; a domain gets a real one."))
        }
        CertState::Invalid if name.parse::<IpAddr>().is_ok() => {
            Some(fail("Certificates", format!("none for {name}{why}"), "Let's Encrypt looks for this server at port 80 and 443 of that address: is a firewall in the way?"))
        }
        CertState::Pending if status.error.is_none() => Some(note("Certificates", format!("the one for {name} is on its way"), retried)),
        CertState::Pending => Some(note("Certificates", format!("none yet for {name}{why}"), retried)),
        CertState::Invalid => Some(fail("Certificates", format!("none for {name}{why}"), "Its DNS doesn't point here. The Domains page says which records it needs.")),
        CertState::RenewalFailed => Some(fail("Certificates", format!("the one for {name} couldn't be renewed{why}"), format!("It's valid until {}. {retried}", status.not_after.as_deref().unwrap_or("it ends")))),
    }
}

/// Whether GitHub tells this server of pushes, if it's connected.
async fn github(ctx: Option<&Ctx>) -> Option<Found> {
    match tokio::time::timeout(LONGEST, crate::connect::missed::elsewhere(ctx?)).await {
        Ok(Ok(None)) => None,
        Ok(Ok(Some((now, _)))) => Some(fail("GitHub", format!("sends pushes to {now}, not to this server"), "sudo forkrail server github: from then on it sends them here")),
        Ok(Err(e)) => Some(note("GitHub", format!("doesn't answer: {e:#}"), "Pushes may not be built until it does.")),
        Err(_) => Some(note("GitHub", "doesn't answer", "Pushes may not be built until it does.")),
    }
}

/// This server's address, as its settings have it.
pub(crate) fn address() -> Option<IpAddr> {
    std::fs::read_to_string("/etc/forkrail/server.env").ok()?.lines().find_map(|l| l.strip_prefix("FORKRAIL_ADDRESS=")?.parse().ok())
}

async fn backups(ctx: Option<&Ctx>) -> Vec<Found> {
    let Some(ctx) = ctx else { return Vec::new() };
    match crate::server_care::ask(ctx, json!({"op": "backups"})).await {
        Ok(answer) => vec![backed_up(&answer["backups"], now_secs())],
        Err(e) => vec![fail("Backups", format!("{e:#}"), "journalctl -u forkrail-server -n 50")],
    }
}

fn backed_up(state: &serde_json::Value, now: u64) -> Found {
    let at = |name: &str| state[name]["at"].as_u64().unwrap_or(0);
    let why = |name: &str| state[name]["why"].as_str().unwrap_or("it didn't say why").to_owned();
    if !state["place"].is_object() {
        return note("Backups", "none are made", "If this server is lost, so is all that's on it. `forkrail server backup --to BUCKET` makes one every night, on any S3-compatible storage.");
    }
    if at("failed") > at("last") {
        return fail("Backups", format!("the last one failed: {}", why("failed")), "Try again: forkrail server backup");
    }
    if state["tested"]["why"].is_string() {
        return fail("Backups", format!("the test says that they can't be brought back: {}", why("tested")), "Make a new one: forkrail server backup");
    }
    if at("last") == 0 {
        return note("Backups", format!("none is made yet{}", crate::server_care::brought_back(state).unwrap_or_default()), "The first is made tonight, or now with `forkrail server backup`.");
    }
    match now.saturating_sub(at("last")) {
        old if old > BACKUP_SECS => fail("Backups", format!("the last one is {} hours old", old / 3600), "Try one now: forkrail server backup"),
        old => ok("Backups", format!("the last one was made {} ago", match old / 3600 {
            0 => "less than an hour".to_owned(),
            1 => "an hour".to_owned(),
            hours => format!("{hours} hours"),
        })),
    }
}

async fn postgres() -> Vec<Found> {
    if !Path::new(POSTGRES_DATA).exists() {
        return Vec::new();
    }
    match said("systemctl", &["is-active", "forkrail-postgres.service"]).await {
        Some(_) => vec![ok("Postgres", "runs")],
        None => vec![fail("Postgres", "doesn't run", "Its last words: journalctl -u forkrail-postgres -n 50. `systemctl restart forkrail-helper` starts it.")],
    }
}

async fn release(ctx: Option<&Ctx>) -> Vec<Found> {
    let from = crate::install::download::version();
    let newest = async {
        let ctx = ctx?;
        let source = ReleaseSource::configured(&ctx.store.bucket).ok()?;
        upgrade::newest(&ctx.config, &source).await.ok()?
    };
    // No answer from GitHub says nothing about this server.
    match tokio::time::timeout(LONGEST, newest).await.ok().flatten() {
        Some(newest) if newer(&newest.version, from) => vec![note("Version", format!("{from}, and {} is out", newest.version), "forkrail upgrade")],
        Some(_) => vec![ok("Version", format!("{from}, the newest"))],
        None => vec![ok("Version", from)],
    }
}

/// The system under it: what keeps it safe that isn't Forkrail's.
async fn system() -> Vec<Found> {
    let mut found = Vec::new();
    if let Some(clock) = said("timedatectl", &["show"]).await
        && clock.contains("NTPSynchronized=no")
    {
        found.push(match clock.contains("NTP=yes") {
            true => note("Clock", "it was never compared with a time server's", "With a wrong one, certificates and sign-ins fail: a firewall must let port 123 out over UDP"),
            false => note("Clock", "nothing keeps it right", "With a wrong one, certificates and sign-ins fail: apt-get install systemd-timesyncd"),
        });
    }
    if Path::new("/var/run/reboot-required").exists() {
        found.push(note("System", "an update waits for a restart of the server", "Apps are away for less than a minute: reboot"));
    }
    if Path::new("/usr/bin/apt-get").exists() && !read("/etc/apt/apt.conf.d/20auto-upgrades").contains("Unattended-Upgrade \"1\"") {
        found.push(note("System", "security updates aren't installed by themselves", "apt-get install unattended-upgrades && dpkg-reconfigure -f noninteractive unattended-upgrades"));
    }
    if let Some(sshd) = said("sshd", &["-T"]).await
        && password_for_root(&sshd)
    {
        found.push(note("SSH", "anyone may try to guess root's password", "Sign in with a key, then: echo 'PermitRootLogin prohibit-password' > /etc/ssh/sshd_config.d/10-no-password.conf && systemctl reload ssh"));
    }
    if found.is_empty() {
        found.push(ok("System", "up to date, and closed to guessed passwords"));
    }
    found
}

fn password_for_root(sshd: &str) -> bool {
    let has = |line: &str| sshd.lines().any(|l| l.trim() == line);
    has("permitrootlogin yes") && (has("passwordauthentication yes") || has("kbdinteractiveauthentication yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_that_stopped_is_named() {
        let unit = |name: &str, state: &str, n: u32| format!("NRestarts={n}\nId={name}\nActiveState={state}\n");
        let all = [unit("forkrail-helper.service", "active", 0), unit("forkrail-server.service", "active", 0)].join("\n");
        assert_eq!(services(&all), [ok("Forkrail", "its three services run")]);
        let again = [unit("forkrail-helper.service", "active", 0), unit("forkrail-server.service", "active", 3)].join("\n");
        assert_eq!((services(&again)[0].level, services(&again)[0].said.ends_with("forkrail-server.service 3 times")), (Level::Note, true));
        let down = [unit("forkrail-helper.service", "active", 1), unit("forkrail-router.service", "failed", 9)].join("\n");
        assert_eq!((services(&down).len(), services(&down)[0].level), (1, Level::Fail));
    }

    #[test]
    fn memory_and_disk_say_when_they_run_out() {
        let info = |free: u64, swap: u64, swap_free: u64| format!("MemTotal:  2000000 kB\nMemAvailable: {free} kB\nSwapTotal: {swap} kB\nSwapFree: {swap_free} kB\n");
        let level = |info: &str| memory(info, Ended::default())[0].level;
        assert_eq!(level(&info(900_000, 4_000_000, 3_000_000)), Level::Ok);
        assert_eq!(level(&info(900_000, 4_000_000, 500_000)), Level::Note);
        assert_eq!(level(&info(900_000, 0, 0)), Level::Note);
        assert_eq!(level(&info(100_000, 4_000_000, 3_000_000)), Level::Fail);
        assert_eq!(memory(&info(900_000, 4_000_000, 3_000_000), Ended { own: 2, all: 0 }).len(), 2);
        assert_eq!([room(30_000, 40_000).level, room(4_500, 80_000).level, room(4_000, 40_000).level], [Level::Ok, Level::Note, Level::Fail]);
        let disk = |name: &str, free_mb| filling(&DiskUse { name: name.into(), gb: 10, used_mb: 0, free_mb: Some(free_mb) }, 100);
        assert_eq!([2_000, 900, 10].map(|free| disk("shop", free).map(|f| f.level)), [None, Some(Level::Note), Some(Level::Fail)]);
        assert_eq!(disk("shop", 900).unwrap().todo.as_deref(), Some("Make it larger, its files stay: forkrail project shop --disk 20"));
        assert!(disk("shop.previews", 10).unwrap().said.starts_with("the one that shop's previews share is full"));
        assert_eq!([processor("0.1 0.2 0.3 1/200 99", 2).level, processor("9 9 4.1 1/200 99", 2).level], [Level::Ok, Level::Note]);
    }

    /// As the kernel prints them, 6.1 and 6.8.
    #[test]
    fn an_app_that_had_all_it_may_is_told_from_a_full_server() {
        let line = |limit: &str| format!("oom-kill:constraint=CONSTRAINT_MEMCG,nodemask=(null),cpuset=forkrail-box-7.service,mems_allowed=0,{limit},task_memcg=/forkrail.slice/forkrail-apps.slice/forkrail-box-7.service,task=node,pid=4242,uid=61007");
        let lines = [line("oom_memcg=/forkrail.slice/forkrail-apps.slice/forkrail-box-7.service"), line("oom_memcg=/forkrail.slice"), line("global_oom").replace("MEMCG", "NONE")];
        assert_eq!(ended(&lines.join("\n")), Ended { own: 1, all: 2 });
        assert_eq!(ended(""), Ended::default());
    }

    #[test]
    fn ufw_is_read_as_it_prints() {
        let status = "Status: active\n\nTo                         Action      From\n--                         ------      ----\n22/tcp                     ALLOW       Anywhere\n80,443/tcp                 ALLOW       Anywhere\n4747                       ALLOW       Anywhere\n5001:5999/tcp              ALLOW       Anywhere\n4748/tcp                   ALLOW       10.0.0.0/8\n53/udp                     ALLOW       Anywhere\n443/tcp (v6)               ALLOW       Anywhere (v6)\n";
        assert_eq!(ufw_open(status), [22..=22, 80..=80, 443..=443, 4747..=4747, 5001..=5999]);
        assert_eq!(ufw_open("Status: active\nAnywhere    ALLOW    Anywhere\n"), [0..=u16::MAX]);
    }

    #[test]
    fn backups_that_failed_or_stopped_are_wrong() {
        let now = 1_000_000;
        let place = json!({"bucket": "b"});
        let level = |state: serde_json::Value| backed_up(&state, now).level;
        assert_eq!(level(json!({})), Level::Note);
        assert_eq!(level(json!({"place": place, "last": {"at": now - 3600}})), Level::Ok);
        assert_eq!(level(json!({"place": place, "last": {"at": now - 3600}, "failed": {"at": now - 7200, "why": "x"}})), Level::Ok);
        assert_eq!(level(json!({"place": place, "last": {"at": now - 7200}, "failed": {"at": now - 3600, "why": "x"}})), Level::Fail);
        assert_eq!(level(json!({"place": place, "last": {"at": now - 200_000}})), Level::Fail);
        let restored = backed_up(&json!({"place": place, "from": {"made": 1_700_000_000, "at": now}}), now);
        assert!(restored.said.ends_with("brought back from the one of 2023-11-14T22:13:20Z"), "{}", restored.said);
        assert_eq!(level(json!({"place": place, "last": {"at": now - 3600}, "tested": {"at": now, "why": "x"}})), Level::Fail);
    }

    #[test]
    fn a_certificate_says_what_holds_it_up() {
        let status = |state, error: Option<&str>| CertStatus { state, error: error.map(str::to_owned), ..CertStatus::default() };
        assert_eq!(certificate("a.example", &status(CertState::Issued, None)), None);
        let level = |state, error| certificate("a.example", &status(state, error)).unwrap().level;
        assert_eq!([level(CertState::Pending, None), level(CertState::Invalid, Some("x")), level(CertState::RenewalFailed, Some("x"))], [Level::Note, Level::Fail, Level::Fail]);
        // An address of a home's network never gets one, and one on the internet should.
        let level = |name| certificate(name, &status(CertState::Invalid, Some("x"))).unwrap().level;
        assert_eq!([level("192.168.1.20"), level("203.0.113.7")], [Level::Note, Level::Fail]);
    }

    #[test]
    fn a_password_for_root_is_said() {
        assert!(password_for_root("port 22\npermitrootlogin yes\npasswordauthentication yes\n"));
        assert!(!password_for_root("permitrootlogin yes\npasswordauthentication no\nkbdinteractiveauthentication no\n"));
        assert!(!password_for_root("permitrootlogin without-password\npasswordauthentication yes\n"));
    }
}
