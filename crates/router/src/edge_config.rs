//! Edge Config on the router (`forkrail_common::edge_config` has the design): each store's
//! version in force, kept close, for the functions of the projects that read it and for readers
//! from outside.
//!
//! **Copies.** The routing table names each store's version (its digest). A version is read from
//! the bucket once, when a function or an outside reader first needs it, and written to this
//! router's disk (`FORKRAIL_EDGE_CONFIG_DIR`, default `/var/lib/forkrail/edge-config`), so a
//! restart or a slow bucket doesn't stop reads. In memory are only the stores read lately: at most
//! `FORKRAIL_EDGE_CONFIG_MEMORY_MB` (default 32) of them, least recently read out first, and none
//! that nobody read for 10 minutes. A router is a small machine shared by every project: what the
//! stores take never grows past the budget, however many stores there are. Only stores that
//! something here asked for are ever read: a router never loads every one.
//!
//! **Functions.** A request to a worker that announced `config` names its project's stores and
//! their digests ([`mark`]). Its runtime asks for a version it hasn't got over the tunnel port as
//! that worker ([`dialed`]), and gets the version in force of a store its project reads, never
//! another's.
//!
//! **From outside.** The install's storage host (`Routes::storage_host`, `storage.<base domain>`,
//! where a path's first part is a store's id, `ecfg_...`; or a host of its own,
//! `FORKRAIL_EDGE_CONFIG_HOST`, all of whose paths are Edge Config's) is answered here as Vercel's
//! `edge-config.vercel.com` is: `GET`/`HEAD` `/<id>/item/<key>`,
//! `/<id>/items[?key=a&key=b]`, `/<id>/digest`, for one of the store's read tokens
//! (`Authorization: Bearer`, or `?token=`). Answers carry the digest as their ETag and in
//! `x-edge-config-digest`, so the SDKs' conditional reads cost a 304. Each read is counted, and
//! logged, as a request of the store's first project (by name), which a paused project's stores
//! aren't served to.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use arc_swap::ArcSwap;
use bytes::Bytes;
use forkrail_common::edge_config::{self as wire, Fetch, Reply, StoreRef};
use forkrail_common::routes::Routes;
use forkrail_common::{PurgeHello, ack_preface, read_json_line};
use http_body_util::{BodyExt, Empty, Full};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HeaderName, HeaderValue, IF_NONE_MATCH};
use hyper::{Method, Request, Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::BoxError;
use crate::proxy::ResponseBody;
use crate::registry::Registry;
use crate::statics::Statics;

/// A store nobody read for this long leaves memory (its disk copy stays).
const IDLE: Duration = Duration::from_secs(10 * 60);
/// How often memory and disk are tidied.
const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// The disk copies, at most: past it the least recently written go first.
const DEFAULT_DISK_MB: u64 = 512;
const DEFAULT_MEMORY_MB: usize = 32;
const DEFAULT_DIR: &str = "/var/lib/forkrail/edge-config";
/// A runtime's fetch must come within this.
const FETCH_READ_TIMEOUT: Duration = Duration::from_secs(5);

static STORES: OnceLock<Arc<EdgeConfigs>> = OnceLock::new();

/// The router's stores, once `init` has run.
pub fn get() -> Option<&'static Arc<EdgeConfigs>> {
    STORES.get()
}

/// Start keeping stores, read from `statics`' bucket, with the settings from the environment.
pub fn init(statics: Arc<Statics>) {
    let mb = |name: &str, default: u64| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(default);
    let dir = std::env::var("FORKRAIL_EDGE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(DEFAULT_DIR));
    let dir = match std::fs::create_dir_all(&dir) {
        Ok(()) => Some(dir),
        Err(e) => {
            warn!(dir = %dir.display(), error = %e, "edge config: no disk copies, stores are read from the bucket after a restart");
            None
        }
    };
    let host = std::env::var("FORKRAIL_EDGE_CONFIG_HOST").ok().map(|h| forkrail_common::routes::normalize_host(&h)).filter(|h| !h.is_empty());
    let stores = Arc::new(EdgeConfigs::new(statics, dir, host, mb("FORKRAIL_EDGE_CONFIG_MEMORY_MB", DEFAULT_MEMORY_MB as u64) as usize * (1 << 20), mb("FORKRAIL_EDGE_CONFIG_DISK_MB", DEFAULT_DISK_MB) << 20));
    info!(host = stores.host.as_deref().unwrap_or("none"), memory = %wire::size(stores.memory_budget as u64), disk = %wire::size(stores.disk_budget), "edge config");
    if STORES.set(stores.clone()).is_ok() {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                stores.sweep_memory(Instant::now());
                let disk = stores.clone();
                let _ = tokio::task::spawn_blocking(move || disk.sweep_disk()).await;
            }
        });
    }
}

