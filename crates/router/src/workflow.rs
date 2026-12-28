//! Workflows' store: what the `workflow` SDK keeps of a run (its events, steps, hooks, waits and
//! streams) for our World, `crates/runtime/src/workflow-world.mjs`. The World runs in the app's
//! function and calls here through the runtime as its deployment, on the queue's pipe
//! (`FORKRAIL-QUEUE/1`, `queue::dialed`) under [`API_PREFIX`].
//!
//! The store itself knows nothing of workflows: items under a partition and a sort key, each with
//! a version. A write changes several at once and holds only if each is still at the version the
//! World read, or still missing; else it answers 409 and the World reads again. What the SDK's
//! rules make of the items is the World's. The items are kept in DynamoDB
//! (`FORKRAIL_WORKFLOW_TABLE`, a transaction a write), or in this process with
//! `FORKRAIL_QUEUE=memory`, for tests.
//!
//! Every partition is put under the caller's project and environment here: a call reaches only its
//! own project's runs, and production's apart from previews'.
//!
//! Items live 400 days from their last write (a run may sleep for a year); a run's items are kept
//! a week once it ends (`finish`), for the dashboard to show. Spend: DynamoDB's
//! write and read units as it bills them, and for Usage as Vercel counts them the events written
//! (`workflow_events`), the bytes written (`workflow_bytes`) and, as a run ends, what it kept for
//! how long (`workflow_storage_mb_h`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use forkrail_common::prices::Meter;
use crate::spend::Owner;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::queue::Scope;
use crate::BoxError;

/// Where the World's calls go on the pipe (`https://<region>.vercel-queue.com/forkrail/v1/workflow/<call>`).
pub const API_PREFIX: &str = "/forkrail/v1/workflow/";
/// A value's size at most: DynamoDB keeps an item of 400 KB, names and numbers included.
pub const MAX_VALUE: usize = 350 * 1024;
/// A partition's or sort key's length at most, before the project's prefix.
const MAX_KEY: usize = 512;
/// Items one call reads or writes at most (DynamoDB's transaction and batch-read limits).
const MAX_ITEMS: usize = 100;
/// Items a query returns at most.
const MAX_QUERY: usize = 10_000;
/// A call's body at most.
const MAX_CALL_BYTES: usize = 8 << 20;
/// How long items live after their last write: longer than the longest sleep a run takes in one
/// go (the SDK's hops start again each time one ends).
pub const LIVE_S: u64 = 400 * 86_400;
/// How long a finished run is kept, for the dashboard to show.
pub const KEPT_S: u64 = 7 * 86_400;
/// DynamoDB's units: a write unit per 1 KB of item (two in a transaction), a read unit per 4 KB
/// (strongly consistent).
const WRITE_UNIT: u64 = 1024;
const READ_UNIT: u64 = 4096;
/// Bytes DynamoDB adds to each item's value for its names, keys and numbers, about.
const ITEM_OVERHEAD: u64 = 100;
/// A run's head, in its partition: written new as the run starts.
const HEAD: &str = "h";
/// Event kinds the router's log names for one write, at most.
const LOGGED_KINDS: usize = 8;
/// Items whose expiry `finish` and `touch` move at once.
const RETIME_AT_ONCE: usize = 16;

static WORKFLOWS: OnceLock<Arc<Workflows>> = OnceLock::new();

pub fn get() -> Option<&'static Arc<Workflows>> {
    WORKFLOWS.get()
}

pub fn init(workflows: Arc<Workflows>) {
    if WORKFLOWS.set(workflows).is_err() {
        warn!("workflows set up twice: keeping the first");
    }
}

pub struct Workflows {
    store: Store,
    /// The router's AWS region, for spend.
    region: String,
    ledger: Arc<crate::spend::Ledger>,
}

pub enum Store {
    Aws(Box<AwsStore>),
    Memory(MemoryStore),
}

pub struct AwsStore {
    pub dynamodb: aws_sdk_dynamodb::Client,
    pub table: String,
}

/// An item as the World sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sk: String,
    pub v: String,
    pub ver: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct Key {
    pk: String,
    sk: String,
}

/// A change: `v` to put, or `del`, if the item is still as `if` says.
#[derive(Debug, Clone, Deserialize)]
struct Op {
    pk: String,
    sk: String,
    #[serde(default)]
    v: Option<String>,
    #[serde(default)]
    del: bool,
    #[serde(default, rename = "if")]
    cond: Option<Cond>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum Cond {
    /// `"absent"`: still missing (or expired).
    Absent(String),
    /// `{"ver": n}`: still at version n.
    Ver { ver: u64 },
}

#[derive(Debug, Clone, Deserialize)]
struct Query {
    pk: String,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    desc: bool,
}

/// What the World says a write was, for the logs: never trusted for spend.
#[derive(Debug, Clone, Default, Deserialize)]
struct Info {
    #[serde(default)]
    run: String,
    #[serde(default)]
    workflow: String,
    #[serde(default)]
    status: String,
    /// The deployment the run runs on.
    #[serde(default)]
    deployment: String,
    #[serde(default)]
    events: Vec<InfoEvent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct InfoEvent {
    #[serde(default, rename = "type")]
    kind: String,
    /// The step, hook or wait it's of.
    #[serde(default)]
    corr: Option<String>,
    /// A step's name.
    #[serde(default)]
    step: Option<String>,
    /// Its place in the run's events, from 1.
    #[serde(default)]
    slot: u32,
    /// A sleep's end, Unix ms.
    #[serde(default)]
    until: Option<f64>,
}

/// The World's words for the dashboard, cut to a sane length.
fn said(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// An answer the World reads as the store's error: JSON with `error`, and its status.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, message: message.into() }
    }

    fn conflict() -> Self {
        Self { status: StatusCode::CONFLICT, message: "changed since it was read".into() }
    }

