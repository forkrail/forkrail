//! Remote builds: a deployment built in the install's builder, the Lambda function
//! `forkrail-builder` (crates/builder, deploy/install/builder.yaml), instead of on the machine it's
//! deployed from. As on Vercel, the build runs in the install's own account, on the Linux and
//! Python that Lambda runs, with its log live in the dashboard and the terminal.
//!
//! How one goes:
//! 1. The source goes up (`upload`): the project's files as a git checkout would have them, to
//!    `uploads/<project>/<sha256>.zip`, encrypted under the env key, where a rebuild finds it again.
//! 2. `start` records the deployment as building, writes its order (the build request, env values
//!    and all, encrypted under the env key) to `builds/<project>/<id>/order.json`, and invokes the
//!    builder asynchronously with URLs presigned for this build's own objects: its order and
//!    source to read, its record to watch for a cancel, its output and its log's copy to write. The
//!    builder's role has no rights over the install, so the project's code running in it has none.
//! 3. The builder builds (builder.rs), sending its lines to the dashboard as a local build does.
//!    It starts from the project's build cache (cache.rs) and writes it back if it changed (a Next
//!    build's `.next/cache` after every build), through URLs presigned for that project's cache
//!    alone.
//! 4. Lambda reports the invocation's end, whatever it was, to the SNS topic `forkrail-builds`,
//!    which the control function listens on (`finished`): it publishes the output, or records why
//!    there's none, then deletes the order and the output. That report can be lost, so the builder
//!    also leaves how the build ended beside its output, and control looks for it (buildcheck.rs).
//!
//! A cancel (`cancel`) marks the record; the builder sees it within seconds and stops.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::InvocationType;
use aws_sdk_s3::primitives::ByteStream;
use forkrail_common::install::{BUILDER_FUNCTION, BUILDER_LARGE_FUNCTION, build_key, cache_key, cancel_key, next_cache_key, upload_key};
use forkrail_common::routes::valid_id;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::analytics::Analytics;
use crate::build::Build;
use crate::buildlog::{self, BuildLog, Mask, Stream};
use crate::deploy::{self, Ctx, check_project, hosts_for, log};
use crate::git;
use crate::package::TempDir;
use crate::place;
use crate::progress::{self, Progress};
use crate::publish::{self, Destination, Files};
use crate::report::{self, Echo, Endpoint, Line, Report};
use crate::source::{self, Archive, BuildSource};
use crate::state::{self, Closing, DeploymentRecord, Failure, GitCommit, LargeBuilds, Project, Status, Target, Via, now_ms, now_rfc3339, now_rfc3339_ms};
use crate::track::{self, Begin, LogEnd};
use crate::vercel;

/// How long a build's URLs work: its wait for a free builder (at most 30 minutes, the builder's
/// event age) and its 15 minutes, with room to spare.
const URL_TTL: Duration = Duration::from_secs(2 * 60 * 60);
pub const ORDER_FILE: &str = "order.json";
pub const OUTPUT_FILE: &str = "out.zip";
/// How the build ended, as the builder itself says it (`End`).
pub const END_FILE: &str = "end.json";
/// Development only, never read on Lambda: a folder that builds' jobs are written to, in place
/// of invoking the builder.
pub const JOBS_DIR_ENV: &str = "FORKRAIL_BUILDER_JOBS_DIR";
/// How often `follow` looks for new lines and for the deployment's end.
const FOLLOW_EVERY: Duration = Duration::from_millis(700);
/// And on a server, whose store is beside it.
const FOLLOW_EVERY_HERE: Duration = Duration::from_millis(150);

/// What the builder is invoked with. The URLs reach only this build's own objects, for `URL_TTL`;
/// the key writes only this deployment's log, and only while it builds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub project: String,
    pub key: String,
    /// The dashboard's endpoint for the lines, if the install has a dashboard.
    #[serde(default)]
    pub log_endpoint: Option<String>,
    pub order_url: String,
    pub source_url: String,
    /// The same source's other copy, read when `source_url` finds nothing: a source with nothing
    /// the dashboard's copy leaves out is kept once, as that copy (`stored_source`), and publishing
    /// a build of it may have deleted the upload since this job was made. None from a forkrail
    /// before that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fallback_url: Option<String>,
    /// Read every few seconds to see a cancel: the deployment's record as it was canceled
    /// (`state/deployments/<id>.cancel`), missing until then. The builder has no rights of its
    /// own, and the record itself may be in the install's table, out of a URL's reach.
    pub record_url: String,
    pub output_url: String,
    /// Where the builder says how the build ended (`End`), should Lambda's own report of it get
    /// lost. None from a forkrail before that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_url: Option<String>,
    /// The log's copy, `logs/builds/<project>/<id>.ndjson.gz`.
    pub log_url: String,
    /// The project's build cache. None from a forkrail older than the cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheUrls>,
    /// A Next.js project's `.next/cache`, kept after every build (cache.rs). None from a forkrail
    /// older than it, whose builder keeps it in `cache` as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cache: Option<CacheUrls>,
    /// When it was sent, Unix milliseconds: how long it waited for a builder.
    pub sent_ms: u64,
    /// A build sent again on the large builder after the first ran out of memory (`again_large`):
    /// why, said in its log, which goes on after the first build's lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub again: Option<String>,
}

/// The project's build cache (cache.rs), as one build may use it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheUrls {
    /// Where to read it, the first that's there: the target's own, then for a preview production's.
    pub read: Vec<String>,
    /// Where to write the target's own.
    pub write: String,
}

/// A build's order: what to build, the project's env vars included, and how to publish it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub request: BuildSource<crate::build::Request>,
    pub publish: PublishOptions,
    /// Build without the project's build cache, and write a new one: Vercel's `--force`.
    #[serde(default)]
    pub no_cache: bool,
    /// What's published was built elsewhere, under its deployment's id there (`Built`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elsewhere: bool,
}

/// Publishing's flags, from the deploy that asked for the build.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublishOptions {
    #[serde(default)]
    pub memory: Option<u32>,
    /// Concurrent compute, under the key the project's setting is kept under: a builder from
    /// before the name reads it.
    #[serde(default, rename = "fluid")]
    pub concurrent: Option<bool>,
    #[serde(default)]
    pub skip_domain: bool,
    #[serde(default)]
    pub same_source: bool,
    #[serde(default)]
    pub redeploy_of: Option<String>,
}

/// One run of the builder, as whoever reports its end names it: Lambda, with the job it was sent
/// (`finished`), or the builder itself (`End`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub project: String,
    /// The job's: only this build knows it.
    pub key: String,
    pub sent_ms: u64,
    /// The function it ran on, when that's known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,
    /// When it ended, Unix milliseconds, if its end is only seen later (buildcheck.rs).
    #[serde(skip)]
    pub ended_ms: Option<u64>,
}

impl Run {
    pub fn of(job: &Job, builder: Option<String>) -> Self {
        Self { id: job.id.clone(), project: job.project.clone(), key: job.key.clone(), sent_ms: job.sent_ms, builder, ended_ms: None }
    }
}

/// How a run ended, as the builder leaves it at `Job::end_url`. Never the job itself: its URLs read
/// the order, which is kept encrypted for the env values in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct End {
    pub run: Run,
    pub outcome: Outcome,
}

/// Why a builder ended without an answer, as Lambda reports it.
struct Unanswered<'a> {
    condition: &'a str,
    response: Option<&'a Value>,
}

/// How a build ended, as the builder answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub ending: Ending,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    /// The log: its last line's number and its size, whether it passed 4 MB, and whether its copy
    /// reached S3.
    pub lines: u32,
    pub bytes: u64,
    #[serde(default)]
    pub cut: bool,
    #[serde(default)]
    pub log_kept: bool,
    #[serde(default)]
    pub timings: Timings,
    /// The build's command was killed from outside, as one that ran out of memory is
    /// (`build::OutOfMemory`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub out_of_memory: bool,
    /// The build used the target's own dependencies' cache as it was, with nothing new to write:
    /// control copies it onto itself, so the bucket's rule that deletes a cache 7 days after it
    /// was written counts from this build (cache.rs).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_used: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ending {
    /// Built, and the output is uploaded.
    Built,
    Failed,
    Canceled,
    /// The project's `ignoreCommand` called it off (build.rs): nothing failed, nothing was built.
    Skipped,
}

/// Where a build's time went, in milliseconds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Timings {
    /// From the invoke to the builder starting on it.
    pub queued_ms: u64,
    /// Reading the order and the source.
    pub fetch_ms: u64,
    pub build_ms: u64,
    /// Writing the output.
    pub upload_ms: u64,
    /// Reading and unpacking the build cache, and packing and writing it (0 when it hadn't changed).
    #[serde(default)]
    pub restore_ms: u64,
    #[serde(default)]
    pub keep_ms: u64,
}

/// Zip the project in `dir` for a remote build of `project` and upload it, unless the same source
/// is there already.
pub async fn upload(ctx: &Ctx, dir: &Path, project: &str) -> Result<Archive> {
    let zipped = Zipped::new(dir).await?;
    let started = Instant::now();
    match put_source(ctx, &zipped, project).await? {
        true => log(&format!("source: {} uploaded in {:.1} s", zipped.describe(), started.elapsed().as_secs_f64())),
        false => log(&format!("source: {}, the same as uploaded before", zipped.describe())),
    }
    Ok(zipped.archive)
}

/// A project's source zipped for a remote build, in a folder of its own that goes with it.
pub struct Zipped {
    _tmp: TempDir,
    pub path: PathBuf,
    pub archive: Archive,
    /// The zip's size.
    pub bytes: u64,
}

impl Zipped {
    /// Zip the project in `dir` as a git checkout would have its files.
    pub async fn new(dir: &Path) -> Result<Zipped> {
        let tmp = TempDir::new("upload")?;
        let path = tmp.path().join("source.zip");
        let archive = {
            let (dir, path) = (dir.to_path_buf(), path.clone());
            tokio::task::spawn_blocking(move || source::upload_archive(&dir, &path)).await.context("zipping the source")??
        };
        let bytes = std::fs::metadata(&path)?.len();
        Ok(Zipped { _tmp: tmp, path, archive, bytes })
    }

    /// `812 files (14.2 MB)`.
    pub fn describe(&self) -> String {
        format!("{} files ({:.1} MB)", self.archive.files, self.bytes as f64 / 1e6)
    }

    /// What the terminal says once it was uploaded (`sent`), or found there already.
    pub fn uploaded(&self, sent: bool) -> String {
        match sent {
            true => format!("Uploaded {}", self.describe()),
            false => format!("Source unchanged: {}, uploaded before", self.describe()),
        }
    }
}

/// Upload a zipped source for `project`, unless the same source is there already: whether it was
/// sent.
async fn put_source(ctx: &Ctx, zipped: &Zipped, project: &str) -> Result<bool> {
    let key = upload_key(project, &zipped.archive.sha256);
    if stored_source(ctx, project, &zipped.archive.sha256).await?.is_some() {
        return Ok(false);
    }
    let kms = ctx.env_key(&ctx.install.home_region).await?;
    let body = ByteStream::from_path(&zipped.path).await.context("reading the zipped source")?;
    ctx.store.put_sealed(&key, body, "application/zip", &kms).await?;
    Ok(true)
}

