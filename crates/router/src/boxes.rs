//! Apps in locked boxes on this server, instead of on Lambda (`FORKRAIL_BOXES=1`).
//!
//! It is Lambda in small, so that everything above it stays as it is: the pools start workers, the
//! runtime in a box asks for its invocations at Lambda's runtime API, serves one worker's life per
//! invocation, and is frozen in between. A package therefore runs here as it runs there.
//!
//! - A box is made, frozen, thawed and ended by the helper (`forkrail_common::boxes`), which alone
//!   has the rights to. This process has none.
//! - The runtime API listens on the boxes' own network. Who asks is told by the address, which a
//!   box can't change (the helper's rules drop anything else), so a box only ever gets its own
//!   deployment's invocations.
//! - Between invocations a box is frozen, still in memory: it costs no processor and wakes in
//!   about a millisecond. After `sleep_after`, or at once when the server runs short, its memory
//!   goes to swap. After `stop_after` it ends, or sooner when swap fills up: a server with neither
//!   memory nor swap left does nothing but read its programs from the disk again and again, and
//!   can't even be signed in to.
//! - A program that always runs (`daemons.rs`) has a box of its own: its one invocation is its life,
//!   and the box goes with it.
//! - What a box is made from is its function version's configuration, as Lambda has it: the store
//!   on this server (`crates/local`) answers for Lambda, and has unpacked the version's code. A
//!   deployment without a function is made from its entry in the routing table (the proof's).

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use forkrail_common::boxes::{APP_SLOTS, Answer, BUILD_SLOTS, DAEMON_SLOTS, DISK_ENV, DISK_FOLDER, Disk, HOST_ADDRESS, Job, Kind, Language, OWN_SLOTS, RUNTIME_API_PORT, Start, ask, code_folder, layers_folder, slot_of};
use forkrail_common::daemons::{Daemon, RUN_ENV};
use forkrail_common::{START_SECS_ENV, random_hex};
use forkrail_common::routes::{DEFAULT_MEMORY_MB, Deployment};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::net::TcpListener;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tracing::{debug, info, warn};

use crate::BoxError;
use crate::spawner::InvokeFailure;

/// The runtime API's paths, all under this.
const API: &str = "/2018-06-01/runtime/";
/// What a worker's report, or an app's last words, may come to.
const MAX_REPORT: usize = 1 << 20;
/// Told to the runtime as the invocation's end: a box has none. The router retires a worker.
const NO_DEADLINE: Duration = Duration::from_secs(365 * 24 * 3600);
/// How often the server's memory is looked at.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// Boxes moved to swap at one look when memory is short, and boxes ended when swap is.
const AT_ONCE: usize = 4;
/// Swap is short with less than this share of it free, in percent. It must never be full: a kernel
/// without free swap leaves alone even the memory whose content is there already (`SwapCached`, often
/// a third of all), and starts to read its programs from the disk again instead.
const SWAP_SHORT_PCT: u64 = 25;
/// With less free than this, that memory can't be had.
const SWAP_FULL_PCT: u64 = 5;
/// Asleep, a box still takes some of the kernel's own memory, which can't go to swap: one unused
/// for this long ends when memory is short and there's nothing left to move.
const SHORT_STOP_AFTER: Duration = Duration::from_secs(600);
/// The apps do nothing but wait for memory: what they need at once doesn't fit, and none of them is
/// idle. Above this share of the last 10 s, in percent, the largest is stopped, so that the others
/// run again; and the next one no sooner than those 10 s say something new.
const STALLED_PCT: f64 = 50.0;
const STALLED_EVERY: Duration = Duration::from_secs(15);
/// How often a copy's processor time is looked at: its share is of the time since.
const CPU_EVERY: Duration = Duration::from_millis(500);
/// How often what each deployment used is written down.
const USED_EVERY: Duration = Duration::from_secs(60);
/// How long the helper may take to be there at the start.
const HELPER_WAIT: Duration = Duration::from_secs(20);
/// The role of the dashboard's project (deploy/install/web.yaml).
const DASHBOARD_ROLE: &str = "forkrail-dashboard";

/// How long an app has until it listens: the runtime's own 9 s are for Lambda, which stops a start
/// at 10 s and shares its processors with no one.
pub const START_SECS: u64 = 45;
/// Apps start in turn, two at a time or as many as the server has processors: more of them would
/// only take those from each other, every start slower and all their memory in use at once. This is
/// how long one keeps its turn at most, since an app that waits for something takes no processor.
const TURN: Duration = Duration::from_secs(10);
/// The longest one waits for its turn. Then it starts anyway.
pub const LINE: Duration = Duration::from_secs(60);
/// How long a daemon of an earlier router's may take to end: its own grace, an hour at most, which
/// its runtime sees to.
const LEAVING: Duration = Duration::from_secs(3700);

pub struct Settings {
    pub helper: PathBuf,
    pub sleep_after: Duration,
    pub stop_after: Duration,
    /// Memory is short when less than this share of it is available, in percent.
    pub short_pct: u64,
    /// What the dashboard's boxes get beside their own variables: its key to the store.
    pub dashboard: BTreeMap<String, String>,
}

/// Whose box it is, and what it's made from.
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub project: String,
    pub deployment: String,
    pub from: From,
    /// The one of its daemons that it's for, not for the app.
    pub daemon: Option<Daemon>,
    /// Its project's, for files that stay.
    pub disk: Option<Disk>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum From {
    /// A function and its version, looked up when a box is made: its variables are secrets, and
    /// stay where they're kept until then.
    Version { function: String, version: String },
    Given(Made),
}

/// What a box is made from.
#[derive(Debug, Clone, PartialEq)]
pub struct Made {
    /// The folder of its package, and of its layers.
    pub code: String,
    pub layers: Option<String>,
    pub runtime: String,
    pub memory_mb: u32,
    pub env: BTreeMap<String, String>,
    /// It's the dashboard, by the role its project has: its boxes reach the store.
    pub dashboard: bool,
}

impl Spec {
    pub fn of(id: &str, deployment: &Deployment) -> Self {
        let from = if deployment.function.is_empty() {
            let mut env = deployment.env.clone();
            if let Some(entry) = &deployment.entry {
                env.entry("FORKRAIL_APP_ENTRY".to_owned()).or_insert_with(|| entry.clone());
            }
            From::Given(Made {
                code: id.to_owned(),
                layers: None,
                runtime: deployment.runtime.clone().unwrap_or_default(),
                memory_mb: if deployment.memory_mb == 0 { DEFAULT_MEMORY_MB } else { deployment.memory_mb },
                env,
                dashboard: false,
            })
        } else {
            From::Version { function: deployment.function.clone(), version: deployment.qualifier.clone() }
        };
        Self { project: deployment.project.clone(), deployment: id.to_owned(), from, daemon: None, disk: deployment.disk() }
    }