/// What the routing table says of stores, made once per table.
#[derive(Default)]
struct Table {
    stores: HashMap<String, StoreRef>,
    /// Project → the stores its functions read.
    projects: HashMap<String, Vec<String>>,
    /// Project → [`wire::HEADER`]'s value for its requests.
    headers: HashMap<String, HeaderValue>,
    /// Store → the project its outside reads are counted for: its first, by name.
    owners: HashMap<String, String>,
    /// The install's storage host, which Edge Config shares with Files.
    storage_host: Option<String>,
}

impl Table {
    fn of(routes: &Routes) -> Self {
        let stores: HashMap<String, StoreRef> = routes.edge_configs.iter().map(|(id, s)| (id.clone(), s.clone())).collect();
        let mut projects = HashMap::new();
        let mut headers = HashMap::new();
        let mut owners: HashMap<String, String> = HashMap::new();
        // The projects come in name order, so the first to name a store is its first by name.
        for (project, routing) in &routes.projects {
            let ids: Vec<String> = routing.edge_configs.iter().filter(|id| stores.contains_key(*id)).take(wire::MAX_PER_PROJECT).cloned().collect();
            if ids.is_empty() {
                continue;
            }
            for id in &ids {
                owners.entry(id.clone()).or_insert_with(|| project.clone());
            }
            let value = wire::header_value(ids.iter().map(|id| (id.as_str(), stores[id].digest.as_str())));
            if let Ok(value) = HeaderValue::from_str(&value) {
                headers.insert(project.clone(), value);
            }
            projects.insert(project.clone(), ids);
        }
        let storage_host = routes.storage_host.as_deref().map(forkrail_common::routes::normalize_host).filter(|h| !h.is_empty());
        Self { stores, projects, headers, owners, storage_host }
    }
}

/// A version in memory.
struct Kept {
    digest: String,
    items: Bytes,
    used: Instant,
}

pub struct EdgeConfigs {
    statics: Arc<Statics>,
    dir: Option<PathBuf>,
    host: Option<String>,
    memory_budget: usize,
    disk_budget: u64,
    table: ArcSwap<Table>,
    memory: Mutex<HashMap<String, Kept>>,
    /// Held while a store's version is read from disk or the bucket, so it's read once.
    loading: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Why a version couldn't be had.
#[derive(Debug, PartialEq, Eq)]
pub enum Missing {
    /// No such store in the table.
    NoStore,
    /// The table names it, but its version couldn't be read.
    Unreadable(String),
}

impl EdgeConfigs {
    fn new(statics: Arc<Statics>, dir: Option<PathBuf>, host: Option<String>, memory_budget: usize, disk_budget: u64) -> Self {
        Self {
            statics,
            dir,
            host,
            memory_budget,
            disk_budget,
            table: ArcSwap::from_pointee(Table::default()),
            memory: Mutex::new(HashMap::new()),
            loading: Mutex::new(HashMap::new()),
        }
    }

    /// Take a new routing table's stores. Versions no longer in force leave memory at once.
    pub fn set_table(&self, routes: &Routes) {
        let table = Table::of(routes);
        self.memory.lock().unwrap().retain(|id, kept| table.stores.get(id).is_some_and(|s| s.digest == kept.digest));
        self.table.store(Arc::new(table));
    }

