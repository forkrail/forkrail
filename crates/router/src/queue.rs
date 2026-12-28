//! Queues: Vercel Queues' push mode for apps that use `@vercel/queue`, unchanged (see
//! `forkrail_common::queue` for consumers and the app's side).
//!
//! - **The app's calls.** A worker's runtime passes each call its app makes to
//!   `https://<region>.vercel-queue.com/api/v3/topic/…` over the tunnel, as itself (`dialed`): the
//!   project, environment and deployment are the live worker's, never what the call says.
//! - **Sends.** A message goes on the line (`queue_line.rs`) once for each consumer of its topic in
//!   the deployment it's for: the sending deployment's own (`pin`, the client's default), or with
//!   `follow` routing a production sender's current production. A body over `INLINE_MAX` waits in
//!   the bucket and the line carries its key. An idempotency key is claimed in the table first: a
//!   repeat gets the first message's id and sends nothing. A delay past what SQS holds back goes
//!   through Scheduler, which puts the message on the line when it's due.
//! - **Deliveries.** Routers in the line's region take messages off it and post each to its
//!   consumer's route at the deployment's own host, `<project>-<deployment>.<base>`, through this
//!   process's loopback listener as a schedule's run goes (`Entry::Schedule`, with a single-use
//!   token in `DELIVERY_HEADER`), with the `ce-*` headers `handleCallback` reads and a signed
//!   receipt handle. Only deliveries reach a consumer's route (`Target::is_consumer`).
//! - **After.** The app acknowledges (the message leaves the line), extends its lease or asks for
//!   a retry (the message is hidden that long) through the same API. A delivery that failed
//!   without either goes again after the consumer's `retryAfterSeconds`, backing off past 32
//!   deliveries, until `maxDeliveries` or the message's retention ends it. A consumer's
//!   `maxConcurrency` is counted here: messages over it wait (`PARKED_PER_GROUP`), then go back on
//!   the line for about as long as the wait ahead of them.
//! - **Counting.** Every call to SQS, S3, DynamoDB and Scheduler is in the project's spend, and the
//!   operations Vercel would count are in `queue_operations` for Usage. Sends and what happens to
//!   a message besides its deliveries are rows of `queue_events`; deliveries are requests in the
//!   access log, with entry `queue`.
//!
//! Not yet: receiving messages yourself (poll mode) is answered with 501.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use forkrail_common::PurgeHello;
use forkrail_common::prices::Meter;
use forkrail_common::queue::{self as q, Consumer, Envelope};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap, HeaderValue, USER_AGENT};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ring::hmac;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};
use tracing::{debug, info, warn};

use crate::BoxError;
use crate::queue_line::{Line, Received};
use crate::registry::Registry;
use crate::spend::Owner;

/// On a delivery's request to the loopback listener: the token naming it.
pub const DELIVERY_HEADER: &str = "x-forkrail-delivery";
/// The user agent of deliveries, as Vercel's.
const USER_AGENT_VALUE: &str = "vercel-queue/1.0";
/// Bodies up to this size travel on the line; bigger ones wait in the bucket.
const INLINE_MAX: usize = 192 * 1024;
/// Scheduler's input is a few KB at most: a message due later carries its body this big at most.
const LATER_INLINE_MAX: usize = 4 * 1024;
/// A delivery's lease, and how long a router keeps a message hidden while it runs.
const LEASE_S: u64 = q::DELIVERY_LEASE_S;
/// How long after a schedule's time Scheduler may run it: a long delay's message is asked for this
/// much early, and waits on the line for the rest.
const SCHEDULER_LATE_S: u64 = 60;
/// While a delivery runs and its app hasn't extended its lease, the router does, this often.
const HEARTBEAT: Duration = Duration::from_secs(LEASE_S - 60);
/// Beyond a delivery's maxDuration, how long its request may take.
const DELIVERY_GRACE: Duration = Duration::from_secs(60);
/// Long polls: SQS answers as soon as a message arrives, or after this long with none.
const WAIT_S: i32 = 20;
/// While no deployment takes deliveries, how often the router looks again.
const IDLE_LOOK: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(5);
const WARN_EVERY: Duration = Duration::from_secs(300);
/// Deliveries after which retries back off whatever the consumer asks (Vercel's), to this at most.
const BACKOFF_AFTER: u32 = 32;
const MAX_BACKOFF_S: u64 = 3600;
/// Deliveries this router runs at once, at most, unless `FORKRAIL_QUEUE_INFLIGHT` says.
pub const DEFAULT_INFLIGHT: usize = 1000;
/// A paused project's message is looked at again this much later.
const PAUSED_WAIT_S: u64 = 900;
/// Messages kept waiting here for a consumer at its `maxConcurrency`, at most; past it they go
/// back on the line. A waiting message goes back too before its lease ends.
const PARKED_PER_GROUP: usize = 50;
const PARKED_FOR: Duration = Duration::from_secs(LEASE_S - 60);
/// The request an API call may send: a message (100 MB) and a batch's framing.
const MAX_CALL_BYTES: u64 = q::MAX_MESSAGE_BYTES + (1 << 20);
/// An idempotency key is kept for the message's retention, a day at most (Vercel's window).
const IDEMPOTENCY_MAX_S: u64 = 86_400;
const MAX_IDEMPOTENCY_KEY: usize = 256;
/// SQS bills each started 64 KB of a request's payload as one request.
const SQS_CHUNK: u64 = 64 * 1024;

static QUEUES: OnceLock<Arc<Queues>> = OnceLock::new();

/// The router's queues, once `init` has run.
pub fn get() -> Option<&'static Arc<Queues>> {
    QUEUES.get()
}

pub fn init(queues: Arc<Queues>) {
    let _ = QUEUES.set(queues);
}

/// What the proxy needs to know about a delivery when its request arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryInfo {
    pub topic: String,
    pub consumer: String,
    pub message: String,
    /// This delivery's number, from 1.
    pub delivery: u32,
}

/// Where a deployment takes deliveries (`Registry::queue_target`).
#[derive(Debug, Clone)]
pub struct QueueTarget {
    /// `<project>-<deployment>.<base>`.
    pub host: String,
    pub consumers: Vec<Consumer>,
    pub max_duration: Duration,
}

/// What a receipt handle carries, signed: only its own project can use it, for its own topic and
/// consumer group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    p: String,
    d: String,
    t: String,
    g: String,
    i: String,
    /// The delivery, while this router runs it.
    k: String,
    /// The line's receipt.
    q: String,
}