    /// The boxes of `daemon`, one of deployment `id`'s, made from that version of its function.
    pub fn of_daemon(id: &str, project: &str, function: &str, version: &str, daemon: &Daemon, disk: Option<Disk>) -> Self {
        let from = From::Version { function: function.to_owned(), version: version.to_owned() };
        Self { project: project.to_owned(), deployment: id.to_owned(), from, daemon: Some(daemon.clone()), disk }
    }
}

impl Made {
    /// What a function version's configuration says.
    fn of(config: &aws_sdk_lambda::operation::get_function_configuration::GetFunctionConfigurationOutput) -> Self {
        let env = config.environment().and_then(|e| e.variables()).into_iter().flatten();
        Self {
            code: code_folder(config.code_sha256().unwrap_or_default()),
            layers: layers_folder(config.layers().iter().filter_map(|l| l.arn())),
            runtime: config.runtime().map(|r| r.as_str().to_owned()).unwrap_or_default(),
            memory_mb: config.memory_size().and_then(|mb| mb.try_into().ok()).unwrap_or(DEFAULT_MEMORY_MB),
            env: env.map(|(k, v)| (k.clone(), v.clone())).collect(),
            dashboard: config.role().is_some_and(|r| r.rsplit('/').next() == Some(DASHBOARD_ROLE)),
        }
    }

    /// The box's variables: what Lambda sets for a function, over the project's own where a
    /// project may not choose.
    fn variables(&self, function: &str, version: &str) -> BTreeMap<String, String> {
        let mut env = BTreeMap::from(
            [
                ("LANG", "en_US.UTF-8"),
                ("TZ", ":UTC"),
                ("HOME", "/tmp"),
                ("PATH", "/var/lang/bin:/usr/local/bin:/usr/bin/:/bin:/opt/bin"),
                ("LD_LIBRARY_PATH", "/var/lang/lib:/lib64:/usr/lib64:/var/task:/var/task/lib:/opt/lib"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
        );
        env.extend(self.env.clone());
        for (name, value) in [
            ("AWS_LAMBDA_RUNTIME_API", format!("{HOST_ADDRESS}:{RUNTIME_API_PORT}")),
            ("AWS_LAMBDA_FUNCTION_NAME", function.to_owned()),
            ("AWS_LAMBDA_FUNCTION_VERSION", version.to_owned()),
            ("AWS_LAMBDA_FUNCTION_MEMORY_SIZE", self.memory_mb.to_string()),
            (START_SECS_ENV, START_SECS.to_string()),
        ] {
            env.insert(name.to_owned(), value);
        }
        env
    }
}

/// systemd's own `CPUWeight`.
const ORDINARY: u32 = 100;

type Outcome = Result<String, InvokeFailure>;

/// A box that can be made.
struct Ready {
    slots: std::ops::RangeInclusive<u16>,
    job: Start,
}

struct Invocation {
    id: String,
    payload: String,
    answer: oneshot::Sender<Outcome>,
}

struct Boxed {
    /// Tells it from an earlier box of the same slot.
    number: u64,
    spec: Arc<Spec>,
    memory_mb: u32,
    /// Its processor time that's been counted, in microseconds, and until when it was awake.
    counted: (u64, Option<Instant>),
    /// Handed to it when it next asks.
    next: Option<Invocation>,
    /// Wakes its waiting ask.
    asked: Arc<Notify>,
    /// The invocation it's in.
    running: Option<(String, oneshot::Sender<Outcome>)>,
    /// What its runtime said as it failed to start.
    last_words: Option<String>,
    /// It has asked and there was nothing: from then on it may be frozen.
    idle_since: Option<Instant>,
    /// Its memory is in swap.
    out: bool,
    /// It's being removed, so nothing new is given to it.
    ending: bool,
    /// Its turn to start (`TURN`), until its app is up.
    turn: Option<OwnedSemaphorePermit>,
    /// Held over what the helper does to it, and whether it's frozen.
    frozen: Arc<tokio::sync::Mutex<bool>>,
}

impl Boxed {
    fn new(number: u64, spec: Arc<Spec>, memory_mb: u32, next: Option<Invocation>, turn: Option<OwnedSemaphorePermit>) -> Self {
        Self { number, spec, memory_mb, counted: (0, Some(Instant::now())), next, asked: Arc::default(), running: None, last_words: None, idle_since: None, out: false, ending: false, turn, frozen: Arc::default() }
    }

    fn free(&self) -> bool {
        !self.ending && self.next.is_none() && self.running.is_none() && self.last_words.is_none()
    }
}

pub struct Boxes {
    settings: Settings,
    /// This server's store, which answers for Lambda.
    versions: aws_sdk_lambda::Client,
    boxes: Mutex<HashMap<u16, Boxed>>,
    /// What the table's deployments have boxes of, by their ids, once it was read.
    wanted: Mutex<Option<HashMap<String, Spec>>>,
    /// Deployments' shares of the processors, where they aren't the ordinary one.
    weights: Mutex<HashMap<String, u32>>,
    made: AtomicU64,
    /// What each deployment used since it was last written down, by its project and its id.
    used: Mutex<HashMap<(String, String), Used>>,
    /// As it was when a box last ended by itself.
    killed: Mutex<Killed>,
    /// The turns to start (`TURN`).
    turns: Arc<Semaphore>,
}

/// How many apps start at a time.
fn turns() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get().max(2))))
}

/// What a deployment used of the server.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
struct Used {
    /// Processor time, in microseconds: all of it, a start's and what's done between requests too.
    cpu_us: u64,
    /// How long its boxes were awake, each on its own.
    awake: Duration,
    /// The memory they held meanwhile, in MB times milliseconds: over `awake`, what one held.
    held: u64,
}

