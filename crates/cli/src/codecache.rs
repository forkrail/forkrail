//! Node apps' code caches (the runtime's codecache.rs): V8's compiled code of a deployment's
//! modules, taken from the deployment while it runs, so that its cold starts, and the next
//! deployment's, read compiled code instead of compiling it all again. Deploys take no longer for
//! it.
//!
//! A production deployment has two:
//!
//! - its own, made from itself: stored in each region its function runs in, where every new
//!   environment downloads it as it starts (forkrail_common::codecache has where, the runtime's
//!   livecache.rs how). A published deployment never changes, and needn't: what's stored for it does.
//! - the one it's published with, a layer: made from the production deployment before it, for the
//!   starts before it has its own, and for the modules a start needs before the download is there.
//!
//! Each module's cache is named by a hash of its source, so a module the next deployment changed is
//! compiled as before, and one it kept (the framework, the packages) is read compiled.
//!
//! Its own is taken in rounds (`ROUNDS`): as it goes live, for what starting it compiles, and again
//! as its requests have reached more of its code. A round asks its function for the cache
//! (forkrail_common::CodeCacheRequest), and the environments that answer say what their app has
//! compiled by then. What they add is merged with what's stored: of a module both have, the one
//! with more of its functions compiled. The rounds are messages of the queue `forkrail-code-cache`
//! (`begin`), which the control function reads (`take`), so nothing waits for one, however many
//! projects deploy at once. The first and the last round also publish the result as a version of
//! the project's layer `forkrail-cache-<project>` in each region, for the next deployment
//! (`newest`; lambda.rs `publish_package`). `state/code-cache/<project>.json` keeps those versions
//! (`Kept`), the newest first; older ones are deleted but for the one before (`KEEP`), which a
//! publish may have just picked.
//!
//! Production only, both ways (`ships`): a preview is never asked for a cache and never gets
//! one. V8 checks a cache's version and its source's length, not its content, so whoever writes a
//! cache decides what the deployment that reads it runs; a preview's (a branch's code) must never
//! reach production. The app could have written anything into its answer: it's read as a pack
//! within limits and written again (`unpacked`), and only ever goes back to its own project. To a
//! project whose app was broken into, that's the way its next deployment could be too: one deployed
//! with `FORKRAIL_CODE_CACHE=0` drops all the project has (`forget`), and it starts over. So does
//! one built without the build cache once it's production, which keeps the cache on: what was
//! published before it is behind the project's floor (`before_floor`), never used or made again,
//! and deleted by the next production deployment's first round (`drop_older`).
//!
//! A code cache never fails anything: what goes wrong is logged, and the deployment starts as it
//! would without.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use aws_sdk_s3::types::ServerSideEncryption;
use aws_sdk_lambda::error::DisplayErrorContext;
use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::InvocationType;
use base64::Engine;
use forkrail_common::codecache::{self, MAX_LIVE_BYTES, PLACE_ENV, Place};
use forkrail_common::install::{WORKER_ROLE, function_name, shared_role};
use forkrail_common::{CODE_CACHE_ZIP_DIR, CodeCacheReport, CodeCacheRequest};
use serde::{Deserialize, Serialize};

use crate::deploy::Ctx;
use crate::publish::Lock;
use crate::state::{self, DeploymentRecord, Status, Target, s3_error};

/// How long a deployment's function may take to answer: a cold start (the runtime gives an app 9 s
/// to listen) and the pack.
const ASK_WAIT: Duration = Duration::from_secs(60);
/// The most an answer's cache may hold, unzipped: twice what's stored, so that three answers and
/// the stored one fit in a small control function.
const MAX_BYTES: usize = 2 * MAX_LIVE_BYTES;
/// When a deployment's cache is taken: this many seconds after it went live.
const ROUNDS: [u64; 4] = [0, 120, 900, 3600];
/// How many environments a round after the first asks at once: each served requests of its own.
const COPIES: usize = 3;
/// The longest SQS holds a message back.
const MAX_DELAY_S: u64 = 900;
/// The metadata that says which Node made a stored cache: V8 takes one only from its own version.
const NODE_META: &str = "node";
/// Layer versions kept per region: the newest, and the one a publish may have just picked.
const KEEP: usize = 2;
/// How a cache's layer versions are described: `<DESCRIPTION>: deployment <id>`.
pub const DESCRIPTION: &str = "forkrail code cache";
/// The entries Node runs (the runtime's app.rs `NODE_EXTENSIONS`).
const NODE_EXTENSIONS: [&str; 6] = ["mjs", "js", "cjs", "ts", "mts", "cts"];
const STATE_PREFIX: &str = "state/code-cache/";

/// A project's code cache, as `STATE_PREFIX<project>.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Kept {
    /// The deployment the newest was made from.
    #[serde(default)]
    deployment: String,
    /// That deployment's number (`DeploymentRecord::seq`), for `before_floor`; 0 in one kept
    /// before they were counted, which any floor puts behind it.
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    files: u64,
    #[serde(default)]
    bytes: u64,
    /// The Node that made it (`v24.13.0`).
    #[serde(default)]
    node: String,
    /// Region → its layer versions' ARNs, the newest first.
    #[serde(default)]
    layers: BTreeMap<String, Vec<String>>,
}

fn state_key(project: &str) -> String {
    format!("{STATE_PREFIX}{project}.json")
}

/// Whether a deployment runs a Node app of its own (`runtime`, its entry): one with a code cache.
pub fn node_app(runtime: &str, entry: &str) -> bool {
    runtime.starts_with("nodejs") && entry.rsplit_once('.').is_some_and(|(_, ext)| NODE_EXTENSIONS.contains(&ext))
}

/// Whether a deployment of `target` running `runtime` and `entry` makes the project's code cache
/// and is published with it: a production Node app's. Not on a server, whose store has neither the
/// workers' folders nor the layers' way of taking one.
pub fn ships(target: Target, runtime: &str, entry: &str) -> bool {
    target == Target::Production && node_app(runtime, entry) && !crate::place::on_server()
}

/// `0` in the project's env vars turns the cache off: the runtime uses none and gives none
/// (its codecache.rs), so nothing is shipped either.
pub const SETTING: &str = "FORKRAIL_CODE_CACHE";

pub fn turned_off(env: &BTreeMap<String, String>) -> bool {
    env.get(SETTING).is_some_and(|v| v.trim() == "0")
}

/// The project's newest code cache: the deployment it was made from, and its layer version in each
/// region it was published in. None when there's none, or it can't be read (said in the log).
pub struct Newest {
    pub deployment: String,
    /// That deployment's number (`DeploymentRecord::seq`).
    pub seq: u64,
    pub layers: BTreeMap<String, String>,
}

impl Newest {
    /// Whether a deployment of the project `project` may start with it: not made by one published
    /// before its floor (`before_floor`). Read under the project's lock, as publishing reads it.
    pub fn usable(&self, project: Option<&state::Project>) -> bool {
        !before_floor(&self.deployment, self.seq, project.and_then(|p| p.code_cache_floor.as_ref()))
    }
}

/// Whether deployment `id`, the project's `seq`th published, came before the project's `floor`: a
/// production deployment built without the build cache became production after it was published,
/// so its code caches are never used, kept or made again. The floor's own deployment didn't.
pub fn before_floor(id: &str, seq: u64, floor: Option<&state::CodeCacheFloor>) -> bool {
    floor.is_some_and(|floor| id != floor.deployment && seq <= floor.seq)
}

/// Whether making `rec` production puts the project's code caches behind a floor (`on_production`):
/// it was built without the build cache, and is of the kind that has one.
pub fn sets_floor(rec: &DeploymentRecord) -> bool {
    rec.no_cache && ships(rec.target, &rec.runtime, &rec.entry)
}

/// `project`'s production is now deployment `rec`: if it `sets_floor`, every deployment published
/// so far is behind it, and so is one whose publish took its number but didn't finish (it failed
/// after writing its record, or lost the lock): that number is used up. Called under the project's
/// publish lock wherever production is set, so that no deployment publishes with a code cache from
/// behind a floor set meanwhile.
pub fn on_production(project: &mut state::Project, rec: &DeploymentRecord) {
    if sets_floor(rec) {
        project.published += 1;
        project.code_cache_floor = Some(state::CodeCacheFloor { deployment: rec.id.clone(), seq: project.published, dropped: false });
    }
}

