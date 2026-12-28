//! S3's objects. A small one is in the database, a bigger one is a file of its own that is never
//! changed: a new version is a new file, and the row says which one counts.

use std::io::Write as _;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{HeaderName, HeaderValue};
use hyper::{Method, Response, StatusCode};
use md5::{Digest, Md5};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};
use tracing::error;

use crate::access::Does;
use crate::clock::Expiry;
use crate::http::{self, Answer, Ask, base64};
use crate::sigv4::{self, decode, encode, hex};
use crate::store::{INLINE_MAX, Store};
use crate::{dynamodb, time};

/// The largest object: what one request can bring, as at S3.
const MAX_OBJECT: u64 = 5 << 30;
/// The longest list of objects to delete, or of parts to join.
const MAX_XML: usize = 2 << 20;
const MAX_KEYS: usize = 1000;
/// What an object keeps of the headers it's written with, besides its own (`x-amz-meta-…`).
const KEPT: [&str; 5] = ["content-type", "cache-control", "content-disposition", "content-encoding", "content-language"];

pub struct Refusal(StatusCode, &'static str, String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.2)
    }
}

impl From<rusqlite::Error> for Refusal {
    fn from(e: rusqlite::Error) -> Self {
        error!(error = %e, "the store's database");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "the store couldn't read or write its database".to_owned())
    }
}

impl From<std::io::Error> for Refusal {
    fn from(e: std::io::Error) -> Self {
        error!(error = %e, "the store's files");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "the store couldn't read or write a file".to_owned())
    }
}

type Done = Result<Response<Answer>, Refusal>;

fn no(status: StatusCode, code: &'static str, message: &str) -> Refusal {
    Refusal(status, code, message.to_owned())
}

fn no_such_key() -> Refusal {
    no(StatusCode::NOT_FOUND, "NoSuchKey", "The specified key does not exist.")
}

fn precondition() -> Refusal {
    no(StatusCode::PRECONDITION_FAILED, "PreconditionFailed", "At least one of the pre-conditions you specified did not hold")
}

pub fn refuse(status: StatusCode, code: &str, message: &str) -> Response<Answer> {
    xml(status, &format!("<Error><Code>{code}</Code><Message>{}</Message></Error>", escape(message)))
}

fn xml(status: StatusCode, body: &str) -> Response<Answer> {
    let mut response = Response::new(Answer::of(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{body}")));
    *response.status_mut() = status;
    response.headers_mut().insert("content-type", HeaderValue::from_static("application/xml"));
    response
}

fn empty(status: StatusCode) -> Response<Answer> {
    let mut response = Response::new(Answer::empty());
    *response.status_mut() = status;
    response
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // XML 1.0 has no way to write the others below a space.
            c if c < ' ' => out.push_str(&format!("&#{};", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// What's in each `<name>` of a request's XML, which the SDKs write without attributes there.
fn inside<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    xml.split(&open).skip(1).filter_map(|rest| rest.split_once(&close).map(|(v, _)| v)).collect()
}

fn unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('&') {
        let (entity, next) = after.split_once(';')?;
        out.push_str(before);
        out.push(match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = entity.strip_prefix('#')?;
                char::from_u32(number.strip_prefix('x').map_or_else(|| number.parse().ok(), |h| u32::from_str_radix(h, 16).ok())?)?
            }
        });
        rest = next;
    }
    out.push_str(rest);
    Some(out)
}

pub async fn answer(store: &Arc<Store>, ask: &Ask, body: Incoming) -> Response<Answer> {
    let head = ask.method == Method::HEAD;
    match route(store, ask, body).await {
        Ok(response) => response,
        // A HEAD's answer has no body, and no way to say more than its status.
        Err(Refusal(status, ..)) if head => empty(status),
        Err(Refusal(status, code, message)) => refuse(status, code, &message),
    }
}

/// Whether the part that asks may do this with an object (`access.rs`).
fn may(ask: &Ask, does: Does, bucket: &str, key: &str) -> Result<(), Refusal> {
    if ask.part.may_object(does, bucket, key) {
        return Ok(());
    }
    let refusal = http::denied(ask.part, &format!("s3:{does:?} {bucket}/{key}"));
    Err(Refusal(StatusCode::FORBIDDEN, "AccessDenied", refusal.message))
}

async fn route(store: &Arc<Store>, ask: &Ask, body: Incoming) -> Done {
    let path = decode(ask.path.strip_prefix('/').unwrap_or(&ask.path)).ok_or_else(|| no(StatusCode::BAD_REQUEST, "InvalidURI", "the key isn't text"))?;
    let (bucket, key) = path.split_once('/').unwrap_or((&path, ""));
    let (bucket, key) = (bucket.to_owned(), key.to_owned());
    if bucket.is_empty() {
        return Err(no(StatusCode::NOT_IMPLEMENTED, "NotImplemented", "a bucket is needed"));
    }
    if key.len() > 1024 {
        return Err(no(StatusCode::BAD_REQUEST, "KeyTooLongError", "Your key is too long"));
    }
    let has = |name: &str| ask.query(name).is_some();
    // One object, or the names in a bucket; the objects of `delete_many` and what a copy is of are
    // in the request, and looked at there.
    let does = match (&ask.method, key.is_empty()) {
        (&Method::GET, true) => Some(Does::List),
        (_, true) => None,
        (&Method::GET | &Method::HEAD, false) => Some(Does::Get),
        (&Method::DELETE, false) if !has("uploadId") => Some(Does::Delete),
        (_, false) => Some(Does::Put),
    };
    if let Some(does) = does {
        may(ask, does, &bucket, if key.is_empty() { ask.query("prefix").unwrap_or_default() } else { &key })?;
    }
    match (&ask.method, key.is_empty()) {
        // Buckets are names, and every name is there.
        (&Method::HEAD | &Method::PUT, true) => {
            whole(ask, body, MAX_XML).await?;
            Ok(empty(StatusCode::OK))
        }
        (&Method::GET, true) if ask.query("list-type") == Some("2") => list(store, ask, bucket).await,
        (&Method::POST, true) if has("delete") => delete_many(store, ask, bucket, &whole(ask, body, MAX_XML).await?).await,
        (&Method::GET | &Method::HEAD, false) => get(store, ask, bucket, key).await,
        (&Method::PUT, false) if ask.header("x-amz-copy-source").is_some() => copy(store, ask, bucket, key).await,
        (&Method::PUT, false) if has("partNumber") => put_part(store, ask, body).await,
        (&Method::PUT, false) if ask.query.iter().all(|(name, _)| name.starts_with("X-Amz-") || name == "x-id") => put(store, ask, body, bucket, key).await,
        (&Method::DELETE, false) if has("uploadId") => abort(store, ask).await,
        (&Method::DELETE, false) => delete(store, ask, bucket, key).await,
        (&Method::POST, false) if has("uploads") => start_upload(store, ask, bucket, key).await,
        (&Method::POST, false) if has("uploadId") => finish_upload(store, ask, &whole(ask, body, MAX_XML).await?, bucket, key).await,
        _ => Err(no(StatusCode::NOT_IMPLEMENTED, "NotImplemented", "the store doesn't do that")),
    }
}

// ---- What comes in

/// A body as it arrives, out of AWS's chunks if it's in them.
struct Upload<'a> {
    body: Incoming,
    chunked: Option<Chunks>,
    ask: &'a Ask,
    hash: Option<ring::digest::Context>,
    /// What the bytes' SHA-256 has to be, in base64: whoever signed an address for one file named it.
    sum: Option<&'a str>,
    size: u64,
    max: u64,
}