    /// Whether a request for `path` at `host` is an outside read: any path of the Edge Config
    /// host, and on the storage host, a path whose first part is a store's id.
    pub fn answers(&self, host: &str, path: &str) -> bool {
        let host = forkrail_common::routes::normalize_host(host);
        if self.host.as_deref() == Some(host.as_str()) {
            return true;
        }
        self.table.load().storage_host.as_deref() == Some(host.as_str()) && path.trim_start_matches('/').starts_with(wire::ID_PREFIX)
    }

    /// The version in force of store `id`, and its items as JSON.
    pub async fn items(&self, id: &str) -> Result<(String, Bytes), Missing> {
        let digest = self.table.load().stores.get(id).map(|s| s.digest.clone()).ok_or(Missing::NoStore)?;
        if digest.is_empty() {
            return Ok((digest, Bytes::from_static(wire::EMPTY_ITEMS)));
        }
        if let Some(items) = self.in_memory(id, &digest) {
            return Ok((digest, items));
        }
        let lock = self.loading.lock().unwrap().entry(id.to_owned()).or_default().clone();
        let _held = lock.lock().await;
        // Another reader may have brought it in meanwhile.
        if let Some(items) = self.in_memory(id, &digest) {
            return Ok((digest, items));
        }
        let items = match self.from_disk(id, &digest).await {
            Some(items) => items,
            None => {
                let items = self.statics.object(&wire::items_key(id, &digest)).await.map_err(Missing::Unreadable)?;
                if !matches(&digest, &items) {
                    return Err(Missing::Unreadable(format!("{id}'s version {digest} isn't what its digest says")));
                }
                self.to_disk(id, &digest, &items).await;
                items
            }
        };
        self.keep(id, &digest, items.clone());
        self.loading.lock().unwrap().remove(id);
        Ok((digest, items))
    }

    fn in_memory(&self, id: &str, digest: &str) -> Option<Bytes> {
        let mut memory = self.memory.lock().unwrap();
        let kept = memory.get_mut(id).filter(|k| k.digest == digest)?;
        kept.used = Instant::now();
        Some(kept.items.clone())
    }

    /// Keep a version in memory, within the budget: the least recently read go first. One past
    /// the budget on its own is served but not kept.
    fn keep(&self, id: &str, digest: &str, items: Bytes) {
        if items.len() > self.memory_budget {
            return;
        }
        let mut memory = self.memory.lock().unwrap();
        memory.insert(id.to_owned(), Kept { digest: digest.to_owned(), items, used: Instant::now() });
        let mut used: usize = memory.values().map(|k| k.items.len()).sum();
        while used > self.memory_budget {
            let Some(oldest) = memory.iter().filter(|(k, _)| *k != id).min_by_key(|(_, kept)| kept.used).map(|(k, _)| k.clone()) else { break };
            if let Some(gone) = memory.remove(&oldest) {
                used -= gone.items.len();
            }
        }
    }

    /// Drop what nobody read for [`IDLE`].
    fn sweep_memory(&self, now: Instant) {
        self.memory.lock().unwrap().retain(|_, kept| now.duration_since(kept.used) < IDLE);
    }

    /// Bytes in memory.
    #[cfg(test)]
    fn memory_bytes(&self) -> usize {
        self.memory.lock().unwrap().values().map(|k| k.items.len()).sum()
    }