pub async fn newest(ctx: &Ctx, project: &str) -> Option<Newest> {
    match ctx.store.get_value::<Kept>(&state_key(project)).await {
        Ok(kept) => kept.map(|kept| Newest {
            deployment: kept.deployment,
            seq: kept.seq,
            layers: kept.layers.into_iter().filter_map(|(region, versions)| versions.into_iter().next().map(|arn| (region, arn))).collect(),
        }),
        Err(e) => {
            crate::deploy::log(&format!("{project}: published without its code cache"));
            eprintln!("{project}: reading its code cache: {e:#}");
            None
        }
    }
}

/// The variable that tells `deployment`'s function where its own cache is, for a production Node
/// app's that runs as the shared role: that role reads no other project's. None for others, and
/// when the role can't be looked up (said in the log).
pub async fn place(ctx: &Ctx, target: Target, runtime: &str, entry: &str, role: Option<&str>, function: &str, deployment: &str) -> Option<(String, String)> {
    if !ships(target, runtime, entry) || !shared_role(role) {
        return None;
    }
    match worker_id(ctx).await {
        Ok(worker) => {
            let place = Place { account: ctx.install.account.clone(), bucket: ctx.install.bucket.clone(), key: codecache::key(&worker, function, deployment) };
            Some((PLACE_ENV.to_owned(), place.to_string()))
        }
        Err(e) => {
            crate::deploy::warn(&format!("deployment {deployment} is published without a code cache of its own: {e:#}"));
            None
        }
    }
}

/// The shared role's id (`AROA…`), which its functions' sessions carry and the caches' folders are
/// named by. It changes only if the role is made again.
async fn worker_id(ctx: &Ctx) -> Result<String> {
    static ID: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    ID.get_or_try_init(|| async {
        let role = aws_sdk_iam::Client::new(&ctx.config).get_role().role_name(WORKER_ROLE).send().await.map_err(|e| anyhow::anyhow!("reading the role {WORKER_ROLE}: {}", DisplayErrorContext(&e)))?;
        role.role().map(|role| role.role_id().to_owned()).context("the role has no id")
    })
    .await
    .cloned()
}

/// One round of taking a deployment's cache, as a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Round {
    deployment: String,
    /// Which of `ROUNDS`.
    round: usize,
    /// When the deployment went live, Unix seconds.
    since: u64,
}

impl Round {
    /// How long until it's due.
    fn wait(&self, now: u64) -> u64 {
        let after = ROUNDS.get(self.round).copied().unwrap_or(0);
        self.since.saturating_add(after).saturating_sub(now)
    }

    /// The one after it, if there is one.
    fn next(&self) -> Option<Round> {
        (self.round + 1 < ROUNDS.len()).then(|| Round { round: self.round + 1, ..self.clone() })
    }

    /// Whether what it makes is kept for the project's next deployment too.
    fn for_the_next(&self) -> bool {
        self.round == 0 || self.round + 1 == ROUNDS.len()
    }
}

/// `rec` was published for production, went live, or runs in a new region: take its cache, from now
/// on. Nothing waits for it, and nothing fails with it.
pub async fn begin(ctx: &Ctx, rec: &DeploymentRecord) {
    if rec.function.is_empty() || !ships(rec.target, &rec.runtime, &rec.entry) {
        return;
    }
    if let Err(e) = send(ctx, &Round { deployment: rec.id.clone(), round: 0, since: state::now_secs() }).await {
        crate::deploy::warn(&format!("deployment {}'s code cache won't be made: {e:#}", rec.id));
    }
}

async fn send(ctx: &Ctx, round: &Round) -> Result<()> {
    let wait = round.wait(state::now_secs()).min(MAX_DELAY_S);
    crate::schedules::sqs(ctx)
        .send_message()
        .queue_url(ctx.install.code_cache_queue_url())
        .message_body(serde_json::to_string(round)?)
        .delay_seconds(wait as i32)
        .send()
        .await
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("sending to the queue {}: {}", codecache::QUEUE, aws_sdk_sqs::error::DisplayErrorContext(&e)))
}

/// A message of the queue: the round it asks for, if it's due, and the next one sent. What
/// happened, for the log; None when there was nothing to do.
pub async fn take(ctx: &Ctx, message: &str) -> Result<Option<String>> {
    let round: Round = serde_json::from_str(message).context("not a code cache's round")?;
    if round.wait(state::now_secs()) > 5 {
        send(ctx, &round).await?;
        return Ok(None);
    }
    let Some(rec) = ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(&round.deployment)).await? else { return Ok(None) };
    if rec.status != Status::Ready || rec.function.is_empty() || rec.version.is_empty() || !ships(rec.target, &rec.runtime, &rec.entry) {
        return Ok(None);
    }
    let Some(project) = ctx.store.get_value::<state::Project>(&state::project_key(&rec.project)).await? else { return Ok(None) };
    // One published for production but not live yet has its first round all the same, and the others
    // once it's promoted; one that another took over from has no more requests to learn from.
    let live = project.production.as_deref() == Some(rec.id.as_str());
    if !live && round.round > 0 {
        return Ok(None);
    }
    // Whichever production deployment's first round comes first after a floor deletes what's
    // behind it, its own too if it's one of them (rolled back to), until that's done once.
    let floor = project.code_cache_floor.as_ref();
    if live && round.round == 0 && let Some(floor) = floor.filter(|floor| !floor.dropped) {
        match drop_older(ctx, &rec).await {
            Ok(0) => {}
            Ok(dropped) => crate::deploy::log(&format!("{}: {dropped} code caches made before deployment {} became production are deleted, as it was built without the build cache", rec.project, floor.deployment)),
            Err(e) => crate::deploy::warn(&format!("{}: code caches made before deployment {} became production are left, for the next production deployment's first round: {e:#}", rec.project, floor.deployment)),
        }
    }
    // Published before such a deployment became production: none, ever again.
    if before_floor(&rec.id, rec.seq, floor) {
        return Ok(Some(format!("deployment {}'s code cache: none, as it was published before the project's code caches were dropped", rec.id)));
    }
    let done = collect(ctx, &rec, &round, live).await;
    // A runtime from before code caches (a deployment made before an upgrade, rolled back to)
    // gives none in any round: it isn't asked again.
    if let Err(e) = &done
        && e.is::<OlderRuntime>()
    {
        return Ok(Some(format!("deployment {}'s code cache: none, as its runtime is from before code caches; a new deployment has one", rec.id)));
    }
    if live && !matches!(done, Ok(Taken::Off)) && let Some(next) = round.next() {
        send(ctx, &next).await?;
    }
    Ok(match done? {
        Taken::Off => Some(format!("{}: its code cache is off", rec.project)),
        Taken::Nothing(why) => Some(format!("deployment {}'s code cache, round {}: {why}", rec.id, round.round)),
        Taken::Kept(said) => Some(said),
    })
}

/// What a round came to.
#[derive(Debug)]
enum Taken {
    /// The project turned it off.
    Off,
    /// Nothing new, and why.
    Nothing(String),
    Kept(String),
}

/// A cache as it's stored: its pack, how many modules it holds, and the Node that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cache {
    pack: Vec<u8>,
    modules: usize,
    node: String,
}

/// The regions a deployment's function runs in, its own first.
fn regions_of(ctx: &Ctx, rec: &DeploymentRecord) -> Vec<String> {
    std::iter::once(rec.region.clone().unwrap_or_else(|| ctx.install.home_region.clone())).chain(rec.replicas.keys().cloned()).collect()
}

/// Ask `rec`'s function for its cache, and keep what comes.
async fn collect(ctx: &Ctx, rec: &DeploymentRecord, round: &Round, live: bool) -> Result<Taken> {
    let home = &regions_of(ctx, rec)[0];
    // All at once, so that each is another environment's.
    let copies = if round.round == 0 { 1 } else { COPIES };
    let token = token(ctx, home, &rec.function, &rec.version).await?;
    let answers = futures_util::future::join_all((0..copies).map(|_| ask(ctx, home, &rec.function, &rec.version, token.as_deref()))).await;
    keep(ctx, rec, round, live, answers).await
}