impl Boxes {
    /// Listen for the boxes, end those an earlier router left, and look after them from now on.
    pub async fn start(settings: Settings, versions: aws_sdk_lambda::Client) -> Result<Arc<Self>, BoxError> {
        let boxes = Arc::new(Self { settings, versions, boxes: Mutex::default(), wanted: Mutex::default(), weights: Mutex::default(), made: AtomicU64::default(), used: Mutex::default(), killed: Mutex::new(Killed::so_far()), turns: turns() });
        // The helper starts beside this, and may be a moment later.
        let until = Instant::now() + HELPER_WAIT;
        while let Err(e) = boxes.ask(&Job::List {}).await {
            if Instant::now() > until {
                return Err(e.into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // Builds are the server's own process's.
        for left in boxes.ask(&Job::List {}).await?.boxes.into_iter().filter(|b| !BUILD_SLOTS.contains(&b.slot)) {
            if DAEMON_SLOTS.contains(&left.slot) {
                boxes.clone().leave(left.slot);
            } else {
                boxes.ask(&Job::Stop { slot: left.slot }).await?;
            }
        }
        let address = SocketAddr::from((HOST_ADDRESS, RUNTIME_API_PORT));
        let listener = TcpListener::bind(address).await.map_err(|e| format!("{address} (the boxes' runtime API): {e}"))?;
        info!(%address, "apps run in boxes on this server");
        tokio::spawn(boxes.clone().serve(listener));
        tokio::spawn(boxes.clone().look_after());
        Ok(boxes)
    }

    /// A daemon's box of an earlier router's: its runtime has the program end by itself, now that
    /// its tunnel is gone, and the number is free once it has. Another one runs meanwhile, as when
    /// a deployment takes the place of another.
    fn leave(self: Arc<Self>, slot: u16) {
        let spec = Spec { project: String::new(), deployment: String::new(), from: From::Version { function: String::new(), version: String::new() }, daemon: None, disk: None };
        let number = self.made.fetch_add(1, Ordering::Relaxed);
        self.boxes.lock().unwrap().insert(slot, Boxed::new(number, Arc::new(spec), 0, None, None));
        info!(slot, "a daemon of before ends");
        tokio::spawn(async move {
            let _ = tokio::time::timeout(LEAVING, ended(slot)).await;
            self.end(slot, number, false, "it ended").await;
        });
    }

    async fn ask(&self, job: &Job) -> Result<Answer, String> {
        ask(&self.settings.helper, job).await
    }

    /// The table's deployments, now: the boxes of others are of no use to anyone.
    pub fn keep(&self, wanted: impl Iterator<Item = Spec>) {
        *self.wanted.lock().unwrap() = Some(wanted.map(|spec| (spec.deployment.clone(), spec)).collect());
    }

    /// What share of the processors each deployment's boxes get from now on, the running ones too.
    pub fn weigh(self: &Arc<Self>, weights: HashMap<String, u32>) {
        let before = std::mem::replace(&mut *self.weights.lock().unwrap(), weights.clone());
        let share = |of: &HashMap<String, u32>, deployment: &str| of.get(deployment).copied().unwrap_or(ORDINARY);
        let running = self.boxes.lock().unwrap().iter().map(|(slot, b)| (*slot, share(&before, &b.spec.deployment), share(&weights, &b.spec.deployment))).collect::<Vec<_>>();
        for (slot, _, weight) in running.into_iter().filter(|(_, was, is)| was != is) {
            let boxes = self.clone();
            tokio::spawn(async move {
                if let Err(e) = boxes.ask(&Job::Weigh { slot, weight }).await {
                    warn!(slot, weight, error = %e, "a box keeps its share of the processor until it starts again");
                }
            });
        }
    }

    /// Run one invocation in a box of `spec`'s deployment: one that's free, else a new one.
    pub async fn invoke(self: &Arc<Self>, spec: &Arc<Spec>, payload: String) -> Outcome {
        let (answer, outcome) = oneshot::channel();
        let invocation = Invocation { id: random_hex(16), payload, answer };
        let found = {
            let mut boxes = self.boxes.lock().unwrap();
            // The one that last ran, so the others get to sleep.
            let free = boxes.iter().filter(|(_, b)| spec.daemon.is_none() && b.spec == *spec && b.free()).max_by_key(|(_, b)| b.idle_since).map(|(slot, _)| *slot);
            match free {
                Some(slot) => {
                    let b = boxes.get_mut(&slot).expect("just found");
                    b.next = Some(invocation);
                    b.idle_since = None;
                    Ok(slot)
                }
                None => Err(invocation),
            }
        };
        let slot = match found {
            Ok(slot) => {
                self.wake(slot).await?;
                slot
            }
            Err(invocation) => self.make(spec, invocation).await?,
        };
        outcome.await.unwrap_or_else(|_| Err(failure(format!("box {slot} ended"))))
    }

    async fn wake(self: &Arc<Self>, slot: u16) -> Result<(), InvokeFailure> {
        let Some((number, frozen, asked)) = self.boxes.lock().unwrap().get(&slot).map(|b| (b.number, b.frozen.clone(), b.asked.clone())) else {
            return Err(failure(format!("box {slot} ended")));
        };
        let mut frozen = frozen.lock().await;
        if *frozen {
            if let Err(e) = self.ask(&Job::Thaw { slot }).await {
                drop(frozen);
                self.end(slot, number, false, &e).await;
                return Err(failure(e));
            }
            *frozen = false;
            if let Some(b) = self.boxes.lock().unwrap().get_mut(&slot) {
                b.out = false;
                b.counted.1 = Some(Instant::now());
            }
        }
        asked.notify_one();
        Ok(())
    }

    async fn make(self: &Arc<Self>, spec: &Arc<Spec>, invocation: Invocation) -> Result<u16, InvokeFailure> {
        let start = self.job(spec).await.map_err(|e| failure(format!("no box: {e}")))?;
        // The dashboard, where the owner sees what happens, never waits.
        let turn = if start.slots == OWN_SLOTS { None } else { tokio::time::timeout(LINE, self.turns.clone().acquire_owned()).await.ok().and_then(Result::ok) };
        let number = self.made.fetch_add(1, Ordering::Relaxed);
        let slot = {
            let mut boxes = self.boxes.lock().unwrap();
            let Some(slot) = start.slots.clone().find(|slot| !boxes.contains_key(slot)) else {
                return Err(InvokeFailure { throttled: true, ..failure("every box is taken") });
            };
            boxes.insert(
                slot,
                Boxed::new(number, spec.clone(), start.job.memory_mb, Some(invocation), turn),
            );
            slot
        };
        let started = Instant::now();
        if let Err(e) = self.ask(&Job::Start(Start { slot, ..start.job })).await {
            // Whatever of it was made goes, for as long as that takes.
            let (boxes, why) = (self.clone(), e.clone());
            tokio::spawn(async move { boxes.end(slot, number, false, &why).await });
            return Err(failure(format!("no box: {e}")));
        }
        info!(slot, deployment = %spec.deployment, ms = started.elapsed().as_millis() as u64, "box made");
        let boxes = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(TURN).await;
            let turn = boxes.boxes.lock().unwrap().get_mut(&slot).filter(|b| b.number == number).and_then(|b| b.turn.take());
            drop(turn);
        });
        let boxes = self.clone();
        tokio::spawn(async move {
            ended(slot).await;
            let why = boxes.killed.lock().unwrap().why(Killed::so_far());
            boxes.end(slot, number, false, why).await;
        });
        Ok(slot)
    }

    /// What the helper needs to know to make a box for `spec`, all but its number, and which it
    /// may have.
    async fn job(&self, spec: &Spec) -> Result<Ready, String> {
        let (mut made, function, version) = match &spec.from {
            From::Given(made) => (made.clone(), spec.deployment.as_str(), "1"),
            From::Version { function, version } => {
                let config = self.versions.get_function_configuration().function_name(function).qualifier(version).send().await;
                let config = config.map_err(|e| format!("reading {function}:{version}: {}", aws_sdk_lambda::error::DisplayErrorContext(&e)))?;
                (Made::of(&config), function.as_str(), version.as_str())
            }
        };
        let language = Language::of_runtime(&made.runtime).ok_or_else(|| format!("this server has no {}", made.runtime))?;
        if let Some(daemon) = &spec.daemon {
            made.memory_mb = daemon.memory_mb;
        }
        let mut env = made.variables(function, version);
        if let Some(daemon) = &spec.daemon {
            env.insert(RUN_ENV.to_owned(), serde_json::to_string(&daemon.run()).expect("a command serializes"));
        }
        if made.dashboard {
            env.extend(self.settings.dashboard.clone());
        }
        if let Some(cert) = crate::certs::own_word_in_use() {
            env.insert(forkrail_common::own_cert::ENV.to_owned(), cert);
        }
        if spec.disk.is_some() {
            env.insert(DISK_ENV.to_owned(), DISK_FOLDER.to_owned());
        }
        let job = Start { slot: 0, kind: Kind::App, id: made.code, layers: made.layers, language, memory_mb: made.memory_mb, env, disk: spec.disk.clone(), weight: self.weights.lock().unwrap().get(&spec.deployment).copied() };
        let slots = match (&spec.daemon, made.dashboard) {
            (Some(_), _) => DAEMON_SLOTS,
            (None, true) => OWN_SLOTS,
            (None, false) => APP_SLOTS,
        };
        Ok(Ready { slots, job })
    }

    /// Box `slot` is over (if it's still the one of that `number`, and with `unused`, if it has
    /// nothing to do): tell whoever waits for it, and have the helper remove what's left.
    async fn end(&self, slot: u16, number: u64, unused: bool, why: &str) {
        let Some((frozen, spec, memory_mb, waiting, last_words)) = self.boxes.lock().unwrap().get_mut(&slot).filter(|b| b.number == number && !b.ending && (!unused || b.free())).map(|b| {
            b.ending = true;
            b.turn = None;
            let waiting: Vec<_> = b.next.take().map(|i| i.answer).into_iter().chain(b.running.take().map(|(_, answer)| answer)).collect();
            (b.frozen.clone(), b.spec.clone(), b.memory_mb, waiting, b.last_words.take())
        }) else {
            return;
        };
        self.count(slot, false);
        info!(slot, deployment = %spec.deployment, why, "box ended");
        // Killed from outside, the app has no words of its own. A daemon's are its pool's to say.
        let line = match why {
            _ if spec.daemon.is_some() => None,
            OVER_LIMIT => Some(format!("forkrail: error: the app went over its memory limit of {memory_mb} MB and was stopped. The next request starts it again. The limit is in the project's settings, under Resources.")),
            NO_MEMORY => Some("forkrail: error: the server ran out of memory, and this app was stopped. The next request starts it again. The apps that run at the same time need more memory than the server has.".to_owned()),
            _ => None,
        };
        if let Some(line) = line
            && let Some(sink) = crate::sink::get()
        {
            sink.app_line(&sink.prefix(&spec.project, &spec.deployment, ""), 0.0, None, "stderr", &line);
        }
        for answer in waiting {
            let _ = answer.send(Err(match &last_words {
                Some(body) => InvokeFailure::returned("Unhandled", body),
                None => failure(format!("box {slot}: {why}")),
            }));
        }
        let _alone = frozen.lock().await;
        // The number is only given again once nothing of the box is left.
        while let Err(e) = self.ask(&Job::Stop { slot }).await {
            warn!(slot, error = %e, "a box couldn't be removed");
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        self.boxes.lock().unwrap().remove(&slot);
    }

    async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    warn!(error = %e, "the runtime API: accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let IpAddr::V4(address) = peer.ip() else { continue };
            let Some(slot) = slot_of(address) else { continue };
            let boxes = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let boxes = boxes.clone();
                    async move { Ok::<_, Infallible>(boxes.answer(slot, request).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
            });
        }
    }

    /// The runtime API, as Lambda's: https://docs.aws.amazon.com/lambda/latest/dg/runtimes-api.html
    async fn answer(self: &Arc<Self>, slot: u16, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let path = request.uri().path().strip_prefix(API).unwrap_or_default().to_owned();
        let segments: Vec<&str> = path.split('/').collect();
        match (request.method(), segments.as_slice()) {
            (&Method::GET, ["invocation", "next"]) => self.next(slot).await,
            (&Method::POST, ["invocation", id, how @ ("response" | "error")]) => {
                let Some(body) = read(request).await else { return status(StatusCode::PAYLOAD_TOO_LARGE) };
                let running = self.boxes.lock().unwrap().get_mut(&slot).and_then(|b| b.running.take_if(|(running, _)| running == id));
                let Some((_, answer)) = running else { return status(StatusCode::BAD_REQUEST) };
                let _ = answer.send(match *how {
                    "response" => Ok(body),
                    _ => Err(InvokeFailure::returned("Unhandled", &body)),
                });
                status(StatusCode::ACCEPTED)
            }
            (&Method::POST, ["init", "error"]) => {
                let Some(body) = read(request).await else { return status(StatusCode::PAYLOAD_TOO_LARGE) };
                if let Some(b) = self.boxes.lock().unwrap().get_mut(&slot) {
                    b.last_words = Some(body);
                }
                status(StatusCode::ACCEPTED)
            }
            _ => status(StatusCode::NOT_FOUND),
        }
    }

    /// The box's next invocation, whenever there is one. Until then it's frozen.
    async fn next(self: &Arc<Self>, slot: u16) -> Response<Full<Bytes>> {
        loop {
            let asked = {
                let mut boxes = self.boxes.lock().unwrap();
                let Some(b) = boxes.get_mut(&slot) else { return status(StatusCode::GONE) };
                // The first time, its app is up.
                b.turn = None;
                // A daemon's box had its only one.
                if b.next.is_none() && DAEMON_SLOTS.contains(&slot) {
                    let (boxes, number) = (self.clone(), b.number);
                    tokio::spawn(async move { boxes.end(slot, number, false, "its program ended").await });
                    return status(StatusCode::GONE);
                }
                if let Some(Invocation { id, payload, answer }) = b.next.take() {
                    let deadline = (SystemTime::now() + NO_DEADLINE).duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
                    let response = Response::builder()
                        .header("content-type", "application/json")
                        .header("lambda-runtime-aws-request-id", &id)
                        .header("lambda-runtime-deadline-ms", deadline.to_string())
                        .header("lambda-runtime-invoked-function-arn", &b.spec.deployment)
                        .body(Full::new(Bytes::from(payload)))
                        .expect("a deployment's id is a header value");
                    b.running = Some((id, answer));
                    return response;
                }
                b.idle_since = Some(Instant::now());
                b.asked.clone()
            };
            let boxes = self.clone();
            tokio::spawn(async move { boxes.freeze(slot).await });
            asked.notified().await;
        }
    }

    async fn freeze(&self, slot: u16) {
        let Some(frozen) = self.boxes.lock().unwrap().get(&slot).map(|b| b.frozen.clone()) else { return };
        let mut frozen = frozen.lock().await;
        // It may have been given an invocation meanwhile.
        if *frozen || !self.boxes.lock().unwrap().get(&slot).is_some_and(|b| b.free()) {
            return;
        }
        match self.ask(&Job::Freeze { slot }).await {
            Ok(_) => {
                self.count(slot, false);
                *frozen = true;
            }
            Err(e) => debug!(slot, error = %e, "not frozen"),
        }
    }

    /// Put boxes nobody has asked for to sleep, and end those nobody has for long.
    async fn look_after(self: Arc<Self>) {
        let mut tick = tokio::time::interval(LOOK_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (mut written, mut stopped) = (Instant::now(), None::<Instant>);
        loop {
            tick.tick().await;
            if written.elapsed() >= USED_EVERY {
                written = Instant::now();
                self.write_used();
            }
            let room = Room::now().await;
            let short = room.is_some_and(|room| room.memory_pct < self.settings.short_pct);
            // Without swap a box asleep stays in memory.
            let swap_short = room.is_some_and(|room| room.swap_pct.map_or(short, |pct| pct < SWAP_SHORT_PCT));
            let mut idle: Vec<(Duration, u16, u64, bool)> =
                self.boxes.lock().unwrap().iter().filter(|(_, b)| b.free()).filter_map(|(slot, b)| Some((b.idle_since?.elapsed(), *slot, b.number, b.out))).collect();
            let left: Vec<(u16, u64)> = {
                let (boxes, wanted) = (self.boxes.lock().unwrap(), self.wanted.lock().unwrap());
                boxes.iter().filter(|(_, b)| b.free() && of_no_use(&b.spec, wanted.as_ref())).map(|(slot, b)| (*slot, b.number)).collect()
            };
            for (slot, number) in left {
                idle.retain(|(_, s, ..)| *s != slot);
                self.end(slot, number, true, "its deployment is gone or has changed").await;
            }
            // Those unused for longest first.
            idle.sort_by(|a, b| b.cmp(a));
            let stalled = short && stopped.is_none_or(|at| at.elapsed() >= STALLED_EVERY) && stalled_pct().await.is_some_and(|pct| pct >= STALLED_PCT);
            if stalled
                && idle.iter().all(|(.., out)| *out)
                && let Some((slot, number, mb)) = self.largest()
            {
                stopped = Some(Instant::now());
                warn!(slot, mb, "the apps only wait for memory: the largest is stopped");
                self.end(slot, number, false, NO_MEMORY).await;
            }
            let all_out = idle.iter().all(|(.., out)| *out);
            MEMORY_IS_SHORT.store(short && all_out, Ordering::Relaxed);
            let (mut moved, mut ended) = (0, 0);
            for (unused, slot, number, out) in idle {
                if unused >= self.settings.stop_after {
                    self.end(slot, number, true, "unused").await;
                } else if ended < AT_ONCE && (swap_short || short && all_out && unused >= SHORT_STOP_AFTER) {
                    ended += 1;
                    info!(slot, unused_s = unused.as_secs(), swap_short, "memory is short: a box nobody asks for ends");
                    self.end(slot, number, true, "memory is short").await;
                } else if !out && (unused >= self.settings.sleep_after || short && moved < AT_ONCE) {
                    moved += 1;
                    self.sleep(slot, short).await;
                }
            }
        }
    }

    /// The box with the most memory, and how much, of those that work. The dashboard, where the
    /// owner sees what happens, is none of them.
    fn largest(&self) -> Option<(u16, u64, u64)> {
        let working: Vec<(u16, u64)> = self.boxes.lock().unwrap().iter().filter(|(slot, b)| (APP_SLOTS.contains(slot) || DAEMON_SLOTS.contains(slot)) && !b.ending && !b.free()).map(|(slot, b)| (*slot, b.number)).collect();
        let mb = |slot| std::fs::read_to_string(format!("{}/memory.current", group(slot))).ok()?.trim().parse::<u64>().ok().map(|bytes| bytes >> 20);
        working.into_iter().filter_map(|(slot, number)| Some((slot, number, mb(slot)?))).max_by_key(|(.., mb)| *mb)
    }

    /// Add what box `slot` used since the last time to its deployment's. `awake` is whether it goes on.
    fn count(&self, slot: u16, awake: bool) {
        let mut boxes = self.boxes.lock().unwrap();
        let Some(b) = boxes.get_mut(&slot) else { return };
        // Asleep since it was last counted.
        let Some(since) = b.counted.1 else { return };
        // None once the box is gone: what it used after the last look isn't known.
        let cpu = std::fs::read_to_string(format!("{}/cpu.stat", group(slot))).ok().and_then(|stat| cpu_used(&stat)).unwrap_or(b.counted.0);
        let mut used = self.used.lock().unwrap();
        let used = used.entry((b.spec.project.clone(), b.spec.deployment.clone())).or_default();
        used.cpu_us += cpu.saturating_sub(b.counted.0);
        let awake_for = since.elapsed();
        used.awake += awake_for;
        used.held += std::fs::read_to_string(format!("{}/memory.stat", group(slot))).map_or(0, |stat| memory_held(&stat) >> 20) * awake_for.as_millis() as u64;
        b.counted = (cpu, awake.then(Instant::now));
    }

    /// Write down what each deployment used since the last time, for the dashboard's Usage page.
    fn write_used(&self) {
        let slots: Vec<u16> = self.boxes.lock().unwrap().keys().copied().collect();
        slots.into_iter().for_each(|slot| self.count(slot, true));
        let used = std::mem::take(&mut *self.used.lock().unwrap());
        let Some(sink) = crate::sink::get() else { return };
        for ((project, deployment), used) in used {
            for (meter, quantity) in [("app_cpu_us", used.cpu_us), ("app_awake_ms", used.awake.as_millis() as u64), ("app_held_mb_ms", used.held)] {
                sink.used(&project, &deployment, meter, quantity);
            }
        }
    }

    async fn sleep(&self, slot: u16, short: bool) {
        let Some(frozen) = self.boxes.lock().unwrap().get(&slot).map(|b| b.frozen.clone()) else { return };
        let frozen = frozen.lock().await;
        if !*frozen {
            return;
        }
        match self.ask(&Job::PageOut { slot }).await {
            Ok(_) => {
                if let Some(b) = self.boxes.lock().unwrap().get_mut(&slot) {
                    b.out = true;
                }
                info!(slot, short, "box asleep");
            }
            Err(e) => warn!(slot, error = %e, "a box couldn't be put to sleep"),
        }
    }
}

/// Whether a box like this is never asked again: its deployment was deleted, or has boxes with other
/// settings now. It would hold its memory in swap, and its project's disk, for as long as it sleeps.
/// A daemon's is its pool's to end.
fn of_no_use(spec: &Spec, wanted: Option<&HashMap<String, Spec>>) -> bool {
    // The server's own apps aren't in the table (`Registry::own_pool`).
    let own = matches!(&spec.from, From::Version { version, .. } if version == "$LATEST");
    spec.daemon.is_none() && !own && wanted.is_some_and(|wanted| wanted.get(&spec.deployment) != Some(spec))
}

fn failure(message: impl ToString) -> InvokeFailure {
    InvokeFailure { throttled: false, message: message.to_string(), app: None }
}

fn status(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(b"{}")));
    *response.status_mut() = status;
    response
}