/// Where `project`'s source zip with the SHA-256 `sha256` is kept, if it is: the upload a remote
/// build reads (`uploads/`, sealed under the env key, since it may hold a committed `.env`), or else
/// the dashboard's copy of the same bytes (`sources/`). A source that holds nothing the dashboard's
/// copy leaves out zips to the very same bytes as that copy, so once a build of it is published its
/// upload goes and the one copy serves both (publish.rs `keep_one_source`).
pub async fn stored_source(ctx: &Ctx, project: &str, sha256: &str) -> Result<Option<String>> {
    for key in [upload_key(project, sha256), source::archive_key(project, sha256)] {
        if ctx.store.exists(&key).await? {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// What a deploy says first: the project, where it goes and what it is.
pub fn headline(project: &str, target: Target, what: &str) -> String {
    match target {
        Target::Production => format!("Deploying {project} to production · {what}"),
        Target::Preview => format!("Deploying a preview of {project} · {what}"),
    }
}

/// How long a signed upload address works.
const UPLOAD_URL_TTL: Duration = Duration::from_secs(15 * 60);
/// A source's zip at most: what `source::upload_archive` takes unzipped.
pub const MAX_UPLOAD_ZIP_BYTES: u64 = 1 << 30;

/// Where someone without AWS credentials puts a project's source: a signed address for that one
/// zip, or word that the same source is there already.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadUrl {
    pub exists: bool,
    /// On a server of one's own a path alone, at the dashboard's address: its store is reached
    /// through the router.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// To send with the PUT, as given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
}

/// A signed address for `project`'s source whose zip is `bytes` long with the SHA-256 `sha256`:
/// S3 takes that zip there and nothing else, encrypted under the env key as `upload` stores it.
pub async fn upload_url(ctx: &Ctx, project: &str, sha256: &str, bytes: u64) -> Result<UploadUrl> {
    check_project(project)?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("{sha256:?} isn't a SHA-256 in lowercase hex");
    }
    if bytes == 0 || bytes > MAX_UPLOAD_ZIP_BYTES {
        bail!("a source of {bytes} bytes zipped: from 1 byte to {} MB", MAX_UPLOAD_ZIP_BYTES >> 20);
    }
    let key = upload_key(project, sha256);
    if stored_source(ctx, project, sha256).await?.is_some() {
        return Ok(UploadUrl { exists: true, url: None, headers: Vec::new() });
    }
    let kms = ctx.env_key(&ctx.install.home_region).await?;
    let (url, headers) = ctx.store.presign_put_sealed(&key, UPLOAD_URL_TTL, &kms, sha256, bytes).await?;
    let url = if crate::place::on_server() { at_the_dashboard(&url)? } else { url };
    Ok(UploadUrl { exists: false, url: Some(url), headers })
}

/// Where the router takes what `url`, an address of a server's own store, was signed for.
fn at_the_dashboard(url: &str) -> Result<String> {
    let path = url.split_once("://").and_then(|(_, rest)| rest.split_once('/')).map(|(_, path)| path);
    Ok(format!("{}{}", forkrail_common::boxes::UPLOADS_PATH, path.with_context(|| format!("{url:?} has no path"))?))
}

/// `forkrail deploy --remote`.
pub struct RemoteDeploy {
    pub dir: PathBuf,
    pub prod: bool,
    pub project: Option<String>,
    pub memory: Option<u32>,
    pub concurrent: Option<bool>,
    pub same_source: bool,
    pub skip_domain: bool,
    pub no_cache: bool,
    /// Print every line of the build log as it's written, not only its steps (`--logs`).
    pub logs: bool,
}

/// Upload the project in `dir`, build it in the builder and show how it goes until it ends.
pub async fn deploy(ctx: &Ctx, args: RemoteDeploy) -> Result<()> {
    let dir = deploy::project_dir(&args.dir)?;
    let production = deploy::production_command(&args.dir, &dir, args.project.as_deref());
    // Read here too, so a vercel.json the builder would refuse fails before anything's uploaded.
    let spec = vercel::read(&dir)?;
    let project = match args.project {
        Some(name) => name,
        None => deploy::project_from_dir(&dir)?,
    };
    check_project(&project)?;
    let target = if args.prod { Target::Production } else { Target::Preview };
    let progress = Progress::new(args.logs);
    progress.say(&headline(&project, target, &spec.describe()));
    progress.begin("Uploading");
    let zipped = Zipped::new(&dir).await?;
    progress.relabel(&format!("Uploading {}", zipped.describe()));
    let sent = put_source(ctx, &zipped, &project).await?;
    progress.done(&zipped.uploaded(sent));
    let started = start(
        ctx,
        Start {
            project,
            target,
            upload: BuildSource::Project(zipped.archive),
            git: git::commit(&dir),
            deployer: git::deployer(&dir),
            publish: PublishOptions { memory: args.memory, concurrent: args.concurrent, skip_domain: args.skip_domain, same_source: args.same_source, redeploy_of: None },
            via: Via::Cli,
            no_cache: args.no_cache,
            github_deployment: None,
            previous_sha: None,
        },
    )
    .await?;
    watch(ctx, &started, &progress, Some(&production)).await
}

/// Say where a remote build can be seen, show its steps (or with `--logs` its whole log) until it
/// ends, and say how it ended: its URLs once ready, an error if it failed or was canceled. A
/// ready preview also says how it goes to production: `production` is the command that deploys
/// its source there, for one deployed from this terminal.
pub async fn watch(ctx: &Ctx, started: &Started, progress: &Progress, production: Option<&str>) -> Result<()> {
    let settings = ctx.store.settings().await?;
    let id = &started.id;
    let page = settings.dashboard.as_ref().map(|base| format!("{}/projects/{}/deployments/{id}", base.trim_end_matches('/'), started.project));
    progress.building(id, page.as_deref());
    let rec = follow(ctx, started, progress).await?;
    let ended = rec.ended_at.as_deref().and_then(state::parse_rfc3339_ms);
    match rec.status_now() {
        Status::Ready => {
            progress.ended(true, ended);
            let urls: Vec<String> = rec.hosts.iter().map(|host| settings.url(host)).collect();
            progress.ready(&started.project, Some(started.target), &urls);
            progress::print_urls(&urls);
            if started.target == Target::Production && !progress::went_live(&started.project, &urls) {
                progress.say(&format!("   {}", deploy::not_live_note(&started.project, id)));
            }
            if started.target == Target::Preview
                && let Ok(project) = deploy::project_record(ctx, &started.project).await
            {
                progress.say(&format!("   {}", deploy::preview_ready_note(&started.project, id, project.production.is_some(), production)));
            }
            Ok(())
        }
        Status::Error => {
            progress.ended(false, ended);
            progress.show_tail();
            let error = rec.error.as_ref();
            let step = error.and_then(|e| e.step.as_deref()).map(|s| format!(" ({})", s.to_lowercase())).unwrap_or_default();
            bail!("deployment {id} failed{step}: {}{}", error.map_or("no reason recorded", |e| e.message.as_str()), progress.whole_log(id, page.as_deref()))
        }
        Status::Canceled => {
            progress.ended(false, ended);
            match rec.error.as_ref() {
                Some(why) => bail!("deployment {id} was canceled: {}", why.message),
                None => bail!("deployment {id} was canceled"),
            }
        }
        // Ctrl-C: it goes on without us.
        Status::Building | Status::Queued => Ok(()),
    }
}

/// A remote build to start.
#[derive(Clone)]
pub struct Start {
    pub project: String,
    pub target: Target,
    /// The source, uploaded already (`upload`).
    pub upload: BuildSource<Archive>,
    pub git: Option<GitCommit>,
    pub deployer: Option<String>,
    pub publish: PublishOptions,
    pub via: Via,
    /// Build without the project's build cache.
    pub no_cache: bool,
    /// For a push: GitHub's deployment for it (connect.rs), kept on the record.
    pub github_deployment: Option<u64>,
    /// For a push: the commit its branch was at before, which the build gets as
    /// VERCEL_GIT_PREVIOUS_SHA.
    pub previous_sha: Option<String>,
}

/// A remote build started.
#[derive(Debug, Clone, Serialize)]
pub struct Started {
    pub id: String,
    pub project: String,
    pub target: Target,
    /// The deployment's own URL, once it's ready.
    pub url: String,
}

/// Record a deployment as building and send its build to the builder.
pub async fn start(ctx: &Ctx, s: Start) -> Result<Started> {
    check_project(&s.project)?;
    refuse_paused(ctx, &s.project).await?;
    if s.publish.skip_domain && s.target != Target::Production {
        bail!("--skip-domain is for production deployments");
    }
    if s.target == Target::Production && !s.publish.skip_domain {
        crate::install::upgrade::refuse_dashboard(ctx, &s.project, state::now_ms()).await?;
    }
    if stored_source(ctx, &s.project, &s.upload.value().sha256).await?.is_none() {
        bail!("no source at {}: upload it first", upload_key(&s.project, &s.upload.value().sha256));
    }
    let reserved = reserve(
        ctx,
        Reserve {
            project: s.project.clone(),
            target: s.target,
            via: s.via,
            deployer: s.deployer.clone(),
            git: s.git.clone(),
            redeploy_of: s.publish.redeploy_of.clone(),
            upload: Some(s.upload.clone()),
            github_deployment: s.github_deployment,
            deploy_hook: None,
        },
    )
    .await?;
    match launch(ctx, &reserved, s).await? {
        Launched::Sent(started) | Launched::Stopped(started) => Ok(started),
    }
}

/// A deployment to record before its source is ready.
pub struct Reserve {
    pub project: String,
    pub target: Target,
    pub via: Via,
    pub deployer: Option<String>,
    pub git: Option<GitCommit>,
    pub redeploy_of: Option<String>,
    pub upload: Option<BuildSource<Archive>>,
    pub github_deployment: Option<u64>,
    pub deploy_hook: Option<state::HookRef>,
}

/// A deployment recorded as building whose build hasn't been sent yet (`launch`).
pub struct Reserved {
    pub id: String,
    key: String,
    dest: Destination,
}

impl Reserved {
    /// Its page and log go by this.
    pub fn started(&self) -> Started {
        let host = hosts_for(&self.dest.project, &self.id, &self.dest.settings.base_domain, false).remove(0);
        Started { url: self.dest.settings.url(&host), id: self.id.clone(), project: self.dest.project.clone(), target: self.dest.target }
    }
}

/// Record a deployment as building, before its source is uploaded: a push's shows in the list
/// while GitHub's archive of the commit is fetched (connect.rs). `launch` sends its build; `abandon`
/// or `forget` end it if that never happens.
pub async fn reserve(ctx: &Ctx, r: Reserve) -> Result<Reserved> {
    // Chosen first, so the build knows its URL.
    reserve_as(ctx, r, forkrail_common::random_hex(4)).await
}

async fn reserve_as(ctx: &Ctx, r: Reserve, id: String) -> Result<Reserved> {
    check_project(&r.project)?;
    let mut dest = Destination::read(ctx, &r.project, r.target, r.git.as_ref()).await?;
    if dest.settings.ports.is_some() {
        // And the ports of its hosts, on a server that has no domain for them.
        let base = &dest.settings.base_domain;
        let branch = crate::system_env::build_branch_url(&r.project, base, r.target, r.via == Via::Git, r.git.as_ref());
        let hosts: Vec<String> = hosts_for(&r.project, &id, base, true).into_iter().chain(branch).collect();
        let routes = crate::edge::update_routes(ctx, |routes| {
            let mut routes = routes.unwrap_or_default();
            forkrail_common::ports::hold(&mut routes, &r.project, &hosts, crate::retention::now());
            Ok(routes)
        })
        .await?;
        dest.settings.ports = state::Ports::in_table(&routes);
    }
    let how = Begin {
        via: r.via,
        deployer: r.deployer,
        git: r.git,
        redeploy_of: r.redeploy_of,
        env: dest.env(),
        echo: Echo::Masked,
        // A project one of whose builds ran out of the builder's memory builds on the large one.
        builder: Some(builder_for(dest.current.as_ref()).to_owned()),
        upload: r.upload,
        github_deployment: r.github_deployment,
        deploy_hook: r.deploy_hook,
    };
    let key = track::create(ctx, &dest, &id, how).await?;
    Ok(Reserved { id, key, dest })
}

/// Send a recorded deployment's build to the builder, with its source (uploaded already). If it
/// was canceled meanwhile, nothing is sent. A failure to send is recorded on the deployment.
pub async fn launch(ctx: &Ctx, r: &Reserved, s: Start) -> Result<Launched> {
    let id = &r.id;
    let source_key = stored_source(ctx, &s.project, &s.upload.value().sha256).await?.unwrap_or_else(|| upload_key(&s.project, &s.upload.value().sha256));
    let updated = ctx
        .store
        .update::<DeploymentRecord, _>(&state::deployment_key(id), |current| {
            let mut rec = current.with_context(|| format!("deployment {id}'s record is gone"))?;
            rec.upload = Some(s.upload.clone());
            rec.github_deployment = rec.github_deployment.or(s.github_deployment);
            Ok(rec)
        })
        .await;
    let rec = match updated {
        Ok(rec) => rec,
        Err(e) => {
            abandon(ctx, r, &format!("the build couldn't be recorded: {e:#}")).await;
            return Err(e);
        }
    };
    if !rec.status_now().in_progress() {
        log(&format!("deployment {id} is {} already: its build wasn't sent", rec.status_now().as_str()));
        cleanup(ctx, &s.project, id).await;
        return Ok(Launched::Stopped(r.started()));
    }
    let mut request = r.dest.request(id);
    request.git = s.git.clone();
    request.deployer = s.deployer.clone();
    // Only a push's build asks the project's ignoreCommand: one asked for by hand is built.
    request.pushed = s.via == Via::Git;
    request.previous_sha = s.previous_sha.clone();
    let function = rec.builder.clone().unwrap_or_else(|| BUILDER_FUNCTION.to_owned());
    let request = s.upload.with_request(request);
    if let Err(e) = send(ctx, &r.dest, &function, id, &r.key, &source_key, Order { request, publish: s.publish, no_cache: s.no_cache, elsewhere: false }).await {
        abandon(ctx, r, &format!("the build couldn't be sent to the builder: {e:#}")).await;
        return Err(e.context(format!("starting deployment {id}'s build")));
    }
    crate::buildcheck::begin(ctx, &s.project, id).await;
    crate::events::deployment(ctx, crate::events::DEPLOYMENT_CREATED, &rec).await;
    Ok(Launched::Sent(r.started()))
}

/// A project's build that was made elsewhere, as Forkrail Cloud makes one of every version anyway:
/// a small server hasn't the memory for some. What `forkrail build` wrote, zipped, as a builder
/// leaves it.
#[derive(Debug, Clone, Deserialize)]
pub struct Built {
    /// Where it's fetched from.
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
}

/// The most such a build may be, zipped.
const MAX_BUILT_BYTES: u64 = 1 << 30;

/// Record a deployment whose build was made elsewhere, as `id`, its id there: the pages of the two
/// ask for their files by the same one. Under one of its own if there's a deployment `id` already.
/// `publish_elsewhere` does the rest.
pub async fn reserve_built(ctx: &Ctx, s: &Start, id: &str) -> Result<Reserved> {
    check_project(&s.project)?;
    refuse_paused(ctx, &s.project).await?;
    let free = valid_id(id) && ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(id)).await?.is_none();
    let r = Reserve {
        project: s.project.clone(),
        target: s.target,
        via: s.via,
        deployer: s.deployer.clone(),
        git: s.git.clone(),
        redeploy_of: s.publish.redeploy_of.clone(),
        upload: Some(s.upload.clone()),
        github_deployment: s.github_deployment,
        deploy_hook: None,
    };
    reserve_as(ctx, r, if free { id.to_owned() } else { forkrail_common::random_hex(4) }).await
}

