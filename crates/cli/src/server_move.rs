//! `forkrail server move root@NEW`, as root on the server whose apps move: everything on it goes to
//! another one, over the person's own SSH. Nothing here is lost or changed on the way: until the new
//! server has shown that it answers, this one stays what it was.
//!
//! 1. Everything is copied while it runs, to the new server's own store: as a backup is
//!    (`crates/server/src/backup`), sealed with a key made for it. The new server unpacks it ahead.
//!    That may take long.
//! 2. The router here stops answering, with its visitors waiting in its sockets (the router's
//!    `moved.rs`), the apps stop, and what has changed since is copied: seconds.
//! 3. The new server puts the copy in place (`forkrail server restore`), and is asked for every
//!    project: each has to answer as it did here.
//! 4. The router here passes on whoever still comes, until DNS points to the new server.
//!
//! When something goes wrong before the last step, or this program is stopped, the router here
//! goes on, and the new server is stopped: they'd run the same scheduled jobs.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::config::Credentials;
use forkrail_common::boxes::{self, BUILD_SLOTS, DAEMON_SLOTS, Job};
use forkrail_common::install::{DASHBOARD_PROJECT, PROJECTS_PREFIX, ROUTES_KEY};
use forkrail_common::random_hex;
use forkrail_common::routes::{Routes, private_base};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};

use crate::deploy::Ctx;
use crate::install::upgrade::newer;
use crate::server_care::{MOVE, MOVE_AHEAD, MOVING_HERE, ask, projects, root, run, size};
use crate::server_install::{self, Ssh, word};
use crate::state::{Ports, now_secs};

/// Where this server's apps have gone: its router passes visitors on there, and nothing else starts.
const MOVED_TO: &str = "/etc/forkrail/moved-to.env";
const MOVED_FROM: &str = "/etc/forkrail/moved-from.env";
/// The router's `moved.rs` has the same: visitors wait while someone has it locked.
const MOVING: &str = "/run/forkrail/moving";
const DATA: [&str; 4] = ["/var/lib/forkrail/store", "/var/lib/forkrail/deployments", "/var/lib/forkrail/disks", "/var/lib/forkrail/postgres"];
/// The new server's store, as it's reached there.
const STORE: &str = "198.18.0.1:9003";
/// Where copies go in its bucket.
const COPIES: &str = "moves/";
/// How long the new server believes this one about who its visitors are: DNS takes days at most.
const PASSED_ON_SECS: u64 = 30 * 86_400;
/// What the new server's disk must have left beside twice what's here (the copy, and what's made of it).
const KEPT_KB: u64 = 2 << 20;
/// A build that began before is let end.
const BUILDS: Duration = Duration::from_secs(20 * 60);
/// Programs that always run end by themselves once the router is gone.
const DAEMONS: Duration = Duration::from_secs(30);

/// Projects asked for their first page at the same time: each may have to start, and one that waits
/// for a processor doesn't start in time.
const AT_ONCE: std::ops::RangeInclusive<usize> = 2..=8;
/// Visitors wait meanwhile, so there's an end to asking again.
const ASKED: Duration = Duration::from_secs(45);
/// After this long, and with so many projects that answer, visitors are let through, and the other
/// projects are asked afterwards: what's there is the same files, checked by their hashes.
const FIRST: (Duration, usize) = (Duration::from_secs(10), 3);

pub struct Move {
    /// As `ssh` takes it.
    pub to: String,
    /// A release's file for the new server, in place of the published one.
    pub release: Option<PathBuf>,
}

/// What the new server says of itself.
struct There {
    facts: BTreeMap<String, String>,
}

/// Asked as root there, or as someone whom sudo asks for nothing.
const FACTS: &str = r#"
echo "from=${SSH_CONNECTION%% *}"
echo "processor=$(uname -m)"
echo "processors=$(nproc)"
echo "free=$(df -Pk /var/lib | awk 'NR==2{print $4}')"
if [ -x /usr/local/lib/forkrail/forkrail-server ]; then
  echo "version=$(forkrail --version | awk '{print $2}')"
  sed -n 's/^FORKRAIL_ADDRESS=/address=/p' /etc/forkrail/server.env
  sed -n 's/^FORKRAIL_CONTROL_KEY_ID=/key_id=/p;s/^FORKRAIL_CONTROL_KEY=/key=/p' /etc/forkrail/keys.env
  [ ! -e /etc/forkrail/moved-to.env ] || echo moved=yes
  [ ! -e /var/lib/forkrail/moving-here ] || echo half=yes