/// A request's body as text, unless it's longer than a report can be.
async fn read(request: Request<Incoming>) -> Option<String> {
    let body = Limited::new(request.into_body(), MAX_REPORT).collect().await.ok()?.to_bytes();
    Some(String::from_utf8_lossy(&body).into_owned())
}

/// Resolves once box `slot` has no process left: the kernel says so on its group's events file.
async fn ended(slot: u16) {
    let path = format!("{}/cgroup.events", group(slot));
    let populated = || std::fs::read_to_string(&path).is_ok_and(|events| events.lines().any(|line| line == "populated 1"));
    let Ok(file) = std::fs::File::open(&path) else { return };
    // SAFETY: a `File` owns its descriptor, and this one stays as it is inside the `AsyncFd`.
    let Ok(events) = (unsafe { AsyncFd::register_with_interest(file, Interest::PRIORITY) }) else { return };
    while populated() {
        match events.ready(Interest::PRIORITY).await {
            // Read again after it's cleared, so a change in between isn't missed.
            Ok(mut ready) => ready.clear_ready(),
            Err(_) => return,
        }
    }
}

/// Why a box ended whose group the kernel stopped at its memory limit.
pub const OVER_LIMIT: &str = "it went over its memory limit";
/// The same when it was the server that had no more.
pub const NO_MEMORY: &str = "the server ran out of memory";