/// A delivery under way: what its app has said.
#[derive(Default)]
struct Active {
    acked: AtomicBool,
    extended: AtomicBool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GroupKey {
    project: String,
    deployment: String,
    group: String,
}

#[derive(Default)]
struct Group {
    running: u32,
    parked: VecDeque<Parked>,
    /// How long a delivery takes, on average lately, in seconds.
    avg_s: f64,
}

struct Parked {
    taken: Taken,
    since: Instant,
}

/// A message taken off the line and ready to deliver.
struct Taken {
    received: Received,
    env: Envelope,
    target: QueueTarget,
    consumer: Consumer,
    /// This delivery's number.
    delivery: u32,
}

/// The project, environment and deployment of the worker an API call came from.
#[derive(Debug, Clone)]
pub struct Scope {
    pub project: String,
    pub environment: String,
    pub deployment: String,
    pub worker: String,
}

pub struct Queues {
    registry: Arc<Registry>,
    /// This process's own loopback listener, where deliveries go.
    addr: SocketAddr,
    line: Line,
    key: hmac::Key,
    /// The router's AWS region (spend) and Vercel's name for it (`ce-vqsregion`).
    region: String,
    code: &'static str,
    /// Token → delivery, from sending a delivery's request until the proxy takes it.
    pending: Mutex<HashMap<String, DeliveryInfo>>,
    active: Mutex<HashMap<String, Arc<Active>>>,
    groups: Mutex<HashMap<GroupKey, Group>>,
    slots: Arc<Semaphore>,
}

impl Queues {
    pub fn new(registry: Arc<Registry>, addr: SocketAddr, line: Line, key: hmac::Key, region: &str, inflight: usize) -> Arc<Self> {
        Arc::new(Self {
            registry,
            addr,
            line,
            key,
            region: region.to_owned(),
            code: q::region_code(region),
            pending: Mutex::default(),
            active: Mutex::default(),
            groups: Mutex::default(),
            slots: Arc::new(Semaphore::new(inflight.max(1))),
        })
    }

    /// The delivery a request to the loopback listener names, once: the proxy's half of the
    /// handover.
    pub fn take(&self, token: &str) -> Option<DeliveryInfo> {
        if token.is_empty() {
            return None;
        }
        self.pending.lock().unwrap().remove(token)
    }

    fn spend(&self, project: &str, deployment: &str, meter: Meter, quantity: u64) {
        crate::spend::ledger().add(&Owner::new(project, deployment, &self.region), meter, None, quantity);
    }

    /// SQS requests for a request of `bytes` of payload.
    fn sqs(&self, project: &str, deployment: &str, bytes: usize) {
        self.spend(project, deployment, Meter::QueueRequests, (bytes as u64).div_ceil(SQS_CHUNK).max(1));
    }

    fn event(&self, env: &Envelope, consumer: &str, event: &str, detail: &str, deliveries: u32) {
        info!(project = %env.p, deployment = %env.d, topic = %env.t, consumer, message = %env.i, event, detail, deliveries, "queue");
        if let Some(sink) = crate::sink::get() {
            sink.queue_event(&crate::sink::QueueEvent {
                project: &env.p,
                deployment: &env.d,
                topic: &env.t,
                consumer,
                message: &env.i,
                event,
                detail,
                consumers: 0,
                deliveries,
                bytes: env.len,
            });
        }
    }

    fn seal(&self, r: &Receipt) -> String {
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(r).expect("a receipt serializes"));
        let tag = hmac::sign(&self.key, body.as_bytes());
        format!("{body}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
    }

    fn open(&self, token: &str) -> Option<Receipt> {
        let (body, tag) = token.split_once('.')?;
        hmac::verify(&self.key, body.as_bytes(), &URL_SAFE_NO_PAD.decode(tag).ok()?).ok()?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
    }
}

// ---------------------------------------------------------------------------------------------
// The API, as a worker's app calls it.

/// A queue call from a worker's app (`FORKRAIL-QUEUE/1`): one HTTP/1.1 request on the connection,
/// answered as the queue service would.
pub async fn dialed(mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static, hello: PurgeHello, registry: &Registry) -> Result<(), BoxError> {
    let PurgeHello { worker_id, token } = hello;
    let Some((project, environment)) = registry.worker_scope(&worker_id, &token) else {
        return Err(format!("queue call from {worker_id}: unknown worker or bad token").into());
    };
    let deployment = worker_id.split_once('.').map(|(d, _)| forkrail_common::daemons::split(d).0.to_owned()).unwrap_or_default();
    forkrail_common::ack_preface(&mut stream).await?;
    let scope = Arc::new(Scope { project, environment, deployment, worker: worker_id });
    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
        let scope = scope.clone();
        async move {
            // Workflows' store shares the pipe (`workflow.rs`).
            let response = if req.uri().path().starts_with(crate::workflow::API_PREFIX) {
                match crate::workflow::get() {
                    Some(workflows) => workflows.clone().api(req, &scope).await,
                    None => failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "Workflows aren't on for this install."),
                }
            } else {
                match get() {
                    Some(queues) => queues.clone().api(req, &scope).await,
                    None => failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "Queues aren't on for this install."),
                }
            };
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    hyper::server::conn::http1::Builder::new().keep_alive(false).serve_connection(TokioIo::new(stream), service).await?;
    Ok(())
}

/// An answer the client reads as the queue service's error: JSON with `error`, and the code.
fn failure(status: StatusCode, code: &str, message: &str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(serde_json::json!({ "error": message }).to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(value) = HeaderValue::from_str(code) {
        response.headers_mut().insert("vqs-error-code", value);
    }
    response
}

fn json(status: StatusCode, value: serde_json::Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retryable: bool,
}

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, code: "bad_request", message: message.into(), retryable: false }
    }

    fn internal(e: impl std::fmt::Display) -> Self {
        warn!(error = %e, "queue: a call failed");
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, code: "internal", message: "The queue couldn't take that just now; try again.".into(), retryable: true }
    }

    fn response(&self) -> Response<Full<Bytes>> {
        failure(self.status, self.code, &self.message)
    }
}

/// `%xx` decoded, as `encodeURIComponent` encodes a topic.
fn decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty())
}

fn number(headers: &HeaderMap, name: &str) -> Result<Option<u64>, ApiError> {
    match header(headers, name) {
        None => Ok(None),
        Some(v) => v.parse::<u64>().map(Some).map_err(|_| ApiError::bad(format!("{name} must be a whole number of seconds"))),
    }
}

/// A message to send, as one request or one part of a batch gives it.
struct Outgoing {
    body: Bytes,
    content_type: String,
    idempotency_key: Option<String>,
    retention_s: u64,
    delay_s: u64,
}