/// `aws-chunked`: a length in hex, the bytes, and the next, until one of no length. What follows it
/// is a checksum, which TCP on one machine has no use for.
#[derive(Default)]
struct Chunks {
    held: Vec<u8>,
    left: u64,
    ended: bool,
}

impl Chunks {
    fn feed(&mut self, mut data: &[u8], out: &mut Vec<u8>) -> Option<()> {
        loop {
            if self.ended {
                return Some(());
            }
            if self.left > 2 {
                let n = ((self.left - 2) as usize).min(data.len());
                out.extend_from_slice(&data[..n]);
                self.left -= n as u64;
                data = &data[n..];
            }
            // The line end after a chunk's bytes.
            while (1..=2).contains(&self.left) && !data.is_empty() {
                if data[0] != if self.left == 2 { b'\r' } else { b'\n' } {
                    return None;
                }
                self.left -= 1;
                data = &data[1..];
            }
            if data.is_empty() {
                return Some(());
            }
            let end = data.iter().position(|b| *b == b'\n').map_or(data.len(), |i| i + 1);
            self.held.extend_from_slice(&data[..end]);
            data = &data[end..];
            if self.held.len() > 256 {
                return None;
            }
            if self.held.last() == Some(&b'\n') {
                let line = std::str::from_utf8(&self.held).ok()?.trim_end();
                let size = u64::from_str_radix(line.split(';').next()?, 16).ok()?;
                self.held.clear();
                self.left = if size > MAX_OBJECT { return None } else { size + 2 };
                if size == 0 {
                    self.ended = true;
                    self.left = 0;
                }
            }
        }
    }
}

impl<'a> Upload<'a> {
    fn new(ask: &'a Ask, body: Incoming, max: u64) -> Self {
        let sum = ask.header("x-amz-checksum-sha256");
        Self {
            body,
            chunked: (ask.signed_body == sigv4::Body::Chunked).then(Chunks::default),
            hash: (sum.is_some() || matches!(ask.signed_body, sigv4::Body::Hash(_))).then(|| ring::digest::Context::new(&ring::digest::SHA256)),
            sum,
            ask,
            size: 0,
            max,
        }
    }