/// How often the kernel stopped a program for memory, over all apps: a box's own count goes with it.
struct Killed {
    at_limit: u64,
    any: u64,
}

impl Killed {
    fn so_far() -> Self {
        Self::of(&std::fs::read_to_string(APPS_EVENTS).unwrap_or_default())
    }

    fn of(events: &str) -> Self {
        let count = |name: &str| events.lines().find_map(|l| l.strip_prefix(name)?.trim().parse().ok()).unwrap_or(0);
        Self { at_limit: count("oom "), any: count("oom_kill ") }
    }

    /// Why a box just ended, by what the kernel counts `now`.
    fn why(&mut self, now: Self) -> &'static str {
        let before = std::mem::replace(self, now);
        match (self.any > before.any, self.at_limit > before.at_limit) {
            (true, true) => OVER_LIMIT,
            (true, false) => NO_MEMORY,
            _ => "its program ended",
        }
    }
}

/// The processor time of one copy of an app, as the kernel counts it for its box.
pub struct Cpu {
    slot: u16,
    /// Its group's folder.
    group: String,
    /// When it was last read, and the microseconds it had used by then, and had waited for a processor.
    read: Mutex<Option<(Instant, u64, u64)>>,
}

/// What a copy of an app did with a while of time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Share {
    pub past: Duration,
    /// How much of a processor it used, in thousandths.
    pub used: u64,
    /// How much of the time something in it wanted one and had to wait, in thousandths: others have
    /// them all.
    pub waited: u64,
}