impl Outgoing {
    fn read(headers: &HeaderMap, body: Bytes) -> Result<Self, ApiError> {
        let retention_s = number(headers, "vqs-retention-seconds")?.unwrap_or(q::DEFAULT_RETENTION_S);
        if !(q::MIN_RETENTION_S..=q::MAX_RETENTION_S).contains(&retention_s) {
            return Err(ApiError::bad(format!("Vqs-Retention-Seconds must be from {} to {}", q::MIN_RETENTION_S, q::MAX_RETENTION_S)));
        }
        let delay_s = number(headers, "vqs-delay-seconds")?.unwrap_or(0);
        if delay_s > q::MAX_DELAY_S || delay_s > retention_s {
            return Err(ApiError::bad("Vqs-Delay-Seconds can't be longer than the message's retention (7 days at most)"));
        }
        let idempotency_key = header(headers, "vqs-idempotency-key").map(str::to_owned);
        if idempotency_key.as_ref().is_some_and(|k| k.len() > MAX_IDEMPOTENCY_KEY) {
            return Err(ApiError::bad(format!("Vqs-Idempotency-Key is {MAX_IDEMPOTENCY_KEY} characters at most")));
        }
        if body.len() as u64 > q::MAX_MESSAGE_BYTES {
            return Err(ApiError { status: StatusCode::PAYLOAD_TOO_LARGE, code: "payload_too_large", message: "A message is 100 MB at most.".into(), retryable: false });
        }
        let content_type = header(headers, "content-type").unwrap_or("application/octet-stream").to_owned();
        Ok(Self { body, content_type, idempotency_key, retention_s, delay_s })
    }
}

impl Queues {
    async fn api(self: Arc<Self>, req: Request<Incoming>, scope: &Scope) -> Response<Full<Bytes>> {
        let path = req.uri().path().to_owned();
        let Some(rest) = path.strip_prefix(q::API_PREFIX) else {
            return failure(StatusCode::NOT_FOUND, "not_found", "No such call.");
        };
        let parts: Vec<&str> = rest.split('/').collect();
        let Some(topic) = decode(parts[0]).filter(|t| q::valid_topic(t)) else {
            return failure(StatusCode::BAD_REQUEST, "invalid_topic", "Not a topic name.");
        };
        let method = req.method().clone();
        let started = Instant::now();
        let (kind, response) = match (&method, &parts[1..]) {
            (&Method::POST, []) => ("send", self.send_call(req, scope, &topic).await),
            (&Method::POST, ["batch"]) => ("batch", self.batch_call(req, scope, &topic).await),
            (&Method::DELETE, ["consumer", group, "lease", handle]) => ("ack", self.ack_call(scope, &topic, group, handle).await),
            (&Method::PATCH, ["consumer", group, "lease", handle]) => ("extend", self.extend_call(req, scope, &topic, group, handle).await),
            (&Method::POST, ["consumer", _, "id", _]) => ("receive_by_id", failure(StatusCode::NOT_FOUND, "message_not_found", "Message not found.")),
            (&Method::POST, ["consumer", _]) => (
                "receive",
                failure(
                    StatusCode::NOT_IMPLEMENTED,
                    "poll_mode_unavailable",
                    "Receiving messages yourself (poll mode) isn't available on Forkrail yet. Give the topic a consumer route instead: an experimentalTriggers entry of type queue/v2beta in vercel.json.",
                ),
            ),
            _ => ("unknown", failure(StatusCode::NOT_FOUND, "not_found", "No such call.")),
        };
        debug!(worker = %scope.worker, project = %scope.project, %topic, kind, status = response.status().as_u16(), ms = started.elapsed().as_millis() as u64, "queue call");
        response
    }

    async fn read_body(req: Request<Incoming>) -> Result<(HeaderMap, Bytes), ApiError> {
        let (parts, body) = req.into_parts();
        match Limited::new(body, MAX_CALL_BYTES as usize).collect().await {
            Ok(collected) => Ok((parts.headers, collected.to_bytes())),
            Err(e) if e.downcast_ref::<http_body_util::LengthLimitError>().is_some() => {
                Err(ApiError { status: StatusCode::PAYLOAD_TOO_LARGE, code: "payload_too_large", message: "A message is 100 MB at most.".into(), retryable: false })
            }
            Err(e) => Err(ApiError::bad(format!("reading the request failed: {e}"))),
        }
    }

    /// The deployment a send from `scope` goes to: its own, or with `follow` routing from
    /// production, the project's production now.
    fn send_target(&self, scope: &Scope, headers: &HeaderMap) -> Result<(String, QueueTarget), ApiError> {
        let follow = header(headers, "vqs-routing").is_some_and(|r| r.eq_ignore_ascii_case("follow"));
        // Another deployment named (`Vqs-Deployment-Id`, as a workflow run sends its next step to
        // the deployment it started on): one of the same project and environment only.
        let named = header(headers, "vqs-deployment-id").filter(|d| !d.is_empty() && *d != scope.deployment);
        let deployment = match (named, follow && scope.environment == "production") {
            (Some(named), _) => match self.registry.deployment_scope(named) {
                Some((project, environment)) if project == scope.project && environment == scope.environment => named.to_owned(),
                _ => return Err(ApiError { status: StatusCode::NOT_FOUND, code: "deployment_not_found", message: "That deployment isn't this project's, or can't take messages anymore.".into(), retryable: false }),
            },
            (None, true) => self.registry.production_of(&scope.project).unwrap_or_else(|| scope.deployment.clone()),
            (None, false) => scope.deployment.clone(),
        };
        match self.registry.queue_target(&scope.project, &deployment) {
            Some(target) => Ok((deployment, target)),
            None => Err(ApiError { status: StatusCode::NOT_FOUND, code: "deployment_not_found", message: "This deployment can't take messages anymore.".into(), retryable: false }),
        }
    }

    async fn send_call(&self, req: Request<Incoming>, scope: &Scope, topic: &str) -> Response<Full<Bytes>> {
        let result = async {
            if let Some(why) = crate::budgets::paused(&scope.project) {
                return Err(paused(why.name()));
            }
            let (headers, body) = Self::read_body(req).await?;
            let outgoing = Outgoing::read(&headers, body)?;
            let (deployment, target) = self.send_target(scope, &headers)?;
            self.send(scope, &deployment, &target, topic, outgoing).await
        }
        .await;
        match result {
            Ok(id) => json(StatusCode::OK, serde_json::json!({ "messageId": id })),
            Err(e) => e.response(),
        }
    }

