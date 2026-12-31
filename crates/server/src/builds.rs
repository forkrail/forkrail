//! Builds on a server: `forkrail-builder` (`crates/builder`) as it runs on Lambda, in a locked box
//! instead, as many at once as leave the apps the server (`turns.rs`).
//!
//! - A build is what the builder's function is asked asynchronously on AWS: a job, whose addresses
//!   let it read its source and write what it made. It waits its turn in a queue that is kept, so a
//!   server that restarts goes on with it.
//! - Each gets a new box (the helper's `Kind::Build`): every tool, a disk of its own, half of the
//!   server's memory at most, and the processor's time that nothing else wants. The box asks for its
//!   job at Lambda's runtime API, which is here told by its address, and answers how it went.
//! - One that ran out of memory while others were made beside it is made once more, by itself.
//! - Its log's lines come to the same place as it writes them, and go in the log store.
//! - What a build runs that isn't on the server yet it asks for at the same place (`tools.rs`).
//! - A project can have its repository's builds made on GitHub's machines, which then ask here for
//!   the same things a box does (`github.rs`).
//! - The end goes to control as Lambda's report of it does (`forkrail_cli::remote::finished`), also
//!   when the box ended without an answer or its time ran out.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use forkrail_cli::builder::ROOT_ENV;
use forkrail_cli::deploy::Ctx;
use forkrail_cli::package::NATIVE_PYTHON_ENV;
use forkrail_cli::place;
use forkrail_cli::report::Line;
use forkrail_cli::state::{LONGEST_WAIT_S, now_ms};
use forkrail_cli::track;
use forkrail_common::boxes::{BUILD_API_PORT, BUILD_FOLDER, BUILD_SLOTS, HOST_ADDRESS, Job, Kind, Language, RUNTIME_FOR_PACKAGES, Start, TOOLS_IN_BUILD, TOOLS_PATH, ask, slot_of};
use forkrail_common::install::{BUILDER_FUNCTION, BUILDS_TOPIC};
use forkrail_common::own_cert;
use forkrail_common::random_hex;
use forkrail_logs::Logs;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::AUTHORIZATION;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tracing::{error, info, warn};

use crate::functions::control;
use crate::github::{Claim, Hold, Push, Runs, whole};
use crate::tools::Tools;
use crate::turns::{Held, SIZES_KEY, Server, Sizes, WISH_KEY, Wish, meminfo_mb};

/// The builds that wait or run, each one's job sealed: its addresses read the project's variables.
const KEPT: &str = "state/server/builds/";
/// A job's addresses work for two hours: one that waited longer than this gets new ones.
const FRESH: Duration = Duration::from_secs(60 * 60);
/// How often it's looked for whether the apps leave room for another build by now.
const ROOM: Duration = Duration::from_secs(5);
/// After a build's time, for a builder that is still saying how it went.
pub const GRACE: Duration = Duration::from_secs(10);
/// How often a build's box is looked for.
const LOOK: Duration = Duration::from_secs(1);
/// Lambda's most for an answer.
const MAX_ANSWER: usize = 6 << 20;
/// How far a deployment's log has got: its last line's number, and its size.
const SO_FAR: &str = "SELECT max(l.seq) AS seq, sum(length(l.text)) AS bytes FROM (SELECT seq, any(text) AS text FROM build_logs WHERE deployment = {id:String} GROUP BY seq) AS l";
/// The most of a log's lines at once: the sender's batches are half of it (`report.rs`).
const MAX_LINES_BODY: usize = 1 << 20;
/// The runtime API's paths, all under this.
pub const API: &str = "/2018-06-01/runtime/";
/// Where its log's lines go, as they do at the dashboard: `/api/builds/<deployment>/log`.
const LINES_PATH: &str = "/api/builds/";
/// How long after its end a deployment's log still takes lines, as at the dashboard.
const LAST_LINES_MS: u64 = 2 * 60_000;
/// Less than this and Node builds nothing.
const LEAST_MEMORY_MB: u32 = 512;
/// What a build made again says first.
const AGAIN: &str = "This server restarted while it was building: building it again";
const ALONE: &str = "It ran out of memory while other builds ran beside it: building it again, by itself";

pub struct Settings {
    pub helper: PathBuf,
    pub memory_mb: u32,
    pub server: Server,
    pub time: Duration,
    /// The server's address on the internet, or on its own network.
    pub address: Option<IpAddr>,
}