impl Cpu {
    /// Of the box at the other end of `tunnel`.
    pub fn of(tunnel: &OwnedFd) -> Option<Self> {
        let tunnel = std::net::TcpStream::from(tunnel.try_clone().ok()?);
        let IpAddr::V4(address) = tunnel.peer_addr().ok()?.ip() else { return None };
        let slot = slot_of(address)?;
        let cpu = Self { slot, group: group(slot), read: Mutex::default() };
        // The first look is half a second from now.
        cpu.share(Instant::now());
        Some(cpu)
    }

    /// Whether `address` is that box's.
    pub fn is_at(&self, address: IpAddr) -> bool {
        matches!(address, IpAddr::V4(address) if slot_of(address) == Some(self.slot))
    }

    /// Since the last look; None when that's only a moment ago, or it can't be said.
    pub fn share(&self, now: Instant) -> Option<Share> {
        let mut read = self.read.lock().unwrap();
        if read.is_some_and(|(at, ..)| now - at < CPU_EVERY) {
            return None;
        }
        let said = |file| std::fs::read_to_string(format!("{}/{file}", self.group)).ok();
        let used = cpu_used(&said("cpu.stat")?)?;
        // Not every kernel says it.
        let waited = said("cpu.pressure").and_then(|p| cpu_waited(&p)).unwrap_or(0);
        let (at, used_before, waited_before) = read.replace((now, used, waited))?;
        let past = now - at;
        let of = |now: u64, before: u64| now.saturating_sub(before) * 1000 / past.as_micros().max(1) as u64;
        Some(Share { past, used: of(used, used_before), waited: of(waited, waited_before) })
    }
}

/// The microseconds that a group's `cpu.pressure` says some of it waited for a processor.
fn cpu_waited(pressure: &str) -> Option<u64> {
    pressure.lines().find_map(|line| line.strip_prefix("some "))?.split(' ').find_map(|field| field.strip_prefix("total="))?.parse().ok()
}

/// The microseconds of processor time that a group's `cpu.stat` tells.
fn cpu_used(stat: &str) -> Option<u64> {
    stat.lines().find_map(|line| line.strip_prefix("usage_usec "))?.trim().parse().ok()
}

/// What a group's programs hold themselves and in `/tmp`, in bytes: not the files that the kernel
/// keeps for them while there's room.
fn memory_held(stat: &str) -> u64 {
    ["anon ", "shmem "].iter().filter_map(|name| stat.lines().find_map(|l| l.strip_prefix(name))?.trim().parse::<u64>().ok()).sum()
}