    async fn next(&mut self) -> Result<Option<Bytes>, Refusal> {
        let cut = || no(StatusCode::BAD_REQUEST, "IncompleteBody", "The request body terminated unexpectedly");
        loop {
            let Some(frame) = self.body.frame().await else {
                if self.chunked.as_ref().is_some_and(|c| !c.ended) {
                    return Err(cut());
                }
                if let Some(hash) = self.hash.take().map(ring::digest::Context::finish) {
                    if let sigv4::Body::Hash(told) = &self.ask.signed_body
                        && hex(hash.as_ref()) != *told
                    {
                        return Err(no(StatusCode::BAD_REQUEST, "XAmzContentSHA256Mismatch", "The provided 'x-amz-content-sha256' header does not match what was computed."));
                    }
                    if self.sum.is_some_and(|sum| sum != base64(hash.as_ref())) {
                        return Err(no(StatusCode::BAD_REQUEST, "BadDigest", "The SHA256 you specified did not match the calculated checksum."));
                    }
                }
                return Ok(None);
            };
            let Ok(mut data) = frame.map_err(|_| cut())?.into_data() else { continue };
            if let Some(chunks) = &mut self.chunked {
                let mut out = Vec::with_capacity(data.len());
                chunks.feed(&data, &mut out).ok_or_else(cut)?;
                data = out.into();
            }
            if data.is_empty() {
                continue;
            }
            self.size += data.len() as u64;
            if self.size > self.max {
                return Err(no(StatusCode::BAD_REQUEST, "EntityTooLarge", "Your proposed upload exceeds the maximum allowed size"));
            }
            if let Some(hash) = &mut self.hash {
                hash.update(&data);
            }
            return Ok(Some(data));
        }
    }
}

/// A short body, as text.
async fn whole(ask: &Ask, body: Incoming, max: usize) -> Result<String, Refusal> {
    let mut incoming = Upload::new(ask, body, max as u64);
    let mut out = Vec::new();
    while let Some(data) = incoming.next().await? {
        out.extend_from_slice(&data);
    }
    String::from_utf8(out).map_err(|_| no(StatusCode::BAD_REQUEST, "MalformedXML", "the request isn't text"))
}

/// A body that has been kept: in memory while it's small, else in a new file.
struct Kept {
    data: Option<Vec<u8>>,
    file: Option<Unclaimed>,
    size: u64,
    md5: [u8; 16],
}

/// A new file, gone again unless the database came to name it.
struct Unclaimed {
    store: Arc<Store>,
    name: Option<String>,
}

impl Unclaimed {
    fn new(store: &Arc<Store>) -> std::io::Result<(Self, std::fs::File)> {
        let name = Store::new_name();
        let path = store.file(&name);
        std::fs::create_dir_all(path.parent().expect("a file is in a folder"))?;
        let file = std::fs::File::create_new(path)?;
        Ok((Self { store: store.clone(), name: Some(name) }, file))
    }

    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or_default()
    }

    fn claimed(mut self) {
        self.name = None;
    }
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let _ = std::fs::remove_file(self.store.file(name));
        }
    }
}

/// Take a body in, with only one chunk of a big one in memory.
async fn keep(store: &Arc<Store>, ask: &Ask, body: Incoming, inline: bool) -> Result<Kept, Refusal> {
    let mut incoming = Upload::new(ask, body, MAX_OBJECT);
    let mut md5 = Md5::new();
    let mut held = Vec::new();
    let mut file: Option<(Unclaimed, std::fs::File)> = None;
    // Written in pieces of this size, each in one step that may wait for the disk.
    const PIECE: usize = 1 << 20;
    loop {
        let data = incoming.next().await?;
        if let Some(data) = &data {
            md5.update(data);
            held.extend_from_slice(data);
        }
        let full = held.len() >= PIECE;
        let ended = data.is_none();
        if ended && inline && file.is_none() && held.len() <= INLINE_MAX {
            return Ok(Kept { size: held.len() as u64, data: Some(held), file: None, md5: md5.finalize().into() });
        }
        if full || ended {
            let store = store.clone();
            let (kept, back) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
                let (unclaimed, mut f) = match file {
                    Some(there) => there,
                    None => Unclaimed::new(&store)?,
                };
                f.write_all(&held)?;
                held.clear();
                if ended {
                    f.sync_all()?;
                }
                Ok(((unclaimed, f), held))
            })
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))?;
            held = back;
            if ended {
                return Ok(Kept { data: None, file: Some(kept.0), size: incoming.size, md5: md5.finalize().into() });
            }
            file = Some(kept);
        }
    }
}

fn kept_headers(ask: &Ask) -> Value {
    let mut out = Map::new();
    for (name, value) in &ask.headers {
        let name = name.as_str();
        if let Ok(value) = value.to_str()
            && (KEPT.contains(&name) || name.starts_with("x-amz-meta-"))
        {
            // How it was sent isn't how it's kept.
            let value = if name == "content-encoding" { value.split(',').map(str::trim).filter(|e| *e != "aws-chunked").collect::<Vec<_>>().join(", ") } else { value.to_owned() };
            if !value.is_empty() {
                out.insert(name.to_owned(), json!(value));
            }
        }
    }
    Value::Object(out)
}

// ---- Objects

struct Object {
    etag: String,
    size: u64,
    modified: i64,
    headers: Map<String, Value>,
    data: Option<Vec<u8>>,
    file: Option<String>,
}

fn find(tx: &Transaction<'_>, bucket: &str, key: &str, with_data: bool) -> rusqlite::Result<Option<Object>> {
    tx.prepare_cached("SELECT etag, size, modified, headers, CASE WHEN ?3 THEN data END, file FROM objects WHERE bucket = ?1 AND key = ?2")?
        .query_row(params![bucket, key, with_data], |r| {
            Ok(Object {
                etag: r.get(0)?,
                size: r.get(1)?,
                modified: r.get(2)?,
                headers: serde_json::from_str(r.get_ref(3)?.as_str()?).unwrap_or_default(),
                data: r.get(4)?,
                file: r.get(5)?,
            })
        })
        .optional()
}

