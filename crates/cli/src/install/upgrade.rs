//! `forkrail upgrade`: an install made by `forkrail install` moved to a newer release, and
//! (`--back`) to the one it ran before. The dashboard's Upgrade and Go back buttons run the same
//! steps in the account itself ([`in_account`], the forkrail-upgrade function of
//! deploy/install/upgrade.yaml).
//!
//! An upgrade, in order, each step resumable:
//!
//! 1. `release`: the release is copied into the account ([`super::copier`]), as the installer copies
//!    it, its router binary kept beside the running one ([`steps::router_key`]).
//! 2. `access`: the stacks that hold no code (roles, keys, tables, queues, schedules, the spending
//!    limit) are updated to the release's templates. The machines' own stacks (install-box,
//!    install-network) never are: a change there could replace a machine or its address.
//! 3. `analytics`: the log server is set up again where its setup changed: ClickHouse's version,
//!    its configuration, the schema (every statement safe to run again) and numbered migrations.
//! 4. `router`: the new binary replaces the running one blue/green (deploy/install/box/router.sh:
//!    the old one serves until the new one is ready), then answers over HTTP and HTTPS or the old
//!    one is put back and serves again.
//! 5. `services`: control, the builder, the notifier, the image optimizer, the screenshot function,
//!    the spending guard and the upgrader take the release's code; control must answer, or it goes
//!    back to the code it had.
//! 6. `dashboard`: the release's built dashboard is published as forkrail-web's production
//!    deployment, last, and must answer, or the one before is put back.
//!
//! What ran before is kept in state/release.json (`previous`), so going back puts each part's code
//! back: the dashboard, the functions, the router. Templates, tables and ClickHouse columns stay as
//! the newer release left them, so a release only adds to them.
//!
//! Progress is kept in state/upgrade.json ([`Run`]), written only with S3's conditional writes, so
//! two upgrades never run at once: whoever wrote it last owns it, and a run whose writer stopped
//! saying anything for [`STALE_MS`] may be taken over.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use aws_config::SdkConfig;
use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::InvocationType;
use forkrail_common::install::{DASHBOARD_PROJECT, RELEASE_KEY, UPGRADE_KEY};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::problem::{Problem, aws_text};
use super::record::{RECORD_KEY, Record};
use super::release::{self as rel, Release};
use super::steps::{self, MapErrText as _};
use super::{Cx, Event, Reporter, boxes, checks, copier, download, now_ms, sign, stacks};

/// A run whose writer said nothing for this long has stopped, and may be taken over.
pub const STALE_MS: u64 = 3 * 60 * 1000;
/// How often a running upgrade says it's alive.
const BEAT: Duration = Duration::from_secs(20);
/// How many of its lines a run keeps for the dashboard.
const LINES: usize = 60;
/// The upgrade's steps, by id and title, in order.
pub const UP: &[(&str, &str)] = &[
    ("release", "Copy the new version into your account"),
    ("access", "Access rules, keys and tables"),
    ("analytics", "The log server"),
    ("router", "The router"),
    ("services", "Builds, deploys and alerts"),
    ("dashboard", "Your dashboard"),
];
/// Going back's steps: the newest part first.
pub const BACK: &[(&str, &str)] = &[("dashboard", "Your dashboard"), ("services", "Builds, deploys and alerts"), ("router", "The router")];

/// What a release says about itself beyond its files (deploy/release/release.json): what the
/// install costs a month before apps' traffic, the oldest CLI that may change an install running
/// it, and what's new. Built into the CLI and the upgrader of that release.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct About {
    #[serde(default)]
    pub monthly_usd: u32,
    #[serde(default)]
    pub min_cli: String,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// This build's release's [`About`]. Its oldest CLI is never newer than this build (a release
/// bumps its version as it's published).
pub fn about() -> About {
    let mut about: About = serde_json::from_str(include_str!("../../../../deploy/release/release.json")).expect("deploy/release/release.json is JSON");
    if !is_version(&about.min_cli) || newer(&about.min_cli, version()) {
        about.min_cli = version().to_owned();
    }
    about
}

/// This build's version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// A version's numbers and its pre-release part (`0.2.0-test.1`), for comparing.
fn parse(version: &str) -> Option<([u64; 3], Option<&str>)> {
    let version = version.trim().trim_start_matches('v');
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut numbers = [0u64; 3];
    let mut parts = core.split('.');
    for n in &mut numbers {
        *n = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((numbers, pre))
}

/// Whether `a` is a version newer than `b`. A pre-release comes before its release.
pub fn newer(a: &str, b: &str) -> bool {
    match (parse(a), parse(b)) {
        (Some((x, xp)), Some((y, yp))) => match x.cmp(&y) {
            std::cmp::Ordering::Equal => match (xp, yp) {
                (None, Some(_)) => true,
                (Some(xp), Some(yp)) => pre_order(xp, yp).is_gt(),
                _ => false,
            },
            order => order.is_gt(),
        },
        _ => false,
    }
}

/// Two pre-releases' order, as semver has it: dot by dot, numbers as numbers and before words,
/// so rc.10 comes after rc.9.
fn pre_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.split('.'), b.split('.'));
    loop {
        match (x.next(), y.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) => {
                let order = match (p.parse::<u64>(), q.parse::<u64>()) {
                    (Ok(m), Ok(n)) => m.cmp(&n),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => p.cmp(q),
                };
                if order.is_ne() {
                    return order;
                }
            }
        }
    }
}

/// Whether `version` reads as a version: what an owner may ask for, and what goes in paths.
pub fn is_version(version: &str) -> bool {
    parse(version).is_some() && version.len() <= 40 && version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// What a release runs as: each part's code, by where it is in the install.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Parts {
    pub version: String,
    #[serde(default)]
    pub commit: String,
    /// The release file's SHA-256, for a published release.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release_sha256: String,
    pub router_sha256: String,
    pub control_key: String,
    pub notify_key: String,
    pub guard_key: String,
    pub image_key: String,
    pub screenshot_key: String,
    pub builder_image: String,
    pub vector_key: String,
    pub vector_sha256: String,
    /// The release's built dashboard, while it waits to be published.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub web_built_key: String,
    /// forkrail-web's production deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard: Option<String>,
    /// What the log server and the router were last set up with ([`analytics_setup`],
    /// [`router_setup`]): set up again only when it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analytics_setup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_setup: Option<String>,
    /// What a newer release adds, kept as it is.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

const PART_KEYS: [&str; 13] =
    ["version", "commit", "release_sha256", "router_sha256", "control_key", "notify_key", "guard_key", "image_key", "screenshot_key", "builder_image", "vector_key", "vector_sha256", "web_built_key"];

impl Parts {
    /// From the release step's outputs (the installer's and an upgrade's are the same).
    pub fn from_outputs(outputs: &BTreeMap<String, String>) -> Self {
        let get = |k: &str| outputs.get(k).cloned().unwrap_or_default();
        Parts {
            version: get("version"),
            commit: get("commit"),
            release_sha256: get("release_sha256"),
            router_sha256: get("router_sha256"),
            control_key: get("control_key"),
            notify_key: get("notify_key"),
            guard_key: get("guard_key"),
            image_key: get("image_key"),
            screenshot_key: get("screenshot_key"),
            builder_image: get("builder_image"),
            vector_key: get("vector_key"),
            vector_sha256: get("vector_sha256"),
            web_built_key: get("web_built_key"),
            ..Default::default()
        }
    }

    /// Into the installer's record of its release step, so `forkrail install` knows what runs.
    fn write_outputs(&self, outputs: &mut BTreeMap<String, String>) {
        let value = |k: &str| -> String {
            match k {
                "version" => self.version.clone(),
                "commit" => self.commit.clone(),
                "release_sha256" => self.release_sha256.clone(),
                "router_sha256" => self.router_sha256.clone(),
                "control_key" => self.control_key.clone(),
                "notify_key" => self.notify_key.clone(),
                "guard_key" => self.guard_key.clone(),
                "image_key" => self.image_key.clone(),
                "screenshot_key" => self.screenshot_key.clone(),
                "builder_image" => self.builder_image.clone(),
                "vector_key" => self.vector_key.clone(),
                "vector_sha256" => self.vector_sha256.clone(),
                _ => String::new(),
            }
        };
        for key in PART_KEYS {
            let v = value(key);
            if v.is_empty() {
                outputs.remove(key);
            } else {
                outputs.insert(key.to_owned(), v);
            }
        }
    }

    /// Whether every part's code is named: what a step needs to put it in place.
    fn whole(&self) -> bool {
        [&self.router_sha256, &self.control_key, &self.notify_key, &self.guard_key, &self.image_key, &self.screenshot_key, &self.builder_image, &self.vector_key].iter().all(|v| !v.is_empty())
    }
}

/// What the install runs (state/release.json): written by `forkrail install` and upgrades alone.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    /// The oldest CLI that may change this install: an older one would drop what it doesn't know.
    #[serde(default)]
    pub min_cli: String,
    #[serde(default)]
    pub at_ms: u64,
    pub now: Parts,
    /// What ran before the last upgrade, for going back. None once gone back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Parts>,
    /// `previous`'s `min_cli`, which going back puts back.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub previous_min_cli: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A step of a run, as the dashboard shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepView {
    pub id: String,
    pub title: String,
    /// waiting, running, done, skipped (nothing to change) or failed.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs: Option<u64>,
}

/// What stopped a run, for people.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stopped {
    pub step: String,
    pub action: String,
    pub cause: String,
    pub fix: String,
    pub said: String,
}

impl From<&Problem> for Stopped {
    fn from(p: &Problem) -> Self {
        Stopped { step: p.step.clone(), action: p.action.clone(), cause: p.cause.clone(), fix: upgrade_fix(&p.fix), said: shortened(&p.said) }
    }
}

/// A fix the installer's steps give, for an upgrade: running the upgrade again is what carries on.
fn upgrade_fix(fix: &str) -> String {
    fix.replace("`forkrail install`", "`forkrail upgrade`").replace("forkrail install ", "forkrail upgrade ")
}

/// What AWS said, cut to what a person reads: the whole of it is in the log.
fn shortened(said: &str) -> String {
    const MAX: usize = 600;
    if said.chars().count() <= MAX {
        return said.to_owned();
    }
    let cut: String = said.chars().take(MAX).collect();
    format!("{cut}… (the rest is in the log)")
}

/// An upgrade or a going back, as it goes (state/upgrade.json).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    /// upgrade or back.
    pub op: String,
    pub from: String,
    pub to: String,
    /// running, done or failed.
    pub state: String,
    /// Who asked: a dashboard login, or "terminal (<who>)".
    pub by: String,
    /// terminal or account.
    pub place: String,
    pub started_ms: u64,
    pub beat_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    pub steps: Vec<StepView>,
    #[serde(default)]
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<Stopped>,
    /// What ran when it started.
    pub before: Parts,
    /// What runs once it's done: known from the start going back, once copied upgrading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Parts>,
    /// Each finished (or paused) step's outputs.
    #[serde(default)]
    pub outputs: BTreeMap<String, BTreeMap<String, String>>,
    /// The published release it takes, once its signature or the CLI said which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// The next invocation of the upgrader that may take the run over (it's handed over).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baton: Option<String>,
    /// The code the upgrader was handed over to, after the release step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_usd: Option<u32>,
    #[serde(default)]
    pub notes: Vec<String>,
    /// Going back from an upgrade that stopped partway: that upgrade's id. Its release was never
    /// noted as running, so what's noted stays as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Where a release is copied from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub url: String,
    pub sha256: String,
}

impl Run {
    fn running(&self) -> bool {
        self.state == "running"
    }
    fn stale(&self, now: u64) -> bool {
        now.saturating_sub(self.beat_ms) > STALE_MS
    }
    fn step_mut(&mut self, id: &str) -> Option<&mut StepView> {
        self.steps.iter_mut().find(|s| s.id == id)
    }
}

/// The newest run, as a deployment of the dashboard needs it: whichever release wrote it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Moving {
    op: String,
    to: String,
    state: String,
    beat_ms: u64,
    finished_ms: Option<u64>,
}

impl Moving {
    /// Why a change of the dashboard asked for at `asked` gives way to this run, at `now`: it's
    /// going, or it went on after the asking. What's asked for after it ended doesn't.
    fn over(&self, asked: u64, now: u64) -> Option<String> {
        let back = self.op == "back";
        if self.state == "running" && now.saturating_sub(self.beat_ms) <= STALE_MS {
            let doing = if back { "going back" } else { "upgrading" };
            return Some(format!("forkrail is {doing} to {} now, and its dashboard with it: try again once that's done (Settings > Updates shows it)", self.to));
        }
        let ran = match (back, self.state == "done") {
            (true, true) => "went back",
            (true, false) => "was going back",
            (false, true) => "was upgraded",
            (false, false) => "was being upgraded",
        };
        (asked < self.finished_ms.unwrap_or(self.beat_ms)).then(|| format!("forkrail {ran} to {} after this was asked for, and its dashboard with it: ask again if this should still happen", self.to))
    }
}

/// Why `project`'s production may not change as someone asked at `asked` (Unix ms): it's the
/// dashboard, and forkrail is being upgraded or gone back, or was since. The dashboard comes with
/// its release, so another one put live meanwhile would be left running on an engine it isn't
/// for. The upgrade's own changes (`Ctx::upgrading`) go ahead.
pub async fn dashboard_taken(ctx: &crate::deploy::Ctx, project: &str, asked: u64) -> Result<Option<String>> {
    if project != DASHBOARD_PROJECT || ctx.upgrading {
        return Ok(None);
    }
    let run = ctx.store.get_value::<Moving>(UPGRADE_KEY).await.context("reading whether forkrail is being upgraded")?;
    Ok(run.and_then(|r| r.over(asked, now_ms())))
}