/// What `answers` bring to `rec`'s cache. Only a deployment that is `live` makes the one the
/// project's next deployment starts with: one published for production and never promoted (checked
/// and turned down, or overtaken) leaves the project's as it was.
async fn keep(ctx: &Ctx, rec: &DeploymentRecord, round: &Round, live: bool, answers: Vec<Result<CodeCacheReport>>) -> Result<Taken> {
    let regions = regions_of(ctx, rec);
    let (mut reports, mut failed) = (Vec::new(), None);
    for answer in answers {
        match answer {
            Ok(report) if report.off => {
                forget(ctx, &rec.project).await?;
                forget_live(ctx, &rec.project, &regions).await?;
                return Ok(Taken::Off);
            }
            Ok(CodeCacheReport { error: Some(error), .. }) => failed = Some(anyhow::anyhow!("deployment {} made none: {error}", rec.id)),
            Ok(report) => reports.push(report),
            Err(e) => failed = Some(e),
        }
    }
    if reports.is_empty() {
        return Err(failed.unwrap_or_else(|| anyhow::anyhow!("no answer")));
    }
    // An environment that has served no request has what starting it compiled, which the first round
    // took already; one that couldn't start with the stored cache has the one to replace it.
    let fresh = reports.iter().any(|report| report.fresh);
    if fresh {
        reports.retain(|report| report.fresh);
    } else if round.round > 0 {
        reports.retain(|report| report.requests > 0);
    }
    if reports.is_empty() {
        return Ok(Taken::Nothing("the environments that answered have served no requests".to_owned()));
    }
    // An app of ES modules only.
    reports.retain(|report| report.files > 0);
    if reports.is_empty() {
        return Ok(Taken::Nothing("its app has loaded no CommonJS modules, the only ones a cache holds".to_owned()));
    }
    let requests: u64 = reports.iter().map(|report| report.requests).sum();
    let node = reports[0].node.clone();
    let packs = reports.iter().filter(|report| report.node == node).map(|report| unpacked(&report.pack)).collect::<Result<Vec<_>>>()?;

    let worker = if shared_role(rec.role.as_deref()) { Some(worker_id(ctx).await?) } else { None };
    let key = worker.as_deref().map(|worker| codecache::key(worker, &rec.function, &rec.id));
    let stored = match &key {
        Some(key) if !fresh => stored(ctx, &regions[0], key).await?.filter(|stored| stored.node == node),
        _ => None,
    };
    let cache = merged(stored.as_ref(), &packs, node)?;
    if let Some(key) = &key
        && stored.as_ref() != Some(&cache)
    {
        store(ctx, &regions, key, &cache).await?;
        // Its records go before its stored files when a project or a deployment is deleted, so one
        // still there now has its cache deleted later, and one that's gone is this one's to delete.
        if ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(&rec.id)).await?.is_none() {
            unstore(ctx, &regions, key).await?;
            return Ok(Taken::Nothing("it was deleted meanwhile".to_owned()));
        }
        // A floor set while this round ran (`take` checks before): what it stored goes.
        let floor = ctx.store.get_value::<state::Project>(&state::project_key(&rec.project)).await?.and_then(|p| p.code_cache_floor);
        if before_floor(&rec.id, rec.seq, floor.as_ref()) {
            unstore(ctx, &regions, key).await?;
            return Ok(Taken::Nothing("the project's code caches were dropped meanwhile".to_owned()));
        }
    }
    let mut said = format!(
        "deployment {}'s code cache, round {}: {} modules ({} KB, Node {}) from {requests} requests",
        rec.id,
        round.round,
        cache.modules,
        cache.pack.len().div_ceil(1024),
        cache.node.trim_start_matches('v')
    );
    if round.for_the_next() && live {
        said.push_str(&keep_layer(ctx, rec, &regions, &cache).await?);
    }
    Ok(Taken::Kept(said))
}

/// `stored`, if there is one, with what `packs` add to it.
fn merged(stored: Option<&Cache>, packs: &[Vec<u8>], node: String) -> Result<Cache> {
    let mut modules = BTreeMap::new();
    for pack in stored.map(|stored| &stored.pack).into_iter().chain(packs) {
        modules = codecache::merge(modules, codecache::read(pack).map_err(anyhow::Error::msg)?);
    }
    if modules.is_empty() {
        bail!("it's empty");
    }
    let (pack, modules) = codecache::write(&modules, MAX_LIVE_BYTES);
    Ok(Cache { pack, modules, node })
}

/// Publish `cache` as the project's layer in `regions`, for its next deployment. Says so.
async fn keep_layer(ctx: &Ctx, rec: &DeploymentRecord, regions: &[String], cache: &Cache) -> Result<String> {
    let id = rec.id.as_str();
    let zip = layer(&cache.pack)?;
    let description = format!("{DESCRIPTION}: deployment {id}");
    let project = rec.project.as_str();
    let published = futures_util::future::join_all(regions.iter().map(|region| {
        let (zip, description) = (zip.clone(), &description);
        async move { (region.clone(), ctx.lambda_in(region).publish_layer(&codecache::layer_name(project), zip, description).await) }
    }))
    .await;
    let mut made = BTreeMap::new();
    let mut failed = Vec::new();
    for (region, outcome) in published {
        match outcome {
            Ok((arn, _)) => {
                made.insert(region, arn);
            }
            Err(e) => failed.push(format!("{region}: {e:#}")),
        }
    }
    if made.is_empty() {
        bail!("publishing it failed: {}", failed.join("; "));
    }

    // Kept under the project's lock, which its deletion holds: a project deleted meanwhile keeps
    // none, and a new project of the same name never gets this one's. Nor does a deployment that
    // another took production from meanwhile: that one's are the project's now. Nor one behind the
    // project's floor, set meanwhile; and what's kept from behind it goes, in every region.
    let lock = Lock::acquire(ctx, &rec.project, &format!("code-cache-{id}")).await?;
    let kept = async {
        let floor = match ctx.store.get_value::<state::Project>(&state::project_key(&rec.project)).await? {
            None => return Ok(Err(format!("{} was deleted meanwhile", rec.project))),
            Some(project) if project.production.as_deref() != Some(id) => return Ok(Err(format!("deployment {id} is no longer production"))),
            Some(project) if before_floor(id, rec.seq, project.code_cache_floor.as_ref()) => return Ok(Err("the project's code caches were dropped meanwhile".to_owned())),
            Some(project) => project.code_cache_floor,
        };
        let mut gone = Vec::new();
        ctx.store
            .update::<Kept, _>(&state_key(&rec.project), |kept| {
                let mut kept = kept.unwrap_or_default();
                gone.clear();
                // What a deployment before the floor made is left out in every region, also those
                // where this one's failed to publish.
                if before_floor(&kept.deployment, kept.seq, floor.as_ref()) {
                    gone.extend(std::mem::take(&mut kept.layers).into_iter().flat_map(|(region, versions)| versions.into_iter().map(move |arn| (region.clone(), arn))));
                }
                for (region, arn) in &made {
                    let versions = kept.layers.entry(region.clone()).or_default();
                    versions.insert(0, arn.clone());
                    let past = versions.len().min(KEEP);
                    gone.extend(versions.drain(past..).map(|arn| (region.clone(), arn)));
                }
                (kept.deployment, kept.seq) = (id.to_owned(), rec.seq);
                (kept.files, kept.bytes, kept.node) = (cache.modules as u64, cache.pack.len() as u64, cache.node.clone());
                Ok(kept)
            })
            .await?;
        Ok::<_, anyhow::Error>(Ok(gone))
    }
    .await;
    lock.release(ctx).await;
    let gone = match kept {
        Ok(Ok(gone)) => gone,
        // Not kept (or failed): what was just made goes.
        outcome => {
            delete(ctx, made.iter().map(|(region, arn)| (region.clone(), arn.clone()))).await;
            return outcome.map(|why| format!("; {}", why.err().unwrap_or_default()));
        }
    };
    delete(ctx, gone).await;
    let mut said = "; the project's next deployment starts with it".to_owned();
    if !failed.is_empty() {
        said.push_str(&format!(", but not in {}", failed.join("; ")));
    }
    Ok(said)
}

/// The bucket a region's functions read their caches from.
fn bucket(ctx: &Ctx, region: &str) -> String {
    if region == ctx.install.home_region { ctx.store.bucket.clone() } else { ctx.install.code_bucket(region) }
}