/// Fetch the recorded deployment's build and publish it, as when a builder of this install's own had
/// made it. Whatever goes wrong is the deployment's failure, and said there.
pub async fn publish_elsewhere(ctx: &Ctx, r: &Reserved, s: Start, built: &Built) {
    let id = r.id.as_str();
    let taken = async {
        let mut request = r.dest.request(id);
        request.git = s.git.clone();
        request.deployer = s.deployer.clone();
        let env = request.env.clone();
        let endpoint = track::endpoint_url(r.dest.settings.dashboard.as_deref(), id).map(|url| Endpoint { url, key: r.key.clone() });
        let report = Report::start(endpoint, Mask::new(&env), Echo::Masked);
        let order = Order { request: s.upload.with_request(request), publish: s.publish.clone(), no_cache: false, elsewhere: true };
        let fetched = report::scope(report.clone(), fetch_built(ctx, &s.project, id, &order, built)).await;
        if let Err(e) = &fetched {
            report.info(&format!("Error: {e:#}"));
        }
        let closed = report.close().await;
        fetched?;
        let outcome = Outcome {
            ending: Ending::Built,
            error: None,
            lines: closed.lines.last().map_or(0, |l| l.seq),
            bytes: closed.bytes,
            cut: closed.cut,
            log_kept: false,
            timings: Timings::default(),
            out_of_memory: false,
            cache_used: false,
        };
        let run = Run { id: id.to_owned(), project: s.project.clone(), key: r.key.clone(), sent_ms: now_ms(), builder: None, ended_ms: None };
        Ok::<End, anyhow::Error>(End { run, outcome })
    };
    let end = match taken.await {
        Ok(end) => end,
        Err(e) => return abandon(ctx, r, &format!("the finished build couldn't be fetched: {e:#}")).await,
    };
    if let Ok(rec) = deploy::record(ctx, id).await {
        crate::events::deployment(ctx, crate::events::DEPLOYMENT_CREATED, &rec).await;
    }
    // What it does itself goes on the deployment; the rest is this install's own trouble.
    if let Err(e) = finished_as_left(ctx, end, now_ms(), &format!("built-{}", forkrail_common::random_hex(8))).await {
        abandon(ctx, r, &format!("the finished build couldn't be published: {e:#}")).await;
    }
}

/// The build in this install's store, beside its order, where a builder would have left it.
async fn fetch_built(ctx: &Ctx, project: &str, id: &str, order: &Order, built: &Built) -> Result<()> {
    log(&format!("Forkrail Cloud has built this version already: fetching that build ({:.1} MB)", built.bytes as f64 / 1e6));
    let started = Instant::now();
    if built.bytes == 0 || built.bytes > MAX_BUILT_BYTES {
        bail!("a build of {} bytes: from 1 byte to {} MB", built.bytes, MAX_BUILT_BYTES >> 20);
    }
    let kms = ctx.env_key(&ctx.install.home_region).await?;
    ctx.store.put_sealed(&build_key(project, id, ORDER_FILE), ByteStream::from(serde_json::to_vec(order)?), "application/json", &kms).await?;
    let tmp = TempDir::new("built")?;
    let zip = tmp.path().join(OUTPUT_FILE);
    // The address is for this server's journal alone.
    let bytes = crate::fetch::Http::new()?.download(&built.url, &[], &zip, built.bytes).await.map_err(|e| {
        eprintln!("fetching the finished build of {project} {id}: {e:#}");
        anyhow::anyhow!("it didn't come; the server's journal says why")
    })?;
    let sha256 = {
        let zip = zip.clone();
        tokio::task::spawn_blocking(move || crate::package::file_sha256(&zip)).await.context("reading the build")??
    };
    if bytes != built.bytes || forkrail_common::hex(&sha256) != built.sha256 {
        bail!("what came isn't the build that was announced");
    }
    ctx.store.upload(&build_key(project, id, OUTPUT_FILE), &zip).await?;
    log(&format!("fetched in {:.1} s", started.elapsed().as_secs_f64()));
    Ok(())
}

/// What `launch` came to.
pub enum Launched {
    /// The build is on its way to the builder.
    Sent(Started),
    /// It was canceled (or ended) while its source was readied: nothing was sent.
    Stopped(Started),
}

/// Whether a recorded deployment was canceled (or ended) while its source was being readied.
pub async fn was_stopped(ctx: &Ctx, r: &Reserved) -> Result<bool> {
    let rec = deploy::record(ctx, &r.id).await?;
    Ok(!rec.status_now().in_progress())
}

/// A recorded deployment whose build never started: it ends as failed, saying why.
pub async fn abandon(ctx: &Ctx, r: &Reserved, message: &str) {
    let failure = Failure { step: None, message: message.to_owned() };
    if let Err(e) = track::ended(ctx, &r.dest.project, &r.id, Status::Error, Some(failure), LogEnd::default()).await {
        eprintln!("warning: recording that deployment {} failed: {e:#}", r.id);
    }
    cleanup(ctx, &r.dest.project, &r.id).await;
}

/// A recorded deployment that shouldn't have been (a push to a branch whose deployments are
/// turned off): its record and its line in the project go, as if it never was.
pub async fn forget(ctx: &Ctx, r: &Reserved) -> Result<()> {
    let id = r.id.as_str();
    ctx.store
        .update::<Project, _>(&state::project_key(&r.dest.project), |current| {
            let mut p = current.context("no such project")?;
            p.deployments.retain(|d| d.id != id);
            Ok(p)
        })
        .await?;
    cleanup(ctx, &r.dest.project, id).await;
    // A newer push may have canceled it meanwhile: its marker goes too.
    if let Err(e) = ctx.store.delete(&cancel_key(id)).await {
        eprintln!("warning: deleting {}: {e:#}", cancel_key(id));
    }
    ctx.store.delete(&state::deployment_key(id)).await
}

/// Write the order, presign the build's URLs and invoke the builder.
/// The builder a project's builds run on: the large one once a build of its ran out of the
/// builder's memory (`again_large`).
fn builder_for(project: Option<&Project>) -> &'static str {
    if project.is_some_and(|p| p.large_builds.is_some()) { BUILDER_LARGE_FUNCTION } else { BUILDER_FUNCTION }
}

/// Write the build's order and send its job to `function`.
#[allow(clippy::too_many_arguments)]
async fn send(ctx: &Ctx, dest: &Destination, function: &str, id: &str, key: &str, source_key: &str, order: Order) -> Result<()> {
    let project = &dest.project;
    let kms = ctx.env_key(&ctx.install.home_region).await?;
    let order_key = build_key(project, id, ORDER_FILE);
    ctx.store.put_sealed(&order_key, ByteStream::from(serde_json::to_vec(&order)?), "application/json", &kms).await?;
    let job = job_for(ctx, project, dest.target, dest.settings.dashboard.as_deref(), id, key, source_key).await?;
    invoke(ctx, function, &job).await
}