    fn unavailable(e: BoxError) -> Self {
        warn!(error = %e, "workflow store");
        Self { status: StatusCode::SERVICE_UNAVAILABLE, message: "Workflow storage didn't answer: try again.".into() }
    }
}

fn answer(status: StatusCode, value: serde_json::Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(hyper::header::CONTENT_TYPE, hyper::header::HeaderValue::from_static("application/json"));
    response
}

fn unix_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// Whether `key` is one a World may name: not empty (a partition), not too long, no control
/// characters (the prefix's `/` is fine: it's the caller's own below it).
fn valid_key(key: &str, empty_ok: bool) -> bool {
    (empty_ok || !key.is_empty()) && key.len() <= MAX_KEY && !key.chars().any(char::is_control)
}

/// Whether `pk`/`sk` names an event of a run: what Usage counts as one.
fn is_event(pk: &str, sk: &str) -> bool {
    pk.starts_with("run/") && sk.starts_with("e/")
}

impl Workflows {
    pub fn new(store: Store, region: &str, ledger: Arc<crate::spend::Ledger>) -> Arc<Self> {
        Arc::new(Self { store, region: region.to_owned(), ledger })
    }

    /// The store the environment names: `FORKRAIL_QUEUE=memory` keeps it in this process, else
    /// `FORKRAIL_WORKFLOW_TABLE` (in `region`, Queues' home); none when neither is set.
    pub async fn from_env(region: &str) -> Option<Store> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        if var("FORKRAIL_QUEUE").as_deref() == Some("memory") {
            return Some(Store::Memory(MemoryStore::default()));
        }
        let table = var("FORKRAIL_WORKFLOW_TABLE")?;
        use aws_config::{BehaviorVersion, Region};
        // A server of one's own is in no region (`region` is empty): the SDK then takes AWS_REGION.
        let region = var("FORKRAIL_WORKFLOW_REGION").or_else(|| Some(region.to_owned()).filter(|r| !r.is_empty()));
        let mut loader = aws_config::defaults(BehaviorVersion::latest())
            .timeout_config(aws_config::timeout::TimeoutConfig::builder().connect_timeout(Duration::from_secs(5)).operation_timeout(Duration::from_secs(20)).build());
        if let Some(region) = region {
            loader = loader.region(Region::new(region));
        }
        let config = loader.load().await;
        Some(Store::Aws(Box::new(AwsStore { dynamodb: aws_sdk_dynamodb::Client::new(&config), table })))
    }

    fn spend(&self, scope: &Scope, meter: Meter, quantity: u64) {
        if quantity > 0 {
            self.ledger.add(&Owner::new(&scope.project, &scope.deployment, &self.region), meter, None, quantity);
        }
    }

