//! `forkrail server backup` and `restore`, as root on a server of one's own. The backups are made by
//! the server's own process (`crates/server/src/backup`), which this asks as it asks control; a
//! restore can't be, since it puts another store in that process's place. It's done here: the
//! same program fills a new store from the bucket beside the old one, and only once it's whole do
//! the two change places.

use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_lambda::primitives::Blob;
use forkrail_common::boxes::{self, Job};
use forkrail_common::install::{DASHBOARD_PROJECT, PROJECTS_PREFIX, SERVER_FUNCTION};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::deploy::Ctx;
use crate::state::now_secs;

pub const DATA: &str = "/var/lib/forkrail";
/// What a restore puts aside has this in its name.
pub const BEFORE_RESTORE: &str = ".before-restore-";
/// What Postgres may take to start with data that was just brought back.
const POSTGRES_STARTS: Duration = Duration::from_secs(90);
/// Set for a restore that's part of a move: which one of its two.
pub(crate) const MOVE: &str = "FORKRAIL_MOVE";
/// The first, while the other server still runs: only fetches.
pub(crate) const MOVE_AHEAD: &str = "ahead";
/// There from when the second one puts everything in place until the move is over: what a server has
/// of a move that was cut short may be replaced.
pub(crate) const MOVING_HERE: &str = "/var/lib/forkrail/moving-here";
/// Says from where the folders are filled that wait for the second one.
const AHEAD: &str = "/var/lib/forkrail/ahead";
const PROGRAM: &str = "/usr/local/lib/forkrail/forkrail-server";
const SETTINGS: &str = "/usr/local/lib/forkrail/settings.sh";
/// The user the store is, and nobody else.
const USER: &str = "forkrail-control";
/// The store and the code of its versions, unpacked: what a restore replaces.
const FOLDERS: [&str; 2] = ["store", "deployments"];

/// A bucket, as it's said on the command line.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct At {
    /// Any S3-compatible storage's address, such as https://ACCOUNT.r2.cloudflarestorage.com;
    /// Amazon's own if not given.
    #[arg(long)]
    pub endpoint: Option<String>,
    /// The bucket's region, if the storage has regions.
    #[arg(long)]
    pub bucket_region: Option<String>,
    /// The access key's ID. Its secret is asked for, or read from FORKRAIL_BACKUP_KEY.
    #[arg(long, value_name = "ID")]
    pub key_id: Option<String>,
}

/// `BUCKET` or `BUCKET/FOLDER`, with or without `s3://`.
fn bucket(text: &str) -> Result<(String, Option<String>)> {
    let text = text.strip_prefix("s3://").unwrap_or(text).trim_matches('/');
    let (bucket, folder) = text.split_once('/').map_or((text, None), |(b, f)| (b, Some(f.trim_matches('/').to_owned())));
    if bucket.is_empty() || bucket.contains(':') {
        bail!("say the bucket's name, or BUCKET/FOLDER; the storage's address goes to --endpoint");
    }
    Ok((bucket.to_owned(), folder))
}

/// Something secret: from the environment, asked for without showing it, or a line of the input.
fn secret(name: &str, what: &str) -> Result<String> {
    let value = match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value,
        _ if std::io::stdin().is_terminal() => rpassword::prompt_password(format!("Paste {what} (it isn't shown): "))?,
        _ => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            line
        }
    };
    let value = value.trim().to_owned();
    if value.is_empty() {
        bail!("{what} is missing: run this in a terminal, or set {name}");
    }
    Ok(value)
}

fn asked(name: &str, what: &str, given: Option<&str>) -> Result<String> {
    if let Some(given) = given {
        return Ok(given.to_owned());
    }
    if !std::io::stdin().is_terminal() {
        bail!("{what} is missing: --{name}");
    }
    eprint!("{what}: ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    match line.trim() {
        "" => bail!("{what} is missing"),
        value => Ok(value.to_owned()),
    }
}

/// Ask the server's own process.
pub async fn ask(ctx: &Ctx, request: Value) -> Result<Value> {
    let sent = ctx.lambda.client.invoke().function_name(SERVER_FUNCTION).payload(Blob::new(serde_json::to_vec(&request)?)).send().await;
    let sent = sent.map_err(|e| anyhow!("asking this server: {}", aws_sdk_lambda::error::DisplayErrorContext(&e)))?;
    let answer: Value = serde_json::from_slice(sent.payload().map(Blob::as_ref).unwrap_or_default()).context("the server's answer")?;
    match answer["error"].as_str().or(answer["errorMessage"].as_str()) {
        Some(why) => bail!("{why}"),
        None => Ok(answer),
    }
}