/// What a build may hold in memory at most, unless a setting says: half of the server's, so that
/// one that takes all it can leaves the apps theirs. More goes to swap.
pub fn memory_for(meminfo: &str) -> u32 {
    (meminfo_mb(meminfo, "MemTotal") / 2).max(LEAST_MEMORY_MB)
}

/// One build, as it's kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    /// The request to the builder. Later ones sort after it.
    pub id: String,
    pub sent_ms: u64,
    pub job: Value,
    /// It has a box, or had one when the server stopped.
    #[serde(default)]
    pub begun: bool,
    /// It's made once more, since the server stopped while it was made.
    #[serde(default)]
    again: bool,
    /// It's made once more, since it ran out of memory beside others.
    #[serde(default)]
    alone: bool,
    /// The push whose run at GitHub is to make it, and that run once it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<Push>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Claim>,
}

impl Build {
    pub fn deployment(&self) -> &str {
        self.job["id"].as_str().unwrap_or_default()
    }

    fn project(&self) -> &str {
        self.job["project"].as_str().unwrap_or_default()
    }
}

/// How a build's box answered: with the builder's outcome, or an error.
pub type Answer = Result<Value, Value>;
/// What's answered here.
pub type Body = UnsyncBoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;

/// A build in its box.
pub struct Running {
    id: String,
    /// Handed to it when it asks, once.
    job: Option<Bytes>,
    deadline_ms: u64,
    answer: Option<oneshot::Sender<Answer>>,
    /// Whose lines it may write, and the key it does it with.
    deployment: String,
    project: String,
    environment: &'static str,
    key: String,
    /// The run at GitHub that makes it, in place of a box.
    pub hold: Option<Hold>,
}

pub struct Inner {
    pub ctx: &'static Ctx,
    logs: Arc<Logs>,
    tools: Arc<Tools>,
    pub settings: Settings,
    waiting: Mutex<BTreeMap<String, Build>>,
    news: Notify,
    /// Those whose turn it is, by box.
    turns: Mutex<BTreeMap<u16, Held>>,
    wish: Mutex<Wish>,
    sizes: Mutex<Sizes>,
    /// Those that wait for a run at GitHub.
    pub elsewhere: Mutex<BTreeMap<String, Build>>,
    pub running: Mutex<HashMap<u16, Running>>,
    pub runs: Runs,
}

#[derive(Clone)]
pub struct Builds(pub Arc<Inner>);

impl Builds {
    /// Listen for the builds' boxes, and go on with the builds there were.
    pub async fn start(ctx: &'static Ctx, logs: Arc<Logs>, tools: Arc<Tools>, settings: Settings) -> Result<Self> {
        let address = (HOST_ADDRESS, BUILD_API_PORT);
        let listener = TcpListener::bind(address).await.with_context(|| format!("listening on {HOST_ADDRESS}:{BUILD_API_PORT}"))?;
        let (memory_mb, server) = (settings.memory_mb, settings.server);
        let wish: Wish = ctx.store.get_value(WISH_KEY).await?.unwrap_or_default();
        let sizes: Sizes = ctx.store.get_value(SIZES_KEY).await?.unwrap_or_default();
        let builds = Self(Arc::new(Inner {
            ctx,
            logs,
            tools,
            settings,
            waiting: Mutex::default(),
            news: Notify::new(),
            turns: Mutex::default(),
            wish: Mutex::new(wish),
            sizes: Mutex::new(sizes),
            elsewhere: Mutex::default(),
            running: Mutex::default(),
            runs: Runs::new(),
        }));
        // What an earlier process had in its boxes can't be told to this one.
        let left = builds.helper(&Job::List {}).await.unwrap_or_else(|e| {
            warn!(error = %e, "looking for builds' boxes from before");
            Vec::new()
        });
        for slot in left.into_iter().map(|b| b.slot).filter(|slot| BUILD_SLOTS.contains(slot)) {
            if let Err(e) = builds.helper(&Job::Stop { slot }).await {
                warn!(slot, error = %e, "ending a build's box from before");
            }
        }
        for key in ctx.store.bucket_list(KEPT).await? {
            match ctx.store.get_value::<Build>(&key).await {
                Ok(Some(build)) => match build.claim.clone() {
                    Some(claim) => builds.follow(build, claim).await,
                    None if build.push.is_some() => builds.wait_for_run(build),
                    None => drop(builds.0.waiting.lock().unwrap().insert(build.id.clone(), build)),
                },
                Ok(None) => {}
                Err(e) => error!(key, error = %format!("{e:#}"), "a build that can't be read is left out"),
            }
        }
        info!(memory_mb, at_once = wish.at_once.unwrap_or_else(|| server.most()), waiting = builds.0.waiting.lock().unwrap().len(), "builds run in boxes on this server");
        tokio::spawn(builds.clone().serve(listener));
        tokio::spawn(builds.clone().line());
        Ok(builds)
    }