    /// A World's call, `path` past [`API_PREFIX`].
    pub async fn api(self: Arc<Self>, req: Request<Incoming>, scope: &Scope) -> Response<Full<Bytes>> {
        let call = req.uri().path().strip_prefix(API_PREFIX).unwrap_or_default().to_owned();
        let started = Instant::now();
        if req.method() != Method::POST {
            return answer(StatusCode::METHOD_NOT_ALLOWED, serde_json::json!({ "error": "POST only." }));
        }
        let body = match Limited::new(req.into_body(), MAX_CALL_BYTES).collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(_) => return answer(StatusCode::PAYLOAD_TOO_LARGE, serde_json::json!({ "error": "A workflow call is 8 MB at most." })),
        };
        let result = self.call(&call, &body, scope).await;
        let status = result.as_ref().map_or_else(|e| e.status, |_| StatusCode::OK);
        debug!(project = %scope.project, worker = %scope.worker, call, status = status.as_u16(), ms = started.elapsed().as_millis() as u64, "workflow call");
        match result {
            Ok(value) => answer(StatusCode::OK, value),
            Err(e) => answer(e.status, serde_json::json!({ "error": e.message })),
        }
    }

    async fn call(&self, call: &str, body: &[u8], scope: &Scope) -> Result<serde_json::Value, ApiError> {
        let parse = |what: &str| -> Result<serde_json::Value, ApiError> { serde_json::from_slice(body).map_err(|e| ApiError::bad(format!("{what}: {e}"))) };
        let prefix = format!("{}/{}/", scope.project, scope.environment);
        match call {
            "get" => {
                #[derive(Deserialize)]
                struct Get {
                    keys: Vec<Key>,
                }
                let get: Get = serde_json::from_value(parse("get")?).map_err(|e| ApiError::bad(format!("get: {e}")))?;
                if get.keys.len() > MAX_ITEMS {
                    return Err(ApiError::bad(format!("get takes {MAX_ITEMS} keys at most")));
                }
                if get.keys.iter().any(|k| !valid_key(&k.pk, false) || !valid_key(&k.sk, true)) {
                    return Err(ApiError::bad("not a key"));
                }
                let keys: Vec<(String, String)> = get.keys.iter().map(|k| (format!("{prefix}{}", k.pk), k.sk.clone())).collect();
                let items = self.store.get(&keys).await.map_err(ApiError::unavailable)?;
                let read: u64 = items.iter().map(|i| i.as_ref().map_or(1, |i| units(i.v.len() as u64 + ITEM_OVERHEAD, READ_UNIT))).sum();
                self.spend(scope, Meter::TableReads, read);
                Ok(serde_json::json!({ "items": items }))
            }
            "query" => {
                let mut query: Query = serde_json::from_value(parse("query")?).map_err(|e| ApiError::bad(format!("query: {e}")))?;
                if !valid_key(&query.pk, false) || !valid_key(&query.prefix, true) || [&query.after, &query.before].into_iter().flatten().any(|k| !valid_key(k, true)) {
                    return Err(ApiError::bad("not a key"));
                }
                query.pk = format!("{prefix}{}", query.pk);
                let limit = query.limit.unwrap_or(1000).clamp(1, MAX_QUERY);
                let (items, more) = self.store.query(&query, limit).await.map_err(ApiError::unavailable)?;
                let bytes: u64 = items.iter().map(|i| i.v.len() as u64 + ITEM_OVERHEAD).sum();
                self.spend(scope, Meter::TableReads, units(bytes, READ_UNIT).max(1));
                Ok(serde_json::json!({ "items": items, "more": more }))
            }
            "write" => {
                #[derive(Deserialize)]
                struct Write {
                    ops: Vec<Op>,
                    #[serde(default)]
                    info: Info,
                }
                if let Some(why) = crate::budgets::paused(&scope.project) {
                    return Err(ApiError { status: StatusCode::FORBIDDEN, message: format!("This project is paused ({}): its workflows wait until it runs again.", why.name()) });
                }
                let write: Write = serde_json::from_value(parse("write")?).map_err(|e| ApiError::bad(format!("write: {e}")))?;
                if write.ops.is_empty() {
                    return Ok(serde_json::json!({ "ok": true }));
                }
                if write.ops.len() > MAX_ITEMS {
                    return Err(ApiError::bad(format!("a write changes {MAX_ITEMS} items at most")));
                }
                let mut seen = std::collections::HashSet::new();
                for op in &write.ops {
                    if !valid_key(&op.pk, false) || !valid_key(&op.sk, true) {
                        return Err(ApiError::bad("not a key"));
                    }
                    if !seen.insert((&op.pk, &op.sk)) {
                        return Err(ApiError::bad("a write changes each item once"));
                    }
                    match (&op.v, op.del) {
                        (Some(v), false) if v.len() > MAX_VALUE => {
                            return Err(ApiError { status: StatusCode::PAYLOAD_TOO_LARGE, message: format!("A workflow's step input, result or event is {} KB at most on Forkrail for now.", MAX_VALUE / 1024) });
                        }
                        (Some(_), false) | (None, true) => {}
                        _ => return Err(ApiError::bad("an op puts `v` or has `del`")),
                    }
                    if let Some(Cond::Absent(word)) = &op.cond
                        && word != "absent"
                    {
                        return Err(ApiError::bad("`if` is \"absent\" or {\"ver\": n}"));
                    }
                }
                let events = write.ops.iter().filter(|o| !o.del && matches!(o.cond, Some(Cond::Absent(_))) && is_event(&o.pk, &o.sk)).count() as u64;
                // A run this write starts: its head, new.
                let started: Option<String> = write.ops.iter().find(|o| !o.del && o.sk == HEAD && matches!(o.cond, Some(Cond::Absent(_)))).and_then(|o| o.pk.strip_prefix("run/")).map(str::to_owned);
                let bytes: u64 = write.ops.iter().filter_map(|o| o.v.as_ref()).map(|v| v.len() as u64).sum();
                let units_written: u64 = write.ops.iter().map(|o| 2 * units(o.v.as_ref().map_or(0, |v| v.len() as u64) + ITEM_OVERHEAD, WRITE_UNIT)).sum();
                let ops: Vec<Op> = write.ops.into_iter().map(|o| Op { pk: format!("{prefix}{}", o.pk), ..o }).collect();
                let result = self.store.write(&ops, unix_s()).await;
                // A transaction that fails still costs its units.
                self.spend(scope, Meter::TableWrites, units_written);
                result?;
                self.spend(scope, Meter::WorkflowEvents, events);
                self.spend(scope, Meter::WorkflowBytes, bytes);
                if let Some(run) = started {
                    // Listed under the project while it goes, with its deployment (the World's
                    // word, which reaches only this project's list), else the caller.
                    let deployment = if forkrail_common::routes::valid_id(&write.info.deployment) { write.info.deployment.clone() } else { scope.deployment.clone() };
                    let put = Op { pk: forkrail_common::queue::waiting_runs(&scope.project), sk: run, v: Some(deployment), del: false, cond: None };
                    let listed = self.store.write(std::slice::from_ref(&put), unix_s()).await;
                    self.spend(scope, Meter::TableWrites, 2);
                    if let Err(e) = listed {
                        warn!(project = %scope.project, run = %put.sk, error = ?e, "workflow: listing a run as waiting failed");
                    }
                }
                if events > 0
                    && let Some(sink) = crate::sink::get()
                {
                    let deployment = if forkrail_common::routes::valid_id(&write.info.deployment) { write.info.deployment.as_str() } else { scope.deployment.as_str() };
                    for (i, e) in write.info.events.iter().take(MAX_ITEMS).enumerate() {
                        sink.workflow_event(&crate::sink::WorkflowEvent {
                            project: &scope.project,
                            environment: &scope.environment,
                            deployment,
                            run: said(&write.info.run, 64),
                            workflow: said(&write.info.workflow, 256),
                            status: said(&write.info.status, 32),
                            event: said(&e.kind, 32),
                            step: said(e.step.as_deref().unwrap_or_default(), 256),
                            correlation: said(e.corr.as_deref().unwrap_or_default(), 64),
                            slot: e.slot,
                            until_ms: e.until.filter(|t| t.is_finite() && *t > 0.0).map_or(0, |t| t as u64),
                            bytes: if i == 0 { bytes } else { 0 },
                        });
                    }
                }
                if events > 0 {
                    // The World's words here too: cut as the dashboard's are, and only the first few kinds.
                    let kinds: Vec<&str> = write.info.events.iter().take(LOGGED_KINDS).map(|e| said(&e.kind, 32)).collect();
                    info!(project = %scope.project, deployment = %scope.deployment, run = %said(&write.info.run, 64), workflow = %said(&write.info.workflow, 256), status = %said(&write.info.status, 32), events = %kinds.join(","), bytes, "workflow");
                }
                Ok(serde_json::json!({ "ok": true }))
            }
            "touch" | "finish" => {
                #[derive(Deserialize)]
                struct Run {
                    run: String,
                    /// Items of the run's outside its partition (its row in the list of runs).
                    #[serde(default)]
                    keys: Vec<Key>,
                    /// Partitions of the run's own (its streams).
                    #[serde(default)]
                    partitions: Vec<String>,
                }
                let run: Run = serde_json::from_value(parse(call)?).map_err(|e| ApiError::bad(format!("{call}: {e}")))?;
                let pk = format!("run/{}", run.run);
                if !valid_key(&pk, false) || run.keys.len() > MAX_ITEMS || run.partitions.len() > MAX_ITEMS || run.keys.iter().any(|k| !valid_key(&k.pk, false) || !valid_key(&k.sk, true)) || run.partitions.iter().any(|p| !valid_key(p, false)) {
                    return Err(ApiError::bad("not a run"));
                }
                let now = unix_s();
                let until = match call {
                    "touch" => now + LIVE_S,
                    _ => now + KEPT_S,
                };
                let mut extra: Vec<(String, String)> = run.keys.iter().map(|k| (format!("{prefix}{}", k.pk), k.sk.clone())).collect();
                let waiting = (forkrail_common::queue::waiting_runs(&scope.project), run.run.clone());
                if call == "finish" {
                    // It's no longer waiting on its deployment. The list is the project's, so only a
                    // run of this environment's, one with its head here, takes itself off it.
                    let head = self.store.get(&[(format!("{prefix}{pk}"), HEAD.to_owned())]).await.map_err(ApiError::unavailable)?;
                    self.spend(scope, Meter::TableReads, 1);
                    if head.first().is_some_and(Option::is_some) {
                        let gone = Op { pk: waiting.0, sk: waiting.1, v: None, del: true, cond: None };
                        self.store.write(std::slice::from_ref(&gone), now).await?;
                        self.spend(scope, Meter::TableWrites, 2);
                    }
                } else {
                    extra.push(waiting);
                }
                let mut kept = self.store.retime(&format!("{prefix}{pk}"), &extra, until, now).await.map_err(ApiError::unavailable)?;
                for partition in &run.partitions {
                    kept.add(self.store.retime(&format!("{prefix}{partition}"), &[], until, now).await.map_err(ApiError::unavailable)?);
                }
                self.spend(scope, Meter::TableReads, units(kept.bytes, READ_UNIT).max(1));
                self.spend(scope, Meter::TableWrites, kept.items);
                if call == "finish" {
                    // What the run kept, from each item's first write until it goes.
                    self.spend(scope, Meter::WorkflowStorageMbH, kept.byte_seconds_until(until) / 3_600_000_000);
                }
                Ok(serde_json::json!({ "ok": true }))
            }
            _ => Err(ApiError { status: StatusCode::NOT_FOUND, message: "No such call.".into() }),
        }
    }
}