pub(crate) fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} KB", bytes.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn ago(at: u64) -> String {
    match now_secs().saturating_sub(at) {
        s @ 0..120 => format!("{s} seconds ago"),
        s @ 120..7200 => format!("{} minutes ago", s / 60),
        s @ 7200..172_800 => format!("{} hours ago", s / 3600),
        s => format!("{} days ago", s / 86400),
    }
}

/// Where backups go from now on, and the first one.
pub async fn backups_to(ctx: &Ctx, to: &str, at: &At) -> Result<()> {
    let (bucket, folder) = bucket(to)?;
    let key_id = asked("key-id", "The access key's ID", at.key_id.as_deref())?;
    let key = secret("FORKRAIL_BACKUP_KEY", "the access key's secret")?;
    eprintln!("Trying to write to {bucket}, and to read it again…");
    let answer = ask(ctx, json!({"op": "backups_to", "endpoint": at.endpoint, "region": at.bucket_region, "bucket": bucket, "folder": folder, "key_id": key_id, "key": key})).await?;
    let recovery = answer["recovery"].as_str().context("no recovery key in the answer")?;
    eprintln!("It works. This server is backed up there every night from now on.\n");
    eprintln!("The recovery key opens the backups. Keep it somewhere else than on this server: it's shown only now, and");
    eprintln!("without it nobody can read them, you included.\n");
    println!("{recovery}");
    eprintln!();
    backup(ctx).await
}

/// Make one now, and wait for it.
pub async fn backup(ctx: &Ctx) -> Result<()> {
    let before = ask(ctx, json!({"op": "backup"})).await?;
    let made = |v: &Value| (v["backups"]["last"]["name"].as_str().map(str::to_owned), v["backups"]["failed"]["at"].as_u64());
    let began = Instant::now();
    eprintln!("Making a backup…");
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = ask(ctx, json!({"op": "backups"})).await?;
        if now["working"] == true && began.elapsed() < Duration::from_secs(12 * 3600) {
            continue;
        }
        let (state, was) = (made(&now), made(&before));
        if state.1.is_some() && state.1 != was.1 {
            bail!("the backup failed: {}", now["backups"]["failed"]["why"].as_str().unwrap_or("no reason was given"));
        }
        if state.0 == was.0 {
            continue;
        }
        let last = &now["backups"]["last"];
        let number = |name: &str| last[name].as_u64().unwrap_or_default();
        println!("Backup {} is made: {} files with {}, of which {} were new. {} sent in {:.0} s.", state.0.unwrap_or_default(), number("files"), size(number("bytes")), number("new_files"), size(number("sent")), number("took_ms") as f64 / 1000.0);
        said_of_disks(last);
        return said_of_test(&now["backups"]);
    }
}

/// The projects' disks that are in a backup, and Postgres, and those that should be.
fn said_of_disks(made: &Value) {
    if made["postgres"] == true {
        println!("The databases on this server's Postgres are in it.");
    }
    match made["disks"].as_u64().unwrap_or_default() {
        0 => {}
        1 => println!("The disk of one project is in it."),
        n => println!("The disks of {n} projects are in it."),
    }
    for missing in made["without"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        println!("Not in it: {missing}");
    }
}

fn said_of_test(state: &Value) -> Result<()> {
    let tested = &state["tested"];
    match (tested["at"].as_u64(), tested["why"].as_str()) {
        (Some(at), None) => println!("Tested {}: it can be brought back.", ago(at)),
        (Some(at), Some(why)) => bail!("the test {} says it can't be brought back: {why}", ago(at)),
        _ => {}
    }
    Ok(())
}