/// The cache stored at `key` in `region`. None when there's none, or it isn't one.
async fn stored(ctx: &Ctx, region: &str, key: &str) -> Result<Option<Cache>> {
    let bucket = bucket(ctx, region);
    let got = match ctx.s3_in(region).get_object().bucket(&bucket).key(key).expected_bucket_owner(&ctx.install.account).send().await {
        Ok(got) => got,
        Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_key()) => return Ok(None),
        Err(e) => bail!("reading s3://{bucket}/{key}: {}", s3_error(&e)),
    };
    let node = got.metadata().and_then(|meta| meta.get(NODE_META)).cloned().unwrap_or_default();
    let zipped = got.body.collect().await.with_context(|| format!("reading s3://{bucket}/{key}"))?.into_bytes();
    let Ok(pack) = codecache::unzipped(&zipped, MAX_BYTES) else { return Ok(None) };
    let modules = codecache::read(&pack).map_err(anyhow::Error::msg)?.len();
    Ok(Some(Cache { pack, modules, node }))
}

/// Put `cache` at `key` in every one of `regions`.
async fn store(ctx: &Ctx, regions: &[String], key: &str, cache: &Cache) -> Result<()> {
    let zipped = bytes::Bytes::from(codecache::zipped(&cache.pack)?);
    let put = regions.iter().map(|region| {
        let zipped = zipped.clone();
        async move {
            let bucket = bucket(ctx, region);
            ctx.s3_in(region)
                .put_object()
                .bucket(&bucket)
                .key(key)
                .expected_bucket_owner(&ctx.install.account)
                // S3's own key, whatever the bucket's default: the workers' role has no other's.
                .server_side_encryption(ServerSideEncryption::Aes256)
                .content_type("application/octet-stream")
                .metadata(NODE_META, &cache.node)
                .body(zipped.into())
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("writing s3://{bucket}/{key}: {}", s3_error(&e)))
        }
    });
    futures_util::future::join_all(put).await.into_iter().collect::<Result<Vec<_>>>()?;
    Ok(())
}

/// Delete the cache at `key` from `regions`.
async fn unstore(ctx: &Ctx, regions: &[String], key: &str) -> Result<()> {
    for region in regions {
        let bucket = bucket(ctx, region);
        ctx.s3_in(region)
            .delete_object()
            .bucket(&bucket)
            .key(key)
            .expected_bucket_owner(&ctx.install.account)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("deleting s3://{bucket}/{key}: {}", s3_error(&e)))?;
    }
    Ok(())
}

/// Deployments `removed` are gone, their records too: so are their own caches. What fails is said.
pub async fn remove(ctx: &Ctx, removed: &[DeploymentRecord]) {
    let had: Vec<&DeploymentRecord> = removed.iter().filter(|rec| !rec.function.is_empty() && ships(rec.target, &rec.runtime, &rec.entry) && shared_role(rec.role.as_deref())).collect();
    if had.is_empty() {
        return;
    }
    let worker = match worker_id(ctx).await {
        Ok(worker) => worker,
        Err(e) => return crate::deploy::warn(&format!("removed deployments' code caches are left: {e:#}")),
    };
    for rec in had {
        if let Err(e) = unstore(ctx, &regions_of(ctx, rec), &codecache::key(&worker, &rec.function, &rec.id)).await {
            crate::deploy::warn(&format!("deployment {}'s code cache is left: {e:#}", rec.id));
        }
    }
}

/// `rec` is the project's production and the project has a floor (`before_floor`) whose deletes
/// aren't done: delete what's behind it, the layer its next deployment would have started with and
/// the deployments' own caches, in every region its functions may run in, then mark it done. How
/// many were deleted.
async fn drop_older(ctx: &Ctx, rec: &DeploymentRecord) -> Result<usize> {
    // The floor as it is under the project's lock, which `keep_layer` keeps its layers under: a newer
    // one, or none in a project deleted (and made again) since, is what counts. Layers are deleted
    // after.
    let lock = Lock::acquire(ctx, &rec.project, &format!("code-cache-{}", rec.id)).await?;
    let read = async {
        let Some(project) = ctx.store.get_value::<state::Project>(&state::project_key(&rec.project)).await? else { return Ok(None) };
        let Some(floor) = project.code_cache_floor.clone().filter(|floor| !floor.dropped) else { return Ok(None) };
        let key = state_key(&rec.project);
        let stale = match ctx.store.get_value::<Kept>(&key).await? {
            Some(kept) if before_floor(&kept.deployment, kept.seq, Some(&floor)) => {
                ctx.store.delete(&key).await?;
                Some(kept)
            }
            _ => None,
        };
        Ok::<_, anyhow::Error>(Some((project, floor, stale)))
    }
    .await;
    lock.release(ctx).await;
    let Some((project, floor, stale)) = read? else { return Ok(0) };
    let mut dropped = 0;
    if let Some(kept) = stale {
        let versions: Vec<(String, String)> = kept.layers.into_iter().flat_map(|(region, arns)| arns.into_iter().map(move |arn| (region.clone(), arn))).collect();
        dropped += versions.len().max(1);
        delete(ctx, versions).await;
    }

    // As project.rs `delete` gathers them: the install's regions, its home, the project's own, and
    // this deployment's.
    let mut regions: BTreeSet<String> = ctx.store.settings().await?.regions.into_iter().collect();
    regions.insert(ctx.install.home_region.clone());
    regions.extend(project.regions.iter().cloned());
    regions.extend(regions_of(ctx, rec));
    let folder = codecache::folder(&worker_id(ctx).await?, &rec.function);
    let mut failed = Vec::new();
    for region in &regions {
        let outcome = async {
            for key in listed(ctx, region, &folder).await? {
                let id = key.strip_prefix(&folder).and_then(|name| name.strip_suffix(".pack.zst")).unwrap_or_default();
                // One whose record is gone has no deployment left to use it.
                let seq = ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(id)).await?.map_or(0, |r| r.seq);
                if before_floor(id, seq, Some(&floor)) {
                    unstore(ctx, std::slice::from_ref(region), &key).await?;
                    dropped += 1;
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(e) = outcome {
            failed.push(format!("{region}: {e:#}"));
        }
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("; "));
    }
    // Done for this floor; a newer one has its own to do.
    ctx.store
        .update::<state::Project, _>(&state::project_key(&rec.project), |current| {
            let mut p = current.context("deleted meanwhile")?;
            if let Some(now) = p.code_cache_floor.as_mut().filter(|now| now.deployment == floor.deployment && now.seq == floor.seq) {
                now.dropped = true;
            }
            Ok(p)
        })
        .await?;
    Ok(dropped)
}

/// The keys under `folder` in `region`'s code bucket; none in a region without one.
async fn listed(ctx: &Ctx, region: &str, folder: &str) -> Result<Vec<String>> {
    let bucket = bucket(ctx, region);
    let mut pages = ctx.s3_in(region).list_objects_v2().bucket(&bucket).prefix(folder).expected_bucket_owner(&ctx.install.account).into_paginator().send();
    let mut keys = Vec::new();
    while let Some(page) = pages.next().await {
        match page {
            Ok(page) => keys.extend(page.contents().iter().filter_map(|o| o.key().map(str::to_owned))),
            Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_bucket()) => break,
            Err(e) => bail!("listing s3://{bucket}/{folder}: {}", s3_error(&e)),
        }
    }
    Ok(keys)
}

/// Delete every deployment's own cache of `project` from `regions`.
pub async fn forget_live(ctx: &Ctx, project: &str, regions: &[String]) -> Result<()> {
    // A server has none (`mode`).
    if crate::place::on_server() {
        return Ok(());
    }
    let folder = codecache::folder(&worker_id(ctx).await?, &function_name(project));
    for region in regions {
        for key in listed(ctx, region, &folder).await? {
            unstore(ctx, std::slice::from_ref(region), &key).await?;
        }
    }
    Ok(())
}

/// A runtime from before code caches, which can't give one.
#[derive(Debug)]
struct OlderRuntime;

impl std::fmt::Display for OlderRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("its runtime is from before code caches")
    }
}

impl std::error::Error for OlderRuntime {}