/// Units of `size` bytes, each started one counted.
fn units(bytes: u64, size: u64) -> u64 {
    bytes.div_ceil(size).max(1)
}

/// What `retime` moved: items, their bytes, and each one's bytes with its first write.
#[derive(Debug, Default)]
pub struct Kept {
    items: u64,
    bytes: u64,
    born: Vec<(u64, u64)>,
}

impl Kept {
    fn add(&mut self, other: Kept) {
        self.items += other.items;
        self.bytes += other.bytes;
        self.born.extend(other.born);
    }

    /// Byte-seconds from each item's first write until `until`.
    fn byte_seconds_until(&self, until: u64) -> u64 {
        self.born.iter().map(|(bytes, born)| bytes.saturating_mul(until.saturating_sub(*born))).sum()
    }
}

// ---------------------------------------------------------------------------------------------

impl Store {
    async fn get(&self, keys: &[(String, String)]) -> Result<Vec<Option<Item>>, BoxError> {
        let now = unix_s();
        match self {
            Store::Memory(m) => {
                let items = m.items.lock().unwrap();
                Ok(keys.iter().map(|(pk, sk)| items.get(&(pk.clone(), sk.clone())).filter(|i| i.ttl >= now).map(|i| Item { sk: String::new(), v: i.v.clone(), ver: i.ver })).collect())
            }
            Store::Aws(aws) => aws.get(keys, now).await,
        }
    }

    async fn query(&self, q: &Query, limit: usize) -> Result<(Vec<Item>, bool), BoxError> {
        let now = unix_s();
        match self {
            Store::Memory(m) => {
                let items = m.items.lock().unwrap();
                let from = (q.pk.clone(), q.prefix.clone());
                let mut found: Vec<Item> = items
                    .range(from..)
                    .take_while(|((pk, sk), _)| *pk == q.pk && sk.starts_with(&q.prefix))
                    .filter(|((_, sk), i)| i.ttl >= now && q.after.as_ref().is_none_or(|a| sk > a) && q.before.as_ref().is_none_or(|b| sk < b))
                    .map(|((_, sk), i)| Item { sk: sk.clone(), v: i.v.clone(), ver: i.ver })
                    .collect();
                if q.desc {
                    found.reverse();
                }
                let more = found.len() > limit;
                found.truncate(limit);
                Ok((found, more))
            }
            Store::Aws(aws) => aws.query(q, limit, now).await,
        }
    }

    /// Applies `ops` at once if each item is still as its `if` says; a refusal is a conflict.
    async fn write(&self, ops: &[Op], now: u64) -> Result<(), ApiError> {
        match self {
            Store::Memory(m) => {
                let mut items = m.items.lock().unwrap();
                for op in ops {
                    let live = items.get(&(op.pk.clone(), op.sk.clone())).filter(|i| i.ttl >= now);
                    let holds = match &op.cond {
                        None => true,
                        Some(Cond::Absent(_)) => live.is_none(),
                        Some(Cond::Ver { ver }) => items.get(&(op.pk.clone(), op.sk.clone())).is_some_and(|i| i.ver == *ver),
                    };
                    if !holds {
                        return Err(ApiError::conflict());
                    }
                }
                for op in ops {
                    let key = (op.pk.clone(), op.sk.clone());
                    match &op.v {
                        Some(v) if !op.del => {
                            let old = items.get(&key);
                            let ver = old.map_or(0, |i| i.ver) + 1;
                            let born = old.filter(|i| i.ttl >= now).map_or(now, |i| i.born);
                            items.insert(key, MemoryItem { v: v.clone(), ver, ttl: now + LIVE_S, born });
                        }
                        _ => {
                            items.remove(&key);
                        }
                    }
                }
                Ok(())
            }
            Store::Aws(aws) => aws.write(ops, now).await,
        }
    }