/// Whether there are backups, how the last went, and which are kept.
pub async fn backups(ctx: &Ctx) -> Result<()> {
    let answer = ask(ctx, json!({"op": "backups"})).await?;
    let state = &answer["backups"];
    let Some(place) = state["place"].as_object() else {
        println!("This server has no backups. `forkrail server backup --to BUCKET` starts them, on any S3-compatible storage.");
        return Ok(());
    };
    let text = |name: &str| place.get(name).and_then(Value::as_str);
    println!("Every night to {}/{} at {}", text("bucket").unwrap_or_default(), text("folder").unwrap_or_default(), text("endpoint").unwrap_or("Amazon S3"));
    if let Some(at) = state["last"]["at"].as_u64() {
        println!("Last one {}, with {}", ago(at), size(state["last"]["bytes"].as_u64().unwrap_or_default()));
        said_of_disks(&state["last"]);
    } else {
        println!("None is made yet{}. The first is made tonight, or now with `forkrail server backup`.", brought_back(state).unwrap_or_default());
    }
    if let Some(folder) = state["from"]["folder"].as_str() {
        println!("Those from before {} are still in {}/{folder}", state["from"]["at"].as_u64().map(crate::state::rfc3339).unwrap_or_default(), text("bucket").unwrap_or_default());
    }
    if let Some(at) = state["failed"]["at"].as_u64() {
        println!("The newest try failed {}: {}", ago(at), state["failed"]["why"].as_str().unwrap_or_default());
    }
    let _ = said_of_test(state).inspect_err(|e| println!("{e}"));
    for name in state["kept"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        println!("  {name}");
    }
    Ok(())
}

/// ` since …`: what's said of a server without backups of its own that was brought back from one.
pub fn brought_back(state: &Value) -> Option<String> {
    let from = &state["from"];
    Some(format!(" since this server was brought back from the one of {}", crate::state::rfc3339(from["made"].as_u64()?)))
}

pub async fn backups_off(ctx: &Ctx) -> Result<()> {
    ask(ctx, json!({"op": "backups_off"})).await?;
    println!("No more backups are made. Those in the bucket stay there until you delete them.");
    Ok(())
}

/// How many builds this server makes at once, after changing it if asked to (`Some(None)`: by its
/// size again), and those of now.
pub async fn builds(ctx: &Ctx, at_once: Option<Option<u16>>) -> Result<()> {
    let now = match at_once {
        Some(at_once) => ask(ctx, json!({"op": "builds_at_once", "at_once": at_once})).await?,
        None => ask(ctx, json!({"op": "builds"})).await?,
    };
    println!("{}", builds_words(&now));
    Ok(())
}