/// `dashboard_taken`, as a refusal.
pub async fn refuse_dashboard(ctx: &crate::deploy::Ctx, project: &str, asked: u64) -> Result<()> {
    match dashboard_taken(ctx, project, asked).await? {
        Some(why) => bail!(why),
        None => Ok(()),
    }
}

/// An S3 object's JSON and its ETag, or None.
async fn read_json<T: serde::de::DeserializeOwned>(s3: &aws_sdk_s3::Client, bucket: &str, key: &str) -> Result<Option<(T, String)>, String> {
    match s3.get_object().bucket(bucket).key(key).send().await {
        Ok(out) => {
            let etag = out.e_tag().unwrap_or_default().to_owned();
            let bytes = out.body.collect().await.map_err(|e| e.to_string())?.into_bytes();
            let value = serde_json::from_slice(&bytes).map_err(|e| format!("{key}: {e}"))?;
            Ok(Some((value, etag)))
        }
        Err(e) => {
            let text = aws_text(&e);
            if text.contains("NoSuchKey") { Ok(None) } else { Err(text) }
        }
    }
}

/// How a write is made: over anything, only where nothing is, or only over the version read.
enum When<'a> {
    Always,
    Absent,
    Is(&'a str),
}

enum PutError {
    /// Someone else wrote it since.
    Taken,
    Failed(String),
}

async fn put_json<T: Serialize>(s3: &aws_sdk_s3::Client, bucket: &str, key: &str, value: &T, when: When<'_>) -> Result<String, PutError> {
    let body = serde_json::to_vec_pretty(value).expect("serializes");
    let mut put = s3.put_object().bucket(bucket).key(key).content_type("application/json").body(body.into());
    put = match when {
        When::Always => put,
        When::Absent => put.if_none_match("*"),
        When::Is(etag) => put.if_match(etag),
    };
    match put.send().await {
        Ok(out) => Ok(out.e_tag().unwrap_or_default().to_owned()),
        Err(e) => {
            let text = aws_text(&e);
            if text.contains("PreconditionFailed") || text.contains("ConditionalRequestConflict") { Err(PutError::Taken) } else { Err(PutError::Failed(text)) }
        }
    }
}

/// What the install runs: state/release.json, else (an install from before upgrades) what the
/// installer's record says it copied.
pub async fn installed(s3: &aws_sdk_s3::Client, bucket: &str, record: &Record) -> Result<Installed, String> {
    if let Some((installed, _)) = read_json::<Installed>(s3, bucket, RELEASE_KEY).await? {
        return Ok(installed);
    }
    let outputs = record.steps.get("release").map(|d| d.outputs.clone()).unwrap_or_default();
    let mut now = Parts::from_outputs(&outputs);
    if now.version.is_empty() {
        now.version.clone_from(&record.forkrail);
    }
    // Long published and deleted after the install.
    now.web_built_key.clear();
    Ok(Installed { version: now.version.clone(), min_cli: String::new(), at_ms: record.finished_ms.unwrap_or_default(), now, previous: None, previous_min_cli: String::new(), extra: Map::new() })
}

/// Refuses this CLI where the install needs a newer one (state/release.json `min_cli`): an older
/// CLI would write the install's records without what it doesn't know of them.
pub async fn refuse_older_cli(config: &SdkConfig, bucket: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Needs {
        #[serde(default)]
        version: String,
        #[serde(default)]
        min_cli: String,
    }
    let s3 = aws_sdk_s3::Client::new(config);
    // Not readable (an install from before upgrades, or a role that can't read it): nothing to check.
    let Ok(Some((needs, _))) = read_json::<Needs>(&s3, bucket, RELEASE_KEY).await else { return Ok(()) };
    match too_old(&needs.version, &needs.min_cli, version()) {
        Some(why) => bail!("{why}"),
        None => Ok(()),
    }
}

/// The oldest CLI allowed once a run finishes, and the one noted for going back: going forward,
/// the new release's (`release_min`) with what was allowed kept for going back; going back, what
/// was kept.
fn min_clis(back: bool, noted: &Installed, release_min: String) -> (String, String) {
    if back { (noted.previous_min_cli.clone(), String::new()) } else { (release_min, noted.min_cli.clone()) }
}

/// Why a CLI of version `cli` may not take an install back from `from`: going back applies the
/// CLI's own templates, so an older CLI would take away what `from`'s templates added (and the
/// data in it).
fn cli_behind(from: &str, cli: &str) -> Option<String> {
    newer(from, cli).then(|| format!("this install runs forkrail {from}, newer than this CLI ({cli}): going back needs forkrail {from}'s CLI or newer. Update it: curl -fsSL https://forkrail.com/install | sh"))
}

/// Why a CLI of version `cli` may not change an install running `installed`, which needs `min_cli`.
fn too_old(installed: &str, min_cli: &str, cli: &str) -> Option<String> {
    newer(min_cli, cli).then(|| {
        format!("this install runs forkrail {installed}, which needs forkrail {min_cli} or newer; this CLI is {cli}. Update it: curl -fsSL https://forkrail.com/install | sh")
    })
}

/// After `forkrail install` finished: what it installed, in state/release.json, with the
/// dashboard's deployment.
pub async fn record_install(cx: &Cx) -> Result<(), Problem> {
    let s3 = aws_sdk_s3::Client::new(&cx.config);
    let bucket = cx.bucket();
    if matches!(read_json::<Value>(&s3, &bucket, RELEASE_KEY).await, Ok(Some(_))) {
        return Ok(());
    }
    let mut now = Parts::from_outputs(&cx.record.steps.get("release").map(|d| d.outputs.clone()).unwrap_or_default());
    now.web_built_key.clear();
    now.dashboard = dashboard_deployment(cx).await.ok().flatten();
    now.analytics_setup = Some(analytics_setup());
    let about = about();
    let installed = Installed { version: now.version.clone(), min_cli: about.min_cli, at_ms: now_ms(), now, previous: None, previous_min_cli: String::new(), extra: Map::new() };
    put_json(&s3, &bucket, RELEASE_KEY, &installed, When::Always).await.map_err(|e| match e {
        PutError::Taken => unreachable!("an unconditional write"),
        PutError::Failed(said) => steps::problem("dashboard", "saving which release runs", said, "The install is done, but its release couldn't be noted for upgrades.", "Run `forkrail install` again."),
    })?;
    Ok(())
}

/// What the log server is set up with: its files and ClickHouse's version.
pub fn analytics_setup() -> String {
    let mut hash = Sha256::new();
    for (name, body) in boxes::ANALYTICS_FILES {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(body.as_bytes());
        hash.update([0]);
    }
    hash.update(boxes::CLICKHOUSE_VERSION.as_bytes());
    forkrail_common::hex(&hash.finalize())[..16].to_owned()
}

/// What the router is set up with: its files, its settings, its binary and Vector.
fn router_setup(env_file: &str, parts: &Parts) -> String {
    let mut hash = Sha256::new();
    for (name, body) in boxes::ROUTER_FILES {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(body.as_bytes());
        hash.update([0]);
    }
    for value in [env_file, &parts.router_sha256, &parts.vector_key, &parts.vector_sha256] {
        hash.update(value.as_bytes());
        hash.update([0]);
    }
    forkrail_common::hex(&hash.finalize())[..16].to_owned()
}

/// forkrail-web's production deployment.
async fn dashboard_deployment(cx: &Cx) -> Result<Option<String>> {
    let ctx = crate::deploy::Ctx::connect(cx.config.clone(), cx.region(), Some(&cx.bucket())).await?;
    let project: Option<crate::state::Project> = ctx.store.get_value(&crate::state::project_key(DASHBOARD_PROJECT)).await?;
    Ok(project.and_then(|p| p.production))
}

/// How a step ended: done, or (in the account, short of time) to be continued by the next
/// invocation with these outputs.
enum Ended {
    Done(BTreeMap<String, String>),
    Skipped(BTreeMap<String, String>),
    Paused(BTreeMap<String, String>),
}

/// What a step works from: a copy of the run's settled parts.
struct Job {
    op: String,
    before: Parts,
    after: Option<Parts>,
    source: Option<Source>,
    /// The step's own outputs from an invocation that paused it.
    prior: BTreeMap<String, String>,
    /// In the account: when the invocation must have stopped.
    until: Option<Instant>,
    account: bool,
}

impl Job {
    fn after(&self, step: &str) -> Result<&Parts, Problem> {
        self.after.as_ref().filter(|p| p.whole()).ok_or_else(|| {
            steps::problem(step, "reading what the upgrade copied", "no release in the run", "The upgrade lost track of the release it copied.", "Start the upgrade again: it copies the release again.")
        })
    }
}

/// The time a step needs left in an invocation before it starts, in the account.
fn needs(step: &str) -> Duration {
    Duration::from_secs(match step {
        // The copy goes on across invocations; it only starts with time to see it start.
        "release" => 4 * 60,
        "analytics" => 13 * 60,
        "router" => 12 * 60,
        _ => 8 * 60,
    })
}

/// A run being driven, by a terminal or the upgrader.
pub struct Driver {
    pub cx: Cx,
    pub run: Run,
    etag: String,
    s3: aws_sdk_s3::Client,
    lines: Arc<Mutex<Vec<String>>>,
    until: Option<Instant>,
    account: bool,
}

/// How a drive ended.
pub enum Drove {
    Done,
    /// Out of time in this invocation: the next one goes on.
    Paused,
    /// The release step finished and the upgrader's code is now the release's: the next
    /// invocation goes on with it.
    HandedOver,
}

impl Driver {
    fn bucket(&self) -> String {
        self.cx.bucket()
    }

    /// Writes the run, over the version this driver wrote last. Another writer since: the run
    /// isn't this driver's any more.
    async fn save(&mut self) -> Result<(), Problem> {
        save(&self.s3, &self.bucket(), &mut self.run, &mut self.etag, &self.lines).await
    }

    /// Runs the steps that aren't done, then finishes.
    pub async fn drive(&mut self) -> Result<Drove, Problem> {
        let titles: Vec<(&'static str, &'static str)> = if self.run.op == "back" { BACK.to_vec() } else { UP.to_vec() };
        self.cx.report.send(Event::Plan(titles.clone()));
        for &(id, _) in &titles {
            let state = self.run.steps.iter().find(|s| s.id == id).map(|s| s.state.clone()).unwrap_or_default();
            if state == "done" || state == "skipped" {
                self.cx.report.send(Event::Finished { id, skipped: true, secs: 0 });
                continue;
            }
            if let Some(until) = self.until
                && until.saturating_duration_since(Instant::now()) < needs(id)
            {
                return Ok(Drove::Paused);
            }
            // In the account, every step after the release runs on the release's own code (its
            // templates and steps): a run carried on after its release step (Try again, a run a
            // terminal started, a hand-over that failed) hands over first.
            if id != "release" && self.account && self.run.op == "upgrade" {
                match self.hand_over().await {
                    Ok(true) => return Ok(Drove::HandedOver),
                    Ok(false) => {}
                    Err(problem) => return self.failed(id, problem, 0).await,
                }
            }
            // The dashboard from before is noted before anything changes, so going back finds
            // it even if this is cut off after the new one is published.
            if id == "dashboard"
                && self.run.op == "upgrade"
                && !self.run.outputs.get(id).is_some_and(|o| o.contains_key("before"))
                && let Ok(Some(before)) = dashboard_deployment(&self.cx).await
            {
                self.run.outputs.entry(id.to_owned()).or_default().insert("before".to_owned(), before);
            }
            if let Some(view) = self.run.step_mut(id) {
                view.state = "running".into();
            }
            self.save().await?;
            self.cx.report.send(Event::Started(id));
            let job = Job {
                op: self.run.op.clone(),
                before: self.run.before.clone(),
                after: self.run.after.clone(),
                source: self.run.source.clone(),
                prior: self.run.outputs.get(id).cloned().unwrap_or_default(),
                until: self.until.map(|u| u - Duration::from_secs(45)),
                account: self.account,
            };
            let at = Instant::now();
            let mut step_report = self.cx.clone();
            step_report.report = self.cx.report.for_step(id);
            let result = {
                let Driver { s3, run, etag, lines, .. } = self;
                let bucket = step_report.bucket();
                let work = one(&step_report, id, &job);
                tokio::pin!(work);
                loop {
                    tokio::select! {
                        result = &mut work => break result,
                        () = tokio::time::sleep(BEAT) => {
                            if let Err(problem) = save(s3, &bucket, run, etag, lines).await {
                                break Err(problem);
                            }
                        }
                    }
                }
            };
            let secs = at.elapsed().as_secs();
            match result {
                Ok(Ended::Paused(outputs)) => {
                    self.run.outputs.insert(id.to_owned(), outputs);
                    if let Some(view) = self.run.step_mut(id) {
                        view.state = "waiting".into();
                    }
                    self.save().await?;
                    return Ok(Drove::Paused);
                }
                Ok(ended) => {
                    let (outputs, skipped) = match ended {
                        Ended::Done(o) => (o, false),
                        Ended::Skipped(o) => (o, true),
                        Ended::Paused(_) => unreachable!(),
                    };
                    if id == "release" && self.run.op == "upgrade" {
                        let mut after = Parts::from_outputs(&outputs);
                        after.analytics_setup = None;
                        self.run.after = Some(after);
                    }
                    self.run.outputs.insert(id.to_owned(), outputs);
                    if let Some(view) = self.run.step_mut(id) {
                        view.state = if skipped { "skipped" } else { "done" }.into();
                        view.secs = Some(secs);
                    }
                    self.save().await?;
                    self.cx.report.send(Event::Finished { id, skipped, secs });
                    if id == "release" && self.account {
                        match self.hand_over().await {
                            Ok(true) => return Ok(Drove::HandedOver),
                            Ok(false) => {}
                            // The release is in place; the step after it is what stopped.
                            Err(problem) => return self.failed("access", problem, 0).await,
                        }
                    }
                }
                Err(problem) => return self.failed(id, problem, secs).await,
            }
        }
        self.finish().await?;
        Ok(Drove::Done)
    }