/// Whether an ETag is one of those a header lists.
fn listed(header: &str, etag: &str) -> bool {
    header.split(',').map(|t| t.trim().trim_start_matches("W/").trim_matches('"')).any(|t| t == "*" || t == etag)
}

/// What a write may find in its place.
#[derive(Clone, Default)]
struct Only {
    absent: bool,
    etag: Option<String>,
}

impl Only {
    fn of(ask: &Ask) -> Self {
        Self { absent: ask.header("if-none-match") == Some("*"), etag: ask.header("if-match").map(str::to_owned) }
    }

    fn check(&self, there: Option<&Object>) -> Result<(), Refusal> {
        match (there, &self.etag) {
            (Some(_), _) if self.absent => Err(precondition()),
            (None, Some(_)) => Err(no_such_key()),
            (Some(o), Some(tag)) if !listed(tag, &o.etag) => Err(precondition()),
            _ => Ok(()),
        }
    }
}

/// Write an object's row. Returns the file of the version it replaced.
fn write(tx: &Transaction<'_>, bucket: &str, key: &str, only: &Only, object: &Object) -> Result<Option<String>, Refusal> {
    let there = find(tx, bucket, key, false)?;
    only.check(there.as_ref())?;
    tx.prepare_cached(
        "INSERT INTO objects (bucket, key, etag, size, modified, headers, data, file) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT DO UPDATE SET etag = excluded.etag, size = excluded.size, modified = excluded.modified, headers = excluded.headers, data = excluded.data, file = excluded.file",
    )?
    .execute(params![bucket, key, object.etag, object.size, object.modified, serde_json::to_string(&object.headers).expect("a map of strings"), object.data, object.file])?;
    Ok(there.and_then(|t| t.file))
}

/// Give an object to a key, and its file, if it has one, with it.
async fn place(store: &Arc<Store>, bucket: String, key: String, only: Only, object: Object, file: Option<Unclaimed>) -> Result<(), Refusal> {
    let state = key.starts_with(STATE);
    let replaced = store.run(move |tx| write(tx, &bucket, &key, &only, &object)).await?;
    if state {
        store.state.send_modify(|n| *n += 1);
    }
    if let Some(file) = file {
        file.claimed();
    }
    store.remove(replaced.into_iter().collect());
    Ok(())
}

async fn put(store: &Arc<Store>, ask: &Ask, body: Incoming, bucket: String, key: String) -> Done {
    let kept = keep(store, ask, body, true).await?;
    let etag = hex(&kept.md5);
    let object = Object {
        etag: etag.clone(),
        size: kept.size,
        modified: time::now_ms(),
        headers: kept_headers(ask).as_object().cloned().unwrap_or_default(),
        data: kept.data,
        file: kept.file.as_ref().map(|f| f.name().to_owned()),
    };
    place(store, bucket, key, Only::of(ask), object, kept.file).await?;
    let mut response = empty(StatusCode::OK);
    tag(&mut response, &etag);
    Ok(response)
}

fn tag(response: &mut Response<Answer>, etag: &str) {
    if let Ok(value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        response.headers_mut().insert("etag", value);
    }
}

/// Where the table of what's served is, and what else the router follows.
const STATE: &str = "state/";

/// Hold back the answer to a reader who names the version it has and says how many seconds it
/// waits (`x-forkrail-wait`), until there's another: the router hears of a new table at once, and
/// asks for nothing meanwhile. S3 has no such thing.
async fn wait(store: &Arc<Store>, ask: &Ask, bucket: &str, key: &str) -> Result<(), Refusal> {
    let Some(seconds) = ask.header(forkrail_common::STORE_WAIT_HEADER).and_then(|s| s.parse::<u64>().ok()) else { return Ok(()) };
    let Some(had) = ask.header("if-none-match").filter(|_| key.starts_with(STATE)) else { return Ok(()) };
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(seconds.min(60));
    let mut written = store.state.subscribe();
    loop {
        let (b, k) = (bucket.to_owned(), key.to_owned());
        let there = store.run(move |tx| Ok::<_, Refusal>(find(tx, &b, &k, false)?)).await?;
        if there.is_none_or(|o| !listed(had, &o.etag)) || !matches!(tokio::time::timeout_at(until, written.changed()).await, Ok(Ok(()))) {
            return Ok(());
        }
    }
}

async fn get(store: &Arc<Store>, ask: &Ask, bucket: String, key: String) -> Done {
    wait(store, ask, &bucket, &key).await?;
    // A file can be replaced between the row's reading and its own: then there's a newer row.
    for _ in 0..5 {
        let head = ask.method == Method::HEAD;
        let (b, k) = (bucket.clone(), key.clone());
        let object = store.run(move |tx| Ok::<_, Refusal>(find(tx, &b, &k, !head)?)).await?.ok_or_else(no_such_key)?;
        match got(store, ask, object).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            done => return done?,
        }
    }
    Err(std::io::Error::other(format!("{bucket}/{key}: its file isn't there")).into())
}

/// An object's contents, for another part of the store.
pub enum Contents {
    Bytes(Vec<u8>),
    File(std::fs::File),
}