fi
"#;

impl There {
    async fn ask(ssh: &Ssh<'_>) -> Result<Self> {
        let said = ssh.ask(&as_root(FACTS), Stdio::null()).await?;
        Ok(Self { facts: said.lines().filter_map(|l| l.split_once('=')).map(|(name, value)| (name.to_owned(), value.trim().to_owned())).collect() })
    }

    fn get(&self, name: &str) -> Result<&str> {
        self.facts.get(name).map(String::as_str).filter(|v| !v.is_empty()).with_context(|| format!("the new server doesn't say its {}", name.replace('_', " ")))
    }
}

/// `script` for a shell of root's there.
fn as_root(script: &str) -> String {
    let script = word(script);
    format!("if [ \"$(id -u)\" = 0 ]; then sh -c {script}; elif sudo -n true; then sudo -n --preserve-env=SSH_CONNECTION sh -c {script}; else echo \"root's rights are needed there: say root@ADDRESS, or a user who may use sudo without a password\" >&2; exit 1; fi")
}

/// Where this server's apps have gone, if they have.
pub fn moved_to() -> Option<String> {
    Some(std::fs::read_to_string(MOVED_TO).ok()?.lines().find_map(|l| l.strip_prefix("FORKRAIL_MOVED_TO="))?.to_owned())
}

pub async fn move_to(ctx: &Ctx, o: Move) -> Result<()> {
    if !root() || !Path::new(boxes::SOCKET).exists() {
        bail!("this is run as root on the server whose apps move");
    }
    if let Some(to) = moved_to() {
        bail!("this server's apps have moved to {to} already. `forkrail server move --undo` starts them here again");
    }
    let ssh = Ssh::new(&o.to)?;
    println!("Connecting to {}…", o.to);
    let mut there = There::ask(&ssh).await?;
    let processor = std::env::consts::ARCH;
    if there.get("processor")?.replace("arm64", "aarch64") != processor {
        bail!("the new server has another type of processor ({}, here it's {processor}), and packages are built for one. Deploy the projects there instead", there.get("processor")?);
    }
    let needed = needed_kb().await?;
    let fits = |there: &There| -> Result<()> {
        let free: u64 = there.get("free")?.parse().context("its free disk")?;
        match free < needed {
            true => bail!("the new server's disk has {} free, and the move needs {}: twice what's here, and some to run in", size(free * 1024), size(needed * 1024)),
            false => Ok(()),
        }
    };
    if there.get("version").is_err() {
        fits(&there)?;
        println!("Forkrail isn't there yet: installing it.");
        server_install::install(server_install::Options { server: o.to.clone(), domain: None, check_only: false, release: o.release.clone(), for_move: true, cloud: None }).await?;
        there = There::ask(&ssh).await?;
    }
    let (here, version) = (env!("CARGO_PKG_VERSION"), there.get("version")?);
    if newer(here, version) {
        bail!("the new server has version {version} and this one {here}: run `forkrail upgrade` there first");
    }
    if there.facts.contains_key("moved") {
        bail!("that server's apps have moved away: `forkrail server move --undo` there first, if it's really the one");
    }
    let half = there.facts.contains_key("half");
    if half {
        println!("A move to this server was cut short before: starting over.");
        ssh.ask(&as_root("systemctl start forkrail-server.service forkrail-router.service"), Stdio::null()).await.context("starting forkrail there")?;
    }
    let address: IpAddr = there.get("address")?.parse().context("its address")?;
    for port in [443, 80] {
        let reached = tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect((address, port))).await;
        if !matches!(reached, Ok(Ok(_))) {
            bail!("port {port} of the new server ({address}) can't be reached from here: let it through its firewall, then try again");
        }
    }

    let tunnel = Tunnel::open(&ssh).await?;
    let access = json!({"key_id": there.get("key_id")?, "key": there.get("key")?});
    let new = tunnel.ctx(ctx, &there).await.context("asking the new server's store")?;
    match projects(Some(&new)).await {
        Some(_) if half => {}
        Some(0) => {}
        Some(n) => bail!("the new server has {n} project{} of its own, which a move would replace: if nothing there is needed, `forkrail uninstall` there first, or take another server", if n == 1 { "" } else { "s" }),
        None => bail!("the new server's store doesn't answer: `forkrail server doctor` there says why"),
    }

    // Copies of moves that were cut short, which nobody can open any more.
    for left in new.store.list(COPIES).await? {
        new.store.delete(&left).await?;
    }
    fits(&There::ask(&ssh).await?)?;

    let place = json!({"endpoint": format!("http://127.0.0.1:{}", tunnel.port), "region": "us-east-1", "bucket": new.install.bucket, "folder": format!("{COPIES}{}", random_hex(8))});
    println!("Copying everything, while it runs…");
    let recovery = ask(ctx, json!({"op": "copy", "place": place, "access": access})).await?["recovery"].as_str().context("what opens the copy")?.to_owned();
    copied(ctx).await?;
    let again = json!({"op": "copy", "place": place, "access": access, "recovery": recovery});
    restore(&ssh, &there, &again, MOVE_AHEAD, "").await.context("the new server couldn't fetch the copy")?;
    if Path::new(boxes::POSTGRES_DATA).exists() {
        ask(&new, json!({"op": "postgres_ready"})).await.context("the new server needs Postgres")?;
    }
    println!("Asking every project here for its first page, to compare…");
    let before = Projects::of(ctx, &this_address()?, std::thread::available_parallelism().map_or(1, usize::from)).await?;
    let before = before.ask_all().await;
    builds_end().await?;

    let mut started = false;
    let moved = tokio::select! {
        moved = finish(ctx, &ssh, &there, &tunnel, address, &again, &before, &mut started) => moved,
        why = stopped() => Err(anyhow!("{why}")),
    };
    let Err(e) = moved else { return Ok(()) };
    // Its lock is gone with `finish`: the router here goes on by itself.
    if started && ssh.ask(&as_root("systemctl stop forkrail-router.service forkrail-server.service"), Stdio::null()).await.is_err() {
        eprintln!("warning: forkrail may still run on the new server: stop it there, or both run the same scheduled jobs");
    }
    Err(e.context("nothing has moved: this server goes on as it was"))
}