    async fn batch_call(&self, req: Request<Incoming>, scope: &Scope, topic: &str) -> Response<Full<Bytes>> {
        if let Some(why) = crate::budgets::paused(&scope.project) {
            return paused(why.name()).response();
        }
        let (headers, body) = match Self::read_body(req).await {
            Ok(read) => read,
            Err(e) => return e.response(),
        };
        let Some(boundary) = header(&headers, "content-type").and_then(boundary_of) else {
            return failure(StatusCode::BAD_REQUEST, "bad_request", "A batch is multipart/mixed with a boundary.");
        };
        let parts = match multipart(&body, &boundary) {
            Some(parts) if (1..=q::MAX_BATCH).contains(&parts.len()) => parts,
            Some(_) => return failure(StatusCode::BAD_REQUEST, "bad_request", "A batch has 1 to 100 messages."),
            None => return failure(StatusCode::BAD_REQUEST, "bad_request", "The batch couldn't be read."),
        };
        let (deployment, target) = match self.send_target(scope, &headers) {
            Ok(found) => found,
            Err(e) => return e.response(),
        };
        let mut results = Vec::with_capacity(parts.len());
        for (part_headers, part_body) in parts {
            let sent = match Outgoing::read(&part_headers, part_body) {
                Ok(outgoing) => self.send(scope, &deployment, &target, topic, outgoing).await,
                Err(e) => Err(e),
            };
            results.push(match sent {
                Ok(id) => serde_json::json!({ "status": "sent", "messageId": id }),
                Err(e) => serde_json::json!({ "status": "failed", "statusCode": e.status.as_u16(), "error": e.message, "retryable": e.retryable }),
            });
        }
        json(StatusCode::OK, serde_json::json!({ "results": results }))
    }

    /// Send one message from `scope` to `deployment`'s consumers of `topic`: its id.
    async fn send(&self, scope: &Scope, deployment: &str, target: &QueueTarget, topic: &str, out: Outgoing) -> Result<String, ApiError> {
        let (project, from) = (scope.project.as_str(), scope.deployment.as_str());
        let now = unix_ms();
        let id = q::message_id(now);
        let mut ops = q::operations(out.body.len() as u64);
        if let Some(key) = &out.idempotency_key {
            ops *= 2;
            let until = now / 1000 + out.retention_s.min(IDEMPOTENCY_MAX_S);
            let claimed = self.line.claim(&format!("{project}/{}/{topic}/{key}", scope.environment), &id, until).await;
            self.spend(project, from, Meter::TableWrites, 1);
            match claimed {
                Ok(None) => {}
                Ok(Some(first)) => {
                    self.spend(project, from, Meter::QueueOperations, ops);
                    return Ok(first);
                }
                Err(e) => return Err(ApiError::internal(e)),
            }
        }
        self.spend(project, from, Meter::QueueOperations, ops);
        let consumers: Vec<&Consumer> = target.consumers.iter().filter(|c| c.takes(topic)).collect();
        let mut env = Envelope {
            v: 1,
            p: project.to_owned(),
            d: deployment.to_owned(),
            t: topic.to_owned(),
            g: String::new(),
            i: id.clone(),
            ct: out.content_type.clone(),
            at: now,
            exp: now + out.retention_s * 1000,
            nb: 0,
            n: 0,
            h: 0,
            b: None,
            s: None,
            len: out.body.len() as u64,
        };
        // A send's row names its consumers, one a line: each one's copies are counted from it.
        let row = |event: &str, consumers: &[&Consumer]| {
            if let Some(sink) = crate::sink::get() {
                let names = consumers.iter().map(|c| c.group.as_str()).collect::<Vec<_>>().join("\n");
                sink.queue_event(&crate::sink::QueueEvent {
                    project,
                    deployment,
                    topic,
                    consumer: &names,
                    message: &id,
                    event,
                    detail: "",
                    consumers: consumers.len() as u32,
                    deliveries: 0,
                    bytes: out.body.len() as u64,
                });
            }
        };
        if consumers.is_empty() {
            debug!(%project, %deployment, %topic, message = %id, "queue: a message no consumer takes");
            row("no_consumer", &[]);
            return Ok(id);
        }
        // Due later than the line holds back: Scheduler's input is small, so the body waits in
        // the bucket unless it's tiny.
        let longest = consumers.iter().map(|c| out.delay_s.max(u64::from(c.initial_delay_s.unwrap_or(0)))).max().unwrap_or(0);
        let inline_max = if longest > crate::queue_line::MAX_DELAY_S { LATER_INLINE_MAX } else { INLINE_MAX };
        if out.body.len() > inline_max {
            let key = format!("queue/{project}/{id}");
            self.line.keep(&key, out.body.clone()).await.map_err(ApiError::internal)?;
            self.spend(project, from, Meter::S3Put, 1);
            env.s = Some(key);
        } else {
            env.b = Some(STANDARD.encode(&out.body));
        }
        for consumer in &consumers {
            env.g = consumer.group.clone();
            let delay_s = out.delay_s.max(u64::from(consumer.initial_delay_s.unwrap_or(0)));
            self.put(&env, delay_s, from).await.map_err(ApiError::internal)?;
        }
        row("sent", &consumers);
        Ok(id)
    }

    /// Put `env` on the line, delivered no sooner than `delay_s` from now: through Scheduler when
    /// that's later than SQS holds a message back. Spend goes to `deployment`, who asked.
    async fn put(&self, env: &Envelope, delay_s: u64, deployment: &str) -> Result<(), BoxError> {
        if delay_s > crate::queue_line::MAX_DELAY_S {
            let mut later = env.clone();
            later.nb = unix_ms() + delay_s * 1000;
            let body = later.json();
            let at = later.nb / 1000 - SCHEDULER_LATE_S;
            let name = schedule_name(&later.i, &later.g, later.n + later.h);
            self.line.later(&name, at, &body).await?;
            self.spend(&env.p, deployment, Meter::SchedulerRuns, 1);
            // Scheduler sends it to SQS by when it's due; `arrived` holds it for what's left.
            self.sqs(&env.p, deployment, body.len());
            return Ok(());
        }
        let body = env.json();
        self.line.put(&body, delay_s, &env.group()).await?;
        self.sqs(&env.p, deployment, body.len());
        Ok(())
    }

    /// The receipt handle in a URL, opened and checked against the call's scope.
    fn receipt(&self, scope: &Scope, topic: &str, group: &str, handle: &str) -> Result<Receipt, ApiError> {
        let handle = decode(handle).unwrap_or_default();
        let Some(receipt) = self.open(&handle) else {
            return Err(ApiError::bad("Missing or invalid receipt handle"));
        };
        let group = decode(group).unwrap_or_default();
        if receipt.p != scope.project || receipt.t != topic || receipt.g != group {
            return Err(ApiError { status: StatusCode::FORBIDDEN, code: "forbidden", message: "That receipt handle isn't this project's, topic's and consumer's.".into(), retryable: false });
        }
        Ok(receipt)
    }