pub async fn object(store: &Arc<Store>, bucket: &str, key: &str) -> Result<Option<Contents>, Refusal> {
    let (s, bucket, key) = (store.clone(), bucket.to_owned(), key.to_owned());
    // Its file is opened before another request can replace it.
    store
        .run(move |tx| {
            Ok(match find(tx, &bucket, &key, true)? {
                None => None,
                Some(Object { file: Some(name), .. }) => Some(Contents::File(std::fs::File::open(s.file(&name))?)),
                Some(Object { data, .. }) => Some(Contents::Bytes(data.unwrap_or_default())),
            })
        })
        .await
}

async fn got(store: &Arc<Store>, ask: &Ask, object: Object) -> std::io::Result<Done> {
    let mut response = empty(StatusCode::OK);
    tag(&mut response, &object.etag);
    let headers = response.headers_mut();
    let mut set = |name: &str, value: &str| {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::from_str(value)) {
            headers.insert(name, value);
        }
    };
    set("last-modified", &time::http(object.modified));
    set("accept-ranges", "bytes");
    let since = |name: &str| ask.header(name).and_then(time::from_http);
    if ask.header("if-match").is_some_and(|t| !listed(t, &object.etag)) {
        return Ok(Err(precondition()));
    }
    let unchanged = match ask.header("if-none-match") {
        Some(tags) => listed(tags, &object.etag),
        None => since("if-modified-since").is_some_and(|s| object.modified / 1000 <= s),
    };
    if unchanged {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        return Ok(Ok(response));
    }
    set("content-type", "binary/octet-stream");
    for (name, value) in &object.headers {
        set(name, value.as_str().unwrap_or_default());
    }
    // A presigned address can say what it's downloaded as.
    for (name, value) in &ask.query {
        if let Some(name) = name.strip_prefix("response-")
            && KEPT.contains(&name)
        {
            set(name, value);
        }
    }
    let (mut start, mut len) = (0, object.size);
    match ask.header("range").and_then(|r| range(r, object.size)) {
        None => {}
        Some(None) => return Ok(Err(no(StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange", "The requested range is not satisfiable"))),
        Some(Some((from, to))) => {
            (start, len) = (from, to - from + 1);
            set("content-range", &format!("bytes {from}-{to}/{}", object.size));
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        }
    }
    if ask.method == Method::HEAD {
        response.headers_mut().insert("content-length", len.into());
        return Ok(Ok(response));
    }
    *response.body_mut() = match (&object.file, object.data) {
        (Some(name), _) => Answer::file(&store.file(name), start, len).await?,
        (None, data) => Answer::of(Bytes::from(data.unwrap_or_default()).slice(start as usize..(start + len) as usize)),
    };
    Ok(Ok(response))
}

/// The first and last byte a range asks for. None to answer with all of it, as for one that isn't
/// understood; Some(None) when there's nothing in it.
fn range(header: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let (from, to) = header.strip_prefix("bytes=")?.split_once('-')?;
    if from.is_empty() {
        let last: u64 = to.parse().ok()?;
        return Some((last > 0 && size > 0).then(|| (size.saturating_sub(last), size - 1)));
    }
    let from: u64 = from.parse().ok()?;
    let to = if to.is_empty() { u64::MAX } else { to.parse().ok()? };
    if to < from {
        return None;
    }
    Some((from < size).then(|| (from, to.min(size - 1))))
}

async fn delete(store: &Arc<Store>, ask: &Ask, bucket: String, key: String) -> Done {
    let only = Only { absent: false, etag: ask.header("if-match").map(str::to_owned) };
    let gone = store
        .run(move |tx| {
            let there = find(tx, &bucket, &key, false)?;
            only.check(there.as_ref())?;
            tx.prepare_cached("DELETE FROM objects WHERE bucket = ?1 AND key = ?2")?.execute([&bucket, &key])?;
            Ok::<_, Refusal>(there.and_then(|t| t.file))
        })
        .await?;
    store.remove(gone.into_iter().collect());
    Ok(empty(StatusCode::NO_CONTENT))
}

async fn delete_many(store: &Arc<Store>, ask: &Ask, bucket: String, body: &str) -> Done {
    let keys: Option<Vec<String>> = inside(body, "Object").into_iter().map(|o| unescape(inside(o, "Key").first()?)).collect();
    let keys = keys.filter(|k| !k.is_empty() && k.len() <= MAX_KEYS).ok_or_else(|| no(StatusCode::BAD_REQUEST, "MalformedXML", "the list of keys can't be read"))?;
    for key in &keys {
        may(ask, Does::Delete, &bucket, key)?;
    }
    let gone = store
        .run(move |tx| {
            let mut gone = Vec::new();
            for key in keys {
                gone.extend(tx.prepare_cached("DELETE FROM objects WHERE bucket = ?1 AND key = ?2 RETURNING file")?.query_row([&bucket, &key], |r| r.get::<_, Option<String>>(0)).optional()?.flatten());
            }
            Ok::<_, Refusal>(gone)
        })
        .await?;
    store.remove(gone);
    Ok(xml(StatusCode::OK, "<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"></DeleteResult>"))
}

async fn copy(store: &Arc<Store>, ask: &Ask, bucket: String, key: String) -> Done {
    let bad = || no(StatusCode::BAD_REQUEST, "InvalidArgument", "the copy's source can't be read");
    let source = ask.header("x-amz-copy-source").and_then(decode).ok_or_else(bad)?;
    let (from_bucket, from_key) = source.trim_start_matches('/').split_once('/').map(|(b, k)| (b.to_owned(), k.to_owned())).ok_or_else(bad)?;
    may(ask, Does::Get, &from_bucket, &from_key)?;
    let new_headers = (ask.header("x-amz-metadata-directive") == Some("REPLACE")).then(|| kept_headers(ask).as_object().cloned().unwrap_or_default());
    let wanted = ask.header("x-amz-copy-source-if-match").map(str::to_owned);
    let mut object = store.run(move |tx| Ok::<_, Refusal>(find(tx, &from_bucket, &from_key, true)?)).await?.ok_or_else(no_such_key)?;
    if wanted.is_some_and(|t| !listed(&t, &object.etag)) {
        return Err(precondition());
    }
    // The bytes never change, so a copy can be the same file under another name.
    let file = match object.file.take() {
        Some(name) => {
            let unclaimed = Unclaimed { store: store.clone(), name: Some(Store::new_name()) };
            let (from, to) = (store.file(&name), store.file(unclaimed.name()));
            tokio::fs::create_dir_all(to.parent().expect("a file is in a folder")).await?;
            tokio::fs::hard_link(from, to).await?;
            object.file = Some(unclaimed.name().to_owned());
            Some(unclaimed)
        }
        None => None,
    };
    if let Some(headers) = new_headers {
        object.headers = headers;
    }
    object.modified = time::now_ms();
    let result = format!("<CopyObjectResult><LastModified>{}</LastModified><ETag>&quot;{}&quot;</ETag></CopyObjectResult>", time::iso(object.modified), object.etag);
    place(store, bucket, key, Only::of(ask), object, file).await?;
    Ok(xml(StatusCode::OK, &result))
}

// ---- Lists

async fn list(store: &Arc<Store>, ask: &Ask, bucket: String) -> Done {
    let query = |name: &str| ask.query(name).unwrap_or_default().to_owned();
    let (prefix, delimiter) = (query("prefix"), query("delimiter"));
    let max = ask.query("max-keys").and_then(|m| m.parse().ok()).unwrap_or(MAX_KEYS).min(MAX_KEYS);
    // Where the page before ended: the token is that place, encoded.
    let start = match ask.query("continuation-token") {
        Some(token) => decode(token).ok_or_else(|| no(StatusCode::BAD_REQUEST, "InvalidArgument", "The continuation token provided is incorrect"))?,
        None => query("start-after"),
    };
    let name = bucket.clone();
    let (p, d) = (prefix.clone(), delimiter.clone());
    let (objects, folders, next) = store.run(move |tx| page(tx, &bucket, &p, &d, start, max)).await?;
    let urls = ask.query("encoding-type") == Some("url");
    let show = |key: &str| if urls { encode(key, true) } else { escape(key) };
    let mut out = format!(
        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><MaxKeys>{max}</MaxKeys><IsTruncated>{}</IsTruncated>",
        escape(&name),
        show(&prefix),
        objects.len() + folders.len(),
        next.is_some()
    );
    if !delimiter.is_empty() {
        out.push_str(&format!("<Delimiter>{}</Delimiter>", show(&delimiter)));
    }
    if urls {
        out.push_str("<EncodingType>url</EncodingType>");
    }
    if let Some(next) = next {
        out.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", encode(&next, false)));
    }
    for (key, etag, size, modified) in objects {
        out.push_str(&format!(
            "<Contents><Key>{}</Key><LastModified>{}</LastModified><ETag>&quot;{etag}&quot;</ETag><Size>{size}</Size><StorageClass>STANDARD</StorageClass></Contents>",
            show(&key),
            time::iso(modified)
        ));
    }
    for folder in folders {
        out.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", show(&folder)));
    }
    out.push_str("</ListBucketResult>");
    Ok(xml(StatusCode::OK, &out))
}

type Listed = (Vec<(String, String, u64, i64)>, Vec<String>, Option<String>);

/// Up to `max` objects and folders after `start`, and where to go on if there are more.
fn page(tx: &Transaction<'_>, bucket: &str, prefix: &str, delimiter: &str, start: String, max: usize) -> Result<Listed, Refusal> {
    let (mut objects, mut folders) = (Vec::new(), Vec::new());
    let mut statement = tx.prepare_cached("SELECT key, etag, size, modified FROM objects WHERE bucket = ?1 AND key > ?2 AND key >= ?3 ORDER BY key LIMIT ?4")?;
    // A folder that was given ends in the delimiter: go on after all that's in it.
    let past = |folder: &str| format!("{folder}\u{10FFFF}");
    let mut at = if !delimiter.is_empty() && start.starts_with(prefix) && start[prefix.len()..].ends_with(delimiter) { past(&start) } else { start };
    let mut last = String::new();
    'pages: loop {
        let rows = statement.query_map(params![bucket, at, prefix, MAX_KEYS], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<Vec<_>, _>>()?;
        let full = rows.len() == MAX_KEYS;
        for row in rows {
            let Some(rest) = row.0.strip_prefix(prefix) else { break 'pages };
            let folder = if delimiter.is_empty() { None } else { rest.find(delimiter).map(|i| row.0[..prefix.len() + i + delimiter.len()].to_owned()) };
            if folder.is_some() && folders.last() == folder.as_ref() {
                at = row.0;
                continue;
            }
            if objects.len() + folders.len() == max {
                return Ok((objects, folders, Some(last)));
            }
            at.clone_from(&row.0);
            match folder {
                Some(folder) => {
                    last.clone_from(&folder);
                    // Skip the rest of the folder rather than read it.
                    at = past(&folder);
                    folders.push(folder);
                    continue 'pages;
                }
                None => {
                    last.clone_from(&row.0);
                    objects.push(row);
                }
            }
        }
        if !full {
            break;
        }
    }
    Ok((objects, folders, None))
}

// ---- Uploads in parts

fn no_such_upload() -> Refusal {
    no(StatusCode::NOT_FOUND, "NoSuchUpload", "The specified upload does not exist.")
}

async fn start_upload(store: &Arc<Store>, ask: &Ask, bucket: String, key: String) -> Done {
    let (id, headers) = (Store::new_name(), kept_headers(ask).to_string());
    let result = format!("<InitiateMultipartUploadResult><Bucket>{}</Bucket><Key>{}</Key><UploadId>{id}</UploadId></InitiateMultipartUploadResult>", escape(&bucket), escape(&key));
    store
        .run(move |tx| {
            tx.execute("INSERT INTO uploads (id, bucket, key, headers, started) VALUES (?1, ?2, ?3, ?4, ?5)", params![id, bucket, key, headers, time::now_ms()])?;
            Ok::<_, Refusal>(())
        })
        .await?;
    Ok(xml(StatusCode::OK, &result))
}

async fn put_part(store: &Arc<Store>, ask: &Ask, body: Incoming) -> Done {
    let id = ask.query("uploadId").unwrap_or_default().to_owned();
    let part = ask.query("partNumber").and_then(|p| p.parse::<u32>().ok()).filter(|p| (1..=10_000).contains(p)).ok_or_else(|| no(StatusCode::BAD_REQUEST, "InvalidArgument", "Part number must be an integer between 1 and 10000"))?;
    let kept = keep(store, ask, body, false).await?;
    let file = kept.file.expect("a part is always a file");
    let (name, etag, md5, size) = (file.name().to_owned(), hex(&kept.md5), kept.md5, kept.size);
    let tagged = etag.clone();
    let replaced = store
        .run(move |tx| {
            if !tx.prepare_cached("SELECT 1 FROM uploads WHERE id = ?1")?.exists([&id])? {
                return Err(no_such_upload());
            }
            let there = tx.query_row("SELECT file FROM upload_parts WHERE id = ?1 AND part = ?2", params![id, part], |r| r.get::<_, String>(0)).optional()?;
            tx.execute("INSERT OR REPLACE INTO upload_parts (id, part, etag, md5, size, file) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![id, part, etag, &md5[..], size, name])?;
            Ok(there)
        })
        .await?;
    file.claimed();
    store.remove(replaced.into_iter().collect());
    let mut response = empty(StatusCode::OK);
    tag(&mut response, &tagged);
    Ok(response)
}

type Part = (u32, String, Vec<u8>, u64, String);

fn parts(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<Vec<Part>> {
    tx.prepare_cached("SELECT part, etag, md5, size, file FROM upload_parts WHERE id = ?1 ORDER BY part")?.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect()
}

fn forget(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM upload_parts WHERE id = ?1", [id])?;
    tx.execute("DELETE FROM uploads WHERE id = ?1", [id])?;
    Ok(())
}

async fn finish_upload(store: &Arc<Store>, ask: &Ask, body: &str, bucket: String, key: String) -> Done {
    let id = ask.query("uploadId").unwrap_or_default().to_owned();
    let wanted: Option<Vec<(u32, String)>> =
        inside(body, "Part").into_iter().map(|p| Some((inside(p, "PartNumber").first()?.parse().ok()?, unescape(inside(p, "ETag").first()?)?.trim_matches('"').to_owned()))).collect();
    let wanted = wanted.filter(|w| !w.is_empty()).ok_or_else(|| no(StatusCode::BAD_REQUEST, "MalformedXML", "the list of parts can't be read"))?;
    if !wanted.is_sorted_by_key(|(part, _)| *part) {
        return Err(no(StatusCode::BAD_REQUEST, "InvalidPartOrder", "The list of parts was not in ascending order"));
    }
    let (i, b, k) = (id.clone(), bucket.clone(), key.clone());
    let (headers, there) = store
        .run(move |tx| {
            let headers: Option<String> = tx.query_row("SELECT headers FROM uploads WHERE id = ?1 AND bucket = ?2 AND key = ?3", [&i, &b, &k], |r| r.get(0)).optional()?;
            Ok::<_, Refusal>((headers.ok_or_else(no_such_upload)?, parts(tx, &i)?))
        })
        .await?;
    let chosen: Option<Vec<&Part>> = wanted.iter().map(|(part, etag)| there.iter().find(|p| p.0 == *part && p.1 == *etag)).collect();
    let chosen = chosen.ok_or_else(|| no(StatusCode::BAD_REQUEST, "InvalidPart", "One or more of the specified parts could not be found"))?;
    let mut md5 = Md5::new();
    chosen.iter().for_each(|p| md5.update(&p.2));
    let etag = format!("{}-{}", hex(&md5.finalize()), chosen.len());
    let size = chosen.iter().map(|p| p.3).sum();
    let names: Vec<_> = chosen.iter().map(|p| store.file(&p.4)).collect();
    let s = store.clone();
    // One after the other into a new file; the kernel copies, or shares what's on the disk.
    let file = tokio::task::spawn_blocking(move || -> std::io::Result<Unclaimed> {
        let (unclaimed, mut out) = Unclaimed::new(&s)?;
        for name in names {
            std::io::copy(&mut std::fs::File::open(name)?, &mut out)?;
        }
        out.sync_all()?;
        Ok(unclaimed)
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))?;
    let object = Object { etag: etag.clone(), size, modified: time::now_ms(), headers: serde_json::from_str(&headers).unwrap_or_default(), data: None, file: Some(file.name().to_owned()) };
    let result = format!("<CompleteMultipartUploadResult><Bucket>{}</Bucket><Key>{}</Key><ETag>&quot;{etag}&quot;</ETag></CompleteMultipartUploadResult>", escape(&bucket), escape(&key));
    let only = Only::of(ask);
    let gone = store
        .run(move |tx| {
            let mut gone: Vec<String> = parts(tx, &id)?.into_iter().map(|p| p.4).collect();
            // Ended already, by another request like this one.
            if !tx.prepare_cached("SELECT 1 FROM uploads WHERE id = ?1")?.exists([&id])? {
                return Err(no_such_upload());
            }
            gone.extend(write(tx, &bucket, &key, &only, &object)?);
            forget(tx, &id)?;
            Ok(gone)
        })
        .await?;
    file.claimed();
    store.remove(gone);
    Ok(xml(StatusCode::OK, &result))
}

/// Remove objects whose time has passed, and uploads that nobody finished in a day.
pub async fn expire(store: &Arc<Store>, rules: &Arc<Vec<Expiry>>, now: i64) -> Result<(), Refusal> {
    let rules = rules.clone();
    let gone = store
        .run(move |tx| {
            let mut gone = Vec::new();
            for Expiry { bucket, prefix, days } in &*rules {
                let old = now - i64::from(*days) * 86_400_000;
                let mut remove = tx.prepare("DELETE FROM objects WHERE bucket = ?1 AND key >= ?2 AND key < ?3 AND modified < ?4 RETURNING file")?;
                gone.extend(remove.query_map(params![bucket, prefix, dynamodb::after(prefix).as_deref().unwrap_or("\u{10FFFF}"), old], |r| r.get::<_, Option<String>>(0))?.collect::<Result<Vec<_>, _>>()?.into_iter().flatten());
            }
            let old = tx.prepare("SELECT id FROM uploads WHERE started < ?1")?.query_map([now - 86_400_000], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
            for id in old {
                gone.extend(parts(tx, &id)?.into_iter().map(|p| p.4));
                forget(tx, &id)?;
            }
            Ok::<_, Refusal>(gone)
        })
        .await?;
    store.remove(gone);
    Ok(())
}

async fn abort(store: &Arc<Store>, ask: &Ask) -> Done {
    let id = ask.query("uploadId").unwrap_or_default().to_owned();
    let gone = store
        .run(move |tx| {
            let gone = parts(tx, &id)?;
            forget(tx, &id)?;
            Ok::<_, Refusal>(gone)
        })
        .await?;
    store.remove(gone.into_iter().map(|p| p.4).collect());
    Ok(empty(StatusCode::NO_CONTENT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_s3s() {
        for (header, expected) in [
            ("bytes=0-3", Some(Some((0, 3)))),
            ("bytes=4-", Some(Some((4, 9)))),
            ("bytes=8-100", Some(Some((8, 9)))),
            ("bytes=-3", Some(Some((7, 9)))),
            ("bytes=-100", Some(Some((0, 9)))),
            ("bytes=10-", Some(None)),
            ("bytes=-0", Some(None)),
            ("bytes=5-2", None),
            ("bytes=0-1,4-5", None),
            ("items=0-1", None),
        ] {
            assert_eq!(range(header, 10), expected, "{header}");
        }
    }

    #[test]
    fn chunks_are_put_together_wherever_they_are_cut() {
        let sent = b"5\r\nhello\r\n1\r\n!\r\n0\r\nx-amz-checksum-crc32:AAAA==\r\n\r\n";
        for cut in 0..sent.len() {
            let (mut chunks, mut out) = (Chunks::default(), Vec::new());
            chunks.feed(&sent[..cut], &mut out).unwrap();
            chunks.feed(&sent[cut..], &mut out).unwrap();
            assert_eq!((out.as_slice(), chunks.ended), (&b"hello!"[..], true), "cut at {cut}");
        }
        for wrong in [&b"5\r\nhello0\r\n"[..], b"zz\r\n", b"ffffffffffffffff\r\n", &[b'0'; 300]] {
            assert!(Chunks::default().feed(wrong, &mut Vec::new()).is_none());
        }
    }

    #[test]
    fn xml_goes_there_and_back() {
        let key = "a&b<c>\"d'\u{1}é";
        assert_eq!(unescape(&escape(key)).as_deref(), Some(key));
        assert_eq!(unescape("&#x41;&#66;").as_deref(), Some("AB"));
        assert_eq!(unescape("&nothing;"), None);
        assert_eq!(inside("<Object><Key>a</Key></Object><Object><Key>b</Key></Object>", "Key"), ["a", "b"]);
    }
}