/// From the moment that visitors wait.
#[allow(clippy::too_many_arguments)]
async fn finish(ctx: &Ctx, ssh: &Ssh<'_>, there: &There, tunnel: &Tunnel, address: IpAddr, copy: &Value, before: &Answers, started: &mut bool) -> Result<()> {
    println!("Copying what has changed since. Visitors wait meanwhile…");
    let began = Instant::now();
    let lock = std::fs::File::create(MOVING).with_context(|| MOVING.to_owned())?;
    lock.try_lock().map_err(|_| anyhow!("another move is on its way"))?;
    // The router looks whether it's locked, as a user of its own.
    std::fs::set_permissions(MOVING, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    run("systemctl", &["restart", "forkrail-router.service"]).await?;
    apps_end().await?;
    ask(ctx, copy.clone()).await?;
    copied(ctx).await?;

    println!("Putting it in place on the new server…");
    let from: Vec<String> = [there.get("from").ok().map(str::to_owned), Some(this_address()?)].into_iter().flatten().filter(|a| a.parse::<IpAddr>().is_ok()).collect();
    let trusts = format!("(umask 077; printf 'FORKRAIL_MOVED_FROM=%s\\nFORKRAIL_MOVED_FROM_UNTIL=%s\\n' {} {} > {MOVED_FROM}); ", word(&from.join(",")), now_secs() + PASSED_ON_SECS);
    *started = true;
    restore(ssh, there, copy, "last", &trusts).await.context("the new server couldn't put it in place")?;

    println!("Asking the new server for the projects…");
    let new = tunnel.ctx(ctx, there).await.context("asking the new server's store")?;
    let now = Projects::of(&new, &address.to_string(), there.get("processors")?.parse()?).await?;
    let (worse, later) = now.compare(before, Some(FIRST)).await;
    if !worse.is_empty() {
        bail!("not everything answers there as it did here: {}", worse.join("; "));
    }
    ssh.ask(&as_root(&format!("rm -f {MOVING_HERE}")), Stdio::null()).await?;

    std::fs::write(MOVED_TO, format!("FORKRAIL_MOVED_TO={address}\n")).with_context(|| MOVED_TO.to_owned())?;
    drop(lock);
    let _ = std::fs::remove_file(MOVING);
    for service in ["forkrail-server.service", "forkrail-postgres.service"] {
        let _ = Command::new("systemctl").args(["stop", "-q", service]).stderr(Stdio::null()).status().await;
    }
    run("systemctl", &["restart", "forkrail-router.service"]).await?;
    println!("Done: visitors go to the new server. They waited for {} s.", began.elapsed().as_secs());
    // One after the other: the visitors who waited have their apps started now.
    let worse = Projects { at_once: 1, ..now.clone() }.compare(&later, None).await.0;
    match worse.is_empty() {
        true => println!("Every project answers there as it did here."),
        false => println!("warning: not everything answers there as it did here: {}. If that's bad, `forkrail server move --undo` starts the apps here again.", worse.join("; ")),
    }
    // GitHub may be away: that's no reason to go back.
    let pointed = async {
        let Some((_, there)) = crate::connect::missed::elsewhere(&new).await? else { return Ok(false) };
        crate::connect::missed::point(&new, &there).await.map(|()| true)
    };
    match pointed.await {
        Ok(false) => {}
        Ok(true) => println!("GitHub sends pushes to the new server from now on."),
        Err(e) => println!("GitHub couldn't be told where to send pushes now ({e:#}): run `forkrail server github` on the new server."),
    }
    said_next(&new, &now, before, address).await
}

/// What's left to do, which only its owner can.
async fn said_next(new: &Ctx, now: &Projects, before: &Answers, address: IpAddr) -> Result<()> {
    let here = this_address()?;
    let mut domains: Vec<&str> = now.domains.iter().map(String::as_str).collect();
    if !private_base(&now.base) {
        domains.retain(|domain| *domain != now.base);
        domains.insert(0, &now.base);
    }
    println!();
    if !domains.is_empty() {
        // One that did answer here, through this server.
        let through = Projects { address: here.clone(), ..now.clone() };
        let worse = through.compare(before, None).await.0;
        match worse.is_empty() || private_base(&now.base) {
            true => println!("Point the DNS of {} (its *. too, where there is one) from {here} to {address}. Whoever still comes to this server is passed on meanwhile, for {} days at most.", domains.join(", "), PASSED_ON_SECS / 86_400),
            false => println!("Point the DNS of {} (its *. too, where there is one) from {here} to {address} now: this server couldn't pass visitors on ({}).", domains.join(", "), worse.join("; ")),
        }
    }
    if private_base(&now.base) {
        println!("Each project has the same port as here, at {address} instead of {here}. An app's own settings (VERCEL_URL and the like) say so from its next deploy on.");
    }
    println!("The dashboard is at {}. Sign in as before.", new.store.settings().await?.dashboard.unwrap_or_else(|| format!("https://{address}:4747")));
    println!("Delete this server once nobody comes to it any more. Until then `forkrail server move --undo` starts its apps here again, as they were now.");
    Ok(())
}

/// Start again what was here, as it was when it moved.
pub async fn undo() -> Result<()> {
    let Some(to) = moved_to() else { bail!("nothing has moved from this server") };
    if !root() {
        bail!("this is run as root");
    }
    std::fs::remove_file(MOVED_TO)?;
    run("systemctl", &["start", "forkrail-server.service"]).await?;
    run("systemctl", &["restart", "forkrail-router.service"]).await?;
    println!("This server's apps run here again, as they were when they moved. What has happened at {to} since isn't here.");
    println!("Stop forkrail there (systemctl disable forkrail-router forkrail-server forkrail-helper forkrail-geoip.timer; systemctl stop 'forkrail*'), or both run the same scheduled jobs, and point DNS back here if it was changed.");
    Ok(())
}

/// GitHub, too, tells this server again.
pub async fn undone(ctx: Option<&Ctx>) -> Result<()> {
    let pointed = async {
        let ctx = ctx.context("this server's store doesn't answer yet")?;
        let Some((_, here)) = crate::connect::missed::elsewhere(ctx).await? else { return Ok(false) };
        crate::connect::missed::point(ctx, &here).await.map(|()| true)
    };
    match pointed.await {
        Ok(false) => {}
        Ok(true) => println!("GitHub sends pushes here again."),
        Err(e) => println!("GitHub couldn't be told where to send pushes now ({e:#}): run `forkrail server github` here."),
    }
    Ok(())
}

/// Told to stop, or its terminal is gone.
async fn stopped() -> &'static str {
    let (Ok(mut hangup), Ok(mut terminate)) = (signal(SignalKind::hangup()), signal(SignalKind::terminate())) else { return std::future::pending().await };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "stopped",
        _ = hangup.recv() => "the terminal is gone",
        _ = terminate.recv() => "stopped",
    }
}