    pub async fn helper(&self, job: &Job) -> Result<Vec<forkrail_common::boxes::Running>, String> {
        ask(&self.0.settings.helper, job).await.map(|a| a.boxes)
    }

    /// A build is to be made: kept, then it waits its turn.
    pub async fn add(&self, job: Bytes) -> Result<(), String> {
        let job: Value = serde_json::from_slice(&job).map_err(|e| format!("the job isn't JSON: {e}"))?;
        let sent_ms = now_ms();
        let push = self.for_github(&job).await;
        let build = Build { id: format!("{sent_ms:013}-{}", random_hex(8)), sent_ms, job, begun: false, again: false, alone: false, push, claim: None };
        self.keep(&build).await.map_err(|e| format!("{e:#}"))?;
        if build.push.is_some() {
            self.waits(&build, true).await;
            self.wait_for_run(build);
        } else {
            self.queue(build).await;
        }
        Ok(())
    }

    /// Have `build` wait for its turn in a box here.
    pub async fn queue(&self, build: Build) {
        if !self.0.waiting.lock().unwrap().is_empty() || !self.room_for(&build) {
            self.waits(&build, true).await;
        }
        self.0.waiting.lock().unwrap().insert(build.id.clone(), build);
        self.0.news.notify_one();
    }

    /// Say on `build`'s deployment that it waits for others, or that its turn has come. Whether it
    /// still has to be built: not when it was canceled, or its project deleted, while it waited.
    pub async fn waits(&self, build: &Build, waiting: bool) -> bool {
        match track::set_waiting(self.0.ctx, build.deployment(), waiting).await {
            Ok(wanted) => wanted,
            Err(e) => {
                warn!(build = build.deployment(), error = %format!("{e:#}"), "saying whether a build waits");
                true
            }
        }
    }

    pub async fn keep(&self, build: &Build) -> Result<()> {
        let ctx = self.0.ctx;
        let key = ctx.env_key(&ctx.install.home_region).await?;
        ctx.store.put_sealed(&format!("{KEPT}{}.json", build.id), serde_json::to_vec(build)?.into(), "application/json", &key).await
    }

    /// Whether `build` could begin now.
    fn room_for(&self, build: &Build) -> bool {
        let running: Vec<Held> = self.0.turns.lock().unwrap().values().cloned().collect();
        if build.alone && !running.is_empty() {
            return false;
        }
        let needs = self.0.sizes.lock().unwrap().of(build.project()).min(self.0.settings.memory_mb);
        let free = std::fs::read_to_string("/proc/meminfo").map_or(0, |m| meminfo_mb(&m, "MemAvailable"));
        self.0.settings.server.takes(*self.0.wish.lock().unwrap(), &running, needs, free)
    }

    /// Give the builds that wait their turn, the oldest first, as long as there's room for them.
    async fn line(self) {
        loop {
            let first = self.0.waiting.lock().unwrap().first_key_value().map(|(_, b)| b.clone());
            let Some(first) = first else {
                self.0.news.notified().await;
                continue;
            };
            if !self.room_for(&first) {
                // One ends, or the apps hold less.
                let _ = tokio::time::timeout(ROOM, self.0.news.notified()).await;
                continue;
            }
            self.0.waiting.lock().unwrap().remove(&first.id);
            let slot = {
                let mut turns = self.0.turns.lock().unwrap();
                let slot = BUILD_SLOTS.into_iter().find(|slot| !turns.contains_key(slot)).expect("fewer builds than boxes");
                let needs_mb = self.0.sizes.lock().unwrap().of(first.project()).min(self.0.settings.memory_mb);
                turns.values_mut().for_each(|t| t.beside = true);
                let turn = Held { deployment: first.deployment().to_owned(), project: first.project().to_owned(), needs_mb, alone: first.alone, beside: !turns.is_empty(), ..Held::default() };
                turns.insert(slot, turn);
                slot
            };
            let builds = self.clone();
            tokio::spawn(async move {
                let again = builds.turn(slot, first).await;
                builds.0.turns.lock().unwrap().remove(&slot);
                if let Some(build) = again {
                    builds.queue(build).await;
                }
                builds.0.news.notify_one();
            });
        }
    }

