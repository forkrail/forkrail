//! Backups: every night, and when asked, what this server keeps goes to a bucket of its owner's
//! (`bucket.rs`), sealed with a key that the owner has too (`seal.rs`). `restore.rs` brings it back,
//! on this server or on a new one.
//!
//! In the server's folder of the bucket are:
//! - `files/NAME`, each file of the store once: a file never changes, so a night adds only new ones;
//!   What's on projects' disks is there too, and the server's Postgres, in pieces (`disk.rs`);
//! - `sets/TIME`, one for each backup: the store's database and its key, the server's settings, and
//!   which files and pieces belong to it, in a compressed tar;
//! - `sets/TIME.files`, those files alone, to know what an old backup still needs.
//!
//! The database is copied while everything goes on, and no file is deleted until the backup has it
//! (`Store::hold`). What can be made again isn't in it: build caches, optimized images, the code
//! that deployments' zips are unpacked to, and logs. Nor is the disk that previews share.
//!
//! Every backup of the last week is kept, and one a week for the month before it. Once a week the
//! newest is opened again as if it were needed: its database checked, its files looked for, and a
//! few of them read.

mod bucket;
pub mod disk;
pub mod restore;
mod seal;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use forkrail_cli::deploy::Ctx;
use forkrail_cli::secrets::Secrets;
use forkrail_cli::state::{now_secs, parse_rfc3339, rfc3339};
use forkrail_common::boxes::{self, Job};
use forkrail_common::random_hex;
use forkrail_local::{Contents, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use bucket::{Access, Bucket, Place};
use seal::Recovery;

const STATE_KEY: &str = "state/server/backups.json";
/// The access key and the recovery key, sealed as every secret here.
const SECRET: &str = "/forkrail/server/backups";
const FILES: &str = "files/";
const SETS: &str = "sets/";
/// A set's list of files, beside it.
const LIST: &str = ".files";
const DAY: u64 = 24 * 3600;
/// When the nightly one is due, in seconds after midnight UTC: 02:40, before the daily tidying up.
const NIGHTLY_AT: u64 = 2 * 3600 + 40 * 60;
const LOOK: Duration = Duration::from_secs(300);
/// How long one that failed is left alone.
const AGAIN: u64 = 3600;
const TEST_EVERY: u64 = 7 * DAY - DAY / 2;
/// Files sent at the same time.
const AT_ONCE: usize = 4;
/// Files that a test reads, and how large they may be.
const READ: usize = 5;
const READ_MAX: u64 = 64 << 20;
/// The settings that the server's owner added, which an install would not bring back.
const OWN_SETTINGS: [&str; 2] = ["/etc/forkrail/server-more.env", "/etc/forkrail/router-more.env"];

/// What there is to say of the backups, which the dashboard and `forkrail server` show.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// None while there are no backups.
    place: Option<Place>,
    last: Option<Made>,
    /// The last try that failed, if none has worked since.
    failed: Option<Failed>,
    tested: Option<Tested>,
    /// Every backup that's there, the newest first.
    kept: Vec<String>,
    /// Where this server was brought back from, if it was.
    from: Option<Origin>,
}