fn builds_words(now: &Value) -> String {
    let number = |name: &str| now[name].as_u64().unwrap_or_default();
    let builds = |n: u64| if n == 1 { "one build".to_owned() } else { format!("{n} builds") };
    let server = format!("{} processor{} and {} GB of memory", number("processors"), if number("processors") == 1 { "" } else { "s" }, number("memory_gb"));
    let mut lines = vec![match now["at_once"].as_u64() {
        Some(n) => format!("At once:  up to {}, as you chose (`--at-once auto` goes by the server: {} for {server})", builds(n), number("most")),
        None => format!("At once:  up to {}, by this server's {server}", builds(number("most"))),
    }];
    lines.push("Another one starts only while the apps leave the memory for it; the others wait in line.".to_owned());
    for run in now["running"].as_array().into_iter().flatten() {
        lines.push(format!("Running:  {} ({})", text(&run["project"]), text(&run["deployment"])));
    }
    lines.push(match number("waiting") {
        0 => "Waiting:  none".to_owned(),
        n => format!("Waiting:  {n}"),
    });
    lines.join("\n")
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

pub struct Restore {
    pub from: String,
    pub at: At,
    pub name: Option<String>,
    pub list: bool,
    /// The domain apps get names under here, in place of the backup's; `none` for ports.
    pub domain: Option<String>,
    pub yes: bool,
}

pub(crate) fn root() -> bool {
    #[cfg(unix)]
    return std::fs::metadata("/proc/self").is_ok_and(|me| std::os::unix::fs::MetadataExt::uid(&me) == 0);
    #[cfg(not(unix))]
    false
}

pub(crate) async fn run(program: &str, args: &[&str]) -> Result<()> {
    let done = Command::new(program).args(args).status().await.with_context(|| format!("running {program}"))?;
    if !done.success() {
        bail!("{program} {} didn't work: what it said is above", args.join(" "));
    }
    Ok(())
}

/// A folder of the store's user alone.
async fn folder(path: &Path) -> Result<()> {
    if path.exists() {
        std::fs::remove_dir_all(path).with_context(|| path.display().to_string())?;
    }
    run("install", &["-d", "-m", "700", "-o", USER, "-g", USER, &path.display().to_string()]).await
}

/// Whether there's something of the owner's on this server: a project besides the dashboard.
pub(crate) async fn projects(ctx: Option<&Ctx>) -> Option<usize> {
    let listed = ctx?.store.list(PROJECTS_PREFIX).await.ok()?;
    Some(listed.iter().filter(|key| !key.ends_with(&format!("/{DASHBOARD_PROJECT}.json"))).count())
}

/// Put a backup in the place of what's on this server.
pub async fn restore(ctx: Option<&Ctx>, ask: &Restore) -> Result<()> {
    if !root() || !Path::new(PROGRAM).exists() || !Path::new(SETTINGS).exists() {
        bail!("this is run as root on a server that has forkrail: `forkrail install root@SERVER` puts it there, and this then brings the backup back");
    }
    let (bucket, folder_there) = bucket(&ask.from)?;
    let move_part = std::env::var(MOVE).ok();
    let key_id = asked("key-id", "The access key's ID", ask.at.key_id.as_deref())?;
    let key = secret("FORKRAIL_BACKUP_KEY", "the access key's secret")?;
    let recovery = secret("FORKRAIL_RECOVERY_KEY", "the backups' recovery key")?;
    let region = ask.at.bucket_region.clone().unwrap_or_else(|| if ask.at.endpoint.is_some() { "auto".into() } else { "us-east-1".into() });
    let request = json!({
        "place": {"endpoint": ask.at.endpoint, "region": region, "bucket": bucket, "folder": folder_there.unwrap_or_else(|| "forkrail".into())},
        "access": {"key_id": key_id, "key": key}, "recovery": recovery, "name": ask.name, "list": ask.list, "ahead": move_part.as_deref() == Some(MOVE_AHEAD),
    });

    let new: Vec<PathBuf> = FOLDERS.iter().map(|f| Path::new(DATA).join(format!("{f}.restoring"))).collect();
    // What the first one of the same move has fetched is only added to.
    if move_part.is_none() || std::fs::read_to_string(AHEAD).ok().as_ref() != Some(&ask.from) {
        for path in &new {
            folder(path).await?;
        }
    }
    let _ = std::fs::remove_file(AHEAD);
    // Of another try that was cut short.
    disks(&Job::DropFilled {}).await?;
    let filled = fill(&new, &request).await;
    let about = match filled {
        Ok(Some(_)) if move_part.as_deref() == Some(MOVE_AHEAD) => return std::fs::write(AHEAD, &ask.from).context(AHEAD),
        Ok(Some(about)) => about,
        // Only listed, or stopped: nothing here has changed.
        other => {
            new.iter().for_each(|path| drop(std::fs::remove_dir_all(path)));
            disks(&Job::DropFilled {}).await?;
            return other.map(|_| ());
        }
    };

    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_owned();
    let had = if move_part.is_some() && Path::new(MOVING_HERE).exists() { Some(0) } else { projects(ctx).await };
    if had != Some(0) && !ask.yes {
        let what = had.map_or("what's on this server".to_owned(), |n| format!("the {n} project{} on this server", if n == 1 { "" } else { "s" }));
        eprint!("This replaces {what} with the backup. Type the server's name ({host}) to go on: ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != host {
            new.iter().for_each(|path| drop(std::fs::remove_dir_all(path)));
            disks(&Job::DropFilled {}).await?;
            bail!("nothing was changed");
        }
    }

    if about["postgres"] == true
        && let Some(ctx) = ctx
    {
        // Fetched now, nobody waits for it later. If it can't be, the server goes on trying.
        eprintln!("Seeing that this server has Postgres…");
        if let Err(e) = self::ask(ctx, json!({"op": "postgres_ready"})).await {
            eprintln!("warning: {e:#}");
        }
    }

    eprintln!("Putting it in place…");
    let domain = ask.domain.clone().unwrap_or_else(|| about["base_domain"].as_str().filter(|d| *d != "forkrail.internal").unwrap_or("none").to_owned());
    if move_part.is_some() {
        std::fs::write(MOVING_HERE, &ask.from).context(MOVING_HERE)?;
    }
    run("systemctl", &["stop", "forkrail-router.service", "forkrail-server.service"]).await?;
    let stamp = now_secs();
    let old = format!("before-restore-{stamp}");
    let mut moved = Vec::new();
    for (name, new) in FOLDERS.iter().zip(&new) {
        let (path, aside) = (Path::new(DATA).join(name), Path::new(DATA).join(format!("{name}.{old}")));
        if path.exists() {
            std::fs::rename(&path, &aside).with_context(|| path.display().to_string())?;
            moved.push(aside);
        }
        std::fs::rename(new, &path).with_context(|| path.display().to_string())?;
    }
    disks(&Job::UseFilled { stamp }).await?;
    moved.extend(["disks", "postgres"].map(|name| Path::new(DATA).join(format!("{name}.{old}"))).into_iter().filter(|path| path.exists()));
    own_settings(&about)?;
    let set = Command::new("bash").arg(SETTINGS).env("FORKRAIL_BASE_DOMAIN", &domain).status().await.context("running settings.sh")?;
    let started = if set.success() { run("systemctl", &["start", "forkrail-server.service", "forkrail-router.service"]).await } else { Err(anyhow!("this server's settings couldn't be written")) };
    if let Err(e) = started {
        return Err(e.context(format!("the backup is in place, but forkrail doesn't start with it. What was here before is in {DATA}/*.{old}")));
    }
    if about["postgres"] == true && !listens(SocketAddr::from((boxes::HOST_ADDRESS, boxes::POSTGRES_PORT)), POSTGRES_STARTS).await {
        eprintln!("warning: Postgres hasn't started yet, and the projects that use it wait for it: `journalctl -u forkrail-postgres -u forkrail-server` says why");
    }
    // A new server's own: only its dashboard, which the backup has too.
    if had == Some(0) {
        moved.iter().for_each(|path| drop(std::fs::remove_dir_all(path)));
    } else if !moved.is_empty() {
        println!("What was here before is in {}: delete it once you don't need it.", moved.iter().map(|m| m.display().to_string()).collect::<Vec<_>>().join(" and "));
    }

    // A move goes on from here, on the other server (`server_move.rs`).
    if move_part.is_some() {
        return Ok(());
    }
    let address = std::fs::read_to_string("/etc/forkrail/server.env").ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("FORKRAIL_ADDRESS=").map(str::to_owned))).unwrap_or_default();
    println!("This server is what {} was at {}.", about["name"].as_str().unwrap_or("the other"), crate::state::rfc3339(about["at"].as_u64().unwrap_or_default()));
    println!("The dashboard is at https://{address}:4747, and `forkrail sign-in` makes a link that signs you in.");
    if domain != "none" {
        println!("Point the DNS of {domain} and *.{domain} to {address}: visitors come here from then on.");
    }
    println!("If the other server still runs, turn it off: both would run the same scheduled jobs.");
    if let Some(ctx) = ctx
        && let Ok(Some((now, _))) = crate::connect::missed::elsewhere(ctx).await
    {
        println!("GitHub still tells {now} of pushes. Once this server is the one to stay: `forkrail server github`.");
    }
    Ok(())
}