    /// Make `build` in box `slot`. The build once more, if it's to be made again.
    async fn turn(&self, slot: u16, mut build: Build) -> Option<Build> {
        let name = build.deployment().to_owned();
        // One that was in its box when the server stopped (an upgrade, a reboot) is made once
        // more, its log going on where it was.
        let again = build.begun && !build.again;
        if again {
            build.again = true;
            build.job["again"] = AGAIN.into();
        }
        if build.begun && !again {
            let why = failed("Forkrail.Restarted", "the server restarted twice while it was building; deploy again");
            self.over(&build, "RetriesExhausted", Err(why)).await;
            return None;
        }
        if !self.waits(&build, false).await {
            self.canceled(&build).await;
            return None;
        }
        let waited_ms = now_ms().saturating_sub(build.sent_ms);
        if waited_ms > LONGEST_WAIT_S * 1000 {
            self.over(&build, "EventAgeExceeded", Err(failed("Forkrail.Waited", "no builder was free"))).await;
            return None;
        }
        if waited_ms > FRESH.as_millis() as u64 {
            match forkrail_cli::remote::with_new_addresses(self.0.ctx, &build.job).await {
                Ok(job) => build.job = job,
                Err(e) => warn!(build = %name, error = %format!("{e:#}"), "new addresses for a build that waited long"),
            }
        }
        build.begun = true;
        if let Err(e) = self.keep(&build).await {
            warn!(build = %name, error = %format!("{e:#}"), "writing down that a build began");
        }
        let answer = self.make(slot, &name, &build).await;
        let turn = self.0.turns.lock().unwrap().get(&slot).cloned().unwrap_or_default();
        self.note(&turn).await;
        // Others took memory that it would have had by itself.
        if turn.ran_out && turn.beside && !build.alone && has_failed(&answer) {
            info!(build = %name, held_mb = turn.holds_mb, "it ran out of memory beside others: once more, by itself");
            match forkrail_cli::remote::once_more(self.0.ctx, &build.job).await {
                Ok(job) => {
                    build.job = job;
                    build.job["again"] = ALONE.into();
                    (build.alone, build.begun) = (true, false);
                    if let Err(e) = self.keep(&build).await {
                        warn!(build = %name, error = %format!("{e:#}"), "writing down that a build is made again");
                    }
                    return Some(build);
                }
                Err(e) => warn!(build = %name, error = %format!("{e:#}"), "making a build again"),
            }
        }
        self.over(&build, if answer.is_ok() { "Success" } else { "RetriesExhausted" }, answer).await;
        None
    }

    /// Remember what a build held, for its project's next ones.
    async fn note(&self, turn: &Held) {
        if turn.holds_mb == 0 {
            return;
        }
        let sizes = {
            let mut sizes = self.0.sizes.lock().unwrap();
            sizes.note(&turn.project, turn.holds_mb);
            sizes.clone()
        };
        if let Err(e) = self.0.ctx.store.put_bytes(SIZES_KEY, json!(sizes).to_string().into(), "application/json").await {
            warn!(error = %format!("{e:#}"), "writing down what a build held");
        }
    }