/// A build's job, its order already written: URLs to this build's own objects, fresh for `URL_TTL`.
async fn job_for(ctx: &Ctx, project: &str, target: Target, dashboard: Option<&str>, id: &str, key: &str, source_key: &str) -> Result<Job> {
    let order_key = build_key(project, id, ORDER_FILE);
    Ok(Job {
        id: id.to_owned(),
        project: project.to_owned(),
        key: key.to_owned(),
        log_endpoint: track::endpoint_url(dashboard, id),
        order_url: ctx.store.presign_get(&order_key, URL_TTL).await?,
        source_url: ctx.store.presign_get(source_key, URL_TTL).await?,
        // `uploads/<project>/<sha>.zip`'s other copy is `sources/<project>/<sha>.zip`.
        source_fallback_url: match source_key.strip_prefix("uploads/") {
            Some(rest) => Some(ctx.store.presign_get(&format!("sources/{rest}"), URL_TTL).await?),
            None => None,
        },
        record_url: ctx.store.presign_get(&cancel_key(id), URL_TTL).await?,
        output_url: ctx.store.presign_put(&build_key(project, id, OUTPUT_FILE), URL_TTL).await?,
        end_url: Some(ctx.store.presign_put(&build_key(project, id, END_FILE), URL_TTL).await?),
        log_url: ctx.store.presign_put(&track::log_key(project, id), URL_TTL).await?,
        // A preview reads only previews' caches: production's dependency archive also holds
        // framework caches (Gatsby's, Nuxt's, Eleventy's fetches, and before the split Next's
        // `.next/cache`) that production's build filled with production's env vars.
        cache: Some(cache_urls(ctx, project, target, cache_key, false).await?),
        // Sent whatever the project is: only the builder knows it's Next.js.
        // Never production's for a preview: it holds production's Server Actions key (`.rscinfo`) and
        // what production's build fetched with production's env vars.
        next_cache: Some(cache_urls(ctx, project, target, next_cache_key, false).await?),
        sent_ms: now_ms(),
        again: None,
    })
}

/// `job` with new addresses, for a server's build that waited so long for its turn that its own may
/// not last until it's done.
pub async fn with_new_addresses(ctx: &Ctx, job: &Value) -> Result<Value> {
    let old: Job = serde_json::from_value(job.clone()).context("not a build's job")?;
    let rec = deploy::record(ctx, &old.id).await?;
    let upload = rec.upload.as_ref().context("its source isn't recorded")?;
    let source = stored_source(ctx, &old.project, &upload.value().sha256).await?.context("its source isn't kept any more")?;
    let settings = ctx.store.settings().await?;
    let new = job_for(ctx, &old.project, rec.target, settings.dashboard.as_deref(), &old.id, &old.key, &source).await?;
    Ok(serde_json::to_value(Job { sent_ms: old.sent_ms, again: old.again, ..new })?)
}

/// The job of a server's build that is made again though its builder said how it ended: that word is
/// taken back, before anyone acts on it (`buildcheck`).
pub async fn once_more(ctx: &Ctx, job: &Value) -> Result<Value> {
    let new = with_new_addresses(ctx, job).await?;
    let text = |name: &str| job[name].as_str().unwrap_or_default();
    ctx.store.delete(&build_key(text("project"), text("id"), END_FILE)).await?;
    Ok(new)
}

/// No build for a paused project (spend protection: its budget or the install's is reached, or a
/// person paused it): a build costs too, and the routers would serve nothing of it.
async fn refuse_paused(ctx: &Ctx, project: &str) -> Result<()> {
    match paused_why(ctx, project).await? {
        Some(why) => bail!(why),
        None => Ok(()),
    }
}

/// Why nothing of `project` builds, if it's paused.
pub(crate) async fn paused_why(ctx: &Ctx, project: &str) -> Result<Option<String>> {
    let routes = ctx.store.get::<forkrail_common::routes::Routes>(state::ROUTES_KEY).await?.map(|(r, _)| r).unwrap_or_default();
    Ok(why_paused(&routes, project))
}

pub(crate) fn why_paused(routes: &forkrail_common::routes::Routes, project: &str) -> Option<String> {
    if !crate::spend::is_paused(routes, project) {
        return None;
    }
    Some(format!("{project} is paused (spend protection), so nothing of it builds: raise the budget and resume it first (Settings → Spend, or `forkrail spend resume {project}`)"))
}

/// The longest a builder runs (deploy/install/builder.yaml's `Timeout`, 900 s), with a minute
/// to spare: no build is counted longer.
const MAX_BUILDER_RUN_MS: u64 = 16 * 60 * 1000;

/// Count what one builder run cost (its memory from when control sent the job until its end was
/// reported, so a little over) toward the project's month. A failure is said, never fatal.
///
/// The job comes back in the notice, which a build's own code can send (`finished`): its send
/// time is taken no earlier than the deployment's record was made, and the run no longer than a
/// builder can run, so a made-up notice can't claim a cost that pauses the install.
async fn count_cost(ctx: &Ctx, run: &Run, builder: &str, recorded_ms: Option<u64>) {
    use forkrail_common::prices::{self, Meter};
    // On a server of one's own a build costs nothing.
    if place::on_server() {
        return;
    }
    let sent = run.sent_ms.max(recorded_ms.unwrap_or(0));
    let ms = run.ended_ms.unwrap_or_else(now_ms).saturating_sub(sent).min(MAX_BUILDER_RUN_MS);
    let (mb, x86) = match ctx.lambda.client.get_function_configuration().function_name(builder).send().await {
        Ok(c) => (
            c.memory_size().map_or(4096, |m| m.max(128) as u64),
            !c.architectures().iter().any(|a| *a == aws_sdk_lambda::types::Architecture::Arm64),
        ),
        Err(_) => (if builder == BUILDER_LARGE_FUNCTION { 8192 } else { 4096 }, true),
    };
    let region = ctx.install.home_region.as_str();
    let meter = if x86 { Meter::FnX86MbMs } else { Meter::FnMbMs };
    let cost_n = prices::cost(meter, region, None, ms * mb) + prices::cost(Meter::FnRequests, region, None, 1);
    let op = crate::spend::SpendOp::Build {
        project: run.project.clone(),
        build: format!("{}:{builder}", run.id),
        month: prices::month_of(state::now_secs()),
        cost_n,
    };
    if let Err(e) = crate::spend::run(ctx, op).await {
        eprintln!("warning: deployment {}'s build cost wasn't counted toward its budget: {e:#}", run.id);
    }
}

/// Hand `job` to the builder `function`, asynchronously: Lambda reports its end on the builds topic.
async fn invoke(ctx: &Ctx, function: &str, job: &Job) -> Result<()> {
    // Away from Lambda only, for trying a change before it's released: the job is left in a
    // folder for a builder run by hand (`forkrail-builder --job FILE`), and no builder is invoked.
    if std::env::var_os("AWS_LAMBDA_FUNCTION_NAME").is_none()
        && let Some(dir) = std::env::var_os(JOBS_DIR_ENV).filter(|d| !d.is_empty())
    {
        let path = Path::new(&dir).join(format!("{}.json", job.id));
        std::fs::write(&path, serde_json::to_vec_pretty(job)?).with_context(|| format!("writing {}", path.display()))?;
        eprintln!("note: {JOBS_DIR_ENV} is set, so no builder was invoked: the job for {function} is in {}", path.display());
        return Ok(());
    }
    let sent = ctx
        .lambda
        .client
        .invoke()
        .function_name(function)
        .invocation_type(InvocationType::Event)
        .payload(Blob::new(serde_json::to_vec(job)?))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("invoking {function}: {}", aws_sdk_lambda::error::DisplayErrorContext(&e)))?;
    if sent.status_code() != 202 {
        bail!("{function} answered {} to an asynchronous invoke", sent.status_code());
    }
    Ok(())
}

/// One of the project's build caches, named by `key`, as a build for `target` uses it: the target's
/// own, and for a preview production's while it has none of its own when `fallback`. A production
/// build reads only what production builds wrote.
async fn cache_urls(ctx: &Ctx, project: &str, target: Target, key: fn(&str, &str) -> String, fallback: bool) -> Result<CacheUrls> {
    let own = key(project, target.as_str());
    let mut read = vec![ctx.store.presign_get(&own, URL_TTL).await?];
    if fallback && target != Target::Production {
        read.push(ctx.store.presign_get(&key(project, Target::Production.as_str()), URL_TTL).await?);
    }
    Ok(CacheUrls { read, write: ctx.store.presign_put(&own, URL_TTL).await? })
}

/// Stop a remote build: its record says canceled at once, and the builder stops within seconds.
pub async fn cancel(ctx: &Ctx, id: &str) -> Result<DeploymentRecord> {
    let rec = deploy::record(ctx, id).await?;
    if rec.builder.is_none() && rec.status_now().in_progress() {
        bail!("deployment {id} is building where it was deployed from, not in the builder: stop it there (Ctrl-C)");
    }
    let rec = ctx
        .store
        .update::<DeploymentRecord, _>(&state::deployment_key(id), |current| {
            let mut r = current.with_context(|| format!("deployment {id}'s record is gone"))?;
            let status = r.status_now();
            if !status.in_progress() {
                bail!("deployment {id} is {} already", status.as_str());
            }
            r.status = Status::Canceled;
            r.error = None;
            r.closing = None;
            r.ended_at = Some(now_rfc3339_ms());
            Ok(r)
        })
        .await?;
    // What the builder looks for. A builder from before the marker reads the record itself, which
    // says the same while the bucket keeps a copy of each record.
    ctx.store.put_bytes(&cancel_key(id), serde_json::to_vec(&rec)?, "application/json").await?;
    track::set_summary_status(ctx, &rec.project, id, Status::Canceled).await?;
    crate::events::deployment(ctx, crate::events::DEPLOYMENT_CANCELED, &rec).await;
    Ok(rec)
}

/// The end of a builder invocation, as Lambda reports it on the builds topic, handled by the control
/// function's request `by`: see `end`.
pub async fn finished(ctx: &Ctx, notice: &Value, by: &str) -> Result<String> {
    let job = notice.get("requestPayload").cloned().context("no requestPayload")?;
    let job: Job = serde_json::from_value(job).map_err(|e| Rejected(format!("requestPayload isn't a build: {e}")))?;
    // Lambda's record names the function.
    let builder = notice.pointer("/requestContext/functionArn").and_then(Value::as_str).and_then(function_of);
    let condition = notice.pointer("/requestContext/condition").and_then(Value::as_str).unwrap_or("");
    let function_error = notice.pointer("/responseContext/functionError").and_then(Value::as_str);
    let response = notice.get("responsePayload");
    let outcome = match (condition, function_error) {
        ("Success", None) => response.and_then(|p| serde_json::from_value::<Outcome>(p.clone()).ok()),
        _ => None,
    };
    end(ctx, &Run::of(&job, builder.map(str::to_owned)), outcome.ok_or(Unanswered { condition, response }), by).await
}

/// The end of a builder's run, as the builder itself left it at `written_ms` (buildcheck.rs), handled
/// by the control function's request `by`: see `end`.
pub(crate) async fn finished_as_left(ctx: &Ctx, left: End, written_ms: u64, by: &str) -> Result<String> {
    end(ctx, &Run { ended_ms: Some(written_ms), ..left.run }, Ok(left.outcome), by).await
}