/// The group of everything that is Forkrail's: the router, the store, the apps, the builds.
const SLICE: &str = "/sys/fs/cgroup/forkrail.slice";
/// What happened to the apps for memory, all boxes together.
const APPS_EVENTS: &str = "/sys/fs/cgroup/forkrail.slice/forkrail-apps.slice/memory.events";
const APPS_PRESSURE: &str = "/sys/fs/cgroup/forkrail.slice/forkrail-apps.slice/memory.pressure";

/// Where the kernel keeps the group of box `slot`.
fn group(slot: u16) -> String {
    format!("/sys/fs/cgroup/forkrail.slice/forkrail-apps.slice/forkrail-box-{slot}.service")
}

/// The server's memory is as good as full, with everything asleep that can be.
static MEMORY_IS_SHORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn memory_is_short() -> bool {
    MEMORY_IS_SHORT.load(Ordering::Relaxed)
}

/// What the server has left.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Room {
    memory_pct: u64,
    /// None on a server without swap.
    swap_pct: Option<u64>,
}

impl Room {
    async fn now() -> Option<Self> {
        let read = async |name| tokio::fs::read_to_string(format!("{SLICE}/{name}")).await.unwrap_or_default();
        let room = Self::of(&tokio::fs::read_to_string("/proc/meminfo").await.ok()?)?;
        let ours = share_of_limit(&read("memory.max").await, &read("memory.current").await, &read("memory.stat").await, room.swap_pct);
        Some(Self { memory_pct: ours.map_or(room.memory_pct, |pct| pct.min(room.memory_pct)), ..room })
    }

    fn of(meminfo: &str) -> Option<Self> {
        Some(Self { memory_pct: share_available(meminfo)?, swap_pct: swap_free(meminfo) })
    }
}

/// The share still available of what Forkrail and its apps may use together (`setup.sh` leaves the
/// system the rest). The files the kernel holds in memory go as soon as anything needs the room.
fn share_of_limit(max: &str, current: &str, stat: &str, swap_pct: Option<u64>) -> Option<u64> {
    let (max, current): (u64, u64) = (max.trim().parse().ok()?, current.trim().parse().ok()?);
    let may_go = |name: &str| matches!(name, "inactive_file" | "active_file" | "slab_reclaimable") || name == "swapcached" && swap_pct.is_some_and(|pct| pct >= SWAP_FULL_PCT);
    let goes: u64 = stat.lines().filter_map(|l| l.split_once(' ')).filter(|(name, _)| may_go(name)).filter_map(|(_, n)| n.parse::<u64>().ok()).sum();
    Some((max.saturating_sub(current) + goes).min(max) * 100 / max.max(1))
}

/// The share of the last 10 s in which every app that had something to do waited for memory.
async fn stalled_pct() -> Option<f64> {
    stalled(&tokio::fs::read_to_string(APPS_PRESSURE).await.ok()?)
}

fn stalled(pressure: &str) -> Option<f64> {
    pressure.lines().find_map(|l| l.strip_prefix("full avg10=")?.split(' ').next()?.parse().ok())
}

pub fn kb(meminfo: &str, name: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| l.strip_prefix(name)?.trim().strip_suffix("kB")?.trim().parse().ok())
}

/// The server's.
pub fn memory_mb() -> Option<u64> {
    kb(&std::fs::read_to_string("/proc/meminfo").ok()?, "MemTotal:").map(|kb| kb >> 10)
}

/// Whether the server has memory for another copy of an app that already runs: a quarter of it.
pub fn has_memory_to_spare() -> bool {
    std::fs::read_to_string("/proc/meminfo").ok().and_then(|m| share_available(&m)).is_none_or(|pct| pct >= 25)
}

/// What the kernel calls available, and the copies it keeps of what is already in swap: a box
/// asleep wakes from those in a fraction of the time, and they go as soon as anything needs the
/// room, while swap isn't full.
fn share_available(meminfo: &str) -> Option<u64> {
    let cached = if swap_free(meminfo).is_some_and(|pct| pct >= SWAP_FULL_PCT) { kb(meminfo, "SwapCached:")? } else { 0 };
    Some((kb(meminfo, "MemAvailable:")? + cached) * 100 / kb(meminfo, "MemTotal:")?.max(1))
}