    async fn ack_call(&self, scope: &Scope, topic: &str, group: &str, handle: &str) -> Response<Full<Bytes>> {
        let receipt = match self.receipt(scope, topic, group, handle) {
            Ok(r) => r,
            Err(e) => return e.response(),
        };
        let done = self.line.done(&receipt.q).await;
        self.sqs(&receipt.p, &receipt.d, 1);
        self.spend(&receipt.p, &receipt.d, Meter::QueueOperations, 1);
        match done {
            Ok(()) => {
                if let Some(active) = self.active.lock().unwrap().get(&receipt.k) {
                    active.acked.store(true, Ordering::Relaxed);
                }
                Response::builder().status(StatusCode::NO_CONTENT).body(Full::new(Bytes::new())).expect("a plain response")
            }
            Err(e) if stale(&e) => failure(StatusCode::CONFLICT, "receipt_expired", "That lease has ended: the message went back on the queue or was handled already."),
            Err(e) => ApiError::internal(e).response(),
        }
    }

    async fn extend_call(&self, req: Request<Incoming>, scope: &Scope, topic: &str, group: &str, handle: &str) -> Response<Full<Bytes>> {
        let receipt = match self.receipt(scope, topic, group, handle) {
            Ok(r) => r,
            Err(e) => return e.response(),
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Change {
            visibility_timeout_seconds: u64,
        }
        let change = match Self::read_body(req).await.map(|(_, body)| serde_json::from_slice::<Change>(&body)) {
            Ok(Ok(change)) if change.visibility_timeout_seconds <= q::MAX_LEASE_S => change,
            Ok(Ok(_)) => return failure(StatusCode::BAD_REQUEST, "bad_request", "visibilityTimeoutSeconds is 0 to 3600."),
            Ok(Err(_)) => return failure(StatusCode::BAD_REQUEST, "bad_request", "Expected {\"visibilityTimeoutSeconds\": <seconds>}."),
            Err(e) => return e.response(),
        };
        let hidden = self.line.hide(&receipt.q, change.visibility_timeout_seconds).await;
        self.sqs(&receipt.p, &receipt.d, 1);
        self.spend(&receipt.p, &receipt.d, Meter::QueueOperations, 1);
        match hidden {
            Ok(()) => {
                if let Some(active) = self.active.lock().unwrap().get(&receipt.k) {
                    active.extended.store(true, Ordering::Relaxed);
                }
                json(StatusCode::OK, serde_json::json!({}))
            }
            Err(e) if stale(&e) => failure(StatusCode::CONFLICT, "receipt_expired", "That lease has ended: the message went back on the queue or was handled already."),
            Err(e) => ApiError::internal(e).response(),
        }
    }
}

fn paused(why: &str) -> ApiError {
    ApiError {
        status: StatusCode::FORBIDDEN,
        code: "project_paused",
        message: format!("This project is paused ({why}), so it can't send messages until it's resumed."),
        retryable: false,
    }
}

/// Whether the line refused a receipt as no longer valid.
fn stale(e: &BoxError) -> bool {
    let text = e.to_string();
    text.contains("ReceiptHandleIsInvalid") || text.contains("receipt expired") || text.contains("MessageNotInflight")
}

/// A Scheduler schedule's name for a message's copy: unique to it and the try, 64 characters at
/// most.
fn schedule_name(id: &str, group: &str, n: u32) -> String {
    use sha2::Digest as _;
    let hash = forkrail_common::hex(&sha2::Sha256::digest(group.as_bytes()));
    format!("q-{}-{}-{n}", id.trim_start_matches("msg_"), &hash[..16])
}

/// `boundary=` of a `multipart/mixed` content type.
fn boundary_of(content_type: &str) -> Option<String> {
    let (kind, params) = content_type.split_once(';')?;
    if !kind.trim().eq_ignore_ascii_case("multipart/mixed") {
        return None;
    }
    params.split(';').find_map(|p| {
        let (name, value) = p.trim().split_once('=')?;
        name.trim().eq_ignore_ascii_case("boundary").then(|| value.trim().trim_matches('"').to_owned())
    })
}

/// The parts of a multipart body: each one's headers and body.
fn multipart(body: &[u8], boundary: &str) -> Option<Vec<(HeaderMap, Bytes)>> {
    let delimiter = format!("--{boundary}");
    let find = |hay: &[u8], needle: &[u8], from: usize| hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| i + from);
    let mut at = find(body, delimiter.as_bytes(), 0)? + delimiter.len();
    let mut parts = Vec::new();
    loop {
        // `--` ends the body; otherwise the line ends and a part starts.
        if body.get(at..at + 2) == Some(b"--") {
            return Some(parts);
        }
        at = find(body, b"\r\n", at)? + 2;
        let head_end = find(body, b"\r\n\r\n", at).filter(|end| *end >= at);
        let (headers, body_start) = match (head_end, body.get(at..at + 2)) {
            // No headers at all: the blank line comes first.
            (_, Some(b"\r\n")) => (HeaderMap::new(), at + 2),
            (Some(end), _) => {
                let mut headers = HeaderMap::new();
                for line in std::str::from_utf8(&body[at..end]).ok()?.split("\r\n") {
                    let (name, value) = line.split_once(':')?;
                    let name = hyper::header::HeaderName::from_bytes(name.trim().as_bytes()).ok()?;
                    headers.append(name, HeaderValue::from_str(value.trim()).ok()?);
                }
                (headers, end + 4)
            }
            _ => return None,
        };
        let next = find(body, format!("\r\n{delimiter}").as_bytes(), body_start)?;
        parts.push((headers, Bytes::copy_from_slice(&body[body_start..next])));
        at = next + 2 + delimiter.len();
    }
}

// ---------------------------------------------------------------------------------------------
// Deliveries.