/// A builder's run ended: publish what was built, or record why there's nothing. Returns what was
/// done, for the control function's log.
///
/// Anything that doesn't match its deployment's record (an unknown id, a key whose hash isn't the
/// record's) is refused: code running in the builder can publish to the topic too, and write what
/// the builder leaves, but it knows only its own build's key, so it can end only its own build.
async fn end(ctx: &Ctx, run: &Run, answer: Result<Outcome, Unanswered<'_>>, by: &str) -> Result<String> {
    let rejected = |why: String| anyhow::Error::new(Rejected(why));
    if !valid_id(&run.id) {
        return Err(rejected(format!("{:?} isn't a deployment id", run.id)));
    }
    check_project(&run.project).map_err(|e| rejected(format!("{e:#}")))?;
    let Some(rec) = ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(&run.id)).await? else {
        // Its project was deleted while it built (project.rs `delete`): what the builder left goes
        // too, and the project's build cache if the builder wrote one after the delete, so a new
        // project of the same name never starts from it. Nothing here names another deployment's.
        cleanup(ctx, &run.project, &run.id).await;
        let mut gone = vec![track::log_key(&run.project, &run.id)];
        if ctx.store.get_value::<Project>(&state::project_key(&run.project)).await?.is_none() {
            gone.extend(ctx.store.bucket_list(&format!("cache/{}/", run.project)).await?);
        }
        for key in gone {
            if let Err(e) = ctx.store.delete(&key).await {
                eprintln!("warning: deleting {key}: {e:#}");
            }
        }
        return Err(rejected(format!("no deployment {} (its project was deleted?): the build's files are deleted", run.id)));
    };
    let hash = forkrail_common::hex(&Sha256::digest(run.key.as_bytes()));
    if rec.project != run.project || rec.builder.is_none() || rec.log.as_ref().map(|l| l.key_sha256.as_str()) != Some(hash.as_str()) {
        return Err(rejected(format!("the notice for deployment {} doesn't match its record", run.id)));
    }
    // Which builder this is the end of. A build sent again on the large builder is that builder's to
    // end: a late or repeated notice of its first build changes nothing, and leaves the build's
    // files to the second.
    let from = run.builder.as_deref();
    if let (Some(from), Some(builder)) = (from, rec.builder.as_deref())
        && from != builder
    {
        return Ok(format!("the end of deployment {}'s build on {from}, which builds on {builder} now: left to it", run.id));
    }
    // What this run of the builder cost counts toward the project's month (spend.rs).
    if let Some(builder) = from.or(rec.builder.as_deref()) {
        count_cost(ctx, run, builder, state::parse_rfc3339_ms(&rec.created)).await;
    }
    // From here it's this request's alone, and `rec` is the record as it was claimed.
    let Some(rec) = claim(ctx, &run.id, by).await? else {
        return Ok(format!("the end of deployment {}'s build, which another request is handling: left to it", run.id));
    };
    // Out of memory on the builder: once more on the large one, never again after that.
    let oom = match &answer {
        Ok(o) => o.ending == Ending::Failed && o.out_of_memory,
        Err(none) => out_of_memory(none.response),
    };
    let mut note = None;
    // A new account's memory limit (Settings::memory_limits) leaves the builder small and makes no
    // large builder: the advice says so.
    let limit = match oom {
        true => ctx.store.settings().await.ok().and_then(|s| s.memory_limits.get(&ctx.install.home_region).copied()).filter(|limit| *limit <= LARGE_BUILDER_ABOVE_MB),
        false => None,
    };
    if let Some(limit) = limit {
        note = Some(account_limit_note(limit));
    } else if oom && !place::on_server() && rec.status_now().in_progress() && rec.builder.as_deref() == Some(BUILDER_FUNCTION) {
        match again_large(ctx, run, &rec).await {
            Ok(done) => return Ok(done),
            Err(e) => note = Some(format!("building it again on the large builder failed: {e:#}")),
        }
    }
    let on_large = rec.builder.as_deref() == Some(BUILDER_LARGE_FUNCTION);
    let done = match answer {
        Ok(mut outcome) => {
            if oom && let Some(error) = outcome.error.as_mut() {
                error.message = format!("{}; {}", error.message, memory_advice(on_large, note.as_deref()));
            }
            ended_with(ctx, run, &rec, &outcome).await
        }
        Err(Unanswered { condition, response }) => {
            // No answer: the builder crashed, ran out of time or memory, or never got to it. Its
            // lines are in ClickHouse, which the dashboard keeps showing.
            let mut message = stopped(condition, response, on_large);
            if let Some(note) = &note {
                message = format!("{message} ({note})");
            }
            if rec.status.in_progress() {
                track::ended(ctx, &run.project, &run.id, Status::Error, Some(Failure { step: None, message: message.clone() }), LogEnd::default())
                    .await
                    .map(|()| format!("failed: {message}"))
            } else {
                Ok(format!("{} already; the builder stopped: {message}", rec.status.as_str()))
            }
        }
    };
    // It failed before the record says how the build ended: the build's files stay, for the next
    // look at it (buildcheck.rs).
    if done.is_err() && let_go(ctx, &run.id).await {
        return done;
    }
    cleanup(ctx, &run.project, &run.id).await;
    done
}

/// How long one request may take over a build's end: the control function's time limit
/// (deploy/install/control.yaml's `Timeout`, 900 s), with a minute to spare.
const CLAIM_S: u64 = 16 * 60;

/// Whether the request `by` may end a build whose end is in `closing`'s hands, at `now`.
pub(crate) fn may_claim(closing: Option<&Closing>, by: &str, now: u64) -> bool {
    closing.is_none_or(|c| c.by == by || c.until <= now)
}

/// Take the end of deployment `id`'s build for the request `by`, so that it's published once
/// whoever reports it: its record from then on, or None while another request has it. Nothing to
/// take in a deployment that ended already.
async fn claim(ctx: &Ctx, id: &str, by: &str) -> Result<Option<DeploymentRecord>> {
    let mut mine = false;
    let rec = ctx
        .store
        .update::<DeploymentRecord, _>(&state::deployment_key(id), |current| {
            let mut r = current.with_context(|| format!("deployment {id}'s record is gone"))?;
            let now = state::now_secs();
            mine = !r.status.in_progress() || may_claim(r.closing.as_ref(), by, now);
            if mine && r.status.in_progress() {
                r.closing = Some(Closing { by: by.to_owned(), until: now + CLAIM_S });
            }
            Ok(r)
        })
        .await?;
    Ok(mine.then_some(rec))
}

/// This request couldn't end deployment `id`'s build: another may. Whether it's still to be ended.
async fn let_go(ctx: &Ctx, id: &str) -> bool {
    let left = ctx
        .store
        .update::<DeploymentRecord, _>(&state::deployment_key(id), |current| {
            let mut r = current.with_context(|| format!("deployment {id}'s record is gone"))?;
            r.closing = None;
            Ok(r)
        })
        .await;
    match left {
        Ok(rec) => rec.status.in_progress(),
        Err(e) => {
            eprintln!("warning: leaving the end of deployment {id}'s build to another request: {e:#}");
            true
        }
    }
}