/// The share of swap that's free, in percent; None without swap.
fn swap_free(meminfo: &str) -> Option<u64> {
    let total = kb(meminfo, "SwapTotal:").filter(|total| *total > 0)?;
    Some(kb(meminfo, "SwapFree:")? * 100 / total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(runtime: &str, env: &[(&str, &str)]) -> Arc<Spec> {
        let env: HashMap<_, _> = env.iter().copied().collect();
        let deployment = serde_json::from_value(serde_json::json!({"project": "p", "runtime": runtime, "memory_mb": 512, "env": env, "entry": "server.mjs"}));
        Arc::new(Spec::of("d1", &deployment.unwrap()))
    }

    fn lambda() -> aws_sdk_lambda::Client {
        aws_sdk_lambda::Client::from_conf(aws_sdk_lambda::Config::builder().behavior_version(aws_sdk_lambda::config::BehaviorVersion::latest()).build())
    }

    #[test]
    fn a_function_version_says_what_its_box_is_made_from() {
        use aws_sdk_lambda::types::{EnvironmentResponse, Layer, Runtime};
        let config = aws_sdk_lambda::operation::get_function_configuration::GetFunctionConfigurationOutput::builder()
            .code_sha256("Zm9v")
            .runtime(Runtime::Python313)
            .memory_size(1024)
            .layers(Layer::builder().arn("arn:aws:lambda:local:0:layer:env:1").build())
            .environment(EnvironmentResponse::builder().variables("KEY", "v").build())
            .role("arn:aws:iam::000000000000:role/forkrail-worker")
            .build();
        let made = Made::of(&config);
        assert!(!made.dashboard);
        let config = aws_sdk_lambda::operation::get_function_configuration::GetFunctionConfigurationOutput::builder().role("arn:aws:iam::000000000000:role/forkrail-dashboard").build();
        assert!(Made::of(&config).dashboard);
        assert_eq!((made.code, made.layers), (code_folder("Zm9v"), layers_folder(["arn:aws:lambda:local:0:layer:env:1"])));
        assert_eq!((made.runtime.as_str(), made.memory_mb, made.env["KEY"].as_str()), ("python3.13", 1024, "v"));
        let deployment = serde_json::from_value(serde_json::json!({"project": "p", "function": "forkrail-app-p", "qualifier": "7"})).unwrap();
        assert_eq!(Spec::of("d1", &deployment).from, From::Version { function: "forkrail-app-p".into(), version: "7".into() });
    }

    #[test]
    fn a_box_goes_with_its_deployment() {
        let spec = |id: &str, version: &str| Spec { project: "shop".into(), deployment: id.into(), from: From::Version { function: "f".into(), version: version.into() }, daemon: None, disk: None };
        let table = HashMap::from([("aaaaaaaa".to_owned(), spec("aaaaaaaa", "3"))]);
        assert!(!of_no_use(&spec("aaaaaaaa", "3"), Some(&table)));
        assert!(of_no_use(&spec("aaaaaaaa", "2"), Some(&table)) && of_no_use(&spec("bbbbbbbb", "3"), Some(&table)));
        assert!(!of_no_use(&spec("bbbbbbbb", "3"), None), "the table isn't read yet");
        assert!(!of_no_use(&spec("forkrail-image", "$LATEST"), Some(&table)));
        let daemon = Daemon { name: "w".into(), command: vec!["w".into()], root: String::new(), instances: 1, memory_mb: 128, grace_s: 30 };
        assert!(!of_no_use(&Spec { daemon: Some(daemon), ..spec("bbbbbbbb", "3") }, Some(&table)));
    }

    #[test]
    fn copies_of_what_is_in_swap_count_as_available() {
        let meminfo = "MemTotal:        2000000 kB\nMemFree:           50000 kB\nMemAvailable:     200000 kB\nSwapCached:       300000 kB\n";
        let with_swap = |total: u64, free: u64| format!("{meminfo}SwapTotal: {total} kB\nSwapFree: {free} kB\n");
        assert_eq!(share_available(&with_swap(2_000_000, 500_000)), Some(25));
        // Full, it keeps them; and without swap there's nothing of it.
        assert_eq!((share_available(&with_swap(2_000_000, 50_000)), share_available(meminfo)), (Some(10), Some(10)));
        assert_eq!(share_available("MemTotal: 2000000 kB\n"), None);
        assert_eq!(Room::of(meminfo), Some(Room { memory_pct: 10, swap_pct: None }));
        let swap = |total, free| Room::of(&with_swap(total, free)).unwrap().swap_pct;
        assert_eq!((swap(0, 0), swap(2_000_000, 0), swap(2_000_000, 1_700_000)), (None, Some(0), Some(85)));
        let stat = "anon 400\ninactive_file 100\nactive_file 50\nslab_reclaimable 10\nswapcached 200\n";
        let share = |max, swap| share_of_limit(max, "900\n", stat, swap);
        assert_eq!((share("1000\n", Some(30)), share("1000\n", Some(1)), share("1000\n", None), share("max\n", Some(30))), (Some(46), Some(26), Some(26), None));
        assert_eq!(stalled("some avg10=61.20 avg60=1.00 avg300=0.00 total=136383\nfull avg10=50.05 avg60=0.00 avg300=0.00 total=32021\n"), Some(50.05));
    }

    #[test]
    fn a_box_stopped_for_memory_says_so() {
        let of = |limit: u64, any: u64| Killed::of(&format!("low 0\nhigh 0\nmax 90\noom {limit}\noom_kill {any}\noom_group_kill 0\n"));
        let mut killed = of(1, 1);
        assert_eq!(killed.why(of(1, 1)), "its program ended");
        assert_eq!(killed.why(of(2, 3)), OVER_LIMIT);
        assert_eq!(killed.why(of(2, 3)), "its program ended", "that was another's");
        assert_eq!(killed.why(of(2, 4)), "the server ran out of memory");
        assert_eq!(killed.why(Killed::of("")), "its program ended", "no such file");
    }

    #[test]
    fn processor_time_is_a_share_of_the_time_since_the_last_look() {
        let group = std::env::temp_dir().join(format!("forkrail-cpu-{}", random_hex(4)));
        let cpu = Cpu { slot: 1, group: group.to_str().unwrap().into(), read: Mutex::default() };
        let start = Instant::now();
        assert_eq!(cpu.share(start), None, "no such group");
        std::fs::create_dir(&group).unwrap();
        let say = |used: u64, waited: u64| {
            std::fs::write(group.join("cpu.stat"), format!("usage_usec {used}\nuser_usec 1\nsystem_usec 2\n")).unwrap();
            std::fs::write(group.join("cpu.pressure"), format!("some avg10=1.00 avg60=0.10 avg300=0.00 total={waited}\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=7\n")).unwrap();
        };
        say(5_000_000, 100);
        assert_eq!(cpu.share(start), None, "nothing to compare it with");
        say(5_300_000, 200_100);
        assert_eq!(cpu.share(start + Duration::from_millis(100)), None, "too soon");
        assert_eq!(cpu.share(start + Duration::from_millis(500)), Some(Share { past: Duration::from_millis(500), used: 600, waited: 400 }));
        std::fs::remove_file(group.join("cpu.pressure")).unwrap();
        assert_eq!(cpu.share(start + Duration::from_millis(1500)), Some(Share { past: Duration::from_secs(1), used: 0, waited: 0 }));
        std::fs::remove_dir_all(group).unwrap();
    }

    #[test]
    fn a_project_cannot_point_its_box_at_another_runtime_api() {
        let From::Given(made) = &given("nodejs24.x", &[("AWS_LAMBDA_RUNTIME_API", "evil:1"), ("PATH", "/mine"), ("KEY", "v")]).from else { panic!() };
        let env = made.variables("f", "7");
        assert_eq!(env["AWS_LAMBDA_RUNTIME_API"], "198.18.0.1:9001");
        assert_eq!((env["PATH"].as_str(), env["KEY"].as_str(), env["FORKRAIL_APP_ENTRY"].as_str()), ("/mine", "v", "server.mjs"));
    }

    #[tokio::test]
    async fn no_helper_is_a_failed_start() {
        let settings = Settings { helper: "/nonexistent/helper.sock".into(), sleep_after: Duration::MAX, stop_after: Duration::MAX, short_pct: 0, dashboard: BTreeMap::new() };
        let boxes = Arc::new(Boxes { settings, versions: lambda(), boxes: Mutex::default(), wanted: Mutex::default(), weights: Mutex::default(), made: AtomicU64::default(), used: Mutex::default(), killed: Mutex::new(Killed::so_far()), turns: turns() });
        let failed = boxes.invoke(&given("nodejs24.x", &[]), "{}".into()).await.unwrap_err();
        assert!(failed.message.starts_with("no box: the helper"), "{}", failed.message);
        assert!(!failed.throttled && failed.app.is_none());
        // Until the helper says that nothing is left of it, the box isn't used again.
        tokio::task::yield_now().await;
        assert!(boxes.boxes.lock().unwrap().values().all(|b| b.ending));
        let failed = boxes.invoke(&given("ruby3.4", &[]), "{}".into()).await.unwrap_err();
        assert_eq!(failed.message, "no box: this server has no ruby3.4");
    }
}