    fn disk_path(&self, id: &str, digest: &str) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join(id).join(format!("{digest}.json")))
    }

    async fn from_disk(&self, id: &str, digest: &str) -> Option<Bytes> {
        let path = self.disk_path(id, digest)?;
        let bytes = Bytes::from(tokio::fs::read(&path).await.ok()?);
        if matches(digest, &bytes) {
            return Some(bytes);
        }
        let _ = tokio::fs::remove_file(&path).await;
        None
    }

    /// Write a version to disk, in place of the store's older ones.
    async fn to_disk(&self, id: &str, digest: &str, items: &Bytes) {
        let Some(path) = self.disk_path(id, digest) else { return };
        let (items, digest) = (items.clone(), digest.to_owned());
        let written = tokio::task::spawn_blocking(move || {
            let folder = path.parent().expect("a store's folder");
            std::fs::create_dir_all(folder)?;
            let partial = folder.join(format!(".{digest}.partial"));
            std::fs::write(&partial, &items)?;
            std::fs::rename(&partial, &path)?;
            for entry in std::fs::read_dir(folder)?.flatten() {
                if entry.path() != path {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            Ok::<_, std::io::Error>(())
        })
        .await;
        if let Ok(Err(e)) = written {
            warn!(store = id, error = %e, "edge config: couldn't keep a copy on disk");
        }
    }

    /// Take off the disk what no store in the table has any more, and past the budget the least
    /// recently written.
    fn sweep_disk(&self) {
        let Some(dir) = &self.dir else { return };
        let table = self.table.load();
        let Ok(folders) = std::fs::read_dir(dir) else { return };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for folder in folders.flatten() {
            let id = folder.file_name().to_string_lossy().into_owned();
            let current = table.stores.get(&id).map(|s| format!("{}.json", s.digest));
            let Ok(entries) = std::fs::read_dir(folder.path()) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // A version still being written is the writer's.
                if name.starts_with('.') {
                    continue;
                }
                if current.as_deref() != Some(name.as_str()) {
                    let _ = std::fs::remove_file(entry.path());
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    files.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), entry.path()));
                }
            }
            let _ = std::fs::remove_dir(folder.path());
        }
        let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
        files.sort();
        for (_, len, path) in files {
            if total <= self.disk_budget {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
    }

    /// [`wire::HEADER`]'s value for a request to one of `project`'s workers.
    pub fn header_for(&self, project: &str) -> Option<HeaderValue> {
        self.table.load().headers.get(project).cloned()
    }

    /// Whether `project`'s functions read store `id`.
    fn reads(&self, project: &str, id: &str) -> bool {
        self.table.load().projects.get(project).is_some_and(|ids| ids.iter().any(|i| i == id))
    }

    /// An outside read of the Edge Config host: the answer, and the project it's counted for (empty
    /// when the store has none, or isn't there).
    pub async fn answer<B>(&self, req: &Request<B>) -> (Response<ResponseBody>, String) {
        let path = req.uri().path().trim_start_matches('/');
        let (id, rest) = path.split_once('/').unwrap_or((path, ""));
        if !wire::valid_id(id) {
            return (json_error(StatusCode::NOT_FOUND, "not_found", "There's no Edge Config here.", None), String::new());
        }
        let (store, owner) = {
            let table = self.table.load();
            (table.stores.get(id).cloned(), table.owners.get(id).cloned().unwrap_or_default())
        };
        let Some(store) = store else {
            return (json_error(StatusCode::NOT_FOUND, "edge_config_not_found", "The Edge Config could not be found.", None), String::new());
        };
        if !matches!(*req.method(), Method::GET | Method::HEAD) {
            return (json_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "Reads only: change items through the API.", None), owner);
        }
        let token = bearer(req).or_else(|| query_values(req.uri().query(), "token").into_iter().next());
        if !token.is_some_and(|t| store.tokens.contains(&wire::hash_token(&t))) {
            return (json_error(StatusCode::UNAUTHORIZED, "unauthorized", "The token isn't one of this Edge Config's.", None), owner);
        }
        if !owner.is_empty() && crate::budgets::paused(&owner).is_some() {
            return (json_error(StatusCode::SERVICE_UNAVAILABLE, "paused", "The team's spending limit paused this Edge Config.", None), owner);
        }
        let (digest, items) = match self.items(id).await {
            Ok(found) => found,
            Err(e) => {
                warn!(store = id, error = ?e, "edge config: an outside read couldn't be answered");
                return (json_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "The Edge Config can't be read right now; try again in a moment.", None), owner);
            }
        };
        let etag = format!("\"{digest}\"");
        let fresh = req.headers().get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == etag));
        let head = *req.method() == Method::HEAD;
        let body = match rest {
            "items" | "" => {
                let keys = query_values(req.uri().query(), "key");
                if keys.is_empty() {
                    Ok(items)
                } else {
                    some_items(&items, &keys).map(Bytes::from)
                }
            }
            "digest" => Ok(Bytes::from(serde_json::to_vec(&digest).expect("a string"))),
            _ => match rest.strip_prefix("item/") {
                Some(key) if wire::valid_key(key) => match item(&items, key) {
                    Ok(Some(value)) => Ok(Bytes::from(value)),
                    Ok(None) => {
                        let answer = json_error(StatusCode::NOT_FOUND, "edge_config_item_not_found", "The item could not be found.", Some(&digest));
                        return (answer, owner);
                    }
                    Err(e) => Err(e),
                },
                Some(_) => {
                    let answer = json_error(StatusCode::NOT_FOUND, "edge_config_item_not_found", "The item could not be found.", Some(&digest));
                    return (answer, owner);
                }
                None => return (json_error(StatusCode::NOT_FOUND, "not_found", "There's no such Edge Config address.", None), owner),
            },
        };
        let body = match body {
            Ok(body) => body,
            Err(e) => {
                warn!(store = id, error = %e, "edge config: a version didn't parse");
                return (json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "The Edge Config couldn't be read.", None), owner);
            }
        };
        let mut response = if fresh {
            let mut r = Response::new(Empty::new().map_err(|never| match never {}).boxed());
            *r.status_mut() = StatusCode::NOT_MODIFIED;
            r
        } else {
            let length = body.len();
            let mut r = Response::new(if head { Empty::new().map_err(|never| match never {}).boxed() } else { Full::new(body).map_err(|never| match never {}).boxed() });
            r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
            r.headers_mut().insert(CONTENT_LENGTH, HeaderValue::from(length));
            r
        };
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&etag) {
            headers.insert(ETAG, value);
        }
        if let Ok(value) = HeaderValue::from_str(&digest) {
            headers.insert(HeaderName::from_static(wire::DIGEST_HEADER), value);
        }
        // Each reader has its own token: nothing between keeps a copy for another.
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
        (response, owner)
    }
}