/// A builds-topic notice `finished` turned away before acting on it: not one of a build's own
/// (whatever published it), so nothing more is done for the deployment it names.
#[derive(Debug)]
pub struct Rejected(pub String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

/// The builder's error, from Lambda's answer for an invocation that didn't return.
fn error_of(response: Option<&Value>) -> (String, String) {
    let text = |key: &str| response.and_then(|r| r.get(key)).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    (text("errorType"), text("errorMessage"))
}

/// Lambda stopped the builder for running out of its memory.
fn out_of_memory(response: Option<&Value>) -> bool {
    let (kind, message) = error_of(response);
    kind.contains("OutOfMemory") || message.contains("out of memory")
}

/// The function an ARN names (`arn:aws:lambda:REGION:ACCOUNT:function:NAME[:QUALIFIER]`).
fn function_of(arn: &str) -> Option<&str> {
    arn.split(':').nth(6).filter(|name| !name.is_empty())
}

/// The builder's memory (deploy/install/builder.yaml); a large builder exists only where the
/// account allows more than this.
const LARGE_BUILDER_ABOVE_MB: u32 = 4096;

/// Why a build had little memory on a new account.
fn account_limit_note(limit: u32) -> String {
    format!("this AWS account lets each function use only {limit} MB for now, the builder too; AWS raises the limit as the account gets used, or sooner through a support case")
}

/// What a build that ran out of memory with nowhere bigger to go can do.
fn memory_advice(on_large: bool, note: Option<&str>) -> String {
    let advice = if place::on_server() {
        "give builds on this server more (FORKRAIL_BUILD_MEMORY_MB), add swap, or build it with `forkrail deploy --local` on a machine with more memory"
    } else if on_large {
        "it ran out on the large builder too: build it with `forkrail deploy --local` on a machine with more memory, or give the large builder more (deploy/install/builder.yaml: LargeMemorySize, at most Lambda's 10,240 MB)"
    } else {
        "build it with `forkrail deploy --local` on a machine with more memory, or give the builder more (deploy/install/builder.yaml: MemorySize, at most Lambda's 10,240 MB)"
    };
    match note {
        Some(note) => format!("{advice} ({note})"),
        None => advice.to_owned(),
    }
}

/// The end of a builder's line when it fetches a language that its machine hasn't, for a server.
pub const FIRST_FETCH: &str = ", which isn't on this machine yet";
/// What a build sent again on the large builder says first, its log going on after the first build's.
pub(crate) const AGAIN: &str = "The build ran out of the builder's memory: building it again on the large builder, where this project's next builds start too";

/// A build that ran out of the builder's memory, sent once to the large builder: the same
/// deployment, key, source and order, with fresh URLs, its log going on after the first build's
/// lines. The record names the large builder before it's sent, so a repeated notice of the first
/// build is left alone (`finished`), and one that runs out there too fails. The project's next
/// builds start on the large builder (`Project::large_builds`).
async fn again_large(ctx: &Ctx, run: &Run, rec: &DeploymentRecord) -> Result<String> {
    let id = run.id.clone();
    let upload = rec.upload.as_ref().context("its source isn't recorded")?;
    let source = stored_source(ctx, &run.project, &upload.value().sha256).await?.unwrap_or_else(|| upload_key(&run.project, &upload.value().sha256));
    let key = state::deployment_key(&id);
    // The end of its build on the large builder is for whoever hears of it: `closing` goes with the
    // move, and is back with it.
    let moved = |to: &'static str, from: &'static str, closing: Option<Closing>| {
        let id = id.clone();
        move |current: Option<DeploymentRecord>| {
            let mut r = current.with_context(|| format!("deployment {id}'s record is gone"))?;
            if r.builder.as_deref() != Some(from) {
                bail!("deployment {id} builds on {} already", r.builder.as_deref().unwrap_or("this machine"));
            }
            r.builder = Some(to.to_owned());
            r.closing = closing.clone();
            Ok(r)
        }
    };
    // Paused while it built (its budget reached): no second build.
    refuse_paused(ctx, &run.project).await?;
    ctx.store.update::<DeploymentRecord, _>(&key, moved(BUILDER_LARGE_FUNCTION, BUILDER_FUNCTION, None)).await?;
    let sent = async {
        let settings = ctx.store.settings().await?;
        let mut again = job_for(ctx, &run.project, rec.target, settings.dashboard.as_deref(), &id, &run.key, &source).await?;
        again.again = Some(AGAIN.to_owned());
        invoke(ctx, BUILDER_LARGE_FUNCTION, &again).await
    }
    .await;
    if let Err(e) = sent {
        // Back on the builder, whose failure it then is.
        if let Err(back) = ctx.store.update::<DeploymentRecord, _>(&key, moved(BUILDER_FUNCTION, BUILDER_LARGE_FUNCTION, rec.closing.clone())).await {
            eprintln!("warning: putting deployment {id} back on {BUILDER_FUNCTION}: {back:#}");
        }
        return Err(e);
    }
    let marked = ctx
        .store
        .update::<Project, _>(&state::project_key(&run.project), |current| {
            let mut p = current.context("no such project")?;
            p.large_builds.get_or_insert_with(|| LargeBuilds { since: now_rfc3339(), deployment: id.clone() });
            Ok(p)
        })
        .await;
    if let Err(e) = marked {
        eprintln!("warning: noting that {}'s builds need the large builder: {e:#}", run.project);
    }
    Ok(format!("ran out of {BUILDER_FUNCTION}'s memory: sent again to {BUILDER_LARGE_FUNCTION}"))
}

/// What a builder that didn't answer stopped of.
fn stopped(condition: &str, response: Option<&Value>, on_large: bool) -> String {
    let (kind, message) = error_of(response);
    if condition == "EventAgeExceeded" {
        return match place::on_server() {
            true => "it waited a day for its turn on this server; deploy it again".to_owned(),
            false => "no builder was free for 30 minutes; try again, or build with --local".to_owned(),
        };
    }
    if out_of_memory(response) {
        return match on_large {
            // The advice says it ran out there too.
            true => memory_advice(true, None).replacen("it ran out", "the build ran out of the builder's memory, and", 1),
            false => format!("the build ran out of the builder's memory; {}", memory_advice(false, None)),
        };
    }
    if kind.contains("Timedout") || message.contains("timed out") {
        return match place::on_server() {
            true => format!("the build took too long and was stopped ({message})"),
            false => format!("the builder stopped at Lambda's 15 minutes ({message}); build with --local for longer builds"),
        };
    }
    match (kind.is_empty(), message.is_empty()) {
        (true, true) => format!("the builder stopped without answering ({})", if condition.is_empty() { "no condition" } else { condition }),
        (false, true) => format!("the builder stopped: {kind}"),
        _ => format!("the builder stopped: {message}"),
    }
}

/// The builder answered: publish, or record the failure or the cancel.
async fn ended_with(ctx: &Ctx, run: &Run, rec: &DeploymentRecord, outcome: &Outcome) -> Result<String> {
    let kept = outcome.log_kept.then(|| track::log_key(&run.project, &run.id));
    let log = LogEnd { lines: outcome.lines.into(), bytes: outcome.bytes, cut: outcome.cut, kept };
    let t = &outcome.timings;
    let timings = format!(
        "queued {} ms, fetch {} ms, cache {} ms, build {} ms, upload {} ms, keeping the cache {} ms",
        t.queued_ms, t.fetch_ms, t.restore_ms, t.build_ms, t.upload_ms, t.keep_ms
    );
    let status = rec.status_now();
    match outcome.ending {
        // Canceled while it was finishing: nothing is published.
        Ending::Built if status == Status::Canceled => {
            track::ended(ctx, &run.project, &run.id, Status::Canceled, None, log).await?;
            Ok(format!("built, but canceled first ({timings})"))
        }
        Ending::Built if status.in_progress() => {
            if outcome.cache_used {
                let key = cache_key(&run.project, rec.target.as_str());
                if let Err(e) = ctx.store.touch(&key).await {
                    // At worst the cache goes a week after it was written, and a build makes it again.
                    eprintln!("warning: noting the build cache's use: {e:#}");
                }
            }
            Ok(match publish_built(ctx, run, rec, outcome).await? {
                Ending::Canceled => format!("built, but canceled while it published ({timings})"),
                _ => format!("published ({timings})"),
            })
        }
        Ending::Built => {
            // Its time was up first (`status_now`): the record says so too.
            if rec.status.in_progress() {
                let why = Failure { step: None, message: state::STOPPED_REPORTING.to_owned() };
                track::ended(ctx, &run.project, &run.id, status, Some(why), log).await?;
            }
            Ok(format!("built, but {} already", status.as_str()))
        }
        Ending::Failed => {
            track::ended(ctx, &run.project, &run.id, Status::Error, outcome.error.clone(), log).await?;
            Ok(format!("failed: {} ({timings})", outcome.error.as_ref().map_or("?", |e| e.message.as_str())))
        }
        Ending::Canceled => {
            track::ended(ctx, &run.project, &run.id, Status::Canceled, None, log).await?;
            Ok(format!("canceled ({timings})"))
        }
        // Called off by the project itself: canceled, with the reason where a failure's would be.
        Ending::Skipped => {
            let why = Failure { step: None, message: crate::build::IGNORED.to_owned() };
            track::ended(ctx, &run.project, &run.id, Status::Canceled, Some(why), log).await?;
            Ok(format!("skipped by ignoreCommand ({timings})"))
        }
    }
}

/// Publish the builder's output, its lines going on in the deployment's log after the builder's.
/// `Ending::Canceled` if it was canceled before it was published.
async fn publish_built(ctx: &Ctx, run: &Run, rec: &DeploymentRecord, outcome: &Outcome) -> Result<Ending> {
    let order: Order = ctx.store.get_value(&build_key(&run.project, &run.id, ORDER_FILE)).await?.context("the build's order is gone")?;
    let env = order.request.value().env.clone();
    // Publishing's lines go to the dashboard with the build's key, after the builder's.
    let settings = ctx.store.settings().await?;
    let endpoint = track::endpoint_url(settings.dashboard.as_deref(), &run.id).map(|url| Endpoint { url, key: run.key.clone() });
    let report = Report::start_after(endpoint, Mask::new(&env), Echo::Masked, outcome.lines, outcome.bytes);
    let started = Instant::now();
    let work = async {
        let dest = Destination::read(ctx, &run.project, rec.target, rec.git.as_ref()).await?.with_env(env.clone());
        let tmp = TempDir::new("publish")?;
        let zip = tmp.path().join(OUTPUT_FILE);
        if !ctx.store.download(&build_key(&run.project, &run.id, OUTPUT_FILE), &zip).await? {
            bail!("the build's output is gone");
        }
        let out = tmp.path().join("out");
        let (from, to) = (zip.clone(), out.clone());
        tokio::task::spawn_blocking(move || unzip(&from, &to)).await.context("unzipping the output")??;
        let mut build = Build::read(&out)?;
        if order.elsewhere {
            build.id = run.id.clone();
        }
        if build.id != run.id || build.project != run.project || build.target != rec.target {
            bail!("the output isn't deployment {}'s build", run.id);
        }
        // The output is the build's own code's to write (statics.rs treats it as hostile): which
        // commit and branch it is, and who deployed it, are the record's, set when the build was
        // asked for (a push's by GitHub's word). A build that named another branch would take that
        // branch's host and custom domains, and its commit statuses.
        build.git = rec.git.clone();
        build.deployer = rec.deployer.clone();
        // As on Vercel, a push's production build that ends after a newer one was started keeps
        // its own address and leaves production to the newer one.
        let newer = match (rec.via, rec.target, &dest.current) {
            (Some(via), Target::Production, Some(project)) if via.from_repository() => superseded_by(project, &run.id),
            _ => None,
        };
        if let Some(newer) = &newer {
            log(&format!("deployment {newer} was started after this one: production is left to it, and this one keeps its own address"));
        }
        let opts = publish::Options {
            memory: order.publish.memory,
            concurrent: order.publish.concurrent,
            skip_domain: order.publish.skip_domain || newer.is_some(),
            same_source: order.publish.same_source,
            redeploy_of: order.publish.redeploy_of.clone(),
            no_cache: order.no_cache,
        };
        publish::publish(ctx, &dest, Files::Folder(&out), &build, &opts, started).await
    };
    let result = report::scope(report.clone(), work).await;
    let (status, failure) = match &result {
        Ok(_) => (Status::Ready, None),
        Err(e) if e.downcast_ref::<track::Canceled>().is_some() => {
            report.info("Canceled");
            (Status::Canceled, None)
        }
        Err(e) => {
            let message = report.mask(&format!("{e:#}"));
            report.info(&format!("Error: {message}"));
            (Status::Error, Some(Failure { step: report.step_now().or_else(|| Some(buildlog::PUBLISHING.to_owned())), message }))
        }
    };
    let closed = report.close().await;
    let kept = match outcome.log_kept {
        true => keep_whole_log(ctx, run, &closed.lines).await,
        // A copy without the builder's lines would hide them: ClickHouse has them all.
        false => None,
    };
    let log = LogEnd { lines: u64::from(outcome.lines) + closed.lines.len() as u64, bytes: closed.bytes, cut: outcome.cut || closed.cut, kept };
    track::ended(ctx, &run.project, &run.id, status, failure, log).await?;
    if status == Status::Canceled {
        return Ok(Ending::Canceled);
    }
    result.map(|_| Ending::Built)
}

/// The production deployment started after `id` that is building or ready, if there is one.
fn superseded_by(project: &state::Project, id: &str) -> Option<String> {
    if !project.deployments.iter().any(|d| d.id == id) {
        return None;
    }
    let now = state::now_secs();
    project
        .deployments
        .iter()
        .take_while(|d| d.id != id)
        .find(|d| d.target == Target::Production && matches!(d.status.at(&d.created, now), Status::Queued | Status::Building | Status::Ready))
        .map(|d| d.id.clone())
}

/// The builder's copy of the log with `more` after it, written back; its key, if that worked.
async fn keep_whole_log(ctx: &Ctx, run: &Run, more: &[Line]) -> Option<String> {
    let key = track::log_key(&run.project, &run.id);
    if more.is_empty() {
        return Some(key);
    }
    let joined = async {
        let bytes = ctx.store.get_bytes(&key).await?.context("the builder's copy of the log is gone")?;
        let mut lines = report::gunzip_lines(&bytes)?;
        lines.extend_from_slice(more);
        ctx.store.put_bytes(&key, report::gzip_lines(&lines)?, "application/gzip").await
    };
    match joined.await {
        Ok(()) => Some(key),
        Err(e) => {
            eprintln!("warning: deployment {}'s log couldn't be kept whole: {e:#}", run.id);
            None
        }
    }
}

/// A build's order, output and end are gone once it ends, whatever happened. The source stays, for a
/// rebuild.
pub(crate) async fn cleanup(ctx: &Ctx, project: &str, id: &str) {
    for name in [ORDER_FILE, OUTPUT_FILE, END_FILE] {
        let key = build_key(project, id, name);
        if let Err(e) = ctx.store.delete(&key).await {
            eprintln!("warning: deleting {key}: {e:#}");
        }
    }
}

/// Unzip `zip` into the folder `out`. Names that would land outside it are refused.
pub fn unzip(zip: &Path, out: &Path) -> Result<()> {
    unzip_limited(zip, out, usize::MAX, u64::MAX)
}

/// GitHub's ZIP includes files the build won't see. Limit the whole extraction independently
/// of the size of the download, including when the ZIP doesn't say its unpacked size.
pub(crate) fn unzip_limited(zip: &Path, out: &Path, max_entries: usize, max_bytes: u64) -> Result<()> {
    use std::io::Read;
    let file = std::fs::File::open(zip).with_context(|| format!("opening {}", zip.display()))?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).with_context(|| format!("{} isn't a zip", zip.display()))?;
    if archive.len() > max_entries {
        bail!("the ZIP has more than {max_entries} entries, including folders");
    }
    let too_large = || format!("the ZIP unpacks to more than {} MiB", max_bytes >> 20);
    if archive.decompressed_size().is_some_and(|n| n > u128::from(max_bytes)) {
        bail!(too_large());
    }
    let mut left = max_bytes;
    std::fs::create_dir_all(out)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else { bail!("{}: {:?} would land outside the folder", zip.display(), entry.name()) };
        let path = out.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        // Count actual bytes too. At the exact limit, check for EOF without writing past it.
        left -= std::io::copy(&mut entry.by_ref().take(left), &mut file).with_context(|| format!("unzipping {}", path.display()))?;
        if left == 0 && entry.read(&mut [0])? != 0 {
            bail!(too_large());
        }
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & 0o755))?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Row {
    seq: u32,
    /// Unix milliseconds.
    #[serde(default)]
    t: Option<u64>,
    stream: String,
    text: String,
}