    /// Step `id` stopped with `problem`: the run is noted as stopped there, for Try again.
    async fn failed(&mut self, id: &str, problem: Problem, secs: u64) -> Result<Drove, Problem> {
        self.cx.report.send(Event::Failed(problem.clone()));
        if let Some(view) = self.run.step_mut(id) {
            view.state = "failed".into();
            view.secs = Some(secs);
        }
        self.run.state = "failed".into();
        self.run.problem = Some(Stopped::from(&problem));
        self.run.finished_ms = Some(now_ms());
        let _ = self.save().await;
        Err(problem)
    }

    /// In the account, after the release step: the upgrader takes the release's code, which runs
    /// the steps after (it knows the release's own templates and steps). Whether it did.
    async fn hand_over(&mut self) -> Result<bool, Problem> {
        let Some(key) = self.run.after.as_ref().map(|a| a.control_key.clone()) else { return Ok(false) };
        if self.run.handed_to.as_deref() == Some(key.as_str()) {
            return Ok(false);
        }
        let lambda = aws_sdk_lambda::Client::new(&self.cx.config);
        let function = std::env::var("AWS_LAMBDA_FUNCTION_NAME").unwrap_or_else(|_| forkrail_common::install::UPGRADER_FUNCTION.to_owned());
        let bucket = self.bucket();
        self.cx.report.note(format!("     The upgrader now runs {}'s own code for the rest.", self.run.to));
        self.cx
            .call("services", "giving the upgrader the new release's code", || lambda.update_function_code().function_name(&function).s3_bucket(&bucket).s3_key(&key).send().map_err_text())
            .await?;
        // The code is in place once Lambda says so. The run's beat goes on meanwhile, so no one
        // takes it for stopped (STALE_MS).
        for tries in 0..60 {
            if tries > 0 && tries % 5 == 0 {
                self.save().await?;
            }
            let config = lambda.get_function_configuration().function_name(&function).send().await.ok();
            let status = config.as_ref().and_then(|c| c.last_update_status()).map(|s| s.as_str().to_owned()).unwrap_or_default();
            match status.as_str() {
                "Successful" => break,
                "Failed" => {
                    return Err(steps::problem(
                        "services",
                        "giving the upgrader the new release's code",
                        config.and_then(|c| c.last_update_status_reason().map(str::to_owned)).unwrap_or_default(),
                        "Lambda couldn't take the new release's code for the upgrader.",
                        "Run `forkrail upgrade` from a terminal, or try again.",
                    ));
                }
                _ => tokio::time::sleep(Duration::from_secs(3)).await,
            }
        }
        self.run.handed_to = Some(key);
        Ok(true)
    }

    /// The run is done: what runs now is noted (state/release.json, the installer's record).
    async fn finish(&mut self) -> Result<(), Problem> {
        let back = self.run.op == "back";
        if self.run.undoes.is_some() {
            // The stopped upgrade's release was never noted as running: what's noted runs again.
            self.run.state = "done".into();
            self.run.finished_ms = Some(now_ms());
            self.run.problem = None;
            return self.save().await;
        }
        let Some(mut now) = self.run.after.clone() else {
            return Err(steps::problem("dashboard", "finishing", "no release in the run", "The upgrade lost track of the release it copied.", "Start it again."));
        };
        now.web_built_key.clear();
        let out = |step: &str, key: &str| self.run.outputs.get(step).and_then(|o| o.get(key)).cloned();
        now.dashboard = out("dashboard", "after").or(now.dashboard);
        now.router_setup = out("router", "router_setup").or(now.router_setup.clone());
        now.analytics_setup = if back { self.run.before.analytics_setup.clone() } else { out("analytics", "analytics_setup").or(self.run.before.analytics_setup.clone()) };
        let mut before = self.run.before.clone();
        before.dashboard = out("dashboard", "before").or(before.dashboard);
        let about = about();
        let bucket = self.bucket();
        // The oldest CLI the release that runs next allows: this code's (the new release's) going
        // forward, the one before's going back, as it was noted when it ran.
        let noted = read_json::<Installed>(&self.s3, &bucket, RELEASE_KEY).await.ok().flatten().map(|(i, _)| i).unwrap_or_default();
        let (min_cli, previous_min_cli) = min_clis(back, &noted, about.min_cli);
        let installed = Installed {
            version: now.version.clone(),
            min_cli,
            at_ms: now_ms(),
            previous: if back { None } else { Some(before) },
            previous_min_cli,
            now: now.clone(),
            extra: Map::new(),
        };
        put_json(&self.s3, &bucket, RELEASE_KEY, &installed, When::Always).await.map_err(|e| match e {
            PutError::Taken => unreachable!("an unconditional write"),
            PutError::Failed(said) => steps::problem("dashboard", "saving which release runs", said, "Every part runs the new release, but that couldn't be noted.", "Run `forkrail upgrade` again: it finds nothing left to change and notes it."),
        })?;
        // The installer's record: what its release step copied is what runs now.
        let mut record = self.cx.record.clone();
        if let Some((fresh, _)) = read_json::<Record>(&self.s3, &bucket, RECORD_KEY).await.ok().flatten() {
            record = fresh;
        }
        record.forkrail.clone_from(&now.version);
        let mut outputs = record.steps.get("release").map(|d| d.outputs.clone()).unwrap_or_default();
        now.write_outputs(&mut outputs);
        outputs.remove("web_built_key");
        record.finish("release", now_ms(), outputs);
        let _ = put_json(&self.s3, &bucket, RECORD_KEY, &record, When::Always).await;
        self.run.state = "done".into();
        self.run.finished_ms = Some(now_ms());
        self.run.problem = None;
        self.save().await
    }
}

/// Writes `run` (with its latest lines and a new beat) over `etag`, the version last written.
async fn save(s3: &aws_sdk_s3::Client, bucket: &str, run: &mut Run, etag: &mut String, lines: &Arc<Mutex<Vec<String>>>) -> Result<(), Problem> {
    run.beat_ms = now_ms();
    {
        let lines = lines.lock().expect("lines");
        let skip = lines.len().saturating_sub(LINES);
        run.lines = lines[skip..].to_vec();
    }
    match put_json(s3, bucket, UPGRADE_KEY, run, When::Is(etag)).await {
        Ok(new) => {
            *etag = new;
            Ok(())
        }
        Err(PutError::Taken) => Err(Problem {
            step: "Upgrade".into(),
            action: "keeping the upgrade's progress".into(),
            said: format!("{UPGRADE_KEY} changed under this upgrade"),
            cause: "Another upgrade took this one over (from the dashboard or another terminal).".into(),
            fix: "Let that one finish: the dashboard's Settings > Updates shows it.".into(),
            link: None,
        }),
        Err(PutError::Failed(said)) => Err(steps::problem("dashboard", "keeping the upgrade's progress", said, "The install's bucket refused the upgrade's progress.", "Run the upgrade again: it carries on.")),
    }
}

/// Step `id`'s work.
async fn one(cx: &Cx, id: &str, job: &Job) -> Result<Ended, Problem> {
    match id {
        "release" => {
            // Going back runs the builder image that runs now: kept from here on, before the
            // new one is copied, and the new one with it.
            keep_image(cx, &job.before.builder_image, rel::KEEP_BEFORE).await;
            let ended = release(cx, job).await?;
            if let Ended::Done(outputs) = &ended {
                keep_image(cx, outputs.get("builder_image").map_or("", String::as_str), rel::KEEP_NEWEST).await;
            }
            Ok(ended)
        }
        "access" => access(cx, job).await,
        "analytics" => analytics(cx, job).await,
        "router" => router(cx, job).await,
        "services" => services(cx, job).await,
        "dashboard" => dashboard(cx, job).await,
        other => unreachable!("no step {other}"),
    }
}

/// Keeps a builder image from expiring in the install's registry, which has only the newest few
/// (deploy/install/registry.yaml). The upgrade goes on without: it matters many releases later.
async fn keep_image(cx: &Cx, image: &str, tag: &str) {
    if image.is_empty() {
        return;
    }
    if let Err(why) = rel::tag_image(&aws_sdk_ecr::Client::new(&cx.config), "forkrail-builder", image, tag).await {
        cx.report.note(format!("     warning: the builder's image couldn't be marked as one to keep ({tag}): {why}"));
    }
}

/// The release, copied into the account: from a release folder (`--release`), else from where it's
/// published, by the account itself (in a terminal, uploaded from here when the account can't).
async fn release(cx: &Cx, job: &Job) -> Result<Ended, Problem> {
    let registry = cx.stack("release", "registry", &[]).await?;
    let repository_uri = registry.get("RepositoryUri").cloned().unwrap_or_else(|| format!("{}.dkr.ecr.{}.amazonaws.com/forkrail-builder", cx.account(), cx.region()));
    if cx.release.is_some() {
        let release = steps::open_release(cx, "release")?;
        return Ok(Ended::Done(steps::upload_folder(cx, &release, &repository_uri, true).await?));
    }
    let Some(source) = &job.source else {
        return Err(steps::problem("release", "finding the release", "no release named", "The upgrade wasn't told which release to take.", "Start it again."));
    };
    let version = job.after.as_ref().map(|a| a.version.clone()).filter(|v| !v.is_empty()).unwrap_or_default();
    let started = match (job.prior.get("copy_prefix"), job.prior.get("copy_status")) {
        (Some(prefix), Some(status_key)) => copier::Started { prefix: prefix.clone(), status_key: status_key.clone() },
        _ => match copier::start(cx, &source.url, &version, &source.sha256).await {
            Ok(started) => started,
            Err(why) if !job.account => return here(cx, source, &version, &repository_uri, &why).await,
            Err(why) => return Err(copy_failed(&why)),
        },
    };
    let mut outputs = match copier::finish(cx, &started, job.until).await {
        Ok(Some(copied)) => steps::from_copy(cx, &copied, &repository_uri, true).await?,
        Ok(None) => return Ok(Ended::Paused(BTreeMap::from([("copy_prefix".to_owned(), started.prefix), ("copy_status".to_owned(), started.status_key)]))),
        Err(why) if !job.account => return here(cx, source, &version, &repository_uri, &why).await,
        Err(why) => return Err(copy_failed(&why)),
    };
    outputs.insert("release_sha256".into(), source.sha256.clone());
    Ok(Ended::Done(outputs))
}

fn copy_failed(why: &str) -> Problem {
    steps::problem("release", "copying the release into your account", why, "Your account couldn't download the new release.", "Try again in a few minutes; if it stops here again, run `forkrail upgrade` from a terminal.")
}

/// The release downloaded here and uploaded, as the installer does when the account can't copy it.
async fn here(cx: &Cx, source: &Source, version: &str, repository_uri: &str, why: &str) -> Result<Ended, Problem> {
    cx.report.note(format!("     Your account couldn't download forkrail itself ({why}), so this computer downloads it and copies it up instead."));
    let dir = download::fetch(&cx.report, &source.url, &source.sha256)
        .await
        .map_err(|e| steps::problem("release", &format!("downloading forkrail {version}"), format!("{e:#}"), "forkrail's release couldn't be downloaded.", "Check this computer's internet connection, then run `forkrail upgrade` again."))?;
    let release = Release::open(&dir).map_err(|e| steps::problem("release", "reading the downloaded release", format!("{e:#}"), "The download is incomplete.", "Run `forkrail upgrade` again."))?;
    let mut outputs = steps::upload_folder(cx, &release, repository_uri, true).await?;
    outputs.insert("release_sha256".into(), source.sha256.clone());
    Ok(Ended::Done(outputs))
}