impl Queues {
    /// Take messages off the line until `stop`, while this router has room for their deliveries.
    pub async fn poll(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        info!("queues: polling");
        let mut warned: Option<Instant> = None;
        loop {
            // No deployment takes deliveries: nothing to take, so no request is made for nothing.
            // A message left from a deployment since deleted waits until one does (and is then
            // put with the others given up on), or until the line's own retention ends.
            if !self.registry.takes_deliveries() {
                tokio::select! {
                    _ = tokio::time::sleep(IDLE_LOOK) => continue,
                    _ = stop.wait_for(|s| *s) => break,
                }
            }
            // Room first: messages are taken only as fast as they can be delivered.
            let room = tokio::select! {
                permit = self.slots.clone().acquire_owned() => permit.expect("never closed"),
                _ = stop.wait_for(|s| *s) => break,
            };
            let max = (self.slots.available_permits() + 1).min(10) as i32;
            drop(room);
            let received = tokio::select! {
                r = self.line.take(max, WAIT_S, LEASE_S as i32) => r,
                _ = stop.wait_for(|s| *s) => break,
            };
            match received {
                Ok(messages) => {
                    if warned.take().is_some() {
                        info!("queues: polling works again");
                    }
                    for m in messages {
                        self.clone().arrived(m).await;
                    }
                }
                Err(e) => {
                    if warned.is_none_or(|at| at.elapsed() >= WARN_EVERY) {
                        warn!(error = %e, "queues: taking messages failed");
                        warned = Some(Instant::now());
                    }
                    tokio::time::sleep(RETRY_AFTER).await;
                }
            }
        }
        info!("queues: stopped polling");
    }