    /// Moves the expiry of every item under `pk`, and of `extra`, to `until`.
    async fn retime(&self, pk: &str, extra: &[(String, String)], until: u64, now: u64) -> Result<Kept, BoxError> {
        match self {
            Store::Memory(m) => {
                let mut items = m.items.lock().unwrap();
                let mut kept = Kept::default();
                for ((p, s), item) in items.iter_mut() {
                    if (p == pk || extra.iter().any(|(ep, es)| ep == p && es == s)) && item.ttl >= now {
                        item.ttl = until;
                        kept.items += 1;
                        kept.bytes += item.v.len() as u64;
                        kept.born.push((item.v.len() as u64, item.born));
                    }
                }
                Ok(kept)
            }
            Store::Aws(aws) => aws.retime(pk, extra, until, now).await,
        }
    }
}

/// The store in this process: for local runs and tests.
#[derive(Default)]
pub struct MemoryStore {
    items: Mutex<BTreeMap<(String, String), MemoryItem>>,
}

struct MemoryItem {
    v: String,
    ver: u64,
    ttl: u64,
    born: u64,
}

// ---------------------------------------------------------------------------------------------
// DynamoDB: one table, partition key `pk`, sort key `sk`, both strings; `v` the value, `ver` its
// version, `born` its first write, `ttl` when DynamoDB may remove it (the table's TTL attribute).
// A read leaves out what is past its `ttl`: DynamoDB removes it within a few days.

use aws_sdk_dynamodb::types::AttributeValue as Av;

fn dynamo_error<E: std::error::Error + Send + Sync + 'static>(e: aws_sdk_dynamodb::error::SdkError<E>) -> BoxError {
    format!("{}", aws_sdk_dynamodb::error::DisplayErrorContext(&e)).into()
}

fn item_of(map: &std::collections::HashMap<String, Av>, now: u64) -> Option<(String, Item)> {
    let n = |name: &str| map.get(name).and_then(|v| v.as_n().ok()).and_then(|n| n.parse::<u64>().ok());
    if n("ttl").is_some_and(|ttl| ttl < now) {
        return None;
    }
    let sk = map.get("sk")?.as_s().ok()?.clone();
    let v = map.get("v")?.as_s().ok()?.clone();
    Some((sk, Item { sk: String::new(), v, ver: n("ver").unwrap_or(0) }))
}