async fn needed_kb() -> Result<u64> {
    let there: Vec<&str> = DATA.into_iter().filter(|path| Path::new(path).exists()).collect();
    let out = Command::new("du").args(["-sck", "--"]).args(there).output().await.context("du")?;
    let total = String::from_utf8_lossy(&out.stdout).lines().last().and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok());
    Ok(2 * total.context("how much is on this server's disk")? + KEPT_KB)
}

fn this_address() -> Result<String> {
    let settings = std::fs::read_to_string("/etc/forkrail/server.env").context("/etc/forkrail/server.env")?;
    settings.lines().find_map(|l| l.strip_prefix("FORKRAIL_ADDRESS=")).map(str::to_owned).context("this server's address")
}

/// Wait for the copy that was asked for.
async fn copied(ctx: &Ctx) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let state = ask(ctx, json!({"op": "copy"})).await?;
        if let Some(why) = state["failed"].as_str() {
            bail!("copying: {why}");
        }
        if state["made"].is_object() {
            let number = |name: &str| state["made"][name].as_u64().unwrap_or_default();
            println!("  {} files and {} project{} with a disk of their own, {} in all, {} sent in {:.0} s", number("files"), number("disks"), if number("disks") == 1 { "" } else { "s" }, size(number("bytes")), size(number("sent")), number("took_ms") as f64 / 1000.0);
            return Ok(());
        }
    }
}