    /// Messages waiting for a slot that have waited long: back on the line before their lease
    /// ends, every few seconds until `stop`.
    pub async fn tend(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                _ = stop.wait_for(|s| *s) => return,
            }
            let stale: Vec<(Taken, f64)> = {
                let mut groups = self.groups.lock().unwrap();
                let mut stale = Vec::new();
                for group in groups.values_mut() {
                    let wait = group.avg_s * (group.parked.len() as f64 + f64::from(group.running));
                    while group.parked.front().is_some_and(|p| p.since.elapsed() >= PARKED_FOR) {
                        stale.push((group.parked.pop_front().expect("checked").taken, wait));
                    }
                }
                groups.retain(|_, g| g.running > 0 || !g.parked.is_empty());
                stale
            };
            for (taken, wait) in stale {
                self.bounce(taken, wait).await;
            }
        }
    }

    /// A message taken off the line: delivered now, kept waiting, put back or let go.
    async fn arrived(self: Arc<Self>, m: Received) {
        let env = match serde_json::from_str::<Envelope>(&m.body) {
            Ok(env) if env.v == 1 => env,
            Ok(env) => {
                warn!(version = env.v, "queues: a message of another version");
                return;
            }
            Err(e) => {
                warn!(error = %e, "queues: a message that isn't one; dropped");
                let _ = self.line.done(&m.receipt).await;
                return;
            }
        };
        // Taking it is the project's spend, as SQS bills it.
        self.sqs(&env.p, &env.d, m.body.len());
        let now = unix_ms();
        let made = env.n + m.receives.saturating_sub(1);
        if env.exp <= now {
            self.let_go(&m, &env, "expired", "its retention ended", made).await;
            return;
        }
        // Due later still (a long delay's message, up to SCHEDULER_LATE_S early): back with the
        // time left.
        if env.nb > now + 1000 {
            let mut again = env.clone();
            again.n = made;
            if self.put(&again, (env.nb - now).div_ceil(1000), &env.d).await.is_ok() {
                self.done(&m, &env).await;
            }
            return;
        }
        let Some(target) = self.registry.queue_target(&env.p, &env.d) else {
            self.let_go(&m, &env, "deployment_gone", "the deployment was deleted", made).await;
            return;
        };
        let Some(consumer) = target.consumers.iter().find(|c| c.group == env.g && c.takes(&env.t)).cloned() else {
            self.let_go(&m, &env, "consumer_gone", "the deployment has no such consumer", made).await;
            return;
        };
        if consumer.max_deliveries.is_some_and(|max| made >= max) {
            self.let_go(&m, &env, "gave_up", "maxDeliveries reached", made).await;
            return;
        }
        if crate::budgets::paused(&env.p).is_some() {
            let _ = self.line.hide(&m.receipt, PAUSED_WAIT_S).await;
            self.sqs(&env.p, &env.d, 1);
            return;
        }
        let taken = Taken { received: m, env, target, consumer, delivery: made + 1 };
        let Some(max) = taken.consumer.max_concurrency else {
            self.start(taken);
            return;
        };
        let key = GroupKey { project: taken.env.p.clone(), deployment: taken.env.d.clone(), group: taken.env.g.clone() };
        enum Then {
            Start(Taken),
            Bounce(Taken, f64),
            Parked,
        }
        let then = {
            let mut groups = self.groups.lock().unwrap();
            let group = groups.entry(key).or_default();
            if group.running < max {
                group.running += 1;
                Then::Start(taken)
            } else if group.parked.len() < PARKED_PER_GROUP {
                group.parked.push_back(Parked { taken, since: Instant::now() });
                Then::Parked
            } else {
                let wait = group.avg_s.max(1.0) * (group.parked.len() as f64 + f64::from(group.running)) / f64::from(max);
                Then::Bounce(taken, wait)
            }
        };
        match then {
            Then::Start(taken) => self.start(taken),
            Then::Bounce(taken, wait) => self.bounce(taken, wait).await,
            Then::Parked => {}
        }
    }

    /// Back on the line for about `wait_s`, the wait ahead of it: as a new copy, so its
    /// deliveries stay counted right.
    async fn bounce(&self, taken: Taken, wait_s: f64) {
        let mut again = taken.env.clone();
        again.n = taken.delivery - 1;
        again.h += 1;
        let delay = (wait_s.ceil() as u64).clamp(2, crate::queue_line::MAX_DELAY_S);
        if self.put(&again, delay, &taken.env.d).await.is_ok() {
            self.done(&taken.received, &taken.env).await;
        }
    }

    async fn done(&self, m: &Received, env: &Envelope) {
        if let Err(e) = self.line.done(&m.receipt).await {
            debug!(error = %e, message = %env.i, "queues: letting a message go failed");
        }
        self.sqs(&env.p, &env.d, 1);
    }

    async fn let_go(&self, m: &Received, env: &Envelope, event: &str, detail: &str, made: u32) {
        // Given up on, it's kept for the dashboard to send again (control's `queues`), before it
        // leaves the line: a copy that can't be kept goes again shortly instead. A deleted
        // deployment's too: restored, its messages (a workflow's waiting runs) can go again.
        if matches!(event, "gave_up" | "expired" | "deployment_gone") {
            let at = unix_ms();
            let record = q::GaveUp { env: env.clone(), at, attempts: made, why: event.to_owned(), error: detail.to_owned() };
            let key = q::gave_up_key(&env.p, &env.t, &env.i, &env.g, at);
            let body = Bytes::from(serde_json::to_vec(&record).expect("a record serializes"));
            if let Err(e) = self.line.keep(&key, body).await {
                warn!(error = %e, message = %env.i, "queues: keeping a message given up on failed; it goes again shortly");
                let _ = self.line.hide(&m.receipt, 30).await;
                return;
            }
            self.spend(&env.p, &env.d, Meter::S3Put, 1);
        }
        self.done(m, env).await;
        self.event(env, &env.g, event, detail, made);
    }

    /// Deliver `taken` in the background, with a slot of this router's.
    fn start(self: &Arc<Self>, taken: Taken) {
        let queues = self.clone();
        tokio::spawn(async move {
            let permit = queues.slots.clone().acquire_owned().await.expect("never closed");
            let key = taken.consumer.max_concurrency.map(|_| GroupKey { project: taken.env.p.clone(), deployment: taken.env.d.clone(), group: taken.env.g.clone() });
            let started = Instant::now();
            queues.deliver(taken).await;
            drop(permit);
            if let Some(key) = key {
                let next = {
                    let mut groups = queues.groups.lock().unwrap();
                    let group = groups.entry(key).or_default();
                    group.avg_s = if group.avg_s == 0.0 { started.elapsed().as_secs_f64() } else { group.avg_s * 0.8 + started.elapsed().as_secs_f64() * 0.2 };
                    match group.parked.pop_front() {
                        Some(parked) => Some(parked.taken),
                        None => {
                            group.running = group.running.saturating_sub(1);
                            None
                        }
                    }
                };
                // The slot passes to the next waiting message as it is.
                if let Some(next) = next {
                    queues.start(next);
                }
            }
        });
    }

    async fn deliver(self: &Arc<Self>, taken: Taken) {
        let Taken { received, env, target, consumer, delivery } = taken;
        let body = match (&env.b, &env.s) {
            (Some(b), _) => match STANDARD.decode(b) {
                Ok(body) => Bytes::from(body),
                Err(_) => {
                    self.let_go(&received, &env, "unreadable", "the message's body couldn't be read", delivery - 1).await;
                    return;
                }
            },
            (None, Some(key)) => match self.line.fetch(key).await {
                Ok(body) => {
                    self.spend(&env.p, &env.d, Meter::S3Get, 1);
                    body
                }
                Err(e) => {
                    warn!(error = %e, message = %env.i, "queues: reading a message's body failed; it goes again shortly");
                    let _ = self.line.hide(&received.receipt, 30).await;
                    return;
                }
            },
            (None, None) => Bytes::new(),
        };
        let ops = q::operations(body.len() as u64) * if consumer.max_concurrency.is_some() { 2 } else { 1 };
        self.spend(&env.p, &env.d, Meter::QueueOperations, ops);
        let k = forkrail_common::random_hex(8);
        let handle = self.seal(&Receipt { p: env.p.clone(), d: env.d.clone(), t: env.t.clone(), g: env.g.clone(), i: env.i.clone(), k: k.clone(), q: received.receipt.clone() });
        let active = Arc::new(Active::default());
        self.active.lock().unwrap().insert(k.clone(), active.clone());
        let token = forkrail_common::random_hex(16);
        let info = DeliveryInfo { topic: env.t.clone(), consumer: env.g.clone(), message: env.i.clone(), delivery };
        self.pending.lock().unwrap().insert(token.clone(), info);
        let deadline = SystemTime::now() + Duration::from_secs(LEASE_S);
        let created = rfc3339_ms(env.at);
        let expires = rfc3339_ms(env.exp);
        let visibility = rfc3339_ms(deadline.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or_default());
        let headers = q::delivery_headers(&q::Delivery {
            topic: &env.t,
            group: &env.g,
            message_id: &env.i,
            receipt_handle: &handle,
            delivery_count: delivery,
            created_at: &created,
            expires_at: &expires,
            visibility_deadline: &visibility,
            region: self.code,
        });
        let content_type = if env.ct.is_empty() { "application/octet-stream" } else { env.ct.as_str() };
        let request = self.send_request(&target.host, &consumer.path, &token, headers, content_type, body);
        tokio::pin!(request);
        let limit = tokio::time::sleep(target.max_duration + DELIVERY_GRACE);
        tokio::pin!(limit);
        // While it runs and its app hasn't extended the lease itself, the router does.
        let result = loop {
            tokio::select! {
                r = &mut request => break Some(r),
                _ = &mut limit => break None,
                _ = tokio::time::sleep(HEARTBEAT) => {
                    if !active.extended.load(Ordering::Relaxed) && !active.acked.load(Ordering::Relaxed) {
                        let _ = self.line.hide(&received.receipt, LEASE_S).await;
                        self.sqs(&env.p, &env.d, 1);
                    }
                }
            }
        };
        if self.take(&token).is_some() {
            warn!(project = %env.p, topic = %env.t, message = %env.i, "a delivery's request never reached the proxy");
        }
        self.active.lock().unwrap().remove(&k);
        let (acked, extended) = (active.acked.load(Ordering::Relaxed), active.extended.load(Ordering::Relaxed));
        let status = match &result {
            Some(Ok(status)) => Some(*status),
            Some(Err(e)) => {
                debug!(error = %e, message = %env.i, "queues: a delivery's request failed");
                None
            }
            None => None,
        };
        let ok = status.is_some_and(|s| (200..300).contains(&s));
        match (acked, ok, extended) {
            // Acknowledged: gone from the line already.
            (true, _, _) => self.event(&env, &env.g, "done", "", delivery),
            // Answered well after asking for a retry (`handleCallback`'s retry directive): it
            // comes back when the app said.
            (false, true, true) => {}
            // Answered well by a route that doesn't acknowledge: done.
            (false, true, false) => {
                self.done(&received, &env).await;
                self.event(&env, &env.g, "done", "", delivery);
            }
            // Failed: again after the consumer's delay, unless that was its last.
            (false, false, _) => {
                if consumer.max_deliveries.is_some_and(|max| delivery >= max) {
                    let detail = format!("maxDeliveries reached; the last answer was {}", status.map_or("none".to_owned(), |s| s.to_string()));
                    self.let_go(&received, &env, "gave_up", &detail, delivery).await;
                } else if env.exp <= unix_ms() {
                    self.let_go(&received, &env, "expired", "its retention ended", delivery).await;
                } else {
                    let _ = self.line.hide(&received.receipt, retry_delay(&consumer, delivery)).await;
                    self.sqs(&env.p, &env.d, 1);
                }
            }
        }
    }

    /// A delivery's request to the loopback listener: its status once the whole answer came.
    async fn send_request(&self, host: &str, path: &str, token: &str, headers: Vec<(&'static str, String)>, content_type: &str, body: Bytes) -> Result<u16, BoxError> {
        let mut req = Request::builder().method(Method::POST).uri(path).header(HOST, host).header(USER_AGENT, USER_AGENT_VALUE).header(DELIVERY_HEADER, token).header(CONTENT_TYPE, content_type).header(CONTENT_LENGTH, body.len());
        for (name, value) in headers {
            if let Ok(value) = HeaderValue::from_str(&value) {
                req = req.header(name, value);
            }
        }
        let req = req.body(Full::new(body))?;
        let tcp = TcpStream::connect(self.addr).await?;
        tcp.set_nodelay(true)?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let response = sender.send_request(req).await?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        while let Some(frame) = body.frame().await {
            frame?;
        }
        Ok(status)
    }
}