/// Whether something listens at `at` before `longest` is over.
async fn listens(at: SocketAddr, longest: Duration) -> bool {
    let began = Instant::now();
    while began.elapsed() < longest {
        if tokio::net::TcpStream::connect(at).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

/// Ask the helper about the projects' disks.
async fn disks(job: &Job) -> Result<()> {
    boxes::ask(Path::new(boxes::SOCKET), job).await.map(drop).map_err(anyhow::Error::msg)
}

/// Have the server's program fill the folders: what the backup says of its server, or None after a
/// list.
async fn fill(new: &[PathBuf], request: &Value) -> Result<Option<Value>> {
    let mut child = Command::new("runuser")
        .args(["-u", USER, "--", PROGRAM, "restore"])
        .args(new)
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running forkrail-server")?;
    let mut input = child.stdin.take().context("its input")?;
    input.write_all(request.to_string().as_bytes()).await?;
    drop(input);
    let mut lines = BufReader::new(child.stdout.take().context("its output")?).lines();
    let (mut about, mut postgres) = (None, false);
    while let Some(line) = lines.next_line().await? {
        let Ok(said) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(names) = said["backups"].as_array() {
            println!("In {}:", said["folder"].as_str().unwrap_or_default());
            names.iter().filter_map(Value::as_str).for_each(|n| println!("  {n}"));
        } else if said["about"].is_object() {
            let of = &said["about"];
            eprintln!("It's of {}, {}: {} files with {}", of["name"].as_str().unwrap_or("a server"), ago(of["at"].as_u64().unwrap_or_default()), said["files"], size(said["bytes"].as_u64().unwrap_or_default()));
            about = Some(of.clone());
        } else if let Some(step) = said["step"].as_str() {
            match step {
                "database" => eprintln!("Fetching the backup {} of {}…", said["name"].as_str().unwrap_or_default(), said["folder"].as_str().unwrap_or_default()),
                "files" => eprintln!("  {} of {} files", said["done"], said["of"]),
                "disk" => eprintln!("Filling the disk of {}: {}…", said["name"].as_str().unwrap_or_default(), size(said["bytes"].as_u64().unwrap_or_default())),
                "postgres" => {
                    postgres = true;
                    eprintln!("Filling Postgres: {}…", size(said["bytes"].as_u64().unwrap_or_default()));
                }
                _ => eprintln!("Unpacking the apps…"),
            }
        } else if let Some(missing) = said["missing"].as_array().filter(|m| !m.is_empty()) {
            eprintln!("note: {} deployments have lost their code and can't be started: {}", missing.len(), missing.iter().filter_map(Value::as_str).take(5).collect::<Vec<_>>().join("; "));
        }
    }
    if !child.wait().await?.success() {
        bail!("the backup wasn't brought back, and nothing on this server has changed: what's wrong is above");
    }
    if let Some(about) = &mut about {
        about["postgres"] = json!(postgres);
    }
    Ok(about)
}

/// The settings the owner had added on the other server, unless this one has its own.
fn own_settings(about: &Value) -> Result<()> {
    let mut new = std::fs::OpenOptions::new();
    new.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
    for (name, text) in about["settings"].as_object().into_iter().flatten() {
        let (true, Some(text)) = (matches!(name.as_str(), "server-more.env" | "router-more.env"), text.as_str()) else { continue };
        match new.open(Path::new("/etc/forkrail").join(name)) {
            Ok(mut file) => file.write_all(text.as_bytes())?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| name.clone()),
        }
    }
    Ok(())
}

/// `forkrail server connect CODE` (`crates/server/src/cloud.rs`).
pub async fn connect(ctx: &Ctx, code: &str) -> Result<()> {
    eprintln!("Connecting this server to Forkrail Cloud (up to two minutes)...");
    let answer = ask(ctx, json!({"op": "cloud_connect", "code": code})).await?;
    let (server, team) = (answer["server"].as_str().unwrap_or_default(), answer["team"].as_str().unwrap_or_default());
    // The installer's page reads it too.
    if std::env::var_os("FORKRAIL_MARKS").is_some() {
        println!("::cloud {} {server}", if answer["ready"] == true { "ready" } else { "waiting" });
    }
    if answer["ready"] == true {
        println!("Connected to {team} on Forkrail Cloud, as {server}. Choose there which projects run on this server.");
        return Ok(());
    }
    let why = answer["why"].as_str().unwrap_or("it didn't say why");
    println!("Connected to {team} on Forkrail Cloud, as {server}, but it can't reach this server yet: {why}");
    println!("Port 443 has to be open to the internet, here and in your provider's firewall. Cloud looks again by itself.");
    Ok(())
}

/// `forkrail server disconnect`.
pub async fn disconnect(ctx: &Ctx) -> Result<()> {
    let answer = ask(ctx, json!({"op": "cloud_disconnect"})).await?;
    println!("This server isn't connected to Forkrail Cloud any more. What's on it stays, and goes on at its own addresses.");
    if answer["told"] != true {
        println!("Cloud couldn't be told: remove {} there too, under Servers.", answer["disconnected"].as_str().unwrap_or("the server"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_is_said_in_a_few_ways() {
        assert_eq!(bucket("backups").unwrap(), ("backups".into(), None));
        assert_eq!(bucket("s3://backups/my/servers/").unwrap(), ("backups".into(), Some("my/servers".into())));
        for bad in ["", "s3://", "https://s3.example.com/backups"] {
            assert!(bucket(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn says_how_many_builds_run_at_once() {
        let auto = builds_words(&json!({"at_once": null, "most": 2, "processors": 4, "memory_gb": 8, "running": [{"project": "shop", "deployment": "ab12"}], "waiting": 3}));
        assert!(auto.starts_with("At once:  up to 2 builds, by this server's 4 processors and 8 GB of memory\n") && auto.ends_with("Running:  shop (ab12)\nWaiting:  3"), "{auto}");
        let chosen = builds_words(&json!({"at_once": 1, "most": 2, "processors": 4, "memory_gb": 8, "running": [], "waiting": 0}));
        assert!(chosen.starts_with("At once:  up to one build, as you chose (`--at-once auto` goes by the server: 2 for 4"), "{chosen}");
    }
}