/// The stacks that hold no code, to the release's templates. Parameters keep their values; new
/// ones take the template's defaults. Then what the installer sets outside stacks, as a fresh
/// install of this release would have it (every one safe to set again).
async fn access(cx: &Cx, job: &Job) -> Result<Ended, Problem> {
    // The upgrader's own rights first, as the release has them: in the account, what follows runs
    // with them. Its code is the release's already (the release step handed it over).
    let config = cx.config.clone();
    if cx.call("access", "looking for the upgrader", || stacks::exists(&config, "upgrade")).await? {
        let after = job.after("access")?;
        cx.stack("access", "upgrade", &[("CodeKey", after.control_key.clone())]).await?;
        // IAM takes a few seconds to apply a role's new policy everywhere.
        if job.account {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }
    cx.stack("roles", "install-roles", &[]).await?;
    let names = ["install-secrets", "secrets", "registry", "state", "web", "schedules", "retention"];
    futures_util::future::try_join_all(names.iter().map(|name| cx.stack("roles", name, &[]))).await?;
    // Queues and workflows (0.3.0): made on an install from before them, before the router that
    // reads them starts. Its policies go onto control's and the routers' roles, which exist.
    let queues = steps::queues_parameters(cx, "roles").await?;
    let queues: Vec<(&str, String)> = queues.iter().map(|(k, v)| (*k, v.clone())).collect();
    cx.stack("roles", "queues", &queues).await?;
    // The bucket's lifecycle rules (optimized images, unused build caches and drains' tests expire).
    steps::bucket_rules(cx, &cx.bucket()).await?;
    // The dashboard's uploads from the browser (0.4.0).
    steps::upload_rule(cx, &cx.bucket()).await?;
    // The Files token key (files.rs), which an install from before Files lacks: made once, never
    // replaced (every store's tokens are made with it).
    let ssm = aws_sdk_ssm::Client::new(&cx.config);
    steps::put_secret(cx, &ssm, forkrail_common::files::TOKEN_KEY_PARAM, &forkrail_common::random_hex(32), false).await?;
    // The alerts topic's policy: an install from before 0.2.0 has SNS's own, which lets in the
    // roles that run apps and builds. Its alarms, Budgets and forkrail's own roles keep using it.
    if let Some(topic) = cx.record.output("services", "alerts_topic").map(str::to_owned) {
        let sns = aws_sdk_sns::Client::new(&cx.config);
        let policy = steps::alerts_topic_policy(&topic, cx.account(), &cx.caller.partition).to_string();
        cx.call("access", "keeping the alerts topic to its alarms", || sns.set_topic_attributes().topic_arn(&topic).attribute_name("Policy").attribute_value(&policy).send().map_err_text()).await?;
    }
    // The spending limit and the cost tag, where AWS keeps them, if the install has them.
    let billing = cx.config_in("us-east-1");
    for name in ["cost-tags", "spend-backstop"] {
        let config = billing.clone();
        let there = cx.call("protection", "looking for the spending limit", || stacks::exists(&config, name)).await?;
        if there {
            let config = billing.clone();
            cx.call("protection", &format!("updating {} (stack forkrail-{name}, us-east-1)", stacks::purpose(name)), || stacks::apply(&config, name, &[])).await?;
        }
    }
    Ok(Ended::Done(BTreeMap::new()))
}

/// The log server set up again, where its setup changed.
async fn analytics(cx: &Cx, job: &Job) -> Result<Ended, Problem> {
    let setup = analytics_setup();
    let outputs = BTreeMap::from([("analytics_setup".to_owned(), setup.clone())]);
    if job.before.analytics_setup.as_deref() == Some(setup.as_str()) {
        cx.report.note("     Its setup hasn't changed.");
        return Ok(Ended::Skipped(outputs));
    }
    let instance = steps::need(cx, "analytics", "analytics", "instance")?;
    let private = steps::need(cx, "analytics", "analytics", "private_ip")?;
    let public = steps::need(cx, "analytics", "analytics", "public_ip")?;
    let files = boxes::ANALYTICS_FILES.iter().map(|(n, b)| (*n, (*b).to_owned())).collect();
    let env = [("PUBLIC_IP", public), ("PRIVATE_IP", private), ("CLICKHOUSE_VERSION", boxes::CLICKHOUSE_VERSION.to_owned())];
    steps::set_up(cx, "analytics", &instance, "analytics", files, "analytics.sh", &env, if job.account { 12 } else { 20 }).await?;
    Ok(Ended::Done(outputs))
}

/// The router: `from`'s binary kept, `to`'s started blue/green, checked, and `from`'s put back if
/// it doesn't answer.
async fn router(cx: &Cx, job: &Job) -> Result<Ended, Problem> {
    let to = job.after("router")?;
    let from = &job.before;
    let env_file = steps::router_env(cx)?;
    let setup = router_setup(&env_file, to);
    let outputs = BTreeMap::from([("router_setup".to_owned(), setup.clone())]);
    if from.router_sha256 == to.router_sha256 && from.router_setup.as_deref() == Some(setup.as_str()) {
        cx.report.note("     The router hasn't changed.");
        return Ok(Ended::Skipped(outputs));
    }
    keep_router(cx, &from.router_sha256).await?;
    put_router(cx, &to.router_sha256).await?;
    let swapped = match set_up_router(cx, &env_file, to, job).await {
        Ok(()) => healthy(cx).await.map_err(|said| {
            steps::problem("router", "checking the new router", said, "The new router started but didn't answer as it should.", "Nothing more is needed: the router from before serves again. Open an issue with what it said.")
        }),
        Err(problem) => Err(problem),
    };
    if let Err(problem) = swapped {
        cx.report.note("     The new router isn't right, so the one from before is put back.");
        put_router(cx, &from.router_sha256).await?;
        set_up_router(cx, &env_file, from, job).await?;
        let mut problem = problem;
        problem.cause = format!("{} The router from before serves again.", problem.cause);
        return Err(problem);
    }
    if !regional_routers(cx).await.is_empty() {
        cx.report.note("     Routers you set up yourself in other regions take this router the next time they start: restart them one at a time to move them now.");
    }
    Ok(Ended::Done(outputs))
}

/// The routers in other regions (`forkrail regions add`), which the installer didn't make.
async fn regional_routers(cx: &Cx) -> Vec<String> {
    let Ok(ctx) = crate::deploy::Ctx::connect(cx.config.clone(), cx.region(), Some(&cx.bucket())).await else { return Vec::new() };
    let Ok(settings) = ctx.store.settings().await else { return Vec::new() };
    crate::regions::router_regions(cx.region(), &settings).into_iter().filter(|r| r != cx.region()).collect()
}

/// Keeps the running router binary at its [`steps::router_key`], to go back to.
async fn keep_router(cx: &Cx, sha256: &str) -> Result<(), Problem> {
    if sha256.is_empty() {
        return Ok(());
    }
    let s3 = aws_sdk_s3::Client::new(&cx.config);
    let bucket = cx.bucket();
    let key = steps::router_key(sha256);
    if s3.head_object().bucket(&bucket).key(&key).send().await.is_ok() {
        return Ok(());
    }
    let running = s3.head_object().bucket(&bucket).key(steps::ROUTER_KEY).send().await.ok().and_then(|h| h.metadata().and_then(|m| m.get("sha256").cloned()));
    if running.as_deref() != Some(sha256) {
        cx.report.note("     The running router's binary isn't the one the install noted, so going back can't take it.");
        return Ok(());
    }
    cx.call("router", "keeping the running router's binary", || {
        s3.copy_object().bucket(&bucket).key(&key).copy_source(format!("{bucket}/{}", steps::ROUTER_KEY)).metadata_directive(aws_sdk_s3::types::MetadataDirective::Copy).send().map_err_text()
    })
    .await?;
    Ok(())
}

/// Puts the binary `sha256` where routers take it at every start.
async fn put_router(cx: &Cx, sha256: &str) -> Result<(), Problem> {
    let s3 = aws_sdk_s3::Client::new(&cx.config);
    let bucket = cx.bucket();
    let from = steps::router_key(sha256);
    let current = s3.head_object().bucket(&bucket).key(steps::ROUTER_KEY).send().await.ok().and_then(|h| h.metadata().and_then(|m| m.get("sha256").cloned()));
    if current.as_deref() == Some(sha256) {
        return Ok(());
    }
    cx.call("router", "putting the router's binary in place", || {
        s3.copy_object()
            .bucket(&bucket)
            .key(steps::ROUTER_KEY)
            .copy_source(format!("{bucket}/{from}"))
            .metadata_directive(aws_sdk_s3::types::MetadataDirective::Replace)
            .metadata("sha256", sha256)
            .send()
            .map_err_text()
    })
    .await?;
    Ok(())
}

/// deploy/install/box/router.sh on the router, with `parts`' Vector: the binary at
/// `forkrail-router` starts beside the running one, which stops once it's ready.
async fn set_up_router(cx: &Cx, env_file: &str, parts: &Parts, job: &Job) -> Result<(), Problem> {
    let instance = steps::need(cx, "router", "router", "instance")?;
    let analytics = steps::need(cx, "router", "analytics", "private_ip")?;
    let mut files: Vec<(&str, String)> = boxes::ROUTER_FILES.iter().map(|(n, b)| (*n, (*b).to_owned())).collect();
    files.push(("router.env", env_file.to_owned()));
    let env = [("VECTOR_KEY", parts.vector_key.clone()), ("VECTOR_SHA256", parts.vector_sha256.clone()), ("CLICKHOUSE_URL", format!("http://{analytics}:8123"))];
    steps::set_up(cx, "router", &instance, "router", files, "router.sh", &env, if job.account { 10 } else { 15 }).await.map(drop)
}

/// Whether the router answers its health check over HTTP, and the dashboard over HTTPS through it.
async fn healthy(cx: &Cx) -> Result<(), String> {
    let ip = cx.record.output("router", "public_ip").unwrap_or_default().to_owned();
    let http = crate::fetch::Http::new().map_err(|e| format!("{e:#}"))?;
    let started = Instant::now();
    loop {
        let health = http.exchange(hyper::Method::GET, &format!("http://{ip}/_forkrail/health"), &[], None).await;
        let page = http.exchange(hyper::Method::GET, &format!("{}/sign-in", cx.record.dashboard_url()), &[], None).await;
        match (&health, &page) {
            (Ok((200, _)), Ok((status, _))) if serves(*status) => return Ok(()),
            _ => {
                let said = |r: &Result<(u16, bytes::Bytes)>| match r {
                    Ok((status, _)) => status.to_string(),
                    Err(e) => format!("{e:#}"),
                };
                if started.elapsed() > Duration::from_secs(90) {
                    return Err(format!("http://{ip}/_forkrail/health answered {}, {}/sign-in answered {}", said(&health), cx.record.dashboard_url(), said(&page)));
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// The functions' code: `to`'s, with control checked; `from`'s again if control doesn't answer.
async fn services(cx: &Cx, job: &Job) -> Result<Ended, Problem> {
    let to = job.after("services")?.clone();
    let upgrading = job.op != "back";
    apply_code(cx, &to, upgrading).await?;
    if let Err(said) = ping(cx).await {
        cx.report.note("     Control doesn't answer with the new code, so it goes back to the code it had.");
        cx.stack("services", "control", &[("CodeKey", job.before.control_key.clone())]).await?;
        return Err(steps::problem(
            "services",
            "checking the control function",
            said,
            "The control function didn't answer with the new release's code. It runs the code it had again.",
            "Go back (`forkrail upgrade --back`, or Go back in the dashboard) to put the rest back too, and open an issue with what it said.",
        ));
    }
    Ok(Ended::Done(BTreeMap::new()))
}

/// Every function stack with `parts`' code. The upgrader's own stack only `with_upgrader`: going
/// back keeps the newest upgrader, which knows both releases.
async fn apply_code(cx: &Cx, parts: &Parts, with_upgrader: bool) -> Result<(), Problem> {
    let code = |key: &String| [("CodeKey", key.clone())];
    let (control_code, notify_code, image_code, screenshot_code, guard_code) = (code(&parts.control_key), code(&parts.notify_key), code(&parts.image_key), code(&parts.screenshot_key), code(&parts.guard_key));
    let builder_image = [("ImageUri", parts.builder_image.clone())];
    let control = async {
        cx.stack("services", "control", &control_code).await?;
        let (retention, builder) = tokio::join!(cx.stack("services", "retention", &[]), cx.stack("services", "builder", &builder_image));
        retention?;
        builder?;
        if with_upgrader {
            cx.stack("services", "upgrade", &control_code).await?;
        }
        Ok::<_, Problem>(())
    };
    let (control, notify, image, screenshot, guard) = tokio::join!(
        control,
        cx.stack("services", "notify", &notify_code),
        cx.stack("services", "image", &image_code),
        cx.stack("services", "screenshot", &screenshot_code),
        cx.stack("services", "guard", &guard_code),
    );
    control?;
    notify?;
    image?;
    screenshot?;
    guard?;
    Ok(())
}

/// Control's answer to a ping, as the dashboard's calls reach it.
async fn ping(cx: &Cx) -> Result<(), String> {
    let lambda = aws_sdk_lambda::Client::new(&cx.config);
    let mut last = String::new();
    for _ in 0..3 {
        match lambda.invoke().function_name("forkrail-control").payload(Blob::new(br#"{"action":"ping","actor":"forkrail upgrade"}"#.to_vec())).send().await {
            Ok(out) => {
                let body: Value = out.payload().and_then(|p| serde_json::from_slice(p.as_ref()).ok()).unwrap_or_default();
                if out.function_error().is_none() && pinged(&body) {
                    return Ok(());
                }
                last = format!("{} {body}", out.function_error().unwrap_or("no account in the answer:"));
            }
            Err(e) => last = aws_text(&e),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Err(last)
}

/// Whether control's answer to a ping is a working one: `{"ok": true, "result": {"account": ...}}`.
fn pinged(body: &Value) -> bool {
    body.get("ok") == Some(&Value::Bool(true)) && body.pointer("/result/account").and_then(Value::as_str).is_some_and(|a| !a.is_empty())
}

/// The dashboard: the release's build published as forkrail-web's production deployment, or
/// (going back) the deployment from before served again.
async fn dashboard(cx: &Cx, job: &Job) -> Result<Ended, Problem> {
    let to = job.after("dashboard")?.clone();
    let fail = |action: &str, e: anyhow::Error| steps::problem("dashboard", action, format!("{e:#}"), "The dashboard couldn't be updated.", "Run the upgrade again: it carries on from here.");
    let mut ctx = crate::deploy::Ctx::connect(cx.config.clone(), cx.region(), Some(&cx.bucket())).await.map_err(|e| fail("reaching the install", e))?;
    ctx.upgrading = true;
    let before = match job.prior.get("before") {
        Some(id) => Some(id.clone()),
        None => dashboard_deployment(cx).await.map_err(|e| fail("reading the dashboard's deployment", e))?,
    };
    let mut outputs = BTreeMap::new();
    if let Some(id) = &before {
        outputs.insert("before".to_owned(), id.clone());
    }
    if job.op == "back" {
        let Some(id) = to.dashboard.clone() else {
            cx.report.note("     The install didn't note the dashboard from before, so it stays as it is.");
            return Ok(Ended::Skipped(outputs));
        };
        if before.as_deref() == Some(id.as_str()) {
            return Ok(Ended::Skipped(outputs));
        }
        crate::deploy::rollback(&ctx, DASHBOARD_PROJECT, Some(&id)).await.map_err(|e| fail("serving the dashboard from before", e))?;
        outputs.insert("after".to_owned(), id);
        return Ok(Ended::Done(outputs));
    }
    let scratch = std::env::temp_dir().join(format!("forkrail-web-{}", forkrail_common::random_hex(6)));
    let tarball = scratch.with_extension("tar.gz");
    let (tarball, from_bucket) = if !to.web_built_key.is_empty() {
        steps::download_object(cx, &to.web_built_key, &tarball).await?;
        (tarball, true)
    } else {
        let release = match &cx.release {
            Some(_) => steps::open_release(cx, "dashboard")?,
            // In the account only a signed release is taken, and it has its dashboard in the
            // bucket: this one came from a terminal's folder, so a terminal finishes it.
            None if job.account => {
                return Err(steps::problem(
                    "dashboard",
                    "finding the new dashboard",
                    "the release in the run has no dashboard in the install's bucket",
                    "This upgrade started in a terminal with a release from that computer, and only that computer has its dashboard.",
                    "Run `forkrail upgrade` again in that terminal to finish it.",
                ));
            }
            None => {
                let dir = download::release(&cx.report).await.map_err(|e| fail("downloading the release", e))?;
                Release::open(&dir).map_err(|e| fail("reading the downloaded release", e))?
            }
        };
        let built = release.manifest.web_built.clone().ok_or_else(|| fail("opening the release", anyhow::anyhow!("the release has no built dashboard")))?;
        (release.path(&built), false)
    };
    let unpacked = steps::unpack(&tarball, &scratch).map_err(|e| fail("unpacking the dashboard", e.into()));
    if from_bucket {
        let _ = std::fs::remove_file(&tarball);
    }
    let unpacked = unpacked?;
    let published = async {
        steps::fresh_build(&unpacked, "forkrail upgrade")?;
        let built = crate::build::Build::read(&unpacked)?;
        let dest = crate::publish::Destination::read(&ctx, &built.project, built.target, built.git.as_ref()).await?;
        let memory = cx.memory_cap.get().map_or(steps::DASHBOARD_MEMORY_MB, |cap| cap.min(steps::DASHBOARD_MEMORY_MB));
        let opts = crate::publish::Options { memory: Some(memory), ..Default::default() };
        crate::publish::publish(&ctx, &dest, crate::publish::Files::Folder(&unpacked), &built, &opts, Instant::now()).await
    }
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    let published = published.map_err(|e| fail("publishing the new dashboard", e))?;
    outputs.insert("after".to_owned(), published.id.clone());
    if let Err(said) = answers(cx).await {
        if let Some(id) = &before {
            cx.report.note("     The new dashboard doesn't answer, so the one from before is put back.");
            crate::deploy::rollback(&ctx, DASHBOARD_PROJECT, Some(id)).await.map_err(|e| fail("serving the dashboard from before", e))?;
        }
        return Err(steps::problem("dashboard", "checking the new dashboard", said, "The new dashboard didn't answer. The one from before serves again.", "Open an issue with what it said; go back with `forkrail upgrade --back`."));
    }
    // What the account copied isn't needed any more.
    if let Some((prefix, _)) = to.web_built_key.rsplit_once('/') {
        steps::clear_prefix(cx, &format!("{prefix}/")).await;
    }
    Ok(Ended::Done(outputs))
}

/// Whether the sign-in page came back: a page or a redirect, not an error (a 404 means the
/// router doesn't reach the dashboard).
fn serves(status: u16) -> bool {
    (200..400).contains(&status)
}

/// Whether the dashboard's sign-in page answers.
async fn answers(cx: &Cx) -> Result<(), String> {
    let http = crate::fetch::Http::new().map_err(|e| format!("{e:#}"))?;
    let url = format!("{}/sign-in", cx.record.dashboard_url());
    let mut last = String::new();
    for _ in 0..12 {
        match http.exchange(hyper::Method::GET, &url, &[], None).await {
            Ok((status, _)) if serves(status) => return Ok(()),
            Ok((status, _)) => last = format!("{url} answered {status}"),
            Err(e) => last = format!("{url}: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Err(last)
}

/// A new run, claimed: written where none runs (or where one stopped), so no other may start.
async fn claim(s3: &aws_sdk_s3::Client, bucket: &str, mut run: Run) -> Result<(Run, String), String> {
    let current = read_json::<Run>(s3, bucket, UPGRADE_KEY).await?;
    if let Some((current, _)) = &current
        && current.running()
        && !current.stale(now_ms())
    {
        return Err(format!(
            "an upgrade to {} started by {} is running (since {} s ago): let it finish",
            current.to,
            current.by,
            now_ms().saturating_sub(current.started_ms) / 1000
        ));
    }
    run.beat_ms = now_ms();
    let when = match &current {
        Some((_, etag)) => When::Is(etag),
        None => When::Absent,
    };
    match put_json(s3, bucket, UPGRADE_KEY, &run, when).await {
        Ok(etag) => Ok((run, etag)),
        Err(PutError::Taken) => Err("another upgrade started at the same moment: let it finish".into()),
        Err(PutError::Failed(said)) => Err(said),
    }
}

/// Where going back goes, and from what: `(from, to, undoes)`. After an upgrade that stopped
/// partway (failed, or quiet too long), back to the release it started from, from whatever of the
/// new one it had put in place; otherwise back to the release before the last finished upgrade.
fn back_plan(installed: &Installed, last: Option<&Run>, now: u64) -> Result<(Parts, Parts, Option<String>), String> {
    if let Some(run) = last {
        if run.running() && !run.stale(now) {
            return Err(format!("an upgrade to {} started by {} is running: let it finish", run.to, run.by));
        }
        let stopped = run.state == "failed" || run.running();
        // Undoing a stopped upgrade that itself stopped: the same again.
        if run.op == "back" && stopped && run.undoes.is_some() {
            let to = run.after.clone().filter(Parts::whole).ok_or_else(|| format!("going back to {} stopped, and that release isn't noted whole", run.to))?;
            return Ok((run.before.clone(), to, run.undoes.clone()));
        }
        if run.op == "upgrade" && stopped {
            let mut to = run.before.clone();
            if !to.whole() {
                return Err(format!("the upgrade to {} stopped, and the release it started from ({}) isn't noted whole", run.to, to.version));
            }
            let out = |step: &str, key: &str| run.outputs.get(step).and_then(|o| o.get(key)).cloned();
            // The dashboard it served before, if the upgrade got as far as replacing it.
            to.dashboard = out("dashboard", "before").or(to.dashboard);
            let mut from = run.after.clone().filter(Parts::whole).unwrap_or_else(|| run.before.clone());
            from.router_setup = out("router", "router_setup").or_else(|| run.before.router_setup.clone());
            from.analytics_setup = out("analytics", "analytics_setup").or_else(|| run.before.analytics_setup.clone());
            return Ok((from, to, Some(run.id.clone())));
        }
    }
    let previous = installed.previous.clone().ok_or_else(|| format!("forkrail {} runs here, and no earlier release is noted to go back to", installed.version))?;
    if !previous.whole() {
        return Err(format!("the release before ({}) isn't noted whole, so it can't be gone back to", previous.version));
    }
    Ok((installed.now.clone(), previous, None))
}

/// A run's start, before any step.
fn new_run(op: &str, from: &Parts, to: &str, by: &str, place: &str) -> Run {
    let steps = if op == "back" { BACK } else { UP };
    let about = about();
    Run {
        id: forkrail_common::random_hex(6),
        op: op.into(),
        from: from.version.clone(),
        to: to.into(),
        state: "running".into(),
        by: by.into(),
        place: place.into(),
        started_ms: now_ms(),
        beat_ms: now_ms(),
        steps: steps.iter().map(|(id, title)| StepView { id: (*id).into(), title: (*title).into(), state: "waiting".into(), secs: None }).collect(),
        before: from.clone(),
        monthly_usd: (op != "back" && about.monthly_usd > 0).then_some(about.monthly_usd),
        notes: if op == "back" { Vec::new() } else { about.notes },
        ..Default::default()
    }
}

/// Prints (in a terminal) or logs (in the account) what a run says, and keeps its lines.
fn printer(mut events: mpsc::UnboundedReceiver<Event>, lines: Arc<Mutex<Vec<String>>>, terminal: bool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut titles: Vec<(&'static str, &'static str)> = Vec::new();
        let title = |titles: &[(&'static str, &'static str)], id: &str| titles.iter().find(|(i, _)| *i == id).map_or(id.to_owned(), |(_, t)| (*t).to_owned());
        while let Some(event) = events.recv().await {
            let line = match event {
                Event::Note { text, .. } => text,
                Event::Plan(steps) => {
                    titles = steps;
                    continue;
                }
                Event::Started(id) => format!("  …  {}", title(&titles, id)),
                Event::Finished { id, skipped: true, secs: 0 } => format!("  ✓  {} (done before)", title(&titles, id)),
                Event::Finished { id, skipped: true, .. } => format!("  ✓  {} (nothing to change)", title(&titles, id)),
                Event::Finished { id, secs, .. } => format!("  ✓  {} ({secs} s)", title(&titles, id)),
                Event::Failed(problem) => {
                    let text = say(&problem);
                    if terminal {
                        eprintln!("\n{text}");
                    } else {
                        println!("{text}");
                    }
                    lines.lock().expect("lines").push(format!("  ✗  {} stopped while {}", problem.step, problem.action));
                    continue;
                }
                _ => continue,
            };
            if terminal {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
            lines.lock().expect("lines").push(line);
        }
    })
}

/// A problem, for an upgrade: what [`Problem`]'s Display says, but how to carry on.
fn say(p: &Problem) -> String {
    let mut text = format!("{} failed while {}.\n  What happened: {}\n  How to fix it: {}\n", p.step, p.action, p.cause, upgrade_fix(&p.fix));
    if let Some(link) = &p.link {
        text.push_str(&format!("  Where: {link}\n"));
    }
    text.push_str(&format!("  AWS said: {}", shortened(&p.said)));
    text
}

/// What `forkrail upgrade` was asked.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub profile: Option<String>,
    /// Go back to the release that ran before the last upgrade.
    pub back: bool,
    /// Only say what would change.
    pub check: bool,
    pub yes: bool,
    /// A release folder to upgrade to (deploy/aws/bundle.sh), uploaded from here.
    pub release: Option<PathBuf>,
}

/// `forkrail upgrade`.
pub async fn upgrade(options: Options) -> Result<()> {
    use std::io::IsTerminal as _;
    let never: Vec<String> = std::env::var(super::NEVER_ENV).unwrap_or_default().split(',').map(|a| a.trim().to_owned()).filter(|a| !a.is_empty()).collect();
    let probe = super::aws(options.profile.as_deref(), super::DEFAULT_REGION).await;
    let caller = checks::caller(&probe).await.map_err(|said| anyhow::anyhow!("AWS doesn't take this computer's sign-in ({said}): sign in again (aws login, or --profile)"))?;
    if never.contains(&caller.account) {
        bail!("account {} is listed in {}: forkrail won't touch it", caller.account, super::NEVER_ENV);
    }
    let (found, region) = super::find(&probe, &caller.account).await.map_err(|said| anyhow::anyhow!("looking for an install in the account: {said}"))?;
    let record = match found {
        super::record::Found::Ours(record) if record.finished_ms.is_some() => *record,
        super::record::Found::Ours(_) => bail!("forkrail's install in account {} isn't finished: run `forkrail install` to finish it first", caller.account),
        super::record::Found::ByHand => bail!("forkrail in account {} was set up by hand, not by `forkrail install`: update it with deploy/aws/release.sh", caller.account),
        super::record::Found::Nothing => bail!("forkrail isn't installed in account {}: `forkrail install` installs it", caller.account),
    };
    let region = region.unwrap_or_else(|| record.home_region.clone());
    let config = super::aws(options.profile.as_deref(), &region).await;
    let s3 = aws_sdk_s3::Client::new(&config);
    let bucket = forkrail_common::install::default_bucket(&caller.account);
    let installed = installed(&s3, &bucket, &record).await.map_err(|said| anyhow::anyhow!("reading which release runs: {said}"))?;
    if let Some(why) = too_old(&installed.version, &installed.min_cli, version()) {
        bail!("{why}");
    }

    // What to move to, and from where.
    let release = options.release.as_ref().map(|dir| Release::open(dir)).transpose()?;
    let mut back_from: Option<(Parts, Option<String>)> = None;
    let (op, to) = if options.back {
        let last = read_json::<Run>(&s3, &bucket, UPGRADE_KEY).await.map_err(|said| anyhow::anyhow!("reading the last upgrade: {said}"))?;
        let (from, to, undoes) = back_plan(&installed, last.as_ref().map(|(r, _)| r), now_ms()).map_err(|said| anyhow::anyhow!("{said}"))?;
        if let Some(why) = cli_behind(&from.version, version()) {
            bail!("{why}");
        }
        back_from = Some((from, undoes));
        ("back", to)
    } else {
        let (version, commit) = match &release {
            Some(r) => (r.manifest.version.clone(), r.manifest.commit.clone()),
            None => (version().to_owned(), String::new()),
        };
        if let Some(r) = &release {
            if !is_version(&version) {
                bail!("{} names no version forkrail can read ({version:?}): make it again with deploy/aws/bundle.sh", r.dir.display());
            }
            if newer(&version, self::version()) {
                bail!("this release is forkrail {version}, newer than this CLI ({}): upgrade with {version}'s own CLI, which knows its templates and steps", self::version());
            }
        }
        if newer(&installed.version, &version) {
            bail!("forkrail {} runs here, newer than this {} ({version}): update the CLI first (curl -fsSL https://forkrail.com/install | sh)", installed.version, if release.is_some() { "release" } else { "CLI" });
        }
        let same = installed.version == version && (release.is_none() || commit.is_empty() || installed.now.commit == commit);
        if same && options.release.is_none() {
            eprintln!("forkrail {} runs here already: nothing to upgrade. The dashboard: {}", installed.version, record.dashboard_url());
            return Ok(());
        }
        ("upgrade", Parts { version, commit, ..Default::default() })
    };

    // What changes, and what it costs.
    let about = about();
    eprintln!("AWS account {}, the install in {} ({}).", caller.account, region, record.dashboard_url());
    let from_version = back_from.as_ref().map_or(installed.version.clone(), |(from, _)| from.version.clone());
    if op == "back" {
        if back_from.as_ref().is_some_and(|(_, undoes)| undoes.is_some()) {
            eprintln!("The upgrade to {from_version} stopped partway: going back puts {} in place again wherever it had been replaced.", to.version);
        }
        eprintln!("Going back from forkrail {from_version} to {}: the dashboard, the functions and the router take {}'s code again.", to.version, to.version);
        eprintln!("Your apps, their deployments, settings, domains, env vars, logs and budgets stay as they are.");
    } else {
        eprintln!("Upgrading forkrail {} to {}: the router (one at a time, behind a health check), the functions, the builder, the log server's setup and the dashboard (last).", installed.version, to.version);
        eprintln!("Your apps, their deployments, settings, domains, env vars, logs and budgets stay as they are; your apps keep being answered throughout.");
        if about.monthly_usd > 0 {
            eprintln!("What forkrail itself costs on your AWS bill: about ${} a month, plus what your apps use.", about.monthly_usd);
        }
        for note in &about.notes {
            eprintln!("  - {note}");
        }
    }
    if options.check {
        eprintln!("Nothing was changed (--check).");
        return Ok(());
    }
    let asking = std::io::stdin().is_terminal() && !options.yes;
    if !options.yes && !asking {
        bail!("nothing was changed: run it in a terminal to confirm, or add --yes");
    }
    if asking {
        let answer = super::ask(if op == "back" { "Go back? [y/N]" } else { "Upgrade? [y/N]" }, Some("n"))?;
        if !answer.eq_ignore_ascii_case("y") && !answer.eq_ignore_ascii_case("yes") {
            bail!("nothing was changed");
        }
    }

    let by = format!("terminal ({})", super::who(&caller.arn));
    let mut run = match &back_from {
        Some((from, undoes)) => {
            let mut run = new_run(op, from, &to.version, &by, "terminal");
            run.undoes.clone_from(undoes);
            run
        }
        None => new_run(op, &installed.now, &to.version, &by, "terminal"),
    };
    if op == "back" {
        run.after = Some(to.clone());
    } else if release.is_none() {
        let (url, sha256) = download::published().await.context("finding this CLI's release")?;
        run.source = Some(Source { url, sha256 });
        run.after = Some(to.clone());
    } else {
        run.after = Some(to.clone());
    }
    let (run, etag) = claim(&s3, &bucket, run).await.map_err(|said| anyhow::anyhow!("{said}"))?;
    let (sender, receiver) = mpsc::unbounded_channel();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let printing = printer(receiver, lines.clone(), true);
    let memory_cap = std::rc::Rc::new(std::cell::Cell::new(record.memory_cap_mb));
    let cx = Cx { config, profile: options.profile.clone(), caller, record, token: None, release: options.release.clone(), report: Reporter::new(sender), concurrency: None, memory_cap };
    let started = Instant::now();
    let mut driver = Driver { cx, run, etag, s3, lines, until: None, account: false };
    let result = driver.drive().await;
    let dashboard = driver.cx.record.dashboard_url();
    drop(driver);
    let _ = printing.await;
    match result {
        Ok(_) if op == "back" => eprintln!("\nforkrail {} runs again ({} min). `forkrail upgrade` goes forward again.", to.version, started.elapsed().as_secs().div_ceil(60)),
        Ok(_) => {
            eprintln!("\nforkrail {} runs ({} min). The dashboard: {dashboard}. `forkrail upgrade --back` goes back to {}.", to.version, started.elapsed().as_secs().div_ceil(60), installed.version);
            // A CLI from before keeps the install's settings without what it doesn't know: newer
            // ones refuse to change it (`refuse_older_cli`), older ones can't be stopped.
            eprintln!("Update the forkrail CLI on every other computer that deploys here (curl -fsSL https://forkrail.com/install | sh): an older one drops settings it doesn't know.");
        }
        Err(_) if op == "back" => bail!("going back stopped: run `forkrail upgrade --back` again to carry on"),
        Err(_) => bail!("the upgrade stopped: run `forkrail upgrade` again to carry on, or `forkrail upgrade --back` to go back"),
    }
    Ok(())
}

/// The upgrader's own work, as forkrail-upgrade (control's code with FORKRAIL_UPGRADER=1): an
/// owner's `start` (to a version) or `back` (from control), `continue` (from itself, or an owner
/// after a stop), or the daily `check`. `deadline_ms` is when Lambda stops it.
pub async fn in_account(config: SdkConfig, payload: Value, deadline_ms: u64) -> Value {
    let until = Instant::now() + Duration::from_millis(deadline_ms.saturating_sub(now_ms()));
    match account(config, &payload, until).await {
        Ok(answer) => answer,
        Err(e) => {
            println!("forkrail upgrade: {e:#}");
            json!({"error": format!("{e:#}")})
        }
    }
}

async fn account(config: SdkConfig, payload: &Value, until: Instant) -> Result<Value> {
    let op = payload["op"].as_str().unwrap_or_default();
    let by = payload["by"].as_str().unwrap_or("someone").chars().take(100).collect::<String>();
    let caller = checks::caller(&config).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let bucket = forkrail_common::install::default_bucket(&caller.account);
    let s3 = aws_sdk_s3::Client::new(&config);
    let (record, _) = read_json::<Record>(&s3, &bucket, RECORD_KEY).await.map_err(|e| anyhow::anyhow!("{e}"))?.context("no installer's record in the bucket")?;
    let installed = installed(&s3, &bucket, &record).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let source = ReleaseSource::configured(&bucket)?;
    println!("forkrail upgrade: {op} by {by}, forkrail {} runs", installed.version);

    if op == "check" {
        return check(&config, &s3, &bucket, &record, &installed, &source).await;
    }
    let (run, etag) = match asked(&config, &s3, &bucket, &installed, &source, payload, op, &by).await {
        Ok(Claimed::Run(claimed)) => *claimed,
        Ok(Claimed::Done(answer)) => return Ok(answer),
        Err(e) => {
            // Refused before anything changed: kept where the page reads it, as control's answer
            // to the owner only said the upgrader started.
            let baton = op == "continue" && payload["baton"].is_string();
            if !baton {
                refused(&s3, &bucket, op, payload["to"].as_str().unwrap_or_default(), &by, &format!("{e:#}")).await;
            }
            return Err(e);
        }
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    let lines = Arc::new(Mutex::new(run.lines.clone()));
    let printing = printer(receiver, lines.clone(), false);
    let memory_cap = std::rc::Rc::new(std::cell::Cell::new(record.memory_cap_mb));
    let cx = Cx { config: config.clone(), profile: None, caller, record, token: None, release: None, report: Reporter::new(sender), concurrency: None, memory_cap };
    let mut driver = Driver { cx, run, etag, s3, lines, until: Some(until), account: true };
    let result = driver.drive().await;
    let mut answer = json!({"run": driver.run.id, "state": driver.run.state});
    match result {
        Ok(Drove::Done) => {}
        Ok(Drove::Paused | Drove::HandedOver) => {
            let baton = forkrail_common::random_hex(8);
            driver.run.baton = Some(baton.clone());
            driver.save().await.map_err(|p| anyhow::anyhow!("{}", say(&p)))?;
            let next = json!({"op": "continue", "run": driver.run.id, "baton": baton, "by": "the upgrader"});
            let lambda = aws_sdk_lambda::Client::new(&config);
            let function = std::env::var("AWS_LAMBDA_FUNCTION_NAME").unwrap_or_else(|_| forkrail_common::install::UPGRADER_FUNCTION.to_owned());
            lambda
                .invoke()
                .function_name(function)
                .invocation_type(InvocationType::Event)
                .payload(Blob::new(serde_json::to_vec(&next).expect("JSON")))
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("going on in a new invocation: {}", aws_text(&e)))?;
            answer["continues"] = json!(true);
        }
        Err(problem) => answer["error"] = json!(say(&problem)),
    }
    drop(driver);
    let _ = printing.await;
    Ok(answer)
}

/// Where the upgrader takes releases from: GitHub, as published, or (a test) the install's own
/// bucket.
pub(crate) enum ReleaseSource {
    Https(String),
    Bucket { bucket: String, prefix: String },
}

/// The newest release, as published beside each (deploy/release/publish.sh):
/// `<releases>/latest/download/forkrail-latest.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Latest {
    pub version: String,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub monthly_usd: u32,
    #[serde(default)]
    pub min_cli: String,
    /// It has the files for a server of one's own (`deploy/release/server.sh`). Older ones don't say.
    #[serde(default)]
    pub servers: bool,
    #[serde(default)]
    pub checked_ms: u64,
    /// The newest release owners were emailed about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emailed: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Where the dashboard reads [`Latest`].
pub const LATEST_KEY: &str = "state/latest.json";

impl ReleaseSource {
    pub(crate) fn configured(bucket: &str) -> Result<Self> {
        let url = std::env::var("FORKRAIL_RELEASES").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| "https://github.com/forkrail/forkrail/releases".to_owned());
        let url = url.trim().trim_end_matches('/').to_owned();
        if let Some(rest) = url.strip_prefix("s3://") {
            let (b, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            if b != bucket {
                bail!("test releases must be in the install's own bucket, not {b}");
            }
            return Ok(ReleaseSource::Bucket { bucket: b.to_owned(), prefix: prefix.trim_matches('/').to_owned() });
        }
        if !url.starts_with("https://") {
            bail!("releases are taken over HTTPS only, not from {url}");
        }
        Ok(ReleaseSource::Https(url))
    }

    /// The file at `path` under the releases, or None where there's none.
    async fn get(&self, config: &SdkConfig, path: &str) -> Result<Option<Vec<u8>>> {
        match self {
            ReleaseSource::Https(base) => small(&format!("{base}/{path}")).await,
            ReleaseSource::Bucket { bucket, prefix } => {
                let s3 = aws_sdk_s3::Client::new(config);
                match s3.get_object().bucket(bucket).key(format!("{prefix}/{path}")).send().await {
                    Ok(out) => Ok(Some(out.body.collect().await.map_err(|e| anyhow::anyhow!("{e}"))?.into_bytes().to_vec())),
                    Err(e) if aws_text(&e).contains("NoSuchKey") => Ok(None),
                    Err(e) => bail!("{}", aws_text(&e)),
                }
            }
        }
    }

    /// An address the account's copier can download `path` from.
    async fn url(&self, config: &SdkConfig, path: &str) -> Result<String> {
        match self {
            ReleaseSource::Https(base) => Ok(format!("{base}/{path}")),
            ReleaseSource::Bucket { bucket, prefix } => {
                let s3 = aws_sdk_s3::Client::new(config);
                let presigning = aws_sdk_s3::presigning::PresigningConfig::expires_in(Duration::from_secs(3600))?;
                Ok(s3.get_object().bucket(bucket).key(format!("{prefix}/{path}")).presigned(presigning).await?.uri().to_owned())
            }
        }
    }

    /// `version`'s release file `name`, once its `.sha256` is signed with forkrail's key. That
    /// calls it `named`, which says the version too.
    pub(crate) async fn signed(&self, config: &SdkConfig, version: &str, name: &str, named: &str) -> Result<Source> {
        let dir = format!("download/v{version}");
        let sha = self.get(config, &format!("{dir}/{name}.sha256")).await?.with_context(|| format!("forkrail {version} isn't published (no {name}.sha256)"))?;
        let sig = self.get(config, &format!("{dir}/{name}.sha256.sig")).await?.with_context(|| format!("forkrail {version} isn't signed (no {name}.sha256.sig): only signed releases are taken here{}", crate::place::say("; upgrade from a terminal", "")))?;
        let sha256 = sign::verify_named(named, &sha, &String::from_utf8_lossy(&sig))?;
        Ok(Source { url: self.url(config, &format!("{dir}/{name}")).await?, sha256 })
    }
}

/// A small file over HTTPS, redirects followed; None for a 404.
async fn small(url: &str) -> Result<Option<Vec<u8>>> {
    let http = crate::fetch::Http::new()?;
    let path = std::env::temp_dir().join(format!("forkrail-small-{}", forkrail_common::random_hex(6)));
    let got = http.download(url, &[], &path, 1 << 20).await;
    let bytes = std::fs::read(&path).ok();
    let _ = std::fs::remove_file(&path);
    match got {
        Ok(_) => Ok(bytes),
        Err(e) if e.downcast_ref::<crate::fetch::Status>().is_some_and(|s| s.0 == 404 || s.0 == 403) => Ok(None),
        Err(e) => Err(e.context(format!("fetching {url}"))),
    }
}

/// What an owner's (or the upgrader's own) request came to: a run claimed to drive, or an answer.
enum Claimed {
    Run(Box<(Run, String)>),
    Done(Value),
}

/// An owner's `start`, `back` or `continue`, as a claimed run, or why it's refused.
#[allow(clippy::too_many_arguments)]
async fn asked(config: &SdkConfig, s3: &aws_sdk_s3::Client, bucket: &str, installed: &Installed, source: &ReleaseSource, payload: &Value, op: &str, by: &str) -> Result<Claimed> {
    Ok(match op {
        "start" => {
            let to = payload["to"].as_str().unwrap_or_default();
            if !is_version(to) {
                bail!("{to:?} isn't a version");
            }
            if !newer(to, &installed.version) {
                bail!("forkrail {} runs already: {to} isn't newer", installed.version);
            }
            let mut run = new_run("upgrade", &installed.now, to, by, "account");
            run.after = Some(Parts { version: to.to_owned(), ..Default::default() });
            // The release's signature, before anything changes.
            let name = download::file_name(to);
            run.source = Some(source.signed(config, to, &name, &name).await?);
            Claimed::Run(Box::new(claim(s3, bucket, run).await.map_err(|e| anyhow::anyhow!("{e}"))?))
        }
        "back" => {
            let last = read_json::<Run>(s3, bucket, UPGRADE_KEY).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            let (from, to, undoes) = back_plan(installed, last.as_ref().map(|(r, _)| r), now_ms()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut run = new_run("back", &from, &to.version, by, "account");
            run.after = Some(to);
            run.undoes = undoes;
            Claimed::Run(Box::new(claim(s3, bucket, run).await.map_err(|e| anyhow::anyhow!("{e}"))?))
        }
        "continue" => {
            let (mut run, etag) = read_json::<Run>(s3, bucket, UPGRADE_KEY).await.map_err(|e| anyhow::anyhow!("{e}"))?.context("no upgrade to continue")?;
            if payload["run"].as_str() != Some(run.id.as_str()) {
                bail!("upgrade {} isn't the one running", payload["run"].as_str().unwrap_or_default());
            }
            let handed = payload["baton"].as_str().is_some_and(|b| run.baton.as_deref() == Some(b));
            let stopped = run.state == "failed" || (run.running() && run.stale(now_ms()));
            if !handed && !stopped {
                bail!("upgrade {} is running: let it finish", run.id);
            }
            if run.state == "done" {
                return Ok(Claimed::Done(json!({"run": run.id, "state": "done"})));
            }
            run.state = "running".into();
            run.problem = None;
            run.finished_ms = None;
            run.baton = None;
            if !handed {
                run.by = by.to_owned();
            }
            Claimed::Run(Box::new((run, etag)))
        }
        other => bail!("{other:?} isn't something the upgrader does"),
    })
}

/// A request refused before anything changed, for the dashboard to show: state/upgrade.json keeps
/// the last run (going back reads it), so this goes beside it.
async fn refused(s3: &aws_sdk_s3::Client, bucket: &str, op: &str, to: &str, by: &str, why: &str) {
    let body = json!({"op": op, "to": to, "by": by, "at_ms": now_ms(), "why": why.chars().take(600).collect::<String>()});
    let put = s3.put_object().bucket(bucket).key(forkrail_common::install::REFUSED_KEY).content_type("application/json").body(serde_json::to_vec(&body).expect("JSON").into()).send().await;
    if let Err(e) = put {
        println!("forkrail upgrade: the refusal couldn't be noted: {}", aws_text(&e));
    }
}

/// The newest release there is, as published. On a server, none if it hasn't the files for one.
pub(crate) async fn newest(config: &SdkConfig, source: &ReleaseSource) -> Result<Option<Latest>> {
    let Some(body) = source.get(config, "latest/download/forkrail-latest.json").await? else { return Ok(None) };
    let mut latest: Latest = serde_json::from_slice(&body).context("forkrail-latest.json")?;
    if !is_version(&latest.version) {
        bail!("forkrail-latest.json names no version");
    }
    if crate::place::on_server() && !latest.servers {
        return Ok(None);
    }
    latest.notes.truncate(20);
    latest.notes.iter_mut().for_each(|n| *n = n.chars().take(300).collect());
    latest.checked_ms = now_ms();
    Ok(Some(latest))
}

/// On a server of one's own, that this release is what runs there (its setup says so), for the
/// dashboard's Updates.
pub async fn record_server(ctx: &crate::deploy::Ctx) -> Result<()> {
    let noted = ctx.store.get_value::<Installed>(RELEASE_KEY).await?.unwrap_or_default();
    let previous = crate::server_upgrade::kept("previous").filter(|v| v != version());
    if noted.version == version() && noted.previous.as_ref().map(|p| &p.version) == previous.as_ref() {
        return Ok(());
    }
    let now = Parts { version: version().to_owned(), ..Default::default() };
    let at_ms = if noted.version == version() { noted.at_ms } else { now_ms() };
    let previous = previous.map(|version| Parts { version, ..Default::default() });
    let installed = Installed { version: now.version.clone(), at_ms, now, previous, ..Default::default() };
    ctx.store.put_bytes(RELEASE_KEY, serde_json::to_vec_pretty(&installed)?, "application/json").await
}

/// A server's own daily look for a newer release, which only its dashboard tells of.
pub async fn check_server(ctx: &crate::deploy::Ctx) -> Result<Value> {
    let source = ReleaseSource::configured(&ctx.store.bucket)?;
    let Some(latest) = newest(&ctx.config, &source).await? else { return Ok(json!({"latest": null})) };
    ctx.store.put_bytes(LATEST_KEY, serde_json::to_vec_pretty(&latest)?, "application/json").await?;
    Ok(json!({"latest": latest.version}))
}

/// The daily look for a newer release: state/latest.json for the dashboard, and an email (the
/// alerts topic) the first time a release is newer than the install.
async fn check(config: &SdkConfig, s3: &aws_sdk_s3::Client, bucket: &str, record: &Record, installed: &Installed, source: &ReleaseSource) -> Result<Value> {
    let Some(mut latest) = newest(config, source).await? else {
        return Ok(json!({"latest": null}));
    };
    let before = read_json::<Latest>(s3, bucket, LATEST_KEY).await.ok().flatten().map(|(l, _)| l);
    latest.emailed = before.and_then(|b| b.emailed);
    if newer(&latest.version, &installed.version)
        && latest.emailed.as_deref() != Some(latest.version.as_str())
        && let Some(topic) = record.output("services", "alerts_topic")
    {
        let sns = aws_sdk_sns::Client::new(config);
        let message = format!(
            "forkrail {} is out (this install runs {}).\n\nAn owner can upgrade from the dashboard: {}/settings/updates\n\nOr from a terminal: forkrail upgrade",
            latest.version,
            installed.version,
            record.dashboard_url()
        );
        if sns.publish().topic_arn(topic).subject(format!("forkrail {} is out", latest.version)).message(message).send().await.is_ok() {
            latest.emailed = Some(latest.version.clone());
        }
    }
    put_json(s3, bucket, LATEST_KEY, &latest, When::Always).await.map_err(|e| match e {
        PutError::Taken => anyhow::anyhow!("taken"),
        PutError::Failed(said) => anyhow::anyhow!("{said}"),
    })?;
    Ok(json!({"latest": latest.version}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(version: &str) -> Parts {
        let mut p = Parts { version: version.into(), ..Default::default() };
        p.commit = "c".into();
        p.router_sha256 = format!("r{version}");
        p.control_key = format!("control/{version}.zip");
        p.notify_key = "n".into();
        p.guard_key = "g".into();
        p.image_key = "i".into();
        p.screenshot_key = "s".into();
        p.builder_image = "b".into();
        p.vector_key = "v".into();
        p.vector_sha256 = "v".into();
        p
    }

    #[test]
    fn going_back_undoes_a_stopped_upgrade_first() {
        assert!(parts("0.2.0").whole(), "the test's parts are whole");
        let installed = Installed { version: "0.2.0".into(), now: parts("0.2.0"), previous: Some(parts("0.1.6")), ..Default::default() };
        // No run, or a finished one: the release before the last upgrade.
        let (from, to, undoes) = back_plan(&installed, None, 0).unwrap();
        assert_eq!((from.version.as_str(), to.version.as_str(), undoes), ("0.2.0", "0.1.6", None));
        // An upgrade to 0.3.0 that stopped in the router step: back to 0.2.0, not 0.1.6.
        let mut run = new_run("upgrade", &parts("0.2.0"), "0.3.0", "x", "terminal");
        run.after = Some(parts("0.3.0"));
        run.state = "failed".into();
        run.outputs.insert("router".into(), BTreeMap::from([("router_setup".to_owned(), "new".to_owned())]));
        let (from, to, undoes) = back_plan(&installed, Some(&run), now_ms()).unwrap();
        assert_eq!((from.version.as_str(), to.version.as_str()), ("0.3.0", "0.2.0"));
        assert_eq!(from.router_setup.as_deref(), Some("new"));
        assert_eq!(undoes.as_deref(), Some(run.id.as_str()));
        // Stopped before it had copied anything: from what ran.
        run.after = Some(Parts { version: "0.3.0".into(), ..Default::default() });
        assert_eq!(back_plan(&installed, Some(&run), now_ms()).unwrap().0.version, "0.2.0");
        // One that's still going: nothing.
        run.state = "running".into();
        run.beat_ms = now_ms();
        assert!(back_plan(&installed, Some(&run), now_ms()).unwrap_err().contains("let it finish"));
        // Quiet too long counts as stopped.
        assert!(back_plan(&installed, Some(&run), now_ms() + STALE_MS + 1).unwrap().2.is_some());
        // A 0.1.6 install, first upgrade stopped: back to 0.1.6 though nothing earlier is noted.
        let first = Installed { version: "0.1.6".into(), now: parts("0.1.6"), previous: None, ..Default::default() };
        let mut run = new_run("upgrade", &parts("0.1.6"), "0.2.0", "x", "terminal");
        run.state = "failed".into();
        assert_eq!(back_plan(&first, Some(&run), now_ms()).unwrap().1.version, "0.1.6");
        // A stopped going back isn't undone: the release before, again.
        run.op = "back".into();
        assert!(back_plan(&first, Some(&run), now_ms()).unwrap_err().contains("no earlier release"));
        // But going back from a stopped upgrade that stopped too is done again, the same way.
        let mut undo = new_run("back", &parts("0.2.0"), "0.1.6", "x", "terminal");
        undo.after = Some(parts("0.1.6"));
        undo.undoes = Some("abc".into());
        undo.state = "failed".into();
        let (from, to, undoes) = back_plan(&first, Some(&undo), now_ms()).unwrap();
        assert_eq!((from.version.as_str(), to.version.as_str(), undoes.as_deref()), ("0.2.0", "0.1.6", Some("abc")));
        // Fixes speak of the upgrade, and AWS's words are cut.
        assert_eq!(upgrade_fix("Run `forkrail install` again: it carries on."), "Run `forkrail upgrade` again: it carries on.");
        assert!(shortened(&"x".repeat(2000)).ends_with("(the rest is in the log)"));
    }

    #[test]
    fn control_and_the_dashboard_are_checked_by_what_they_answer() {
        // Control's answer to a ping, as forkrail-control 0.1.6 and later write it.
        let working = serde_json::json!({"ok": true, "result": {"account": "123456789012", "home_region": "us-east-1", "version": "0.1.0"}});
        assert!(pinged(&working));
        assert!(!pinged(&serde_json::json!({"ok": false, "error": "no", "code": 500})));
        assert!(!pinged(&serde_json::json!({"ok": true, "result": {}})));
        assert!(!pinged(&serde_json::json!({"account": "123456789012"})));
        assert!(serves(200) && serves(302));
        assert!(!serves(404) && !serves(403) && !serves(502));
    }

    #[test]
    fn going_back_allows_the_clis_the_release_before_allowed() {
        let first = Installed::default();
        let (min, kept) = min_clis(false, &first, "0.2.0".into());
        assert_eq!((min.as_str(), kept.as_str()), ("0.2.0", ""));
        let on_02 = Installed { min_cli: min, previous_min_cli: kept, ..Default::default() };
        let (min, kept) = min_clis(false, &on_02, "0.3.0".into());
        assert_eq!((min.as_str(), kept.as_str()), ("0.3.0", "0.2.0"));
        let on_03 = Installed { min_cli: min, previous_min_cli: kept, ..Default::default() };
        let (min, kept) = min_clis(true, &on_03, "0.3.0".into());
        assert_eq!((min.as_str(), kept.as_str()), ("0.2.0", ""));
    }

    #[test]
    fn older_clis_are_refused() {
        assert!(too_old("0.2.0", "0.2.0", "0.2.0").is_none());
        assert!(too_old("0.3.0", "0.2.0", "0.2.5").is_none());
        // An install that never said (from before min_cli) refuses nobody.
        assert!(too_old("0.2.0", "", "0.1.6").is_none());
        let why = too_old("0.3.0", "0.3.0", "0.2.9").unwrap();
        assert!(why.contains("0.3.0 or newer") && why.contains("this CLI is 0.2.9") && why.contains("forkrail.com/install"), "{why}");
        assert!(too_old("0.3.0", "0.3.0", "0.3.0-rc1").is_some());
    }

    #[test]
    fn going_back_needs_a_cli_as_new_as_what_runs() {
        // A 0.2.0 CLI would apply 0.2.0's templates to a 0.3.0 install, taking 0.3.0's additions away.
        let why = cli_behind("0.3.0", "0.2.0").unwrap();
        assert!(why.contains("0.3.0's CLI or newer") && why.contains("forkrail.com/install"), "{why}");
        assert!(cli_behind("0.2.0", "0.2.0").is_none());
        assert!(cli_behind("0.2.0", "0.3.0").is_none());
        assert!(cli_behind("0.2.0-test.3", "0.2.0").is_none());
        assert!(cli_behind("0.2.0", "0.2.0-test.3").is_some());
    }

    #[test]
    fn versions_compare() {
        assert!(newer("0.2.0", "0.1.6"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("1.0.0", "0.99.99"));
        assert!(!newer("0.1.6", "0.1.6"));
        assert!(!newer("0.1.6", "0.2.0"));
        assert!(newer("0.2.0", "0.2.0-test.1"));
        assert!(!newer("0.2.0-test.1", "0.2.0"));
        assert!(newer("0.2.0-test.2", "0.2.0-test.1"));
        assert!(newer("0.2.0-rc.10", "0.2.0-rc.9") && !newer("0.2.0-rc.9", "0.2.0-rc.10"));
        assert!(newer("0.2.0-rc.1.1", "0.2.0-rc.1") && newer("0.2.0-rc.a", "0.2.0-rc.1"));
        assert!(newer("v0.2.0", "0.1.6"));
        assert!(!newer("junk", "0.1.6") && !newer("0.2.0", "junk"));
        assert!(is_version("0.2.0") && is_version("0.2.0-test.1"));
        assert!(!is_version("0.2") && !is_version("0.2.0/../x") && !is_version("0.2.0 ") && !is_version(""));
    }

    #[test]
    fn this_releases_about_reads() {
        let about = about();
        assert!(is_version(&about.min_cli), "{:?}", about.min_cli);
        assert!(!newer(&about.min_cli, version()), "min_cli {} is newer than this build", about.min_cli);
    }

    #[test]
    fn parts_go_to_and_from_the_record() {
        let outputs: BTreeMap<String, String> = PART_KEYS.iter().map(|k| ((*k).to_owned(), format!("{k}-value"))).chain([("other".to_owned(), "kept".to_owned())]).collect();
        let parts = Parts::from_outputs(&outputs);
        assert!(parts.whole());
        assert_eq!(parts.control_key, "control_key-value");
        let mut back = BTreeMap::from([("other".to_owned(), "kept".to_owned()), ("web_built_key".to_owned(), "old".to_owned())]);
        let mut without = parts.clone();
        without.web_built_key.clear();
        without.write_outputs(&mut back);
        assert_eq!(back.get("other").map(String::as_str), Some("kept"));
        assert_eq!(back.get("router_sha256").map(String::as_str), Some("router_sha256-value"));
        assert!(!back.contains_key("web_built_key"));
        assert!(!Parts::default().whole());
    }

    #[test]
    fn what_a_newer_release_writes_is_kept() {
        let text = r#"{"version":"0.3.0","min_cli":"0.3.0","at_ms":1,"now":{"version":"0.3.0","router_sha256":"r","control_key":"c","notify_key":"n","guard_key":"g","image_key":"i","screenshot_key":"s","builder_image":"b","vector_key":"v","vector_sha256":"vs","queues_key":"q"},"rollout":{"x":1}}"#;
        let installed: Installed = serde_json::from_str(text).unwrap();
        assert_eq!(installed.now.extra.get("queues_key"), Some(&json!("q")));
        let again: Value = serde_json::to_value(&installed).unwrap();
        assert_eq!(again["now"]["queues_key"], "q");
        assert_eq!(again["rollout"]["x"], 1);
        let run: Run = serde_json::from_str(r#"{"id":"a","op":"upgrade","from":"0.2.0","to":"0.3.0","state":"running","by":"x","place":"account","started_ms":1,"beat_ms":2,"steps":[],"before":{"version":"0.2.0","router_sha256":"","control_key":"","notify_key":"","guard_key":"","image_key":"","screenshot_key":"","builder_image":"","vector_key":"","vector_sha256":""},"canary":true}"#).unwrap();
        assert_eq!(serde_json::to_value(&run).unwrap()["canary"], true);
    }

    #[test]
    fn runs_stop_being_anyones_when_quiet() {
        let run = Run { state: "running".into(), beat_ms: 1_000_000, ..Default::default() };
        assert!(run.running() && !run.stale(1_000_000 + STALE_MS) && run.stale(1_000_001 + STALE_MS));
        let up = new_run("upgrade", &Parts { version: "0.1.6".into(), ..Default::default() }, "0.2.0", "ada", "account");
        assert_eq!(up.steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), UP.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        assert!(up.steps.iter().all(|s| s.state == "waiting"));
        let back = new_run("back", &Parts { version: "0.2.0".into(), ..Default::default() }, "0.1.6", "ada", "terminal");
        assert_eq!(back.steps.first().map(|s| s.id.as_str()), Some("dashboard"));
        assert!(back.notes.is_empty() && back.monthly_usd.is_none());
    }

    #[test]
    fn the_dashboard_gives_way_to_a_run() {
        let run = |text: &str| serde_json::from_str::<Moving>(text).unwrap();
        // Going, whenever it was asked for.
        let going = run(r#"{"id":"a","op":"back","to":"0.2.0","state":"running","beat_ms":1000000,"canary":true}"#);
        assert!(going.over(1_000_500, 1_001_000).unwrap().contains("going back to 0.2.0 now"));
        // Quiet for too long, it stopped: only what was asked for before that gives way.
        let quiet = 1_000_001 + STALE_MS;
        assert!(going.over(999_999, quiet).is_some());
        assert_eq!(going.over(1_000_000, quiet), None);
        // Done: a deployment that was building since before it ended would put another release's
        // dashboard live. One asked for afterwards is as wanted.
        let done = run(r#"{"op":"upgrade","to":"0.3.0","state":"done","beat_ms":1990000,"finished_ms":2000000}"#);
        assert!(done.over(1_500_000, 2_010_000).unwrap().contains("to 0.3.0 after this was asked for"));
        assert_eq!(done.over(2_000_000, 2_010_000), None);
        // Stopped partway: the same.
        let failed = run(r#"{"op":"upgrade","to":"0.3.0","state":"failed","beat_ms":1990000,"finished_ms":2000000}"#);
        assert!(failed.over(1_999_999, 2_000_500).is_some());
        assert_eq!(failed.over(2_000_400, 2_000_500), None);
    }

    /// Against a stand-in AWS (moto):
    ///
    ///   moto_server -p 5055
    ///   AWS_ENDPOINT_URL=http://127.0.0.1:5055 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
    ///   AWS_REGION=us-east-1 RUST_MIN_STACK=33554432 cargo test -p forkrail-cli --lib dashboard_e2e -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs a stand-in AWS: moto_server on localhost:5055 (see its comment)"]
    async fn dashboard_e2e_only_the_upgrade_changes_it_while_one_runs() {
        use crate::deploy::{self, Ctx, PreviewEnv, Redeploy};
        use crate::publish::{self, Destination, Files};
        use crate::state::{Project, Target, Via, project_key};
        const BUCKET: &str = "forkrail-dashboard-e2e";
        let aws = aws_config::defaults(aws_config::BehaviorVersion::latest()).load().await;
        let mut ctx = Ctx::connect(aws.clone(), "us-east-1", Some(BUCKET)).await.unwrap();
        let s3 = ctx.store.s3.clone();
        let _ = s3.create_bucket().bucket(BUCKET).send().await;
        ctx.store.table = None;
        for old in s3.list_objects_v2().bucket(BUCKET).send().await.unwrap().contents() {
            s3.delete_object().bucket(BUCKET).key(old.key().unwrap()).send().await.unwrap();
        }
        // Production deployments of static files alone, as a publish makes them.
        let folder = crate::package::TempDir::new("dashboard-e2e").unwrap();
        std::fs::create_dir(folder.path().join("public")).unwrap();
        std::fs::write(folder.path().join("public/index.html"), "hello").unwrap();
        let files = crate::statics::prepare(&folder.path().join("public"), folder.path(), false, &[], None).unwrap();
        let publish = async |ctx: &Ctx, project: &str, id: &str| {
            let built: crate::build::Build = serde_json::from_value(json!({
                "format": crate::build::FORMAT, "id": id, "project": project, "target": "production", "built": "2026-12-25T12:00:00Z",
                "language": "node", "entry": "", "source_sha256": "0".repeat(64), "source_files": 0, "static": files,
            }))
            .unwrap();
            let dest = Destination::read(ctx, project, Target::Production, None).await.unwrap();
            publish::publish(ctx, &dest, Files::Folder(folder.path()), &built, &publish::Options::default(), Instant::now()).await.unwrap().live
        };
        let production = async |ctx: &Ctx, project: &str| ctx.store.get_value::<Project>(&project_key(project)).await.unwrap().unwrap().production.unwrap();
        let run = async |op: &str, state: &str, beat_ms: u64, finished_ms: Option<u64>| {
            let body = json!({"id": "r", "op": op, "to": "0.3.0", "state": state, "beat_ms": beat_ms, "finished_ms": finished_ms});
            s3.put_object().bucket(BUCKET).key(UPGRADE_KEY).body(serde_json::to_vec(&body).unwrap().into()).send().await.unwrap();
        };
        let again = |id: &str| Redeploy { id: id.to_owned(), target: None, skip_domain: false, actor: None, via: Via::Dashboard, no_cache: false };

        // No upgrade yet: as any project.
        for (project, id) in [(DASHBOARD_PROJECT, "aaaaaaa1"), (DASHBOARD_PROJECT, "aaaaaaa2"), ("shop", "bbbbbbb1"), ("shop", "bbbbbbb2")] {
            assert!(publish(&ctx, project, id).await);
        }

        // One going, either way: nothing of a person's moves the dashboard, and another project's goes on.
        for op in ["upgrade", "back"] {
            run(op, "running", now_ms(), None).await;
            let said = [
                deploy::rollback(&ctx, DASHBOARD_PROJECT, Some("aaaaaaa1")).await.unwrap_err(),
                deploy::promote(&ctx, "aaaaaaa1", PreviewEnv::Refuse, None, Via::Dashboard).await.err().unwrap(),
                deploy::redeploy_any(&ctx, again("aaaaaaa1")).await.err().unwrap(),
            ];
            for e in said {
                assert!(format!("{e:#}").contains("to 0.3.0 now, and its dashboard with it"), "{e:#}");
            }
            assert_eq!(production(&ctx, DASHBOARD_PROJECT).await, "aaaaaaa2");
        }
        // One building since before it began ends without going live.
        assert!(!publish(&ctx, DASHBOARD_PROJECT, "aaaaaaa3").await);
        assert_eq!(production(&ctx, DASHBOARD_PROJECT).await, "aaaaaaa2");
        let routes = ctx.store.get_value::<forkrail_common::routes::Routes>(crate::state::ROUTES_KEY).await.unwrap().unwrap();
        assert!(routes.hosts.iter().any(|(h, id)| h.contains("aaaaaaa3") && id == "aaaaaaa3"), "it keeps its own address");
        assert!(!routes.hosts.iter().any(|(h, id)| !h.contains("aaaaaaa3") && id == "aaaaaaa3"), "and no other");
        assert_eq!(deploy::rollback(&ctx, "shop", Some("bbbbbbb1")).await.unwrap(), "bbbbbbb1");

        // The upgrade itself does both.
        ctx.upgrading = true;
        assert_eq!(deploy::rollback(&ctx, DASHBOARD_PROJECT, Some("aaaaaaa1")).await.unwrap(), "aaaaaaa1");
        assert!(publish(&ctx, DASHBOARD_PROJECT, "aaaaaaa4").await);
        ctx.upgrading = false;

        // Over, but this one was building since before it ended: it doesn't go live either.
        run("back", "done", now_ms() - 5_000, Some(now_ms() - 5_000)).await;
        let mut building = deploy::record(&ctx, "aaaaaaa4").await.unwrap();
        (building.id, building.created, building.status) = ("aaaaaaa6".into(), crate::state::rfc3339(now_ms() / 1000 - 60), crate::state::Status::Building);
        ctx.store.update(&crate::state::deployment_key("aaaaaaa6"), |_: Option<crate::state::DeploymentRecord>| Ok(building.clone())).await.unwrap();
        assert!(!publish(&ctx, DASHBOARD_PROJECT, "aaaaaaa6").await);
        assert_eq!(production(&ctx, DASHBOARD_PROJECT).await, "aaaaaaa4");
        // What's asked for now is a person's again, whether it finished or went quiet.
        assert_eq!(deploy::rollback(&ctx, DASHBOARD_PROJECT, Some("aaaaaaa1")).await.unwrap(), "aaaaaaa1");
        run("upgrade", "running", now_ms() - STALE_MS - 1_000, None).await;
        assert!(publish(&ctx, DASHBOARD_PROJECT, "aaaaaaa5").await);
        assert_eq!(production(&ctx, DASHBOARD_PROJECT).await, "aaaaaaa5");
    }

    #[test]
    fn setups_change_with_what_they_take() {
        assert_eq!(analytics_setup(), analytics_setup());
        let parts = Parts { router_sha256: "a".into(), vector_key: "v".into(), vector_sha256: "s".into(), ..Default::default() };
        let other = Parts { router_sha256: "b".into(), ..parts.clone() };
        assert_ne!(router_setup("X=1\n", &parts), router_setup("X=1\n", &other));
        assert_ne!(router_setup("X=1\n", &parts), router_setup("X=2\n", &parts));
        assert_eq!(router_setup("X=1\n", &parts), router_setup("X=1\n", &parts.clone()));
    }

    #[test]
    fn releases_come_over_https_or_from_the_install_bucket() {
        let bucket = "forkrail-artifacts-123456789012";
        // SAFETY: tests that read FORKRAIL_RELEASES run in this one test.
        unsafe { std::env::set_var("FORKRAIL_RELEASES", "s3://forkrail-artifacts-123456789012/test-releases/") };
        assert!(matches!(ReleaseSource::configured(bucket).unwrap(), ReleaseSource::Bucket { ref prefix, .. } if prefix == "test-releases"));
        unsafe { std::env::set_var("FORKRAIL_RELEASES", "s3://someone-elses/x") };
        assert!(ReleaseSource::configured(bucket).is_err());
        unsafe { std::env::set_var("FORKRAIL_RELEASES", "http://example.com/releases") };
        assert!(ReleaseSource::configured(bucket).is_err());
        unsafe { std::env::remove_var("FORKRAIL_RELEASES") };
        assert!(matches!(ReleaseSource::configured(bucket).unwrap(), ReleaseSource::Https(ref u) if u == "https://github.com/forkrail/forkrail/releases"));
    }
}