    /// What the dashboard and `forkrail server builds` ask (`functions.rs`).
    pub async fn say(&self, request: &Value) -> Result<Value> {
        if request["op"] == "builds_at_once" {
            let at_once = match &request["at_once"] {
                Value::Null => None,
                n => Some(n.as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| (1..=BUILD_SLOTS.len() as u16).contains(n)).with_context(|| format!("builds at once are a number from 1 to {}", BUILD_SLOTS.len()))?),
            };
            let wish = Wish { at_once };
            self.0.ctx.store.put_bytes(WISH_KEY, json!(wish).to_string().into(), "application/json").await?;
            *self.0.wish.lock().unwrap() = wish;
            self.0.news.notify_one();
        }
        let server = self.0.settings.server;
        let running: Vec<Value> = self.0.turns.lock().unwrap().values().map(|t| json!({"deployment": t.deployment, "project": t.project})).collect();
        let at_once = self.0.wish.lock().unwrap().at_once;
        Ok(json!({
            "at_once": at_once, "most": server.most(), "processors": server.processors, "memory_gb": server.memory_gb(), "build_memory_mb": self.0.settings.memory_mb,
            "running": running, "waiting": self.0.waiting.lock().unwrap().len(),
        }))
    }

    /// `build` was canceled before it began.
    pub async fn canceled(&self, build: &Build) {
        self.over(build, "RetriesExhausted", Err(failed("Forkrail.Canceled", "it was canceled while it waited"))).await;
    }

    /// `build` has ended: control hears how, and it's off the list.
    pub async fn over(&self, build: &Build, condition: &str, answer: Answer) {
        self.ended(build, condition, answer).await;
        if let Err(e) = self.0.ctx.store.delete(&format!("{KEPT}{}.json", build.id)).await {
            warn!(build = build.deployment(), error = %format!("{e:#}"), "taking a build that ended off the list");
        }
    }

    /// `build` as something is to make it, which tells `answer` how it went.
    pub async fn running(&self, build: &Build, answer: oneshot::Sender<Answer>) -> Running {
        let text = |name: &str| build.job[name].as_str().unwrap_or_default().to_owned();
        let deployment = build.deployment().to_owned();
        let environment = forkrail_cli::deploy::record(self.0.ctx, &deployment).await.map_or("", |r| r.target.as_str());
        let mut job = build.job.clone();
        job["log_endpoint"] = format!("http://{HOST_ADDRESS}:{BUILD_API_PORT}{LINES_PATH}{deployment}/log").into();
        Running {
            id: build.id.clone(),
            job: Some(Bytes::from(job.to_string())),
            deadline_ms: now_ms() + self.0.settings.time.as_millis() as u64,
            answer: Some(answer),
            deployment,
            environment,
            project: text("project"),
            key: text("key"),
            hold: None,
        }
    }

    /// The certificate that only the server's own word stands behind, while there's no other for its
    /// address: the router keeps both here (its `certs.rs`).
    async fn own_word(&self) -> Option<String> {
        let kept = format!("state/certs/{}", self.0.settings.address?);
        let store = &self.0.ctx.store;
        let real = store.exists(&format!("{kept}/cert.pem")).await.unwrap_or(true);
        let own = if real { None } else { store.get_bytes(&format!("{kept}/stand-in/cert.pem")).await.ok()? };
        String::from_utf8(own?).ok()
    }

    /// Make `build` in a new box, and how that went.
    async fn make(&self, slot: u16, name: &str, build: &Build) -> Answer {
        let time = self.0.settings.time;
        let (tell, mut told) = oneshot::channel();
        let running = self.running(build, tell).await;
        self.0.running.lock().unwrap().insert(slot, running);
        let started = std::time::Instant::now();
        info!(build = %name, slot, "building");
        let mut env = variables(self.0.settings.memory_mb);
        env.extend(self.own_word().await.map(|cert| (own_cert::ENV.to_owned(), cert)));
        let start = Start { slot, kind: Kind::Build, id: name.to_owned(), layers: None, language: Language::None, memory_mb: self.0.settings.memory_mb, env, disk: None, weight: None };
        let made = self.helper(&Job::Start(start)).await;
        let answer = match made {
            Err(e) => Err(failed("Forkrail.NoBox", &format!("no box to build in: {e}"))),
            Ok(_) => tokio::select! {
                Ok(answer) = &mut told => answer,
                () = self.gone(slot) => match told.try_recv() {
                    // It answered, and ended before that was seen.
                    Ok(answer) => answer,
                    Err(_) => Err(failed("Runtime.ExitError", "the build's box ended: it may have run out of memory")),
                },
                () = tokio::time::sleep(time + GRACE) => Err(timed_out(time)),
            },
        };
        self.0.running.lock().unwrap().remove(&slot);
        // Until it's gone nothing else may have the number.
        while let Err(e) = self.helper(&Job::Stop { slot }).await {
            error!(build = %name, slot, error = %e, "removing a build's box");
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        info!(build = %name, slot, ok = answer.is_ok(), seconds = started.elapsed().as_secs(), "build ended");
        answer
    }

    /// Returns once box `slot` isn't there any more. Sees what it holds meanwhile.
    async fn gone(&self, slot: u16) {
        loop {
            tokio::time::sleep(LOOK).await;
            match self.helper(&Job::List {}).await {
                Ok(boxes) => {
                    let Some(own) = boxes.iter().find(|b| b.slot == slot) else { return };
                    if let Some(turn) = self.0.turns.lock().unwrap().get_mut(&slot) {
                        turn.holds_mb = turn.holds_mb.max(u32::try_from(own.own_kb / 1024).unwrap_or(u32::MAX));
                        turn.ran_out |= own.ran_out;
                    }
                }
                Err(e) => warn!(slot, error = %e, "looking for a build's box"),
            }
        }
    }

    /// Tell control how a build ended, in the words of Lambda's report to the builds topic.
    async fn ended(&self, build: &Build, condition: &str, answer: Answer) {
        let ctx = self.0.ctx;
        let install = &ctx.install;
        let failed = answer.is_err();
        let mut notice = json!({
            "requestContext": {"functionArn": format!("arn:aws:lambda:{}:{}:function:{BUILDER_FUNCTION}:$LATEST", install.home_region, install.account), "condition": condition},
            "requestPayload": build.job,
            "responsePayload": answer.unwrap_or_else(|e| e),
        });
        if failed {
            notice["responseContext"] = json!({"functionError": "Unhandled"});
        }
        let record = json!({"Sns": {"TopicArn": format!("arn:aws:sns:{}:{}:{BUILDS_TOPIC}", install.home_region, install.account), "Message": notice.to_string()}});
        // What it couldn't do, the next look at the build does (`buildcheck`).
        if let Err(e) = control(ctx, json!({"Records": [record]}), build.id.clone()).await {
            error!(build = %build.id, error = %e, "control stopped over a build's end");
        }
    }

    /// A build's tool `name`: whether it has to be fetched, and what it is then (`GET`), or its
    /// answer once it's there (`POST`).
    async fn tool(&self, slot: u16, method: &Method, name: &str) -> Response<Body> {
        // A box whose build has ended has nothing to ask for.
        if !self.0.running.lock().unwrap().contains_key(&slot) {
            return status(StatusCode::GONE);
        }
        match *method {
            Method::GET => match self.0.tools.missing(name) {
                Some((shows, mb)) => said(StatusCode::OK, format!("{shows} ({mb} MB)")),
                None => status(StatusCode::NO_CONTENT),
            },
            Method::POST => match self.0.tools.need(name).await {
                Ok(()) => status(StatusCode::NO_CONTENT),
                Err(why) => said(StatusCode::SERVICE_UNAVAILABLE, why),
            },
            _ => status(StatusCode::METHOD_NOT_ALLOWED),
        }
    }

    /// Lines of deployment `id`'s log, from the box that builds it, or how far the log has got
    /// (`GET`): what the dashboard answers on AWS (its builds.ts).
    async fn lines(&self, slot: u16, id: &str, request: Request<Incoming>) -> Response<Body> {
        let bearer = bearer(&request);
        let (project, environment) = match self.0.running.lock().unwrap().get(&slot) {
            Some(r) if r.deployment == id && !r.key.is_empty() && bearer == Some(&r.key) => (r.project.clone(), r.environment),
            Some(_) => return said(StatusCode::UNAUTHORIZED, "this box doesn't build that deployment".into()),
            None => return said(StatusCode::CONFLICT, "the deployment has ended".into()),
        };
        self.log_of(id, &project, environment, request).await
    }

    /// The same from this server's own programs, which publish what a build made: deployment `id`'s
    /// key is checked against its record, as at the dashboard.
    pub async fn own_lines(&self, id: &str, request: Request<Incoming>) -> Response<Body> {
        let Ok(record) = forkrail_cli::deploy::record(self.0.ctx, id).await else { return said(StatusCode::UNAUTHORIZED, "no such deployment".into()) };
        let key = bearer(&request).map(|key| forkrail_common::hex(ring::digest::digest(&ring::digest::SHA256, key.as_bytes()).as_ref()));
        if key.is_none() || key != record.log.as_ref().map(|l| l.key_sha256.clone()) {
            return said(StatusCode::UNAUTHORIZED, "wrong key".into());
        }
        let ended = record.ended_at.as_deref().and_then(forkrail_cli::state::parse_rfc3339_ms);
        if !record.status_now().in_progress() && ended.is_none_or(|at| now_ms().saturating_sub(at) > LAST_LINES_MS) {
            return said(StatusCode::CONFLICT, "the deployment has ended".into());
        }
        self.log_of(id, &record.project, record.target.as_str(), request).await
    }

    async fn log_of(&self, id: &str, project: &str, environment: &str, request: Request<Incoming>) -> Response<Body> {
        #[derive(Deserialize)]
        struct Batch {
            lines: Vec<Line>,
        }
        if request.method() == Method::GET {
            let (logs, asked) = (self.0.logs.clone(), HashMap::from([("param_id".to_owned(), id.to_owned())]));
            return match tokio::task::spawn_blocking(move || logs.ask(SO_FAR, None, &asked)).await {
                Ok(Ok((row, _))) => {
                    let row = String::from_utf8_lossy(&row);
                    let mut numbers = row.split_whitespace().map(|n| n.parse::<u64>().unwrap_or(0));
                    let (seq, bytes) = (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0));
                    said(StatusCode::OK, json!({"seq": seq, "bytes": bytes}).to_string())
                }
                Ok(Err(e)) => said(StatusCode::SERVICE_UNAVAILABLE, e),
                Err(e) => said(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
        }
        let Ok(body) = Limited::new(request.into_body(), MAX_LINES_BODY).collect().await else { return status(StatusCode::PAYLOAD_TOO_LARGE) };
        let lines = match serde_json::from_slice::<Batch>(&body.to_bytes()) {
            Ok(batch) => batch.lines,
            Err(e) => return said(StatusCode::BAD_REQUEST, e.to_string()),
        };
        let row = |l: &Line| json!({"deployment": id, "project": project, "seq": l.seq, "time": l.t as f64 / 1000.0, "stream": l.stream, "text": l.text, "environment": environment}).to_string() + "\n";
        let (logs, rows) = (self.0.logs.clone(), lines.iter().map(row).collect::<String>());
        match tokio::task::spawn_blocking(move || logs.insert("build_logs", rows.as_bytes())).await {
            Ok(Ok(_)) => status(StatusCode::OK),
            Ok(Err(e)) => said(StatusCode::SERVICE_UNAVAILABLE, e),
            Err(e) => said(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }

    async fn serve(self, listener: TcpListener) {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    warn!(error = %e, "accepting a build's connection");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            // Who asks is told by the address, which a box can't change (the helper's rules): a
            // box, or the router for a run at GitHub.
            let slot = match peer.ip() {
                IpAddr::V4(ip) if ip == HOST_ADDRESS => None,
                IpAddr::V4(ip) => match slot_of(ip).filter(|slot| BUILD_SLOTS.contains(slot)) {
                    Some(slot) => Some(slot),
                    None => continue,
                },
                IpAddr::V6(_) => continue,
            };
            let builds = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let builds = builds.clone();
                    async move {
                        Ok::<_, Infallible>(match slot {
                            Some(slot) => builds.answer(slot, request).await,
                            None => builds.own(request).await,
                        })
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new().timer(hyper_util::rt::TokioTimer::new()).serve_connection(TokioIo::new(stream), service).await;
            });
        }
    }

    /// What the server itself asks for, or a run at GitHub through the router.
    async fn own(&self, request: Request<Incoming>) -> Response<Body> {
        match log_asked(request.uri().path()).map(str::to_owned) {
            Some(id) => self.own_lines(&id, request).await,
            None => self.from_github(request).await,
        }
    }

    pub async fn answer(&self, slot: u16, request: Request<Incoming>) -> Response<Body> {
        if let Some(name) = request.uri().path().strip_prefix(TOOLS_PATH) {
            return self.tool(slot, request.method(), name).await;
        }
        if let Some(id) = log_asked(request.uri().path()).map(str::to_owned) {
            return self.lines(slot, &id, request).await;
        }
        let path = request.uri().path().strip_prefix(API).unwrap_or_default().to_owned();
        if request.method() == Method::GET && path == "invocation/next" {
            let next = self.0.running.lock().unwrap().get_mut(&slot).and_then(|r| Some((r.job.take()?, r.id.clone(), r.deadline_ms)));
            let Some((job, id, deadline)) = next else {
                // Its one build is done: nothing comes until its box ends.
                std::future::pending::<()>().await;
                unreachable!()
            };
            let mut response = Response::new(whole(job));
            for (name, value) in [("lambda-runtime-aws-request-id", id), ("lambda-runtime-deadline-ms", deadline.to_string()), ("lambda-runtime-invoked-function-arn", format!("arn:aws:lambda:local:0:function:{BUILDER_FUNCTION}"))] {
                response.headers_mut().insert(name, value.parse().expect("letters and digits"));
            }
            return response;
        }
        if request.method() != Method::POST {
            return status(StatusCode::NOT_FOUND);
        }
        let id = path.strip_prefix("invocation/").and_then(|p| p.split_once('/'));
        let Ok(body) = Limited::new(request.into_body(), MAX_ANSWER).collect().await else { return status(StatusCode::PAYLOAD_TOO_LARGE) };
        let body = serde_json::from_slice::<Value>(&body.to_bytes()).unwrap_or_default();
        let mut running = self.0.running.lock().unwrap();
        let Some(running) = running.get_mut(&slot) else { return status(StatusCode::GONE) };
        let answer = match id {
            Some((id, "response")) if id == running.id => Ok(body),
            Some((id, "error")) if id == running.id => Err(body),
            None if path == "init/error" => Err(body),
            _ => return status(StatusCode::NOT_FOUND),
        };
        if let Some(tell) = running.answer.take() {
            let _ = tell.send(answer);
        }
        status(StatusCode::ACCEPTED)
    }
}

/// The deployment whose log a path is for: `/api/builds/<deployment>/log`.
fn log_asked(path: &str) -> Option<&str> {
    path.strip_prefix(LINES_PATH)?.strip_suffix("/log")
}

/// The key that a request for a log brings.
fn bearer<T>(request: &Request<T>) -> Option<&str> {
    request.headers().get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

pub fn said(status: StatusCode, text: String) -> Response<Body> {
    let mut response = Response::new(whole(text));
    *response.status_mut() = status;
    response
}

pub fn status(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(whole(Bytes::new()));
    *response.status_mut() = status;
    response
}

/// Whether a build came to nothing, and nobody had asked for that.
fn has_failed(answer: &Answer) -> bool {
    answer.as_ref().map_or(true, |outcome| outcome["ending"] == "failed")
}

/// Why a build ended without the builder's word, as Lambda says it.
pub fn failed(kind: &str, message: &str) -> Value {
    json!({"errorType": kind, "errorMessage": message})
}

/// As a build that took longer than `time` ends.
pub fn timed_out(time: Duration) -> Value {
    failed("Sandbox.Timedout", &format!("Task timed out after {} minutes", time.as_secs() / 60))
}

/// The builder's variables: Lambda's own, and what its image sets (deploy/aws/builder.sh).
pub fn variables(memory_mb: u32) -> BTreeMap<String, String> {
    [
        ("LANG", "en_US.UTF-8".to_owned()),
        ("TZ", ":UTC".to_owned()),
        // The base's own first, then the scripts that fetch the others and start them.
        ("PATH", "/var/lang/bin:/usr/local/bin:/usr/bin/:/bin:/opt/bin:/opt/forkrail/bin:/opt/fetched/bin".to_owned()),
        ("LD_LIBRARY_PATH", format!("/var/lang/lib:/lib64:/usr/lib64:{TOOLS_IN_BUILD}/python3.12/lib:{TOOLS_IN_BUILD}/python3.14/lib")),
        ("AWS_LAMBDA_RUNTIME_API", format!("{HOST_ADDRESS}:{BUILD_API_PORT}")),
        ("AWS_LAMBDA_FUNCTION_NAME", BUILDER_FUNCTION.to_owned()),
        ("AWS_LAMBDA_FUNCTION_VERSION", "$LATEST".to_owned()),
        ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE", memory_mb.to_string()),
        ("AWS_LAMBDA_LOG_GROUP_NAME", "none".to_owned()),
        ("AWS_LAMBDA_LOG_STREAM_NAME", "none".to_owned()),
        (place::SERVER_ENV, "1".to_owned()),
        (ROOT_ENV, BUILD_FOLDER.to_owned()),
        (NATIVE_PYTHON_ENV, "1".to_owned()),
        ("FORKRAIL_PYTHON", "/var/lang/bin/python3.13".to_owned()),
        ("FORKRAIL_BOOTSTRAP", RUNTIME_FOR_PACKAGES.to_owned()),
        ("FORKRAIL_NODE_22", "/opt/fetched/node22".to_owned()),
        ("FORKRAIL_RUST_CC", "/opt/fetched/cc".to_owned()),
        ("FORKRAIL_NODE_CC", "/opt/fetched/cc".to_owned()),
        ("FORKRAIL_GIT", "/opt/git/bin".to_owned()),
    ]
    .map(|(name, value)| (name.to_owned(), value))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_gets_half_of_the_server() {
        assert_eq!(memory_for("MemTotal:        3911876 kB\nMemFree: 1 kB\n"), 1910);
        assert_eq!(memory_for("MemTotal:         900000 kB\n"), 512);
        assert_eq!(memory_for(""), 512);
    }

    #[test]
    fn older_builds_come_first() {
        let id = |ms: u64| format!("{ms:013}-{}", random_hex(8));
        assert!(id(999_999_999_999) < id(1_798_363_000_000) && id(1_798_363_000_000) < id(1_798_363_000_001));
    }
}