impl AwsStore {
    async fn get(&self, keys: &[(String, String)], now: u64) -> Result<Vec<Option<Item>>, BoxError> {
        use aws_sdk_dynamodb::types::KeysAndAttributes;
        let mut found: std::collections::HashMap<(String, String), Item> = std::collections::HashMap::new();
        let mut asked: Vec<std::collections::HashMap<String, Av>> = keys.iter().map(|(pk, sk)| [("pk".to_owned(), Av::S(pk.clone())), ("sk".to_owned(), Av::S(sk.clone()))].into()).collect();
        asked.dedup();
        for _ in 0..8 {
            if asked.is_empty() {
                break;
            }
            let wanted = KeysAndAttributes::builder().set_keys(Some(std::mem::take(&mut asked))).consistent_read(true).build()?;
            let out = self.dynamodb.batch_get_item().request_items(&self.table, wanted).send().await.map_err(dynamo_error)?;
            for map in out.responses.and_then(|mut r| r.remove(&self.table)).unwrap_or_default() {
                let pk = map.get("pk").and_then(|v| v.as_s().ok()).cloned().unwrap_or_default();
                if let Some((sk, item)) = item_of(&map, now) {
                    found.insert((pk, sk), item);
                }
            }
            asked = out.unprocessed_keys.and_then(|mut u| u.remove(&self.table)).map(|k| k.keys).unwrap_or_default();
            if !asked.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        if !asked.is_empty() {
            return Err("DynamoDB kept back part of a read".into());
        }
        Ok(keys.iter().map(|k| found.get(k).cloned()).collect())
    }

    async fn query(&self, q: &Query, limit: usize, now: u64) -> Result<(Vec<Item>, bool), BoxError> {
        let mut items = Vec::new();
        // Where to start: past `after` going up, before `before` going down, else the prefix's end.
        let start = if q.desc { q.before.clone() } else { q.after.clone() };
        let mut from: Option<std::collections::HashMap<String, Av>> = start.map(|sk| [("pk".to_owned(), Av::S(q.pk.clone())), ("sk".to_owned(), Av::S(sk))].into());
        loop {
            let out = self
                .dynamodb
                .query()
                .table_name(&self.table)
                .consistent_read(true)
                .key_condition_expression(if q.prefix.is_empty() { "pk = :pk" } else { "pk = :pk AND begins_with(sk, :p)" })
                .set_expression_attribute_values(if q.prefix.is_empty() {
                    Some([(":pk".to_owned(), Av::S(q.pk.clone()))].into())
                } else {
                    Some([(":pk".to_owned(), Av::S(q.pk.clone())), (":p".to_owned(), Av::S(q.prefix.clone()))].into())
                })
                .scan_index_forward(!q.desc)
                .limit(i32::try_from(limit + 1 - items.len().min(limit)).unwrap_or(i32::MAX))
                .set_exclusive_start_key(from.take())
                .send()
                .await
                .map_err(dynamo_error)?;
            for map in out.items.unwrap_or_default() {
                if let Some((sk, item)) = item_of(&map, now) {
                    // The other end of the range: `before` going up, `after` going down.
                    let outside = if q.desc { q.after.as_ref().is_some_and(|a| sk <= *a) } else { q.before.as_ref().is_some_and(|b| sk >= *b) };
                    if outside {
                        return Ok(Self::page(items, limit));
                    }
                    items.push(Item { sk, ..item });
                }
            }
            if items.len() > limit {
                return Ok(Self::page(items, limit));
            }
            match out.last_evaluated_key {
                Some(key) => from = Some(key),
                None => return Ok(Self::page(items, limit)),
            }
        }
    }

    fn page(mut items: Vec<Item>, limit: usize) -> (Vec<Item>, bool) {
        let more = items.len() > limit;
        items.truncate(limit);
        (items, more)
    }

    async fn write(&self, ops: &[Op], now: u64) -> Result<(), ApiError> {
        use aws_sdk_dynamodb::types::{Delete, TransactWriteItem, Update};
        let mut items = Vec::with_capacity(ops.len());
        for op in ops {
            let key: std::collections::HashMap<String, Av> = [("pk".to_owned(), Av::S(op.pk.clone())), ("sk".to_owned(), Av::S(op.sk.clone()))].into();
            let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            let mut values: std::collections::HashMap<String, Av> = std::collections::HashMap::new();
            let condition = match &op.cond {
                None => None,
                Some(Cond::Absent(_)) => {
                    names.insert("#ttl".into(), "ttl".into());
                    values.insert(":now".into(), Av::N(now.to_string()));
                    Some("attribute_not_exists(pk) OR #ttl < :now".to_owned())
                }
                Some(Cond::Ver { ver }) => {
                    values.insert(":ver".into(), Av::N(ver.to_string()));
                    Some("ver = :ver".to_owned())
                }
            };
            let item = match &op.v {
                Some(v) if !op.del => {
                    names.insert("#ttl".into(), "ttl".into());
                    values.insert(":v".into(), Av::S(v.clone()));
                    values.insert(":ttl".into(), Av::N((now + LIVE_S).to_string()));
                    values.insert(":now".into(), Av::N(now.to_string()));
                    values.insert(":one".into(), Av::N("1".into()));
                    // An item past its time is a new one: its first write is now.
                    let born = if matches!(op.cond, Some(Cond::Absent(_))) { "born = :now" } else { "born = if_not_exists(born, :now)" };
                    let update = Update::builder()
                        .table_name(&self.table)
                        .set_key(Some(key))
                        .update_expression(format!("SET v = :v, #ttl = :ttl, {born} ADD ver :one"))
                        .set_condition_expression(condition)
                        .set_expression_attribute_names(Some(names))
                        .set_expression_attribute_values(Some(values))
                        .build()
                        .map_err(|e| ApiError::unavailable(e.into()))?;
                    TransactWriteItem::builder().update(update).build()
                }
                _ => {
                    let delete = Delete::builder()
                        .table_name(&self.table)
                        .set_key(Some(key))
                        .set_condition_expression(condition)
                        .set_expression_attribute_names((!names.is_empty()).then_some(names))
                        .set_expression_attribute_values((!values.is_empty()).then_some(values))
                        .build()
                        .map_err(|e| ApiError::unavailable(e.into()))?;
                    TransactWriteItem::builder().delete(delete).build()
                }
            };
            items.push(item);
        }
        match self.dynamodb.transact_write_items().set_transact_items(Some(items)).send().await {
            Ok(_) => Ok(()),
            Err(e) => {
                use aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError as E;
                match e.as_service_error() {
                    // A condition that failed, or another transaction on one of the items now: read
                    // again either way.
                    Some(E::TransactionCanceledException(c)) if c.cancellation_reasons().iter().any(|r| matches!(r.code(), Some("ConditionalCheckFailed" | "TransactionConflict"))) => Err(ApiError::conflict()),
                    _ => Err(ApiError::unavailable(dynamo_error(e))),
                }
            }
        }
    }

    async fn retime(&self, pk: &str, extra: &[(String, String)], until: u64, now: u64) -> Result<Kept, BoxError> {
        let mut keys: Vec<(String, String, u64, u64)> = Vec::new();
        let mut from = None;
        loop {
            let out = self
                .dynamodb
                .query()
                .table_name(&self.table)
                .key_condition_expression("pk = :pk")
                .expression_attribute_values(":pk", Av::S(pk.to_owned()))
                .projection_expression("pk, sk, born, #ttl, #size")
                .expression_attribute_names("#ttl", "ttl")
                .expression_attribute_names("#size", "v")
                .set_exclusive_start_key(from.take())
                .send()
                .await
                .map_err(dynamo_error)?;
            for map in out.items.unwrap_or_default() {
                let n = |name: &str| map.get(name).and_then(|v| v.as_n().ok()).and_then(|n| n.parse::<u64>().ok());
                if n("ttl").is_some_and(|ttl| ttl < now) {
                    continue;
                }
                let Some(sk) = map.get("sk").and_then(|v| v.as_s().ok()) else { continue };
                let size = map.get("v").and_then(|v| v.as_s().ok()).map_or(0, |v| v.len() as u64);
                keys.push((pk.to_owned(), sk.clone(), size, n("born").unwrap_or(now)));
            }
            match out.last_evaluated_key {
                Some(key) => from = Some(key),
                None => break,
            }
        }
        keys.extend(extra.iter().map(|(p, s)| (p.clone(), s.clone(), 0, now)));
        let mut kept = Kept::default();
        for chunk in keys.chunks(RETIME_AT_ONCE) {
            let mut set = tokio::task::JoinSet::new();
            for (i, (p, s, _, _)) in chunk.iter().enumerate() {
                let call = self
                    .dynamodb
                    .update_item()
                    .table_name(&self.table)
                    .key("pk", Av::S(p.clone()))
                    .key("sk", Av::S(s.clone()))
                    .update_expression("SET #ttl = :ttl")
                    .condition_expression("attribute_exists(pk)")
                    .expression_attribute_names("#ttl", "ttl")
                    .expression_attribute_values(":ttl", Av::N(until.to_string()));
                set.spawn(async move { (i, call.send().await) });
            }
            while let Some(joined) = set.join_next().await {
                let (i, result) = joined.map_err(|e| -> BoxError { e.to_string().into() })?;
                let (_, _, size, born) = &chunk[i];
                match result {
                    Ok(_) => {
                        kept.items += 1;
                        kept.bytes += size;
                        kept.born.push((*size, *born));
                    }
                    Err(e) if e.as_service_error().is_some_and(|e| e.is_conditional_check_failed_exception()) => {}
                    Err(e) => return Err(dynamo_error(e)),
                }
            }
        }
        Ok(kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflows() -> Arc<Workflows> {
        Workflows::new(Store::Memory(MemoryStore::default()), "us-east-1", Arc::new(crate::spend::Ledger::new("us-east-1".into())))
    }

    fn scope(project: &str, environment: &str) -> Scope {
        Scope { project: project.into(), environment: environment.into(), deployment: "dpl1".into(), worker: "dpl1.w1".into() }
    }

    async fn call(w: &Workflows, s: &Scope, name: &str, body: serde_json::Value) -> Result<serde_json::Value, (u16, String)> {
        w.call(name, body.to_string().as_bytes(), s).await.map_err(|e| (e.status.as_u16(), e.message))
    }

    #[tokio::test]
    async fn writes_hold_only_as_read() {
        let w = workflows();
        let s = scope("shop", "production");
        let put = |v: &str, cond: serde_json::Value| serde_json::json!({ "ops": [{ "pk": "run/r1", "sk": "h", "v": v, "if": cond }] });
        call(&w, &s, "write", put("one", "absent".into())).await.unwrap();
        // Twice "absent": the second lost.
        assert_eq!(call(&w, &s, "write", put("two", "absent".into())).await.unwrap_err().0, 409);
        let got = call(&w, &s, "get", serde_json::json!({ "keys": [{ "pk": "run/r1", "sk": "h" }, { "pk": "run/r1", "sk": "x" }] })).await.unwrap();
        assert_eq!(got["items"][0]["v"], "one");
        assert_eq!(got["items"][0]["ver"], 1);
        assert!(got["items"][1].is_null());
        assert_eq!(call(&w, &s, "write", put("two", serde_json::json!({ "ver": 7 }))).await.unwrap_err().0, 409);
        call(&w, &s, "write", put("two", serde_json::json!({ "ver": 1 }))).await.unwrap();
        // All or nothing: one op that fails stops the others.
        let both = serde_json::json!({ "ops": [{ "pk": "run/r1", "sk": "e/000000000001", "v": "event", "if": "absent" }, { "pk": "run/r1", "sk": "h", "v": "three", "if": { "ver": 1 } }] });
        assert_eq!(call(&w, &s, "write", both).await.unwrap_err().0, 409);
        let got = call(&w, &s, "query", serde_json::json!({ "pk": "run/r1", "prefix": "e/" })).await.unwrap();
        assert_eq!(got["items"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_project_reaches_only_its_own_environments_items() {
        let w = workflows();
        let ops = serde_json::json!({ "ops": [{ "pk": "run/r1", "sk": "h", "v": "mine", "if": "absent" }] });
        call(&w, &scope("shop", "production"), "write", ops.clone()).await.unwrap();
        let read = serde_json::json!({ "keys": [{ "pk": "run/r1", "sk": "h" }] });
        for other in [scope("other", "production"), scope("shop", "preview")] {
            assert!(call(&w, &other, "get", read.clone()).await.unwrap()["items"][0].is_null());
            assert!(call(&w, &other, "query", serde_json::json!({ "pk": "run/r1" })).await.unwrap()["items"].as_array().unwrap().is_empty());
            // Its own run of the same name is its own.
            call(&w, &other, "write", ops.clone()).await.unwrap();
        }
        // A key can't climb out of the project's prefix: it's only ever put under it.
        let climb = serde_json::json!({ "keys": [{ "pk": "../other/production/run/r1", "sk": "h" }] });
        assert!(call(&w, &scope("shop", "production"), "get", climb).await.unwrap()["items"][0].is_null());
        assert_eq!(call(&w, &scope("shop", "production"), "get", serde_json::json!({ "keys": [{ "pk": "run/\nr1", "sk": "h" }] })).await.unwrap_err().0, 400);
    }

    #[tokio::test]
    async fn queries_page_both_ways() {
        let w = workflows();
        let s = scope("shop", "production");
        let ops: Vec<serde_json::Value> = (1..=5).map(|i| serde_json::json!({ "pk": "run/r1", "sk": format!("e/{i:012}"), "v": format!("e{i}"), "if": "absent" })).collect();
        call(&w, &s, "write", serde_json::json!({ "ops": ops })).await.unwrap();
        call(&w, &s, "write", serde_json::json!({ "ops": [{ "pk": "run/r1", "sk": "s/step", "v": "step", "if": "absent" }] })).await.unwrap();
        let q = |body: serde_json::Value| call(&w, &s, "query", body);
        let got = q(serde_json::json!({ "pk": "run/r1", "prefix": "e/", "limit": 2 })).await.unwrap();
        assert_eq!(got["items"].as_array().unwrap().iter().map(|i| i["v"].as_str().unwrap()).collect::<Vec<_>>(), ["e1", "e2"]);
        assert_eq!(got["more"], true);
        let next = q(serde_json::json!({ "pk": "run/r1", "prefix": "e/", "after": got["items"][1]["sk"], "limit": 10 })).await.unwrap();
        assert_eq!(next["items"].as_array().unwrap().iter().map(|i| i["v"].as_str().unwrap()).collect::<Vec<_>>(), ["e3", "e4", "e5"]);
        assert_eq!(next["more"], false);
        let back = q(serde_json::json!({ "pk": "run/r1", "prefix": "e/", "before": "e/000000000004", "desc": true })).await.unwrap();
        assert_eq!(back["items"].as_array().unwrap().iter().map(|i| i["v"].as_str().unwrap()).collect::<Vec<_>>(), ["e3", "e2", "e1"]);
        // Events only, and every item of the run.
        assert_eq!(q(serde_json::json!({ "pk": "run/r1" })).await.unwrap()["items"].as_array().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn spend_counts_events_bytes_and_what_a_run_kept() {
        let w = workflows();
        let s = scope("wf-spend", "production");
        let events: Vec<serde_json::Value> = (1..=3).map(|i| serde_json::json!({ "pk": "run/r1", "sk": format!("e/{i:012}"), "v": "x".repeat(1000), "if": "absent" })).collect();
        let mut ops = events;
        ops.push(serde_json::json!({ "pk": "run/r1", "sk": "h", "v": "head", "if": "absent" }));
        call(&w, &s, "write", serde_json::json!({ "ops": ops })).await.unwrap();
        let rows = std::cell::RefCell::new(Vec::new());
        let of = |meter: Meter| {
            rows.borrow_mut().extend(w.ledger.flush());
            rows.borrow().iter().filter(|r| &*r.project == "wf-spend" && r.meter == meter).map(|r| r.quantity).sum::<u64>()
        };
        assert_eq!(of(Meter::WorkflowEvents), 3);
        assert_eq!(of(Meter::WorkflowBytes), 3004);
        // Each item twice its 1 KB units, as a transaction is billed; and the run's line in the
        // project's list of runs going.
        assert_eq!(of(Meter::TableWrites), 3 * 4 + 2 + 2);
        call(&w, &s, "finish", serde_json::json!({ "run": "r1" })).await.unwrap();
        // 3,004 bytes kept a week: about 0.5 MB-hours, under one.
        assert_eq!(of(Meter::WorkflowStorageMbH), 0);
        let kept = Kept { items: 1, bytes: 10_000_000, born: vec![(10_000_000, 0)] };
        assert_eq!(kept.byte_seconds_until(3600) / 3_600_000_000, 10);
    }

    #[tokio::test]
    async fn a_run_is_listed_as_waiting_on_its_deployment_until_it_ends() {
        let w = workflows();
        let s = scope("shop", "preview");
        let listed = |w: &Workflows| {
            let Store::Memory(m) = &w.store else { unreachable!() };
            m.items.lock().unwrap().iter().filter(|((pk, _), _)| pk == "shop/waiting").map(|((_, sk), i)| (sk.clone(), i.v.clone())).collect::<Vec<_>>()
        };
        let start = |run: &str, deployment: &str| serde_json::json!({ "ops": [{ "pk": format!("run/{run}"), "sk": "h", "v": "head", "if": "absent" }, { "pk": format!("run/{run}"), "sk": "e/000000000001", "v": "created", "if": "absent" }], "info": { "run": run, "deployment": deployment, "events": [{ "type": "run_created" }] } });
        call(&w, &s, "write", start("r1", "dpl1")).await.unwrap();
        // The World names the deployment (start() may name another); one that isn't an id is the caller.
        call(&w, &s, "write", start("r2", "not an id!")).await.unwrap();
        assert_eq!(listed(&w), [("r1".to_owned(), "dpl1".to_owned()), ("r2".to_owned(), "dpl1".to_owned())]);
        // Later writes to the run don't list it again; touching keeps it listed.
        call(&w, &s, "write", serde_json::json!({ "ops": [{ "pk": "run/r1", "sk": "h", "v": "head2", "if": { "ver": 1 } }] })).await.unwrap();
        call(&w, &s, "touch", serde_json::json!({ "run": "r1" })).await.unwrap();
        assert_eq!(listed(&w).len(), 2);
        // Another environment's World can't take a run off the list: the run isn't its.
        call(&w, &scope("shop", "production"), "finish", serde_json::json!({ "run": "r1" })).await.unwrap();
        assert_eq!(listed(&w).len(), 2);
        // Ended, it's off the list: its deployment isn't kept for it anymore.
        call(&w, &s, "finish", serde_json::json!({ "run": "r1" })).await.unwrap();
        assert_eq!(listed(&w), [("r2".to_owned(), "dpl1".to_owned())]);
    }

    #[tokio::test]
    async fn a_finished_run_goes_after_its_retention() {
        let store = Store::Memory(MemoryStore::default());
        store.write(&[Op { pk: "p/e/run/r1".into(), sk: "h".into(), v: Some("head".into()), del: false, cond: None }], 1_000).await.unwrap();
        let kept = store.retime("p/e/run/r1", &[], 1_000 + KEPT_S, 1_000).await.unwrap();
        assert_eq!((kept.items, kept.bytes), (1, 4));
        let Store::Memory(m) = &store else { unreachable!() };
        assert_eq!(m.items.lock().unwrap().values().next().unwrap().ttl, 1_000 + KEPT_S);
        // Past its time it reads as missing, and a new one may take its place.
        store.write(&[Op { pk: "p/e/run/r1".into(), sk: "h".into(), v: Some("new".into()), del: false, cond: Some(Cond::Absent("absent".into())) }], 1_000 + KEPT_S + 1).await.unwrap();
    }

    #[test]
    fn keys_and_conditions_read_as_the_world_sends_them() {
        let op: Op = serde_json::from_str(r#"{"pk":"run/a","sk":"h","v":"x","if":{"ver":3}}"#).unwrap();
        assert_eq!(op.cond, Some(Cond::Ver { ver: 3 }));
        let op: Op = serde_json::from_str(r#"{"pk":"run/a","sk":"h","del":true,"if":"absent"}"#).unwrap();
        assert!(op.del && op.cond == Some(Cond::Absent("absent".into())));
        assert!(valid_key("run/wrun_01J", false) && !valid_key("", false) && valid_key("", true) && !valid_key("a\u{0}", true) && !valid_key(&"a".repeat(513), false));
        assert!(is_event("run/r1", "e/000000000001") && !is_event("str/x", "e/1") && !is_event("run/r1", "h"));
    }
}