/// Whether `items` are the version `digest` names: their SHA-256 starts with it.
fn matches(digest: &str, items: &[u8]) -> bool {
    forkrail_common::hex(&Sha256::digest(items)).starts_with(digest) && !digest.is_empty()
}

/// One item's value as JSON, if the store has it.
fn item(items: &[u8], key: &str) -> Result<Option<Vec<u8>>, String> {
    let map: HashMap<String, Box<serde_json::value::RawValue>> = serde_json::from_slice(items).map_err(|e| e.to_string())?;
    Ok(map.get(key).map(|v| v.get().as_bytes().to_vec()))
}

/// The items with these keys, as a JSON object (those it hasn't got left out, as Vercel does).
fn some_items(items: &[u8], keys: &[String]) -> Result<Vec<u8>, String> {
    let map: HashMap<String, Box<serde_json::value::RawValue>> = serde_json::from_slice(items).map_err(|e| e.to_string())?;
    let picked: std::collections::BTreeMap<&str, &serde_json::value::RawValue> = keys.iter().filter_map(|k| map.get(k).map(|v| (k.as_str(), v.as_ref()))).collect();
    serde_json::to_vec(&picked).map_err(|e| e.to_string())
}

fn bearer<B>(req: &Request<B>) -> Option<String> {
    let value = req.headers().get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_owned()).filter(|t| !t.is_empty())
}