/// The backup a server is from. Its own go to another folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Origin {
    name: String,
    server: String,
    /// When the backup was made, and when it was brought back.
    made: u64,
    at: u64,
    /// The folder it's in, if that's in the bucket that backups go to.
    folder: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Made {
    name: String,
    at: u64,
    took_ms: u64,
    files: usize,
    /// Of those, the ones this backup sent.
    new_files: usize,
    /// Projects' disks in it.
    #[serde(default)]
    disks: usize,
    /// Whether the server's Postgres is.
    #[serde(default)]
    postgres: bool,
    /// Those that aren't, with why.
    #[serde(default)]
    without: Vec<String>,
    /// What all of it holds, and what was sent.
    bytes: u64,
    sent: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Failed {
    at: u64,
    why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Tested {
    name: String,
    at: u64,
    /// Why it couldn't be used, if it couldn't.
    why: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Secret {
    access: Access,
    recovery: String,
}

/// What a set says of the server it's from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct About {
    pub version: String,
    pub name: String,
    pub base_domain: String,
    pub address: Option<String>,
    pub at: u64,
    /// The owner's own settings, by their files' names.
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

/// A copy that isn't this server's own backup: of all there is, for the server it moves to
/// (`forkrail server move`).
#[derive(Default)]
enum Copying {
    #[default]
    Never,
    Now,
    Made(Made),
    Failed(String),
}

pub struct Backups {
    ctx: &'static Ctx,
    store: Arc<Store>,
    /// The store's folder.
    dir: PathBuf,
    base_domain: String,
    address: Option<String>,
    name: String,
    /// One at a time.
    works: Mutex<()>,
    copying: std::sync::Mutex<Copying>,
}

impl Backups {
    pub fn start(ctx: &'static Ctx, store: Arc<Store>, dir: PathBuf, base_domain: String, address: Option<String>, name: String) -> Arc<Self> {
        let backups = Arc::new(Self { ctx, store, dir, base_domain, address, name, works: Mutex::new(()), copying: std::sync::Mutex::default() });
        tokio::spawn(backups.clone().nightly());
        backups
    }

    /// On a server that was just brought back from a backup: its own backups go to a folder of their
    /// own. The one it came from may still run, and each deletes what it doesn't need.
    async fn after_restore(&self) -> Result<()> {
        let mark = self.dir.join(restore::MARK);
        let Ok(said) = std::fs::read(&mark) else { return Ok(()) };
        let from: restore::Mark = serde_json::from_slice(&said)?;
        let mut state = self.state().await?;
        let folder = state.place.as_ref().map(|place| place.folder.clone());
        if let Some(place) = &mut state.place {
            let above = place.folder.rsplit_once('/').map_or("forkrail", |(above, _)| above);
            place.folder = format!("{above}/{}-{}", self.name, random_hex(8));
        }
        let brought = Origin { name: from.name.clone(), server: from.about.name.clone(), made: from.about.at, at: now_secs(), folder };
        self.write(&State { place: state.place, from: Some(brought), ..State::default() }).await?;
        std::fs::remove_file(&mark)?;
        info!(name = from.name, server = from.about.name, "brought back from a backup");
        Ok(())
    }

    async fn state(&self) -> Result<State> {
        Ok(self.ctx.store.get_value(STATE_KEY).await?.unwrap_or_default())
    }

    async fn write(&self, state: &State) -> Result<()> {
        self.ctx.store.put_bytes(STATE_KEY, serde_json::to_vec(state)?, "application/json").await
    }

    /// The bucket and its key, if there are backups.
    async fn open(&self, state: &State) -> Result<Option<(Bucket, Recovery)>> {
        let Some(place) = state.place.clone() else { return Ok(None) };
        let secret = Secrets::new(self.ctx).get_secret(SECRET).await?.context("the backups' key isn't there")?;
        let secret: Secret = serde_json::from_str(&secret).context("the backups' key")?;
        let recovery = Recovery::read(&secret.recovery).context("the backups' recovery key")?;
        Ok(Some((Bucket::new(place, &secret.access), recovery)))
    }

    /// What the dashboard and `forkrail server` ask (`functions.rs`).
    pub async fn answer(self: &Arc<Self>, request: &Value) -> Result<Value> {
        match request["op"].as_str().unwrap_or_default() {
            "backups" => {
                let state = self.state().await?;
                Ok(json!({"backups": state, "working": self.works.try_lock().is_err()}))
            }
            "backups_to" => self.set(request).await,
            "backups_off" => {
                // What's in the bucket stays: it's the owner's.
                let mut state = self.state().await?;
                state.place = None;
                self.write(&state).await?;
                Ok(json!({"backups": state}))
            }
            "backup" => {
                let state = self.state().await?;
                if state.place.is_none() {
                    bail!("this server has no backups yet: say where they go first");
                }
                let backups = self.clone();
                if self.works.try_lock().is_ok() {
                    tokio::spawn(async move { backups.make().await });
                }
                Ok(json!({"backups": state, "working": true}))
            }
            "copy" if request["place"].is_null() => Ok(match &*self.copying.lock().unwrap_or_else(|e| e.into_inner()) {
                Copying::Never => json!({}),
                Copying::Now => json!({"working": true}),
                Copying::Made(made) => json!({"made": made}),
                Copying::Failed(why) => json!({"failed": why}),
            }),
            "copy" => self.copy(request),
            other => bail!("no such question: {other:?}"),
        }
    }

    /// Copy everything to a place of the asker's: what opens it is the answer. The next one to the same
    /// place, with the same key, copies only what's new. This server's own backups go on as they are.
    fn copy(self: &Arc<Self>, request: &Value) -> Result<Value> {
        let place: Place = serde_json::from_value(request["place"].clone()).context("where to")?;
        let access: Access = serde_json::from_value(request["access"].clone()).context("the access key")?;
        let recovery = match request["recovery"].as_str() {
            Some(text) => Recovery::read(text).context("that isn't a recovery key")?,
            None => Recovery::new(),
        };
        let now = |to: Copying| std::mem::replace(&mut *self.copying.lock().unwrap_or_else(|e| e.into_inner()), to);
        if let Copying::Now = now(Copying::Now) {
            bail!("a copy is being made already");
        }
        let (backups, text) = (self.clone(), recovery.text());
        tokio::spawn(async move {
            let done = {
                let _one = backups.works.lock().await;
                backups.back_up(&Bucket::new(place, &access), &recovery, Instant::now()).await
            };
            let ended = match done {
                Ok((made, _)) if made.without.is_empty() => Copying::Made(made),
                Ok((made, _)) => Copying::Failed(made.without.join("; ")),
                Err(e) => Copying::Failed(format!("{e:#}")),
            };
            *backups.copying.lock().unwrap_or_else(|e| e.into_inner()) = ended;
        });
        Ok(json!({"recovery": text}))
    }

    /// Where backups go from now on. The answer has the recovery key, which is shown once.
    async fn set(&self, request: &Value) -> Result<Value> {
        let text = |name: &str| request[name].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        let endpoint = text("endpoint").map(|e| if e.contains("://") { e } else { format!("https://{e}") });
        let above = text("folder").map_or("forkrail".to_owned(), |f| f.trim_matches('/').to_owned());
        let place = Place {
            region: text("region").unwrap_or_else(|| if endpoint.is_some() { "auto".into() } else { "us-east-1".into() }),
            endpoint,
            bucket: text("bucket").context("which bucket?")?,
            folder: format!("{above}/{}-{}", self.name, random_hex(8)),
        };
        let access = Access { key_id: text("key_id").context("the access key's ID is missing")?, key: text("key").context("the access key's secret is missing")? };
        let _one = self.works.lock().await;
        let recovery = Recovery::new();
        // Whether all that a backup does there may be done.
        let bucket = Bucket::new(place.clone(), &access);
        try_out(&bucket, &recovery).await?;
        let secret = Secret { access, recovery: recovery.text() };
        Secrets::new(self.ctx).put_install(SECRET, &serde_json::to_string(&secret)?, true, "Where this server's backups go, and what opens them").await?;
        let state = State { place: Some(place), ..State::default() };
        self.write(&state).await?;
        Ok(json!({"backups": state, "recovery": recovery.text()}))
    }

    /// Make one now, unless one is being made, and write down how it went.
    async fn make(&self) {
        let _one = self.works.lock().await;
        let mut state = match self.state().await {
            Ok(state) => state,
            Err(e) => return warn!(error = %format!("{e:#}"), "reading about the backups"),
        };
        let (bucket, recovery) = match self.open(&state).await {
            Ok(Some(open)) => open,
            Ok(None) => return,
            Err(e) => return self.failed(e).await,
        };
        let began = Instant::now();
        match self.back_up(&bucket, &recovery, began).await {
            Ok((made, kept)) => {
                info!(name = made.name, files = made.files, new_files = made.new_files, disks = made.disks, sent = made.sent, took_ms = made.took_ms, "backup made");
                (state.last, state.failed, state.kept) = (Some(made), None, kept);
            }
            Err(e) => return self.failed(e).await,
        }
        let newest = state.kept.first().cloned();
        let old = state.tested.as_ref().is_none_or(|t| now_secs().saturating_sub(t.at) >= TEST_EVERY || t.why.is_some());
        if let Some(name) = newest.filter(|_| old) {
            let why = match self.test(&bucket, &recovery, &name).await {
                Ok(has) => {
                    info!(name, objects = has.objects, versions = has.versions, "the backup can be brought back");
                    None
                }
                Err(e) => {
                    error!(name, error = %format!("{e:#}"), "the backup can't be brought back");
                    self.tell(&format!("it was made, but it can't be brought back: {e:#}")).await;
                    Some(format!("{e:#}"))
                }
            };
            state.tested = Some(Tested { name, at: now_secs(), why });
        }
        self.went(move |now| *now = State { place: now.place.take(), ..state }).await;
    }

    async fn failed(&self, e: anyhow::Error) {
        error!(error = %format!("{e:#}"), "the backup failed");
        self.went(|now| now.failed = Some(Failed { at: now_secs(), why: format!("{e:#}") })).await;
        self.tell(&format!("{e:#}")).await;
    }

    /// Tell the owners, once a day however often it's tried.
    async fn tell(&self, why: &str) {
        forkrail_cli::events::emit_as(self.ctx, Some(format!("backup-failed-{}", now_secs() / DAY)), crate::notify::BACKUP_FAILED, json!({"error": why})).await;
    }

    /// Write down how one went, in what's there now: backups may have been turned off meanwhile.
    async fn went(&self, change: impl FnOnce(&mut State)) {
        let written = async {
            let mut state = self.state().await?;
            change(&mut state);
            self.write(&state).await
        };
        if let Err(e) = written.await {
            warn!(error = %format!("{e:#}"), "writing down how the backup went");
        }
    }

    async fn nightly(self: Arc<Self>) {
        while let Err(e) = self.after_restore().await {
            warn!(error = %format!("{e:#}"), "giving this server's backups a place of their own");
            tokio::time::sleep(LOOK).await;
        }
        loop {
            tokio::time::sleep(LOOK).await;
            let state = match self.state().await {
                Ok(state) if state.place.is_some() => state,
                Ok(_) => continue,
                Err(e) => {
                    warn!(error = %format!("{e:#}"), "reading about the backups");
                    continue;
                }
            };
            if due(&state, now_secs()) {
                self.make().await;
            }
        }
    }

    /// Make one: how it went, and which there are now.
    async fn back_up(&self, bucket: &Bucket, recovery: &Recovery, began: Instant) -> Result<(Made, Vec<String>)> {
        let _files = self.store.hold().context("another backup is being made")?;
        let at = now_secs();
        let name = rfc3339(at).replace(':', "-");
        let copy = Temporary::new(&self.dir, "copy")?;
        let database = copy.0.join(forkrail_local::FILE);
        let (store, to, without) = (self.store.clone(), database.clone(), again(self.ctx));
        let files: BTreeMap<String, u64> = tokio::task::spawn_blocking(move || store.copy(&to, &without)).await?.context("copying the database")?.into_iter().collect();

        let mut there = bucket.list(FILES).await?;
        let new: Vec<(String, u64)> = files.iter().filter(|(file, size)| there.get(&format!("{FILES}{file}")) != Some(&seal::sealed(**size))).map(|(f, s)| (f.clone(), *s)).collect();
        let (new_files, mut sent) = (new.len(), 0);
        let mut sending = tokio::task::JoinSet::new();
        let mut new = new.into_iter();
        loop {
            while sending.len() < AT_ONCE
                && let Some((file, _)) = new.next()
            {
                let (bucket, recovery, path) = (bucket.clone(), recovery.clone(), self.store.file(&file));
                sending.spawn(async move {
                    bucket
                        .put(&format!("{FILES}{file}"), &recovery, move |out| {
                            let mut from = std::fs::File::open(&path).with_context(|| path.display().to_string())?;
                            std::io::copy(&mut from, out)?;
                            Ok(())
                        })
                        .await
                });
            }
            match sending.join_next().await {
                Some(done) => sent += done??,
                None => break,
            }
        }

        let (mut folders, mut without) = (disk::Folders::default(), Vec::new());
        // The one that previews share has a name that no project has.
        let disks = forkrail_cli::disks::all().await?.into_iter().filter(|d| boxes::valid_id(&d.name)).map(|d| (d.name, d.gb, false));
        let postgres = Path::new(boxes::POSTGRES_DATA).exists().then(|| ("Postgres".to_owned(), 0, true));
        for (name, gb, postgres) in disks.chain(postgres) {
            let job = if postgres { Job::ReadPostgres {} } else { Job::ReadDisk { name: name.clone() } };
            match disk::keep(bucket, recovery, &mut there, job).await {
                Ok((kept, bytes)) => {
                    sent += bytes;
                    let kept = disk::Kept { name, gb, ..kept };
                    if postgres { folders.postgres = Some(kept) } else { folders.disks.push(kept) }
                }
                Err(e) => {
                    error!(name, error = %format!("{e:#}"), "something isn't in the backup");
                    // The rest is worth having.
                    without.push(format!("{name}: {e:#}"));
                }
            }
        }

        let list = |of: &BTreeMap<String, u64>| of.iter().map(|(file, size)| format!("{file} {size}\n")).collect::<String>();
        let about = About { version: forkrail_common::connected::release().into(), name: self.name.clone(), base_domain: self.base_domain.clone(), address: self.address.clone(), at, settings: own_settings() };
        let mut all = files.clone();
        all.extend(folders.pieces());
        let all = list(&all);
        sent += bucket.put(&format!("{SETS}{name}{LIST}"), recovery, move |out| Ok(out.write_all(all.as_bytes())?)).await?;
        let bytes = files.values().sum::<u64>() + folders.all().map(|d| d.bytes).sum::<u64>();
        let made = Made { name: name.clone(), at, files: files.len(), new_files, disks: folders.disks.len(), postgres: folders.postgres.is_some(), without, bytes, ..Made::default() };
        let (key, list) = (self.dir.join("store.key"), list(&files));
        sent += bucket.put(&format!("{SETS}{name}"), recovery, move |out| pack(out, &about, &key, &list, &folders, &database)).await?;
        let kept = self.tidy(bucket, recovery, at).await.unwrap_or_else(|e| {
            warn!(error = %format!("{e:#}"), "deleting old backups");
            vec![name.clone()]
        });
        Ok((Made { took_ms: began.elapsed().as_millis() as u64, sent, ..made }, kept))
    }

    /// Delete the backups that are old enough, then the files that none of the others needs: those
    /// that stay, the newest first.
    async fn tidy(&self, bucket: &Bucket, recovery: &Recovery, now: u64) -> Result<Vec<String>> {
        let sets = sets(bucket).await?;
        let (keep, old) = kept(&sets, now);
        for name in &old {
            bucket.delete(&format!("{SETS}{name}")).await?;
            bucket.delete(&format!("{SETS}{name}{LIST}")).await?;
        }
        let mut needed = BTreeSet::new();
        for name in &keep {
            needed.extend(files_of(bucket, recovery, name).await?.into_keys());
        }
        for file in bucket.list(FILES).await?.into_keys() {
            if !needed.contains(&file[FILES.len()..]) {
                bucket.delete(&file).await?;
            }
        }
        Ok(keep)
    }

    /// Whether the backup `name` could be brought back.
    async fn test(&self, bucket: &Bucket, recovery: &Recovery, name: &str) -> Result<Contents> {
        let folder = Temporary::new(&self.dir, "test")?;
        let to = folder.0.clone();
        let (_, mut files, folders) = bucket.get(&format!("{SETS}{name}"), recovery, move |from| unpack(from, &to)).await?;
        files.extend(folders.pieces());
        let (database, key) = (folder.0.join(forkrail_local::FILE), folder.0.join("store.key"));
        let has = tokio::task::spawn_blocking(move || Store::check(&database, &key)).await?.map_err(anyhow::Error::msg)?;
        let there = bucket.list(FILES).await?;
        for (file, size) in &files {
            match there.get(&format!("{FILES}{file}")) {
                Some(kept) if *kept == seal::sealed(*size) => {}
                Some(_) => bail!("a file of it has another size: {file}"),
                None => bail!("a file of it isn't in the bucket: {file}"),
            }
        }
        let small: Vec<&String> = files.iter().filter(|(_, size)| **size <= READ_MAX).map(|(file, _)| file).collect();
        for file in small.iter().step_by((small.len() / READ).max(1)).take(READ) {
            bucket.get(&format!("{FILES}{file}"), recovery, |from| Ok(std::io::copy(from, &mut std::io::sink())?)).await?;
        }
        Ok(has)
    }
}

/// Write, read and delete there, to say now what a night's backup would run into.
async fn try_out(bucket: &Bucket, recovery: &Recovery) -> Result<()> {
    let text = random_hex(16);
    let sent = text.clone();
    bucket.put("try", recovery, move |out| Ok(out.write_all(sent.as_bytes())?)).await?;
    let back = bucket
        .get("try", recovery, |from| {
            let mut back = String::new();
            from.read_to_string(&mut back)?;
            Ok(back)
        })
        .await?;
    if back != text || !bucket.list("try").await?.contains_key("try") {
        bail!("the bucket gave back something else than what was written there");
    }
    bucket.delete("try").await
}

/// The backups there, by name, the newest first.
async fn sets(bucket: &Bucket) -> Result<Vec<String>> {
    let names = bucket.list(SETS).await?;
    Ok(names.keys().rev().filter_map(|n| n.strip_prefix(SETS)).filter(|n| !n.ends_with(LIST)).map(str::to_owned).collect())
}

/// The files that the backup `name` needs, with their sizes.
async fn files_of(bucket: &Bucket, recovery: &Recovery, name: &str) -> Result<BTreeMap<String, u64>> {
    bucket
        .get(&format!("{SETS}{name}{LIST}"), recovery, |from| {
            let mut list = String::new();
            from.read_to_string(&mut list)?;
            listed(&list)
        })
        .await
}

fn listed(list: &str) -> Result<BTreeMap<String, u64>> {
    let line = |l: &str| {
        let (file, size) = l.split_once(' ')?;
        // It becomes a path.
        (file.len() == 32 && file.bytes().all(|b| b.is_ascii_hexdigit())).then_some((file.to_owned(), size.parse().ok()?))
    };
    list.lines().map(|l| line(l).ok_or_else(|| anyhow!("its list of files has a line that isn't one: {l:?}"))).collect()
}

/// The objects a backup leaves out, since they're made again.
fn again(ctx: &Ctx) -> Vec<(String, &'static str)> {
    forkrail_cli::install::steps::EXPIRING.iter().map(|(_, prefix, _)| (ctx.install.bucket.clone(), *prefix)).collect()
}

fn own_settings() -> BTreeMap<String, String> {
    OWN_SETTINGS.iter().filter_map(|path| Some((Path::new(path).file_name()?.to_str()?.to_owned(), std::fs::read_to_string(path).ok()?))).collect()
}

/// Whether there should be another by `now`.
fn due(state: &State, now: u64) -> bool {
    let newest = (now + DAY - NIGHTLY_AT) / DAY * DAY - DAY + NIGHTLY_AT;
    let made = state.last.as_ref().is_some_and(|m| m.at >= newest);
    !made && state.failed.as_ref().is_none_or(|f| now.saturating_sub(f.at) >= AGAIN)
}

/// Which of `sets`, the newest first, stay and which go: all of the last seven days, and of the four
/// weeks before those the newest of each.
fn kept(sets: &[String], now: u64) -> (Vec<String>, Vec<String>) {
    let mut weeks = BTreeSet::new();
    sets.iter().enumerate().map(|(n, name)| (n, name.clone())).partition_map(|(n, name)| {
        let age = time_of(&name).map_or(0, |at| now.saturating_sub(at));
        let week = age / (7 * DAY);
        // The newest stays however old it is: a server that was off for months has that one.
        if n == 0 || week == 0 || week <= 4 && weeks.insert(week) { Ok(name) } else { Err(name) }
    })
}

trait PartitionMap<T>: Iterator<Item = T> + Sized {
    fn partition_map<A>(self, mut side: impl FnMut(T) -> Result<A, A>) -> (Vec<A>, Vec<A>) {
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for item in self {
            match side(item) {
                Ok(a) => left.push(a),
                Err(b) => right.push(b),
            }
        }
        (left, right)
    }
}
impl<T, I: Iterator<Item = T>> PartitionMap<T> for I {}

/// The time in a backup's name, `2026-12-27T02-40-00Z`.
fn time_of(name: &str) -> Option<u64> {
    let (day, time) = name.split_once('T')?;
    parse_rfc3339(&format!("{day}T{}", time.replace('-', ":")))
}

const ABOUT_FILE: &str = "about.json";
const LIST_FILE: &str = "files.txt";
const FOLDERS_FILE: &str = "folders.json";

fn pack(out: &mut dyn Write, about: &About, key: &Path, list: &str, folders: &disk::Folders, database: &Path) -> Result<()> {
    let mut tar = tar::Builder::new(zstd::Encoder::new(out, 6)?);
    let mut add = |name: &str, bytes: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        tar.append_data(&mut header, name, bytes)
    };
    add(ABOUT_FILE, &serde_json::to_vec_pretty(about)?)?;
    add(LIST_FILE, list.as_bytes())?;
    add(FOLDERS_FILE, &serde_json::to_vec(folders)?)?;
    add("store.key", &std::fs::read(key).with_context(|| key.display().to_string())?)?;
    tar.append_path_with_name(database, forkrail_local::FILE)?;
    tar.into_inner()?.finish()?;
    Ok(())
}

/// A set's database and key into `to`, and what it says of the server, its files and its folders.
fn unpack(from: &mut dyn Read, to: &Path) -> Result<(About, BTreeMap<String, u64>, disk::Folders)> {
    let mut tar = tar::Archive::new(zstd::Decoder::new(from)?);
    // Sets from before there were any don't say.
    let (mut about, mut files, mut folders) = (None, None, disk::Folders::default());
    for entry in tar.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_str().map(str::to_owned).unwrap_or_default();
        match &*name {
            ABOUT_FILE => about = Some(serde_json::from_reader(&mut entry)?),
            LIST_FILE => {
                let mut list = String::new();
                entry.read_to_string(&mut list)?;
                files = Some(listed(&list)?);
            }
            FOLDERS_FILE => folders = serde_json::from_reader(&mut entry)?,
            "store.key" | forkrail_local::FILE => {
                use std::os::unix::fs::OpenOptionsExt;
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(to.join(&name))?;
                std::io::copy(&mut entry, &mut file)?;
                file.sync_all()?;
            }
            // From a newer version.
            _ => {}
        }
    }
    Ok((about.context("it doesn't say which server it's from")?, files.context("it doesn't say which files it has")?, folders))
}

/// A folder in the store's own, gone with this.
struct Temporary(PathBuf);

impl Temporary {
    fn new(dir: &Path, what: &str) -> Result<Self> {
        let path = dir.join(format!("backup-{what}"));
        // One that a stopped server left.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).with_context(|| path.display().to_string())?;
        Ok(Self(path))
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_week_is_kept_and_a_month_of_weeks() {
        let now = 1_798_000_000;
        let name = |days: u64| rfc3339(now - days * DAY).replace(':', "-");
        assert_eq!(time_of(&name(3)), Some(now - 3 * DAY));
        let sets: Vec<String> = (0..60).map(name).collect();
        let (keep, old) = kept(&sets, now);
        assert_eq!(keep, [0, 1, 2, 3, 4, 5, 6, 7, 14, 21, 28].map(name));
        assert_eq!(keep.len() + old.len(), 60);
        // The only one stays.
        assert_eq!(kept(&[name(400)], now).0, [name(400)]);
    }

    #[test]
    fn one_is_due_each_night_and_a_failed_one_an_hour_later() {
        let night = 20_000 * DAY + NIGHTLY_AT;
        let made = |at| State { last: Some(Made { at, ..Made::default() }), ..State::default() };
        assert!(due(&State::default(), night), "never made one");
        assert!(!due(&made(night - DAY + 60), night - 1), "last night's is there");
        assert!(due(&made(night - DAY + 60), night));
        assert!(!due(&made(night + 5), night + DAY - 1));
        let failed = |at| State { failed: Some(Failed { at, why: String::new() }), ..made(night - DAY) };
        assert!(!due(&failed(night), night + AGAIN - 1) && due(&failed(night), night + AGAIN));
    }

    #[test]
    fn a_list_of_files_names_files_and_nothing_else() {
        let name = "0123456789abcdef0123456789abcdef";
        assert_eq!(listed(&format!("{name} 12\n")).unwrap(), BTreeMap::from([(name.to_owned(), 12)]));
        for bad in ["../../etc/passwd 1", "0123 1", &format!("{name}"), &format!("{name} many"), "0123456789abcdef/../../../abcdef 3"] {
            assert!(listed(bad).is_err(), "{bad}");
        }
    }
}