/// The whole log of deployment `id`, as the analytics store has it.
pub async fn stored_lines(ctx: &Ctx, id: &str) -> Result<Vec<report::Line>> {
    let analytics = Analytics::connect(ctx).await?;
    let mut lines: Vec<report::Line> = Vec::new();
    loop {
        let after = lines.last().map_or(0, |l| l.seq);
        let sql = "SELECT seq, toUnixTimestamp64Milli(time) AS t, stream, text FROM build_logs \
                   WHERE deployment = {id:String} AND seq > {after:UInt32} ORDER BY seq LIMIT 1 BY seq LIMIT 5000";
        let rows = analytics.query::<report::Line>(sql, &[("id", id.to_owned()), ("after", after.to_string())]).await?;
        if rows.is_empty() {
            return Ok(lines);
        }
        lines.extend(rows);
    }
}

/// Follow a remote build's log as it's written (from ClickHouse, as the dashboard reads it) into
/// `progress`, until the deployment ends; how it ended. Ctrl-C stops the following, not the build.
pub async fn follow(ctx: &Ctx, started: &Started, progress: &Progress) -> Result<DeploymentRecord> {
    let id = &started.id;
    let unread = |e: &anyhow::Error| {
        progress.note(&format!("note: the log can't be shown here as it's written ({e:#}); the dashboard shows it"));
        progress.relabel("Building");
    };
    let analytics = match Analytics::connect(ctx).await {
        Ok(a) => Some(a),
        Err(e) => {
            unread(&e);
            None
        }
    };
    let mut live = analytics.is_some();
    let mut after = 0u32;
    let mut ended: Option<Instant> = None;
    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        if live && let Some(a) = &analytics {
            let sql = "SELECT seq, toUnixTimestamp64Milli(time) AS t, stream, text FROM build_logs \
                       WHERE deployment = {id:String} AND seq > {after:UInt32} ORDER BY seq LIMIT 1 BY seq LIMIT 5000";
            match a.query::<Row>(sql, &[("id", id.clone()), ("after", after.to_string())]).await {
                Ok(rows) => {
                    // In order only: a line missing here comes from the kept copy at the end.
                    for row in rows {
                        if row.seq != after + 1 {
                            break;
                        }
                        progress.line(Stream::parse(&row.stream), &row.text, row.t);
                        after = row.seq;
                    }
                }
                Err(e) => {
                    unread(&e);
                    live = false;
                }
            }
        }
        let rec = deploy::record(ctx, id).await?;
        let status = rec.status_now();
        progress.queued(status == Status::Queued);
        if !status.in_progress() {
            // Its last lines and its copy in S3 come a moment after the record says it ended.
            let since = *ended.get_or_insert_with(Instant::now);
            let kept = rec.log.as_ref().is_some_and(|l| l.kept.is_some());
            let settled = kept || rec.log.as_ref().is_some_and(|l| l.lines > 0) || status == Status::Canceled;
            if kept && !live || (settled && since.elapsed() > Duration::from_secs(2)) || since.elapsed() > Duration::from_secs(20) {
                let rec = deploy::record(ctx, id).await?;
                if let Some(key) = rec.log.as_ref().and_then(|l| l.kept.clone())
                    && let Ok(Some(bytes)) = ctx.store.get_bytes(&key).await
                    && let Ok(lines) = report::gunzip_lines(&bytes)
                {
                    for line in lines.iter().filter(|l| l.seq > after) {
                        progress.line(Stream::parse(&line.stream), &line.text, Some(line.t));
                    }
                }
                return Ok(rec);
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(if crate::place::on_server() { FOLLOW_EVERY_HERE } else { FOLLOW_EVERY }) => {}
            _ = &mut ctrl_c => {
                progress.left(id);
                return deploy::record(ctx, id).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_paused_project_is_told_why_nothing_builds() {
        use forkrail_common::routes::{ProjectRouting, ProjectSpend, Routes, SpendPause};
        let mut routes = Routes::default();
        let pause = SpendPause { at: "2026-12-23T09:00:00Z".into(), reason: "project_budget".into(), ..Default::default() };
        routes.projects.insert("shop".into(), ProjectRouting { spend: Some(ProjectSpend { paused: Some(pause), ..Default::default() }), ..Default::default() });
        routes.projects.insert("blog".into(), ProjectRouting { spend: Some(ProjectSpend::default()), ..Default::default() });
        // What a deploy, a push and a deploy hook are told: the reason and how to go on.
        let why = why_paused(&routes, "shop").expect("paused");
        assert!(why.starts_with("shop is paused (spend protection)") && why.contains("forkrail spend resume shop"), "{why}");
        assert_eq!((why_paused(&routes, "blog"), why_paused(&routes, "none")), (None, None));
    }

    #[test]
    fn why_a_builder_stopped() {
        assert!(stopped("EventAgeExceeded", None, false).contains("no builder was free"));
        let oom = json!({"errorType": "Runtime.OutOfMemory", "errorMessage": "RequestId: x Error: Runtime exited with error: signal: killed"});
        assert!(out_of_memory(Some(&oom)));
        assert!(stopped("RetriesExhausted", Some(&oom), false).contains("ran out of the builder's memory"));
        let large = stopped("RetriesExhausted", Some(&oom), true);
        assert!(large.starts_with("the build ran out of the builder's memory, and on the large builder too: build it with") && large.contains("LargeMemorySize"), "{large}");
        let timeout = json!({"errorType": "Sandbox.Timedout", "errorMessage": "RequestId: x Error: Task timed out after 900.00 seconds"});
        assert!(!out_of_memory(Some(&timeout)));
        assert!(stopped("RetriesExhausted", Some(&timeout), false).contains("15 minutes"));
        assert_eq!(stopped("RetriesExhausted", None, false), "the builder stopped without answering (RetriesExhausted)");
    }

    #[test]
    fn a_notice_names_the_builder_it_came_from() {
        assert_eq!(function_of("arn:aws:lambda:us-east-1:123456789012:function:forkrail-builder"), Some(BUILDER_FUNCTION));
        assert_eq!(function_of("arn:aws:lambda:us-east-1:123456789012:function:forkrail-builder-large:$LATEST"), Some(BUILDER_LARGE_FUNCTION));
        assert_eq!(function_of("not an arn"), None);
    }

    /// Against a stand-in AWS:
    ///
    ///   moto_server -p 5055   (with `127.0.0.1 forkrail-e2e.localhost` in /etc/hosts)
    ///   AWS_ENDPOINT_URL=http://localhost:5055 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
    ///   AWS_REGION=us-east-1 cargo test -p forkrail-cli --lib cancel_e2e -- --ignored --nocapture
    #[test]
    #[ignore = "needs a stand-in AWS: moto_server on localhost:5055 (see its comment)"]
    fn cancel_e2e_a_build_canceled_while_it_publishes_leaves_nothing() {
        // A debug build's stack frame for this long test is more than a test thread's stack holds.
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_stack_size(16 << 20).enable_all().build().unwrap();
        std::thread::Builder::new().stack_size(16 << 20).spawn(move || runtime.block_on(canceled_while_it_publishes())).unwrap().join().unwrap();
    }

    async fn canceled_while_it_publishes() {
        const BUCKET: &str = "forkrail-e2e";
        let aws = aws_config::defaults(aws_config::BehaviorVersion::latest()).load().await;
        let _ = aws_sdk_s3::Client::new(&aws).create_bucket().bucket(BUCKET).send().await;
        let kms = aws_sdk_kms::Client::new(&aws);
        let key = kms.create_key().send().await.unwrap().key_metadata.unwrap().key_id;
        let _ = kms.create_alias().alias_name(forkrail_common::install::ENV_KEY_ALIAS).target_key_id(&key).send().await;
        for role in ["forkrail-worker", "forkrail-app"] {
            let _ = aws_sdk_iam::Client::new(&aws).create_role().role_name(role).assume_role_policy_document("{}").send().await;
        }
        let functions = aws_sdk_lambda::Client::new(&aws);
        let ctx = Ctx::connect(aws, "us-east-1", Some(BUCKET)).await.unwrap();
        let project = format!("ca-{}", forkrail_common::random_hex(3));
        let function = forkrail_common::install::function_name(&project);
        let mut file = serde_json::to_value(crate::deploy::new_project(&project)).unwrap();
        file["deployments"] = json!([]);
        ctx.store.put_bytes(&state::project_key(&project), serde_json::to_vec(&file).unwrap(), "application/json").await.unwrap();

        // A deployment built, its output where the builder leaves it.
        let built = async |id: &str| {
            let tmp = TempDir::new("cancel-e2e").unwrap();
            let zip = |path: &Path, name: &str, bytes: &[u8]| {
                let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
                zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                std::io::Write::write_all(&mut zip, bytes).unwrap();
                zip.finish().unwrap();
            };
            let package = tmp.path().join(crate::build::PACKAGE_FILE);
            zip(&package, "app/server.js", format!("// {id}").as_bytes());
            let bytes = std::fs::read(&package).unwrap();
            let sha256 = forkrail_common::hex(&Sha256::digest(&bytes));
            let now = now_rfc3339();
            let build = json!({
                "format": crate::build::FORMAT, "id": id, "project": project, "target": "preview", "built": now, "language": "node",
                "runtime": "nodejs24.x", "entry": "server.js", "source_sha256": sha256, "source_files": 1,
                "package": {"sha256": sha256, "zipped": bytes.len(), "unzipped": 10, "entries": 1},
            });
            let out = tmp.path().join(OUTPUT_FILE);
            let mut whole = zip::ZipWriter::new(std::fs::File::create(&out).unwrap());
            for (name, bytes) in [(crate::build::BUILD_FILE, serde_json::to_vec(&build).unwrap()), (crate::build::PACKAGE_FILE, bytes)] {
                whole.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                std::io::Write::write_all(&mut whole, &bytes).unwrap();
            }
            whole.finish().unwrap();
            ctx.store.upload(&build_key(&project, id, OUTPUT_FILE), &out).await.unwrap();
            let record = json!({
                "id": id, "project": project, "target": "preview", "created": now, "building_at": now, "status": "building",
                "builder": BUILDER_FUNCTION, "log": {"key_sha256": forkrail_common::hex(&Sha256::digest(b"the key"))},
            });
            ctx.store.put_bytes(&state::deployment_key(id), serde_json::to_vec(&record).unwrap(), "application/json").await.unwrap();
            let dest = Destination::read(&ctx, &project, Target::Preview, None).await.unwrap();
            let order = Order { request: BuildSource::Project(dest.request(id)), publish: PublishOptions::default(), no_cache: false, elsewhere: false };
            ctx.store.put_bytes(&build_key(&project, id, ORDER_FILE), serde_json::to_vec(&order).unwrap(), "application/json").await.unwrap();
            sha256
        };
        let run = |id: &str| Run { id: id.into(), project: project.clone(), key: "the key".into(), sent_ms: now_ms(), builder: Some(BUILDER_FUNCTION.into()), ended_ms: None };
        let outcome: Outcome = serde_json::from_value(json!({"ending": "built", "lines": 7, "bytes": 70})).unwrap();
        let versions = async || {
            let got = functions.list_versions_by_function().function_name(&function).send().await.unwrap();
            got.versions().iter().filter(|v| v.version() != Some("$LATEST")).map(|v| v.description().unwrap_or("").to_owned()).collect::<Vec<_>>()
        };
        let record = async |id: &str| deploy::record(&ctx, id).await.unwrap();
        let left = async |id: &str| ctx.store.bucket_list(&format!("builds/{project}/{id}/")).await.unwrap().len();

        // One that nobody cancels is published.
        let first = format!("{project}-aaaa1111");
        built(&first).await;
        let done = end(&ctx, &run(&first), Ok(outcome.clone()), "one").await.unwrap();
        assert!(done.starts_with("published "), "{done}");
        assert_eq!((record(&first).await.status, versions().await), (Status::Ready, vec![format!("forkrail deployment {first}")]));

        // Canceled just before it publishes: nothing is uploaded, no version is made.
        let second = format!("{project}-bbbb2222");
        let package = built(&second).await;
        let before = record(&second).await;
        cancel(&ctx, &second).await.unwrap();
        assert_eq!(publish_built(&ctx, &run(&second), &before, &outcome).await.unwrap(), Ending::Canceled);
        let rec = record(&second).await;
        assert_eq!((rec.status, rec.error.is_none(), versions().await.len()), (Status::Canceled, true, 1));
        assert!(!ctx.store.exists(&format!("packages/{project}/{package}.zip")).await.unwrap());

        // Canceled while Lambda makes its version: the version goes again.
        let third = format!("{project}-cccc3333");
        built(&third).await;
        let code = async || functions.get_function_configuration().function_name(&function).send().await.unwrap().code_sha256.unwrap();
        let was = code().await;
        let stop = async {
            while code().await == was {}
            cancel(&ctx, &third).await.unwrap();
        };
        let third_run = run(&third);
        let (done, ()) = tokio::join!(end(&ctx, &third_run, Ok(outcome.clone()), "one"), stop);
        let done = done.unwrap();
        assert!(done.starts_with("built, but canceled while it published "), "{done}");
        assert_eq!((record(&third).await.status, versions().await, left(&third).await), (Status::Canceled, vec![format!("forkrail deployment {first}")], 0));
        let routes = ctx.store.get_value::<forkrail_common::routes::Routes>(state::ROUTES_KEY).await.unwrap().unwrap();
        assert!(routes.deployments.contains_key(&first) && !routes.deployments.contains_key(&second) && !routes.deployments.contains_key(&third));
    }

    #[test]
    fn a_builds_end_is_one_requests_at_a_time() {
        let closing = Closing { by: "one".into(), until: 1_000 };
        assert!(may_claim(None, "two", 999), "nobody's");
        assert!(!may_claim(Some(&closing), "two", 999));
        // The same request run again (Lambda keeps its id), and one that died in the middle.
        assert!(may_claim(Some(&closing), "one", 999) && may_claim(Some(&closing), "two", 1_000));
    }

    #[test]
    fn a_builder_leaves_no_addresses_with_a_builds_end() {
        let url = |name: &str| format!("https://signed.example/{name}");
        let job = json!({"id": "a1b2c3d4", "project": "shop", "key": "k", "order_url": url("order"), "source_url": url("source"), "record_url": url("record"), "output_url": url("output"), "end_url": url("end"), "log_url": url("log"), "sent_ms": 5});
        let run = Run::of(&serde_json::from_value(job).unwrap(), Some(BUILDER_FUNCTION.to_owned()));
        let outcome = serde_json::from_value(json!({"ending": "built", "lines": 1, "bytes": 2})).unwrap();
        let left = serde_json::to_string(&End { run, outcome }).unwrap();
        assert!(!left.contains("signed.example"), "{left}");
        let back: End = serde_json::from_str(&left).unwrap();
        assert_eq!((back.run.id.as_str(), back.run.project.as_str(), back.run.key.as_str(), back.run.sent_ms, back.run.builder.as_deref()), ("a1b2c3d4", "shop", "k", 5, Some(BUILDER_FUNCTION)));
        assert_eq!((back.outcome.ending, back.run.ended_ms), (Ending::Built, None));
    }

    #[test]
    fn a_project_out_of_memory_once_builds_on_the_large_builder() {
        assert_eq!(builder_for(None), BUILDER_FUNCTION, "a new project");
        let mut project = state::Project::default();
        assert_eq!(builder_for(Some(&project)), BUILDER_FUNCTION);
        project.large_builds = Some(LargeBuilds { since: "2026-11-18T12:00:00Z".into(), deployment: "aaaa1111".into() });
        assert_eq!(builder_for(Some(&project)), BUILDER_LARGE_FUNCTION);
        // Kept through a round trip, and absent from a project that never needed it.
        let back: state::Project = serde_json::from_value(serde_json::to_value(&project).unwrap()).unwrap();
        assert_eq!(back.large_builds, project.large_builds);
        assert!(serde_json::to_value(state::Project::default()).unwrap().get("large_builds").is_none());
    }

    #[test]
    fn memory_advice_says_where_to_go() {
        assert!(memory_advice(false, None).contains("MemorySize") && !memory_advice(false, None).contains("too"));
        assert!(memory_advice(true, None).starts_with("it ran out on the large builder too"));
        assert!(memory_advice(false, Some("building it again on the large builder failed: no such function")).ends_with("(building it again on the large builder failed: no such function)"));
        assert!(memory_advice(false, Some(&account_limit_note(512))).ends_with("(this AWS account lets each function use only 512 MB for now, the builder too; AWS raises the limit as the account gets used, or sooner through a support case)"));
    }

    #[test]
    fn an_older_production_build_leaves_production_to_a_newer_one() {
        let summary = |id: &str, target, status| state::Summary { id: id.into(), target, created: state::now_rfc3339(), version: String::new(), status };
        // Newest first, as a project lists them.
        let mut project = state::Project {
            deployments: vec![
                summary("cccc3333", Target::Preview, Status::Ready),
                summary("bbbb2222", Target::Production, Status::Building),
                summary("aaaa1111", Target::Production, Status::Building),
                summary("00000000", Target::Production, Status::Ready),
            ],
            ..Default::default()
        };
        assert_eq!(superseded_by(&project, "aaaa1111").as_deref(), Some("bbbb2222"));
        assert_eq!(superseded_by(&project, "bbbb2222"), None, "a newer preview doesn't count");
        // The newer one failed: the older takes production after all.
        project.deployments[1].status = Status::Error;
        assert_eq!(superseded_by(&project, "aaaa1111"), None);
        assert_eq!(superseded_by(&project, "unknown0"), None);
        // The older one published first: it keeps its place in the list, so the newer one, ending
        // after it, isn't taken for the older and still gets production.
        project.deployments[1].status = Status::Building;
        crate::publish::list_published(&mut project, state::Summary { version: "4".into(), ..summary("aaaa1111", Target::Production, Status::Ready) });
        assert_eq!(superseded_by(&project, "bbbb2222"), None);
        assert_eq!(superseded_by(&project, "aaaa1111").as_deref(), Some("bbbb2222"));
    }

    #[test]
    fn outcomes_round_trip() {
        let outcome = Outcome {
            ending: Ending::Failed,
            error: Some(Failure { step: Some("Building".into()), message: "`npm run build` failed (exit status: 1)".into() }),
            lines: 42,
            bytes: 3_000,
            cut: false,
            log_kept: true,
            timings: Timings { queued_ms: 30, fetch_ms: 120, build_ms: 30_000, restore_ms: 900, ..Default::default() },
            out_of_memory: true,
            cache_used: false,
        };
        let back: Outcome = serde_json::from_value(serde_json::to_value(&outcome).unwrap()).unwrap();
        assert_eq!((back.ending, back.lines, back.error.unwrap().step.as_deref(), back.out_of_memory, back.cache_used), (Ending::Failed, 42, Some("Building"), true, false));
        assert!(serde_json::to_value(&outcome).unwrap().get("cache_used").is_none(), "said only when it's so");
        assert_eq!(back.timings.restore_ms, 900);
        assert_eq!(serde_json::to_value(Ending::Built).unwrap(), json!("built"));
        assert_eq!(serde_json::from_value::<Ending>(json!("skipped")).unwrap(), Ending::Skipped);
        // What a builder and a CLI from before the build cache send is still read.
        let older = json!({"ending": "built", "lines": 1, "bytes": 2, "timings": {"queued_ms": 1, "fetch_ms": 2, "build_ms": 3, "upload_ms": 4}});
        assert_eq!(serde_json::from_value::<Outcome>(older).unwrap().timings.keep_ms, 0);
        let job = json!({"id": "a1b2c3d4", "project": "shop", "key": "k", "order_url": "o", "source_url": "s", "record_url": "r", "output_url": "u", "log_url": "l", "sent_ms": 1});
        let older = serde_json::from_value::<Job>(job).unwrap();
        assert!(older.cache.is_none() && older.next_cache.is_none() && older.again.is_none() && older.end_url.is_none());
        // A builder from before the large builder says nothing of memory: not out of it.
        assert!(!serde_json::from_value::<Outcome>(json!({"ending": "failed", "lines": 1, "bytes": 2})).unwrap().out_of_memory);
        let order = json!({"request": {"id": "a1b2c3d4", "project": "shop", "target": "preview", "base_domain": "example.dev"}, "publish": {}});
        assert!(!serde_json::from_value::<Order>(order).unwrap().no_cache);
    }

    #[test]
    fn archive_limits_count_folders_and_all_unpacked_bytes() {
        use std::io::Write;
        let dir = TempDir::new("unzip-test").unwrap();
        let path = dir.path().join("repo.zip");
        // A streamed ZIP doesn't declare the total size up front.
        let mut zip = zip::ZipWriter::new_stream(std::fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.add_directory("repo/", options).unwrap();
        for (name, text) in [("repo/a", "abc"), ("repo/b", "de"), ("repo/empty", "")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let out = dir.path().join("out");
        assert!(unzip_limited(&path, &out, 3, 5).unwrap_err().to_string().contains("entries"));
        assert!(!out.exists());
        assert!(unzip_limited(&path, &out, 4, 4).unwrap_err().to_string().contains("unpacks"));
        assert_eq!(std::fs::read(out.join("repo/b")).unwrap(), b"d");
        unzip_limited(&path, &out, 4, 5).unwrap();
        assert_eq!(std::fs::read(out.join("repo/b")).unwrap(), b"de");
        assert!(out.join("repo/empty").is_file());
    }

    #[test]
    fn archive_with_known_excess_size_is_refused_before_writing() {
        let dir = TempDir::new("unzip-test").unwrap();
        let path = dir.path().join("repo.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        zip.start_file("repo/file", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut zip, b"ab").unwrap();
        zip.finish().unwrap();
        let out = dir.path().join("out");
        assert!(unzip_limited(&path, &out, 1, 1).unwrap_err().to_string().contains("unpacks"));
        assert!(!out.exists());
        unzip(&path, &out).unwrap();
        assert_eq!(std::fs::read(out.join("repo/file")).unwrap(), b"ab");
    }

    #[test]
    fn unzip_refuses_names_outside_the_folder() {
        let dir = TempDir::new("unzip-test").unwrap();
        let zip_path = dir.path().join("evil.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file("../outside.txt", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut zip, b"x").unwrap();
        zip.finish().unwrap();
        assert!(unzip(&zip_path, &dir.path().join("out")).unwrap_err().to_string().contains("outside"));
        assert!(!dir.path().join("outside.txt").exists());
    }
}