/// Whether a function error is lambda_runtime's for a payload its handler's type can't hold: a
/// runtime from before code caches, whose handler takes a worker's payload only (as warm.rs reads
/// a warm-up's).
fn older_runtime(answer: &[u8]) -> bool {
    String::from_utf8_lossy(answer).contains("failed to deserialize the incoming data")
}

/// The token `function`'s `version` takes a code cache request with (`codecache::TOKEN_ENV`), from
/// its configuration: none in one published before there were tokens, whose runtime asks for none.
async fn token(ctx: &Ctx, region: &str, function: &str, version: &str) -> Result<Option<String>> {
    let cfg = ctx
        .lambda_in(region)
        .client
        .get_function_configuration()
        .function_name(function)
        .qualifier(version)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("reading {function}:{version}: {}", DisplayErrorContext(&e)))?;
    if let Some(error) = cfg.environment().and_then(|e| e.error()) {
        bail!("{function}:{version}: its env vars can't be read: {}", error.message().unwrap_or("no reason given"));
    }
    Ok(cfg.environment().and_then(|e| e.variables()).and_then(|vars| vars.get(codecache::TOKEN_ENV)).cloned())
}

/// Ask `function`'s `version` in `region` for its app's code cache, with its `token`.
async fn ask(ctx: &Ctx, region: &str, function: &str, version: &str, token: Option<&str>) -> Result<CodeCacheReport> {
    let payload = serde_json::to_vec(&CodeCacheRequest { code_cache: true, token: token.map(str::to_owned) })?;
    let lambda = ctx.lambda_in(region);
    let asked = lambda.client.invoke().function_name(function).qualifier(version).invocation_type(InvocationType::RequestResponse).payload(Blob::new(payload)).send();
    let out = tokio::time::timeout(ASK_WAIT, asked)
        .await
        .map_err(|_| anyhow::anyhow!("{function}:{version} didn't answer within {} s", ASK_WAIT.as_secs()))?
        .map_err(|e| anyhow::anyhow!("asking {function}:{version}: {}", DisplayErrorContext(&e)))?;
    let answer = out.payload().map(|p| p.as_ref()).unwrap_or_default();
    if let Some(error) = out.function_error() {
        if older_runtime(answer) {
            return Err(OlderRuntime.into());
        }
        bail!("{function}:{version}: {error}: {}", String::from_utf8_lossy(&answer[..answer.len().min(500)]));
    }
    serde_json::from_slice(answer).with_context(|| format!("{function}:{version}'s answer"))
}

/// Delete layer versions (region, ARN); what fails is logged, for the sweep to find.
async fn delete(ctx: &Ctx, versions: impl IntoIterator<Item = (String, String)>) {
    for (region, arn) in versions {
        let Some((layer, version)) = arn.rsplit_once(':').and_then(|(rest, v)| Some((rest.rsplit_once(':')?.1, v.parse::<i64>().ok()?))) else {
            crate::deploy::warn(&format!("a code cache's layer version {arn:?} isn't one"));
            continue;
        };
        if let Err(e) = ctx.lambda_in(&region).delete_layer_version(layer, version).await {
            crate::deploy::warn(&format!("{e:#}; `forkrail sweep` removes it"));
        }
    }
}

/// On the project's deletion: every layer version of its code cache, and what kept them.
pub async fn forget(ctx: &Ctx, project: &str) -> Result<()> {
    let key = state_key(project);
    let Some(kept) = ctx.store.get_value::<Kept>(&key).await? else { return Ok(()) };
    for (region, versions) in kept.layers {
        for arn in versions {
            let Some((layer, version)) = arn.rsplit_once(':').and_then(|(rest, v)| Some((rest.rsplit_once(':')?.1, v.parse::<i64>().ok()?))) else { continue };
            // One that can't be deleted now is no longer kept once the record below goes: the
            // sweep finds it.
            if let Err(e) = ctx.lambda_in(&region).delete_layer_version(layer, version).await {
                crate::deploy::warn(&format!("{project}'s code cache in {region} is left for `forkrail sweep`: {e:#}"));
            }
        }
    }
    ctx.store.delete(&key).await
}

/// Every code cache layer version the projects keep, by ARN: what the sweep leaves.
pub async fn kept_layers(ctx: &Ctx) -> Result<BTreeSet<String>> {
    let mut kept = BTreeSet::new();
    for key in ctx.store.list(STATE_PREFIX).await? {
        if let Some(state) = ctx.store.get_value::<Kept>(&key).await? {
            kept.extend(state.layers.into_values().flatten());
        }
    }
    Ok(kept)
}

/// The pack a function answered with, which its app could have written anything into: a pack within
/// limits, with something in it.
fn unpacked(answer: &str) -> Result<Vec<u8>> {
    let zipped = base64::engine::general_purpose::STANDARD.decode(answer.as_bytes()).context("its cache")?;
    let pack = codecache::unzipped(&zipped, MAX_BYTES).map_err(|e| anyhow::anyhow!("its cache: {e}"))?;
    if codecache::read(&pack).map_err(anyhow::Error::msg)?.is_empty() {
        bail!("it's empty");
    }
    Ok(pack)
}

/// The layer that ships `pack`: at `/opt/forkrail-cache/cjs.pack`, read only.
fn layer(pack: &[u8]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(0o444);
    zip.start_file(format!("{CODE_CACHE_ZIP_DIR}{PACK}"), options)?;
    zip.write_all(pack)?;
    Ok(zip.finish()?.into_inner())
}

/// The cache's one file, under `CODE_CACHE_ZIP_DIR` (`/opt/forkrail-cache` once it's a layer).
const PACK: &str = "cjs.pack";

#[cfg(test)]
mod tests {
    use super::*;

    /// A pack of modules named by a digit repeated.
    fn pack(modules: &[(char, &[u8])]) -> Vec<u8> {
        let modules = modules.iter().map(|(digit, cache)| (digit.to_string().repeat(40), *cache)).collect();
        codecache::write(&modules, 1 << 20).0
    }

    /// `pack` as a function answers with it.
    fn sent(pack: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(codecache::zipped(pack).unwrap())
    }