async fn slots() -> Result<Vec<u16>> {
    let answer = boxes::ask(Path::new(boxes::SOCKET), &Job::List {}).await.map_err(anyhow::Error::msg)?;
    Ok(answer.boxes.into_iter().map(|b| b.slot).collect())
}

async fn builds_end() -> Result<()> {
    let began = Instant::now();
    while slots().await?.iter().any(|s| BUILD_SLOTS.contains(s)) {
        if began.elapsed() < Duration::from_secs(1) {
            println!("Waiting for a build that's running…");
        }
        if began.elapsed() > BUILDS {
            bail!("a build has been running for over 20 minutes: try again once it has ended");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

/// End every app, whose files and databases then stay as they are.
async fn apps_end() -> Result<()> {
    let began = Instant::now();
    loop {
        let left: Vec<u16> = slots().await?.into_iter().filter(|s| !BUILD_SLOTS.contains(s)).collect();
        if left.is_empty() {
            return Ok(());
        }
        for slot in left {
            if !DAEMON_SLOTS.contains(&slot) || began.elapsed() > DAEMONS {
                boxes::ask(Path::new(boxes::SOCKET), &Job::Stop { slot }).await.map_err(anyhow::Error::msg)?;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Have the new server take the copy that `copy` made, from its own store: only fetch it, as the
/// first `part` of two, or put it in place.
async fn restore(ssh: &Ssh<'_>, there: &There, copy: &Value, part: &str, before: &str) -> Result<()> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let script = format!(
        "{before}read -r FORKRAIL_BACKUP_KEY; read -r FORKRAIL_RECOVERY_KEY; export FORKRAIL_BACKUP_KEY FORKRAIL_RECOVERY_KEY; exec env {MOVE}={part} forkrail server restore --yes --endpoint http://{STORE} --bucket-region us-east-1 --key-id {} --from {} < /dev/null",
        word(there.get("key_id")?),
        word(&format!("{}/{}", text(&copy["place"]["bucket"]), text(&copy["place"]["folder"]))),
    );
    tell(ssh, &as_root(&script), &format!("{}\n{}\n", text(&copy["access"]["key"]), text(&copy["recovery"]))).await
}

/// Run `script` there with `input`, its words shown as they come.
async fn tell(ssh: &Ssh<'_>, script: &str, input: &str) -> Result<()> {
    let mut child = ssh.command(false).arg(script).stdin(Stdio::piped()).kill_on_drop(true).spawn().context("running ssh")?;
    let mut to = child.stdin.take().context("its input")?;
    to.write_all(input.as_bytes()).await?;
    drop(to);
    let ended = child.wait().await?;
    if !ended.success() {
        bail!("it ended with {ended}: what it said is above");
    }
    Ok(())
}

/// The new server's store, at a port of this one.
struct Tunnel {
    port: u16,
    _ssh: Child,
}

impl Tunnel {
    async fn open(ssh: &Ssh<'_>) -> Result<Self> {
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let forward = format!("127.0.0.1:{port}:{STORE}");
        // `cat` holds the connection for as long as its input is open: with `-N`, one that's shared
        // would end by itself after a while.
        let mut command = ssh.command_with(false, &["-o", "ExitOnForwardFailure=yes", "-L", &forward]);
        let mut child = command.arg("cat").stdin(Stdio::piped()).stdout(Stdio::null()).kill_on_drop(true).spawn().context("running ssh")?;
        let at = SocketAddr::from(([127, 0, 0, 1], port));
        for _ in 0..100 {
            if child.try_wait()?.is_some() {
                break;
            }
            if tokio::net::TcpStream::connect(at).await.is_ok() {
                return Ok(Self { port, _ssh: child });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("no way to the new server's store over SSH: its SSH must allow TCP forwarding (AllowTcpForwarding in /etc/ssh/sshd_config)");
    }

    /// The new server's install, as this program asks an install.
    async fn ctx(&self, here: &Ctx, there: &There) -> Result<Ctx> {
        let key = Credentials::new(there.get("key_id")?, there.get("key")?, None, None, "forkrail-move");
        // Made anew: in a copy of this server's, AWS_ENDPOINT_URL would win over the address.
        let region = aws_config::Region::new(here.install.home_region.clone());
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest()).region(region).endpoint_url(format!("http://127.0.0.1:{}", self.port)).credentials_provider(key).load().await;
        Ctx::connect(config, &here.install.home_region, None).await
    }
}

/// Every project's production, and how it's asked for on the server at `address`.
#[derive(Clone)]
struct Projects {
    address: String,
    base: String,
    /// Its name, and where it answers: a name, or a port of the address.
    at: BTreeMap<String, String>,
    ports: Option<Ports>,
    /// People's own.
    domains: Vec<String>,
    /// The projects that have one.
    own_domain: BTreeSet<String>,
    at_once: usize,
}

type Answers = BTreeMap<String, u16>;

impl Projects {
    async fn of(ctx: &Ctx, address: &str, processors: usize) -> Result<Self> {
        let routes: Routes = ctx.store.get_value(ROUTES_KEY).await?.unwrap_or_default();
        let settings = ctx.store.settings().await?;
        let listed = ctx.store.list(PROJECTS_PREFIX).await?;
        let names = listed.iter().filter_map(|key| key.strip_prefix(PROJECTS_PREFIX)?.strip_suffix(".json")).filter(|name| *name != DASHBOARD_PROJECT);
        let at = names.map(|name| (name.to_owned(), format!("{name}.{}", settings.base_domain))).filter(|(_, host)| routes.hosts.contains_key(host)).collect();
        Ok(Self { address: address.to_owned(), base: settings.base_domain.clone(), at, ports: settings.ports, domains: routes.domains.keys().cloned().collect(), own_domain: routes.domains.values().map(|d| d.project.clone()).collect(), at_once: processors.clamp(*AT_ONCE.start(), *AT_ONCE.end()) })
    }

    /// What `project`'s first page answers with, 0 for nothing.
    async fn ask(&self, project: &str) -> u16 {
        let Some(host) = self.at.get(project) else { return 0 };
        let reached = Ports::reached(self.ports.as_ref(), host);
        let mut curl = Command::new("curl");
        // The certificate is another matter: the new server gets its own.
        curl.args(["-ks", "-o", "/dev/null", "-w", "%{http_code}", "-m", "45", "-A", "forkrail-move", "--noproxy", &format!("{host},{}", self.address)]);
        curl.args(["--resolve", &format!("{host}:443:{}", self.address), &format!("https://{reached}/")]);
        let out = curl.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output().await;
        out.ok().and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse().ok()).unwrap_or(0)
    }

    async fn ask_all(&self) -> Answers {
        stream::iter(self.at.keys()).map(async |project| (project.clone(), self.ask(project).await)).buffer_unordered(self.at_once).collect().await
    }

    /// Those that don't answer as they did, and those that weren't asked: with `first`, the rest is
    /// left once that much time is over and that many answer. They're asked again for a while: a
    /// server that has just started has much to do.
    async fn compare(&self, before: &Answers, first: Option<(Duration, usize)>) -> (Vec<String>, Answers) {
        let began = Instant::now();
        let mut left = before.clone();
        let mut order: Vec<(&String, u16)> = before.iter().map(|(project, was)| (project, *was)).collect();
        order.sort_by_key(|(project, was)| (!self.own_domain.contains(*project), !(200..400).contains(was)));
        let (mut worse, mut good) = (Vec::new(), 0);
        let mut asked = stream::iter(order).map(async |(project, was)| (project, was, self.ask(project).await)).buffer_unordered(self.at_once);
        while let Some((project, was, now)) = asked.next().await {
            left.remove(project);
            match as_good(was, now) {
                true => good += 1,
                false => worse.push((project, was, now)),
            }
            if first.is_some_and(|(time, many)| good >= many && began.elapsed() >= time) {
                break;
            }
        }
        drop(asked);
        // Starting many apps at once may take a small server long: those that weren't there in time
        // are asked again, whatever the time.
        for (round, wait) in [2, 4, 8, 16].into_iter().enumerate() {
            if worse.is_empty() || round > 0 && began.elapsed() > ASKED {
                break;
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let again = stream::iter(worse).map(async |(project, was, _)| (project, was, self.ask(project).await));
            worse = again.buffer_unordered(self.at_once).filter(|(_, was, now)| std::future::ready(!as_good(*was, *now))).collect().await;
        }
        let worse = worse.into_iter().map(|(project, was, now)| format!("{project} answers {} instead of {was}", if now == 0 { "nothing".to_owned() } else { now.to_string() }));
        (worse.collect(), left)
    }
}

/// An app that was broken before may be broken in another way.
fn as_good(was: u16, now: u16) -> bool {
    was == now || was == 0 || was >= 500 || (200..400).contains(&was) && (200..400).contains(&now)
}

/// `forkrail server github`: have GitHub tell this server of pushes, once it's the one to stay.
pub async fn github(ctx: &Ctx) -> Result<()> {
    let Some((now, here)) = crate::connect::missed::elsewhere(ctx).await? else {
        println!("GitHub sends what happens to this server already, or isn't connected.");
        return Ok(());
    };
    crate::connect::missed::point(ctx, &here).await?;
    println!("GitHub sends what happens to {here} from now on. Until now it went to {now}.");
    println!("To sign in with GitHub here, add {}{} as a callback URL in the app's settings at GitHub.", here.trim_end_matches(crate::github::WEBHOOK_PATH), crate::github::CALLBACK_PATH);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_that_worked_has_to_work_there() {
        assert!(as_good(200, 200) && as_good(200, 304) && as_good(307, 200) && as_good(404, 404) && as_good(502, 200) && as_good(500, 502) && as_good(0, 0));
        assert!(!as_good(200, 404) && !as_good(200, 503) && !as_good(401, 200) && !as_good(200, 0) && !as_good(404, 502));
    }

    #[test]
    fn a_script_stays_one_word() {
        assert!(as_root("echo 'a b'").starts_with(r#"if [ "$(id -u)" = 0 ]; then sh -c 'echo '\''a b'\'''; elif "#));
    }
}