/// Seconds before delivery `delivery` (just failed) goes again: the consumer's delay, backing off
/// past `BACKOFF_AFTER` deliveries to an hour at most.
fn retry_delay(consumer: &Consumer, delivery: u32) -> u64 {
    let wanted = u64::from(consumer.retry_after_s());
    if delivery <= BACKOFF_AFTER {
        return wanted;
    }
    let backoff = 60u64.saturating_mul(1 << (delivery - BACKOFF_AFTER).min(6));
    wanted.max(backoff).min(MAX_BACKOFF_S)
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or_default()
}

/// Unix ms as RFC 3339 with milliseconds, UTC.
fn rfc3339_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn consumer(retry: Option<u32>) -> Consumer {
        Consumer {
            path: "/api/q".into(),
            group: "api_Sq".into(),
            topic: "orders".into(),
            file: String::new(),
            retry_after_s: retry,
            initial_delay_s: None,
            max_deliveries: None,
            max_concurrency: None,
        }
    }

    #[test]
    fn times() {
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(1_798_000_000_123), "2026-12-23T04:26:40.123Z");
    }

    #[test]
    fn retries_back_off_past_32() {
        let c = consumer(Some(5));
        assert_eq!(retry_delay(&c, 1), 5);
        assert_eq!(retry_delay(&c, 32), 5);
        assert_eq!(retry_delay(&c, 33), 120);
        assert_eq!(retry_delay(&c, 40), 3600);
        assert_eq!(retry_delay(&consumer(None), 3), 60);
    }

    #[test]
    fn topics_decode() {
        assert_eq!(decode("orders%2Fnew").as_deref(), Some("orders/new"));
        assert_eq!(decode("__wkf_workflow_x").as_deref(), Some("__wkf_workflow_x"));
        assert_eq!(decode("bad%2"), None);
    }

    #[test]
    fn receipts_are_signed() {
        let queues = test_queues();
        let r = Receipt { p: "shop".into(), d: "d1".into(), t: "orders".into(), g: "g".into(), i: "msg_1".into(), k: "k".into(), q: "1:1".into() };
        let sealed = queues.seal(&r);
        assert_eq!(queues.open(&sealed), Some(r.clone()));
        // Changed in any way, it's refused.
        let (body, tag) = sealed.split_once('.').unwrap();
        let mut forged = Receipt { p: "other".into(), ..r };
        forged.q = "1:1".into();
        let forged_body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert_eq!(queues.open(&format!("{forged_body}.{tag}")), None);
        assert_eq!(queues.open(body), None);
    }

    #[test]
    fn multipart_batches() {
        let body = b"--vqs-1\r\nContent-Type: application/json\r\nVqs-Idempotency-Key: a\r\n\r\n{\"n\":1}\r\n--vqs-1\r\ncontent-type: text/plain\r\n\r\ntwo\r\nlines\r\n--vqs-1--\r\n";
        let parts = multipart(body, "vqs-1").unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].0.get("vqs-idempotency-key").unwrap(), "a");
        assert_eq!(&parts[0].1[..], b"{\"n\":1}");
        assert_eq!(&parts[1].1[..], b"two\r\nlines");
        assert_eq!(boundary_of("multipart/mixed; boundary=vqs-1").as_deref(), Some("vqs-1"));
        assert_eq!(boundary_of("application/json"), None);
        assert!(multipart(b"--vqs-1\r\nbroken", "vqs-1").is_none());
    }

    #[test]
    fn schedule_names_fit() {
        let name = schedule_name(&q::message_id(1_798_000_000_000), "a_very_long_group_name_that_goes_on_and_on_and_on", 7);
        assert!(name.len() <= 64, "{name}");
        assert!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    }

    #[test]
    fn envelopes_stay_small() {
        let env = Envelope {
            v: 1,
            p: "shop".into(),
            d: "d1".into(),
            t: "orders".into(),
            g: "g".into(),
            i: "msg_1".into(),
            ct: String::new(),
            at: 1,
            exp: 2,
            nb: 0,
            n: 0,
            h: 0,
            b: Some("e30=".into()),
            s: None,
            len: 2,
        };
        let json = env.json();
        assert!(!json.contains("\"nb\"") && !json.contains("\"s\""), "{json}");
        assert_eq!(serde_json::from_str::<Envelope>(&json).unwrap(), env);
        assert_eq!(env.group(), "p-shop");
    }

    #[tokio::test]
    async fn a_message_that_comes_early_waits_for_its_time() {
        let queues = test_queues();
        let now = unix_ms();
        let env = Envelope { v: 1, p: "shop".into(), d: "d1".into(), t: "orders".into(), g: "g".into(), i: "msg_1".into(), ct: String::new(), at: now, exp: now + 60_000, nb: now + 1500, n: 0, h: 0, b: Some("e30=".into()), s: None, len: 2 };
        queues.line.put(&env.json(), 0, "p-shop").await.unwrap();
        let early = queues.line.take(1, 0, 30).await.unwrap().remove(0);
        queues.clone().arrived(early).await;
        // Back on the line once, as it was, and not before it's due.
        assert!(queues.line.take(1, 0, 30).await.unwrap().is_empty());
        let due = queues.line.take(10, 5, 30).await.unwrap();
        assert!(unix_ms() >= env.nb);
        assert_eq!(due.iter().map(|m| serde_json::from_str::<Envelope>(&m.body).unwrap()).collect::<Vec<_>>(), [env]);
    }

    pub(super) fn test_queues() -> Arc<Queues> {
        let registry = crate::registry::Registry::new(None, crate::registry::Backend::Local(std::path::PathBuf::new()), crate::pool::tests::single(), None, Some("forkrail.test".into()));
        Queues::new(registry, "127.0.0.1:9".parse().unwrap(), Line::Memory(Default::default()), hmac::Key::new(hmac::HMAC_SHA256, b"test"), "us-east-1", 4)
    }
}