    #[test]
    fn an_answer_is_a_pack_with_something_in_it() {
        let good = pack(&[('a', b"v8"), ('b', b"abc")]);
        assert_eq!(unpacked(&sent(&good)).unwrap(), good);
        assert!(unpacked(&sent(b"FRCC2\n")).is_err());
        assert!(unpacked(&sent(&pack(&[]))).is_err());
        assert!(unpacked(&base64::engine::general_purpose::STANDARD.encode(&good)).is_err(), "not zipped");
        assert!(unpacked("not base64!").is_err());
        assert!(unpacked("").is_err());
        // As a layer: the one file, read only.
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(layer(&good).unwrap())).unwrap();
        assert_eq!(archive.len(), 1);
        assert_eq!(archive.by_name("forkrail-cache/cjs.pack").unwrap().unix_mode(), Some(0o100444));
    }

    #[test]
    fn a_round_adds_to_what_is_stored() {
        let first = merged(None, &[pack(&[('a', b"start"), ('b', b"b")])], "v24.13.0".into()).unwrap();
        assert_eq!((first.modules, first.node.as_str()), (2, "v24.13.0"));
        // Two environments: one ran more of `b`, the other a route of its own; `a` had shrunk in both.
        let second = merged(Some(&first), &[pack(&[('a', b"sta"), ('b', b"b, and more")]), pack(&[('a', b"st"), ('c', b"route")])], "v24.13.0".into()).unwrap();
        assert_eq!(second.pack, pack(&[('a', b"start"), ('b', b"b, and more"), ('c', b"route")]));
        // Nothing new: the same cache, which isn't stored again.
        assert_eq!(merged(Some(&second), &[pack(&[('c', b"route")])], "v24.13.0".into()).unwrap(), second);
        assert!(merged(None, &[], "v24.13.0".into()).is_err());
    }

    #[test]
    fn a_floor_puts_what_was_published_before_it_behind() {
        let rec = |id: &str, seq: u64, no_cache: bool| -> DeploymentRecord {
            serde_json::from_value(serde_json::json!({
                "id": id, "project": "shop", "target": "production", "created": "2026-12-24T18:00:00Z", "status": "ready",
                "function": "forkrail-app-shop", "version": "3", "runtime": "nodejs24.x", "entry": "server.mjs", "seq": seq, "no_cache": no_cache,
            }))
            .unwrap()
        };
        let mut project = state::Project { published: 7, ..Default::default() };
        // Production without the build cache: everything published so far, but itself, and the
        // number a publish under way may have taken.
        on_production(&mut project, &rec("shop-2", 5, false));
        assert_eq!((project.code_cache_floor.as_ref(), project.published), (None, 7));
        on_production(&mut project, &rec("shop-5", 5, true));
        let floor = project.code_cache_floor.clone().unwrap();
        assert_eq!(floor, state::CodeCacheFloor { deployment: "shop-5".into(), seq: 8, dropped: false });
        assert_eq!(project.published, 8);
        let newest = |deployment: &str, seq| Newest { deployment: deployment.into(), seq, layers: BTreeMap::new() };
        assert!(!newest("shop-2", 2).usable(Some(&project)));
        assert!(!newest("shop-6", 6).usable(Some(&project)), "published before, made production after");
        assert!(!newest("shop-8", 8).usable(Some(&project)), "under way then");
        assert!(!newest("shop-old", 0).usable(Some(&project)), "kept before deployments were counted");
        assert!(newest("shop-5", 5).usable(Some(&project)));
        assert!(newest("shop-9", 9).usable(Some(&project)));
        assert!(newest("shop-2", 2).usable(Some(&state::Project::default())) && newest("shop-2", 2).usable(None));
        // A preview never sets one, nor does a deployment without a function.
        assert!(!sets_floor(&DeploymentRecord { target: Target::Preview, ..rec("shop-9", 9, true) }));
        assert!(!sets_floor(&DeploymentRecord { runtime: String::new(), ..rec("shop-9", 9, true) }));
        // A later one moves it.
        project.published = 9;
        on_production(&mut project, &rec("shop-9", 9, true));
        assert_eq!(project.code_cache_floor.as_ref().map(|f| f.seq), Some(10));
        assert!(before_floor("shop-5", 5, project.code_cache_floor.as_ref()));
        assert!(!before_floor("shop-9", 9, project.code_cache_floor.as_ref()));
    }

    #[test]
    fn rounds_come_when_theyre_due() {
        let went_live = 1_000_000;
        let mut round = Round { deployment: "shop-1a2b3c4d".into(), round: 0, since: went_live };
        assert_eq!(round.wait(went_live), 0);
        let mut waits = Vec::new();
        let mut kept = vec![round.for_the_next()];
        while let Some(next) = round.next() {
            waits.push(next.wait(went_live));
            kept.push(next.for_the_next());
            round = next;
        }
        assert_eq!(waits, [120, 900, 3600]);
        assert_eq!(kept, [true, false, false, true]);
        assert_eq!((round.wait(went_live + 3000), round.wait(went_live + 9999)), (600, 0));
        let message = serde_json::to_string(&round).unwrap();
        assert_eq!(serde_json::from_str::<Round>(&message).unwrap(), round);
    }

    #[test]
    fn a_runtime_from_before_code_caches_is_told_apart() {
        let older = br#"{"errorType":"&lambda_runtime::deserializer::DeserializeError","errorMessage":"failed to deserialize the incoming data into the function's payload type: missing field `worker_id` at line 1 column 19"}"#;
        assert!(older_runtime(older));
        assert!(!older_runtime(br#"{"errorType":"Runtime.ExitError","errorMessage":"exit status 1"}"#));
        assert!(anyhow::Error::from(OlderRuntime).is::<OlderRuntime>());
    }

    #[test]
    fn only_node_apps_have_a_code_cache() {
        assert!(node_app("nodejs24.x", "server.mjs"));
        assert!(node_app("nodejs22.x", ".forkrail/functions.mjs"));
        assert!(node_app("nodejs24.x", "dist/main.js"));
        assert!(node_app("nodejs24.x", ".next/standalone/server.js"));
        assert!(!node_app("python3.13", "api/main.py"));
        assert!(!node_app("nodejs24.x", ".forkrail/functions.json"));
        assert!(!node_app("provided.al2023", "server"));
        assert!(!node_app("nodejs24.x", ""));
        // Production's only: a preview neither makes one nor gets one.
        assert!(ships(Target::Production, "nodejs24.x", "server.mjs"));
        assert!(!ships(Target::Preview, "nodejs24.x", "server.mjs"));
        assert!(!ships(Target::Production, "python3.13", "api/main.py"));
        let set = |value: &str| turned_off(&[(SETTING.to_owned(), value.to_owned())].into());
        assert!(set("0") && !set("1") && !turned_off(&BTreeMap::new()));
    }

    #[test]
    fn the_newest_first_and_one_before_it() {
        let kept: Kept = serde_json::from_str(r#"{"deployment":"d2","layers":{"us-east-1":["arn:aws:lambda:us-east-1:1:layer:forkrail-cache-shop:9","arn:aws:lambda:us-east-1:1:layer:forkrail-cache-shop:7"]}}"#).unwrap();
        assert_eq!(kept.layers["us-east-1"][0], "arn:aws:lambda:us-east-1:1:layer:forkrail-cache-shop:9");
        // Not the env layer: a function takes one version of each layer, and a sealed env is one.
        assert_eq!((codecache::layer_name("shop"), forkrail_common::envfile::layer_name("shop")), ("forkrail-cache-shop".to_owned(), "forkrail-env-shop".to_owned()));
        assert_eq!(state_key("shop"), "state/code-cache/shop.json");
    }

    /// The control function keeps `Kept` and the caches themselves: its stack has to let it.
    #[test]
    fn control_may_write_what_a_round_keeps() {
        let template = crate::install::stacks::template("control").unwrap();
        let policy = template.split("ManagedPolicyName: forkrail-control-code-cache").nth(1).and_then(|rest| rest.split("\n  Function:").next()).unwrap();
        for kept in [STATE_PREFIX, codecache::PREFIX] {
            let statement = policy.split("- Sid: ").find(|s| s.contains(&format!("forkrail-artifacts-${{AWS::AccountId}}/{kept}*"))).unwrap_or_else(|| panic!("no statement for {kept}"));
            assert!(statement.contains("s3:PutObject") && statement.contains("s3:DeleteObject"), "{kept}");
        }
        // And publish, attach and delete the layers it keeps.
        let layers = policy.split("- Sid: ").find(|s| s.starts_with("CodeCacheLayers")).expect("no statement for the layers");
        for right in ["lambda:PublishLayerVersion", "lambda:GetLayerVersion", "lambda:DeleteLayerVersion", &format!("layer:{}*:*", codecache::LAYER_PREFIX)] {
            assert!(layers.contains(right), "{right}");
        }
    }

    /// The control side against a stand-in AWS:
    ///
    ///   moto_server -p 5055   (with `127.0.0.1 forkrail-e2e.localhost forkrail-e2e-eu-west-1.localhost` in /etc/hosts)
    ///   AWS_ENDPOINT_URL=http://localhost:5055 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
    ///   AWS_REGION=us-east-1 cargo test -p forkrail-cli --lib codecache_e2e -- --ignored --nocapture
    #[test]
    #[ignore = "needs a stand-in AWS: moto_server on localhost:5055 (see its comment)"]
    fn codecache_e2e_rounds_are_stored_merged_and_deleted() {
        // A debug build's stack frame for this long test is more than a test thread's stack holds.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        std::thread::Builder::new().stack_size(16 << 20).spawn(move || runtime.block_on(rounds_are_stored_merged_and_deleted())).unwrap().join().unwrap();
    }

    async fn rounds_are_stored_merged_and_deleted() {
        const BUCKET: &str = "forkrail-e2e";
        let aws = aws_config::defaults(aws_config::BehaviorVersion::latest()).load().await;
        let _ = aws_sdk_s3::Client::new(&aws).create_bucket().bucket(BUCKET).send().await;
        let _ = aws_sdk_iam::Client::new(&aws).create_role().role_name(WORKER_ROLE).assume_role_policy_document("{}").send().await;
        let ctx = &Ctx::connect(aws, "us-east-1", Some(BUCKET)).await.unwrap();
        crate::regions::ensure_code_bucket(ctx, "eu-west-1").await.unwrap();
        let queue = crate::schedules::sqs(ctx).create_queue().queue_name(codecache::QUEUE).send().await.unwrap().queue_url.unwrap();
        let project = format!("cc-{}", forkrail_common::random_hex(3));
        let put = async |key: String, value: serde_json::Value| ctx.store.put_bytes(&key, serde_json::to_vec(&value).unwrap(), "application/json").await.unwrap();
        let id = format!("{project}-1a2b3c4d");
        let mut file = serde_json::to_value(crate::deploy::new_project(&project)).unwrap();
        file["production"] = serde_json::json!(id);
        put(state::project_key(&project), file).await;
        let record = serde_json::json!({
            "id": id, "project": project, "target": "production", "created": "2026-12-21T20:00:00Z", "status": "ready",
            "function": function_name(&project), "version": "7", "runtime": "nodejs24.x", "entry": "server.mjs",
            "region": "us-east-1", "replicas": {"eu-west-1": "3"},
        });
        put(state::deployment_key(&id), record.clone()).await;
        let rec = crate::deploy::record(ctx, &id).await.unwrap();

        // Where its function is told to look, in either region.
        let (name, place) = self::place(ctx, Target::Production, "nodejs24.x", "server.mjs", None, &rec.function, &id).await.unwrap();
        assert_eq!(name, PLACE_ENV);
        let key = Place::parse(&place).unwrap().key;
        assert!(key.ends_with(&format!(":forkrail-app-{project}/{id}.pack.zst")), "{key}");
        assert!(self::place(ctx, Target::Preview, "nodejs24.x", "server.mjs", None, &rec.function, &id).await.is_none());
        assert!(self::place(ctx, Target::Production, "nodejs24.x", "server.mjs", Some("forkrail-own"), &rec.function, &id).await.is_none());

        // Going live sends the first round; one that isn't due yet is held back again.
        let next = async || {
            let sqs = crate::schedules::sqs(ctx);
            let mut ours = Vec::new();
            loop {
                let got = sqs.receive_message().queue_url(&queue).max_number_of_messages(10).wait_time_seconds(1).send().await.unwrap();
                if got.messages().is_empty() {
                    return ours;
                }
                for message in got.messages() {
                    let round = serde_json::from_str::<Round>(message.body().unwrap()).unwrap();
                    if round.deployment.starts_with(&project) {
                        ours.push(round);
                    } else {
                        // An earlier run's, held back until now.
                        sqs.delete_message().queue_url(&queue).receipt_handle(message.receipt_handle().unwrap()).send().await.unwrap();
                    }
                }
            }
        };
        begin(ctx, &rec).await;
        let first = next().await;
        assert_eq!((first.len(), first[0].round, first[0].deployment.as_str()), (1, 0, id.as_str()));
        let early = Round { round: 1, since: state::now_secs() - 118 + 10, ..first[0].clone() };
        assert_eq!(take(ctx, &serde_json::to_string(&early).unwrap()).await.unwrap(), None);
        assert_eq!(next().await, [], "held back");
        // One of a deployment that another took over from, or that's gone, does nothing.
        let gone = Round { deployment: "gone-1a2b3c4d".into(), round: 0, since: 0 };
        assert_eq!(take(ctx, &serde_json::to_string(&gone).unwrap()).await.unwrap(), None);
        assert!(take(ctx, "{}").await.is_err());

        let round = |round| Round { deployment: id.clone(), round, since: 0 };
        let answer = |modules: &[(char, &[u8])], requests: u64| {
            Ok(CodeCacheReport { code_cache: true, pack: sent(&pack(modules)), node: "v24.13.0".into(), files: modules.len() as u64, requests, ..Default::default() })
        };
        let kept = async || {
            let (home, eu) = (stored(ctx, "us-east-1", &key).await.unwrap(), stored(ctx, "eu-west-1", &key).await.unwrap());
            assert_eq!(home, eu, "the same in both regions");
            home.map(|cache| cache.pack)
        };
        assert_eq!(kept().await, None);

        // Not live (published for production, never promoted): kept for itself, but the project's
        // next deployment doesn't start with it.
        keep(ctx, &rec, &round(0), false, vec![answer(&[('a', b"start")], 0)]).await.unwrap();
        assert!(newest(ctx, &project).await.is_none());

        // The first round: stored in both regions, and a layer for the next deployment.
        let Taken::Kept(said) = keep(ctx, &rec, &round(0), true, vec![answer(&[('a', b"start"), ('b', b"b")], 0)]).await.unwrap() else { panic!() };
        println!("{said}");
        assert_eq!(kept().await, Some(pack(&[('a', b"start"), ('b', b"b")])));
        let layers = newest(ctx, &project).await.unwrap();
        assert_eq!((layers.deployment.as_str(), layers.layers.len()), (id.as_str(), 2));
        assert!(layers.layers.values().all(|arn| arn.contains(&format!(":layer:{}:", codecache::layer_name(&project)))), "{:?}", layers.layers);

        // Later: two that served requests add theirs, one that didn't and one that failed don't matter.
        let answers = vec![answer(&[('a', b"st"), ('b', b"b, more")], 3), answer(&[('c', b"route")], 2), answer(&[('d', b"idle")], 0), Err(anyhow::anyhow!("throttled"))];
        assert!(matches!(keep(ctx, &rec, &round(1), true, answers).await.unwrap(), Taken::Kept(said) if said.contains("3 modules") && said.contains("from 5 requests")));
        let grown = pack(&[('a', b"start"), ('b', b"b, more"), ('c', b"route")]);
        assert_eq!(kept().await, Some(grown.clone()));
        assert!(matches!(keep(ctx, &rec, &round(2), true, vec![answer(&[('d', b"idle")], 0)]).await.unwrap(), Taken::Nothing(_)));
        assert!(keep(ctx, &rec, &round(2), true, vec![Err(anyhow::anyhow!("throttled"))]).await.is_err());
        assert_eq!(kept().await, Some(grown.clone()));
        // An app of ES modules has nothing to keep, which is no failure.
        assert!(matches!(keep(ctx, &rec, &round(2), true, vec![answer(&[], 5)]).await.unwrap(), Taken::Nothing(why) if why.contains("CommonJS")));
        assert_eq!(kept().await, Some(grown));

        // From another Node, or an environment that couldn't start with it: replaced.
        let newer = answer(&[('e', b"newer")], 1).map(|report: CodeCacheReport| CodeCacheReport { node: "v24.14.0".into(), ..report });
        keep(ctx, &rec, &round(2), true, vec![newer]).await.unwrap();
        assert_eq!(kept().await, Some(pack(&[('e', b"newer")])));
        let fresh = answer(&[('f', b"clean")], 0).map(|report: CodeCacheReport| CodeCacheReport { fresh: true, node: "v24.14.0".into(), ..report });
        keep(ctx, &rec, &round(2), true, vec![fresh, answer(&[('e', b"newer still")], 4)]).await.unwrap();
        assert_eq!(kept().await, Some(pack(&[('f', b"clean")])));

        // Built without the build cache: published for production, then production. While it
        // isn't, the project's caches stay; once it is, what was published before it is behind the
        // project's floor: never used, kept or made again, and deleted by the first round of
        // whichever production deployment has one first.
        let production = async |id: &str, floor: Option<&state::CodeCacheFloor>| {
            let mut p = crate::deploy::new_project(&project);
            (p.production, p.published, p.code_cache_floor) = (Some(id.to_owned()), 4, floor.cloned());
            put(state::project_key(&project), serde_json::to_value(p).unwrap()).await;
        };
        let usable = async || {
            let p = ctx.store.get_value::<state::Project>(&state::project_key(&project)).await.unwrap();
            newest(ctx, &project).await.filter(|newest| newest.usable(p.as_ref())).map(|newest| newest.deployment)
        };
        let fresh_id = format!("{project}-5e6f7a8b");
        let mut fresh = record.clone();
        (fresh["id"], fresh["no_cache"], fresh["seq"]) = (serde_json::json!(fresh_id), serde_json::json!(true), serde_json::json!(2));
        put(state::deployment_key(&fresh_id), fresh).await;
        let fresh_rec = crate::deploy::record(ctx, &fresh_id).await.unwrap();
        assert!(sets_floor(&fresh_rec));
        let fresh_key = Place::parse(&self::place(ctx, Target::Production, "nodejs24.x", "server.mjs", None, &fresh_rec.function, &fresh_id).await.unwrap().1).unwrap().key;
        let fresh_round = |round| Round { deployment: fresh_id.clone(), round, since: 0 };
        keep(ctx, &fresh_rec, &fresh_round(0), false, vec![answer(&[('7', b"its own")], 0)]).await.unwrap();
        assert_eq!(usable().await.as_deref(), Some(id.as_str()));
        let floor = {
            let mut p = crate::deploy::new_project(&project);
            p.published = 2;
            on_production(&mut p, &fresh_rec);
            p.code_cache_floor.unwrap()
        };
        assert_eq!(floor, state::CodeCacheFloor { deployment: fresh_id.clone(), seq: 3, dropped: false });
        production(&fresh_id, Some(&floor)).await;
        // The layer the next deployment would start with is behind it; the one before makes none.
        assert_eq!(newest(ctx, &project).await.unwrap().deployment, id);
        assert_eq!(usable().await, None);
        assert_eq!(take(ctx, &serde_json::to_string(&round(3)).unwrap()).await.unwrap(), None);
        assert!(kept().await.is_some());
        // Its first round deletes them, though its function isn't there to ask, which fails the
        // round after; its own stays.
        assert!(take(ctx, &serde_json::to_string(&fresh_round(0)).unwrap()).await.is_err());
        assert!(newest(ctx, &project).await.is_none());
        assert_eq!(kept().await, None);
        assert!(stored(ctx, "us-east-1", &fresh_key).await.unwrap().is_some());
        assert_eq!(next().await.iter().map(|r| (r.deployment.as_str(), r.round)).collect::<Vec<_>>(), [(fresh_id.as_str(), 1)]);
        let now = ctx.store.get_value::<state::Project>(&state::project_key(&project)).await.unwrap().unwrap().code_cache_floor.unwrap();
        assert!(now.dropped, "once is enough");
        assert_eq!(drop_older(ctx, &fresh_rec).await.unwrap(), 0);
        // A round of one from behind that was under way stores nothing.
        let Taken::Nothing(why) = keep(ctx, &rec, &round(3), true, vec![answer(&[('8', b"late")], 1)]).await.unwrap() else { panic!() };
        assert!(why.contains("dropped meanwhile"), "{why}");
        assert_eq!(kept().await, None);
        // What it makes itself is kept, again when it's published in another region.
        keep(ctx, &fresh_rec, &fresh_round(0), true, vec![answer(&[('7', b"its own")], 0)]).await.unwrap();
        assert_eq!(usable().await.as_deref(), Some(fresh_id.as_str()));
        assert!(stored(ctx, "eu-west-1", &fresh_key).await.unwrap().is_some());

        // A deployment published after it that became production before its first round (or with
        // that round lost): the layer from behind isn't used, and its own first round deletes it.
        let after_id = format!("{project}-9c0d1e2f");
        let mut after = record.clone();
        (after["id"], after["seq"]) = (serde_json::json!(after_id), serde_json::json!(4));
        put(state::deployment_key(&after_id), after).await;
        let after_rec = crate::deploy::record(ctx, &after_id).await.unwrap();
        let after_round = |round| Round { deployment: after_id.clone(), round, since: 0 };
        let behind = serde_json::json!({"deployment": id, "layers": {"eu-west-1": ["arn:aws:lambda:eu-west-1:123456789012:layer:forkrail-cache-gone:1"]}});
        put(state_key(&project), behind.clone()).await;
        production(&after_id, Some(&floor)).await;
        assert_eq!(usable().await, None);
        assert!(take(ctx, &serde_json::to_string(&after_round(0)).unwrap()).await.is_err());
        assert!(newest(ctx, &project).await.is_none());
        assert_eq!(next().await.iter().map(|r| (r.deployment.as_str(), r.round)).collect::<Vec<_>>(), [(after_id.as_str(), 1)]);
        // Kept over one from behind, it leaves out that one's layers everywhere.
        put(state_key(&project), behind).await;
        keep(ctx, &after_rec, &after_round(0), true, vec![answer(&[('9', b"after")], 0)]).await.unwrap();
        let layers = newest(ctx, &project).await.unwrap();
        assert_eq!((layers.deployment.as_str(), layers.seq), (after_id.as_str(), 4));
        assert!(layers.layers.values().all(|arn| !arn.contains("forkrail-cache-gone")), "{:?}", layers.layers);
        assert_eq!(usable().await.as_deref(), Some(after_id.as_str()));

        // Rolled back to one from behind before the drop was done: it runs with the layer it was
        // published with, makes no more, and its first round deletes its own.
        store(ctx, &regions_of(ctx, &rec), &key, &merged(None, &[pack(&[('a', b"old")])], "v24.13.0".into()).unwrap()).await.unwrap();
        production(&id, Some(&floor)).await;
        let said = take(ctx, &serde_json::to_string(&round(0)).unwrap()).await.unwrap().unwrap();
        assert!(said.contains("published before the project's code caches were dropped"), "{said}");
        assert_eq!(kept().await, None);
        assert_eq!(usable().await.as_deref(), Some(after_id.as_str()));
        assert_eq!(next().await, [], "no next round");
        production(&id, None).await;

        // Turned off: nothing of the project's is left. And again when it's deleted.
        let off = Ok(CodeCacheReport { off: true, error: Some("off".into()), ..Default::default() });
        assert!(matches!(keep(ctx, &rec, &round(0), true, vec![off]).await.unwrap(), Taken::Off));
        assert_eq!(kept().await, None);
        assert_eq!(stored(ctx, "us-east-1", &fresh_key).await.unwrap(), None);
        assert!(newest(ctx, &project).await.is_none());
        keep(ctx, &rec, &round(0), true, vec![answer(&[('a', b"start")], 0)]).await.unwrap();
        remove(ctx, std::slice::from_ref(&rec)).await;
        assert_eq!(kept().await, None);
        // Deleted while a round was under way: what it stored goes with it.
        ctx.store.delete(&state::deployment_key(&id)).await.unwrap();
        assert!(matches!(keep(ctx, &rec, &round(1), true, vec![answer(&[('a', b"start")], 1)]).await.unwrap(), Taken::Nothing(why) if why.contains("deleted")));
        assert_eq!(kept().await, None);
        forget(ctx, &project).await.unwrap();

        // The token control asks a version with is that version's own, from its configuration.
        use aws_sdk_lambda::types::{Environment, FunctionCode, Runtime};
        let lambda = &ctx.lambda_in("us-east-1").client;
        let name = format!("{}-token", rec.function);
        let role = aws_sdk_iam::Client::new(&ctx.config).get_role().role_name(WORKER_ROLE).send().await.unwrap().role.unwrap().arn;
        let mut empty_zip = b"PK\x05\x06".to_vec();
        empty_zip.resize(22, 0);
        let env = |vars: &[(&str, &str)]| Some(vars.iter().fold(Environment::builder(), |env, (k, v)| env.variables(*k, *v)).build());
        let _ = lambda.delete_function().function_name(&name).send().await;
        let made = lambda
            .create_function()
            .function_name(&name)
            .runtime(Runtime::from("nodejs24.x"))
            .role(&role)
            .handler("index.handler")
            .code(FunctionCode::builder().zip_file(aws_sdk_lambda::primitives::Blob::new(empty_zip)).build())
            .set_environment(env(&[(codecache::TOKEN_ENV, "tok"), ("A", "1")]))
            .publish(true)
            .send()
            .await
            .unwrap();
        let first = made.version.unwrap();
        assert_eq!(token(ctx, "us-east-1", &name, &first).await.unwrap().as_deref(), Some("tok"));
        lambda.update_function_configuration().function_name(&name).set_environment(env(&[("A", "2")])).send().await.unwrap();
        let second = lambda.publish_version().function_name(&name).send().await.unwrap().version.unwrap();
        assert_eq!(token(ctx, "us-east-1", &name, &second).await.unwrap(), None, "published without one");
        assert_eq!(token(ctx, "us-east-1", &name, &first).await.unwrap().as_deref(), Some("tok"), "a version keeps its own");
        assert!(token(ctx, "us-east-1", &format!("{name}-gone"), "1").await.is_err());
        lambda.delete_function().function_name(&name).send().await.unwrap();
    }
}