/// A query's values for `name`, decoded. Keys and tokens are letters, digits, `_` and `-`, so
/// only `%XX` and `+` need decoding.
fn query_values(query: Option<&str>, name: &str) -> Vec<String> {
    query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (decode(k) == name).then(|| decode(v))
        })
        .collect()
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if let (Some(hi), Some(lo)) = (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) => {
                out.push(hi << 4 | lo);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An error as Vercel's API words them: `{"error":{"code","message"}}`, with the digest on a
/// missing item's 404 (which tells the SDKs the store is there).
fn json_error(status: StatusCode, code: &str, message: &str, digest: Option<&str>) -> Response<ResponseBody> {
    let body = serde_json::to_vec(&serde_json::json!({"error": {"code": code, "message": message}})).expect("plain json");
    let mut response = Response::new(Full::new(Bytes::from(body)).map_err(|never| match never {}).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    if let Some(value) = digest.and_then(|d| HeaderValue::from_str(d).ok()) {
        response.headers_mut().insert(HeaderName::from_static(wire::DIGEST_HEADER), value);
    }
    response
}

/// Name the stores of `project` and their versions on a request to one of its workers, when the
/// worker keeps them (`config`). A request to a project without stores, or to an older runtime,
/// goes as it is.
pub fn mark<B>(request: &mut Request<B>, project: &str, worker_keeps: bool) {
    let name = HeaderName::from_static(wire::HEADER);
    request.headers_mut().remove(&name);
    if !worker_keeps {
        return;
    }
    if let Some(value) = get().and_then(|stores| stores.header_for(project)) {
        request.headers_mut().insert(name, value);
    }
}

/// A runtime's fetch of a store's version, as its live worker: the version in force of a store
/// its project reads, and nothing of any other's.
pub async fn dialed(mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin, hello: PurgeHello, registry: &Registry) -> Result<(), BoxError> {
    let PurgeHello { worker_id, token } = hello;
    let Some((project, _)) = registry.worker_scope(&worker_id, &token) else {
        return Err(format!("edge config from {worker_id}: unknown worker or bad token").into());
    };
    ack_preface(&mut stream).await?;
    let started = Instant::now();
    let line = tokio::time::timeout(FETCH_READ_TIMEOUT, read_json_line(&mut stream, wire::MAX_FETCH_LINE)).await.map_err(|_| "edge config: no request in time")??;
    let (reply, items, id) = match (serde_json::from_slice::<Fetch>(&line), get()) {
        (Err(e), _) => (Reply { error: Some(format!("not a fetch: {e}")), ..Reply::default() }, None, String::new()),
        (Ok(_), None) => (Reply { error: Some("this router keeps no Edge Config".into()), ..Reply::default() }, None, String::new()),
        (Ok(fetch), Some(stores)) if !stores.reads(&project, &fetch.id) => (Reply { error: Some(format!("{project} doesn't read {}", fetch.id)), ..Reply::default() }, None, fetch.id),
        (Ok(fetch), Some(stores)) => match stores.items(&fetch.id).await {
            Ok((digest, items)) => (Reply { ok: true, digest: Some(digest), length: Some(items.len() as u64), error: None }, Some(items), fetch.id),
            Err(e) => (Reply { error: Some(format!("{e:?}")), ..Reply::default() }, None, fetch.id),
        },
    };
    let mut out = serde_json::to_vec(&reply)?;
    out.push(b'\n');
    if let Some(items) = &items {
        out.extend_from_slice(items);
    }
    stream.write_all(&out).await?;
    stream.shutdown().await.ok();
    info!(worker = %worker_id, %project, store = %id, ok = reply.ok, bytes = items.as_ref().map_or(0, Bytes::len), ms = started.elapsed().as_millis() as u64, "edge config fetch");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use forkrail_common::routes::ProjectRouting;
    use std::path::Path;
    use http_body_util::BodyExt;

    fn digest_of(items: &[u8]) -> String {
        forkrail_common::hex(&Sha256::digest(items))[..32].to_owned()
    }

    /// A bucket in a folder with `items` as store `id`'s version, a table naming it for `projects`,
    /// and the stores kept from it.
    fn setup(dir: &Path, id: &str, items: &[u8], token: &str, projects: &[&str], memory: usize) -> (EdgeConfigs, String) {
        let digest = digest_of(items);
        let key = dir.join("bucket").join(wire::items_key(id, &digest));
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, items).unwrap();
        let statics = Arc::new(Statics::new(crate::statics::Source::Dir(dir.join("bucket")), 1 << 20));
        let stores = EdgeConfigs::new(statics, Some(dir.join("disk")), Some("config.example.com".into()), memory, 1 << 30);
        let mut routes = Routes { storage_host: Some("storage.example.com".into()), ..Routes::default() };
        routes.edge_configs.insert(id.into(), StoreRef { digest: digest.clone(), bytes: items.len() as u64, tokens: vec![wire::hash_token(token)], team: None, updated: 1 });
        for p in projects {
            routes.projects.insert((*p).into(), ProjectRouting { edge_configs: vec![id.into()], ..ProjectRouting::default() });
        }
        stores.set_table(&routes);
        (stores, digest)
    }

    fn request(path: &str, token: Option<&str>) -> Request<()> {
        let mut b = Request::builder().uri(format!("https://config.example.com{path}"));
        if let Some(t) = token {
            b = b.header(AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(()).unwrap()
    }

    async fn body(r: Response<ResponseBody>) -> (StatusCode, hyper::HeaderMap, String) {
        let (parts, body) = r.into_parts();
        (parts.status, parts.headers, String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap())
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forkrail-edge-config-{name}-{}", forkrail_common::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn reads_as_vercels_edge_config_does() {
        let dir = temp("reads");
        let (stores, digest) = setup(&dir, "ecfg_a1", br#"{"flag":true,"list":[1,2],"text":"hi"}"#, "tok", &["shop"], 1 << 20);
        assert!(stores.answers("CONFIG.example.com.", "/anything") && !stores.answers("shop.example.com", "/ecfg_a1/items"));
        // On the storage host, which Files shares: only paths that start with a store's id.
        assert!(stores.answers("storage.example.com", "/ecfg_a1/items") && !stores.answers("storage.example.com", "/filesstore1/a.txt") && !stores.answers("storage.example.com", "/_api"));

        let (status, headers, text) = body(stores.answer(&request("/ecfg_a1/item/flag", Some("tok"))).await.0).await;
        assert_eq!((status, text.as_str()), (StatusCode::OK, "true"));
        assert_eq!(headers[wire::DIGEST_HEADER], digest.as_str());
        assert_eq!(headers[ETAG], format!("\"{digest}\"").as_str());

        // A key it hasn't got: 404 with the digest, which the SDKs read as `undefined`.
        let (status, headers, _) = body(stores.answer(&request("/ecfg_a1/item/nope", Some("tok"))).await.0).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(headers.contains_key(wire::DIGEST_HEADER));

        let (status, _, text) = body(stores.answer(&request("/ecfg_a1/items?version=1&key=flag&key=text&key=nope", Some("tok"))).await.0).await;
        assert_eq!((status, text.as_str()), (StatusCode::OK, r#"{"flag":true,"text":"hi"}"#));
        let (_, _, text) = body(stores.answer(&request("/ecfg_a1/items?version=1", Some("tok"))).await.0).await;
        assert_eq!(text, r#"{"flag":true,"list":[1,2],"text":"hi"}"#);
        let (_, _, text) = body(stores.answer(&request("/ecfg_a1/digest?version=1", Some("tok"))).await.0).await;
        assert_eq!(text, format!("\"{digest}\""));
        // The token in the query, as a connection string has it.
        let (status, _, _) = body(stores.answer(&request("/ecfg_a1/items?token=tok", None)).await.0).await;
        assert_eq!(status, StatusCode::OK);

        // Counted for its first project.
        assert_eq!(stores.answer(&request("/ecfg_a1/items", Some("tok"))).await.1, "shop");

        // The same version again: 304.
        let mut conditional = request("/ecfg_a1/items", Some("tok"));
        conditional.headers_mut().insert(IF_NONE_MATCH, HeaderValue::from_str(&format!("\"{digest}\"")).unwrap());
        assert_eq!(stores.answer(&conditional).await.0.status(), StatusCode::NOT_MODIFIED);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn refuses_other_tokens_stores_and_writes() {
        let dir = temp("refuses");
        let (stores, _) = setup(&dir, "ecfg_a1", br#"{"flag":true}"#, "tok", &["shop"], 1 << 20);
        assert_eq!(stores.answer(&request("/ecfg_a1/item/flag", Some("other"))).await.0.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(stores.answer(&request("/ecfg_a1/item/flag", None)).await.0.status(), StatusCode::UNAUTHORIZED);
        let (status, headers, _) = body(stores.answer(&request("/ecfg_zz9/item/flag", Some("tok"))).await.0).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!headers.contains_key(wire::DIGEST_HEADER), "an unknown store is no store, not a missing key");
        let mut put = request("/ecfg_a1/items", Some("tok"));
        *put.method_mut() = Method::PATCH;
        assert_eq!(stores.answer(&put).await.0.status(), StatusCode::METHOD_NOT_ALLOWED);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn keeps_a_disk_copy_and_memory_within_its_budget() {
        let dir = temp("memory");
        let items = format!("{{\"big\":\"{}\"}}", "x".repeat(600));
        let (stores, digest) = setup(&dir, "ecfg_a1", items.as_bytes(), "tok", &["shop"], 1000);
        let (got, bytes) = stores.items("ecfg_a1").await.unwrap();
        assert_eq!((got.as_str(), bytes.len()), (digest.as_str(), items.len()));
        assert!(dir.join("disk/ecfg_a1").join(format!("{digest}.json")).exists());
        assert_eq!(stores.memory_bytes(), items.len());

        // The bucket's copy gone: the disk's serves.
        std::fs::remove_dir_all(dir.join("bucket")).unwrap();
        stores.memory.lock().unwrap().clear();
        assert_eq!(stores.items("ecfg_a1").await.unwrap().1.len(), items.len());

        // A second store that doesn't fit beside it: the least recently read goes.
        let other = format!("{{\"b\":\"{}\"}}", "y".repeat(500));
        let other_digest = digest_of(other.as_bytes());
        let key = dir.join("bucket").join(wire::items_key("ecfg_b2", &other_digest));
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, &other).unwrap();
        let mut routes = Routes::default();
        routes.edge_configs.insert("ecfg_a1".into(), StoreRef { digest: digest.clone(), ..StoreRef::default() });
        routes.edge_configs.insert("ecfg_b2".into(), StoreRef { digest: other_digest, ..StoreRef::default() });
        stores.set_table(&routes);
        stores.items("ecfg_b2").await.unwrap();
        assert!(stores.memory_bytes() <= 1000);
        assert!(stores.in_memory("ecfg_a1", &digest).is_none());

        // Unread for the idle time: out of memory, still on disk.
        stores.sweep_memory(Instant::now() + IDLE + Duration::from_secs(1));
        assert_eq!(stores.memory_bytes(), 0);
        assert!(dir.join("disk/ecfg_a1").join(format!("{digest}.json")).exists());

        // A store that leaves the table leaves the disk at the next sweep.
        routes.edge_configs.remove("ecfg_a1");
        stores.set_table(&routes);
        stores.sweep_disk();
        assert!(!dir.join("disk/ecfg_a1").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_version_that_isnt_its_digest_is_refused() {
        let dir = temp("digest");
        let (stores, digest) = setup(&dir, "ecfg_a1", br#"{"a":1}"#, "tok", &["shop"], 1 << 20);
        std::fs::write(dir.join("bucket").join(wire::items_key("ecfg_a1", &digest)), br#"{"a":2}"#).unwrap();
        assert!(matches!(stores.items("ecfg_a1").await, Err(Missing::Unreadable(_))));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_header_names_each_projects_own_stores() {
        let mut routes = Routes::default();
        routes.edge_configs.insert("ecfg_a1".into(), StoreRef { digest: "aa".into(), ..StoreRef::default() });
        routes.edge_configs.insert("ecfg_b2".into(), StoreRef::default());
        routes.projects.insert("shop".into(), ProjectRouting { edge_configs: vec!["ecfg_a1".into(), "ecfg_b2".into(), "ecfg_gone".into()], ..ProjectRouting::default() });
        routes.projects.insert("blog".into(), ProjectRouting { edge_configs: vec!["ecfg_b2".into()], ..ProjectRouting::default() });
        let table = Table::of(&routes);
        assert_eq!(table.headers["shop"], "ecfg_a1=aa,ecfg_b2=");
        assert_eq!(table.headers["blog"], "ecfg_b2=");
        // Counted for the first by name.
        assert_eq!(table.owners["ecfg_b2"], "blog");
        assert!(!table.headers.contains_key("other"));
    }

    #[test]
    fn queries_decode() {
        assert_eq!(query_values(Some("version=1&key=a&key=b%2Dc&token=t%20x"), "key"), ["a", "b-c"]);
        assert_eq!(query_values(Some("token=t+x"), "token"), ["t x"]);
        assert!(query_values(None, "key").is_empty());
    }
}
