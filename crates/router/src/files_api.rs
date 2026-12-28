//! The Vercel Blob API (version 13, as `@vercel/blob` 3 calls it) at `https://<storage host>/_api`,
//! which apps reach with `VERCEL_BLOB_API_URL` (and `NEXT_PUBLIC_VERCEL_BLOB_API_URL` for client
//! uploads), set by Connect (`files.rs` has the design). Every answer is JSON; errors are
//! `{"error":{"code","message"}}` with the codes `@vercel/blob` maps to its errors (and never
//! `unknown_error`, which it retries ten times).
//!
//! | Call | SDK | S3 |
//! | --- | --- | --- |
//! | `PUT /?pathname=` | `put`, `createFolder`, client `upload` | head (unless a random suffix), put |
//! | `PUT /?pathname=&fromUrl=` | `copy` | head, head, copy |
//! | `POST /rename?pathname=&fromUrl=` | `rename` | the same, then delete |
//! | `GET /?url=` | `head` | head |
//! | `GET /?prefix=&limit=&cursor=&mode=` | `list` | list (and the store's expiry list) |
//! | `POST /delete {urls}` | `del` | delete |
//! | `POST /mpu` (`x-mpu-action`: create, upload, complete) | multipart `put`, `createMultipartUpload`... | multipart |
//! | `POST /set-ttl {url\|urls, ttlDays}` | `setTtl` | head, copy onto itself |
//! | `POST /signed-token` | `issueSignedToken` | none (`files_presign.rs`) |
//! | `POST /put-optimized?pathname=&width=&quality=&format=` | `put`/`putImage` with `optimizeImage` | head (unless a random suffix), put |
//! | `POST /put-from-url?pathname=&url=&width=...` | `putFromUrl`, `putImage(url)` | head (unless a random suffix), put |
//! | `DELETE /?pathname=` | a presigned `delete` URL | delete |
//!
//! Control's own: `GET /_stats` (what a store holds) and `POST /_empty` (a store being deleted).
//!
//! **Expiry.** A file written with `ttlDays` carries its expiry in its metadata, and a marker
//! `files/_ttl/<id>/<expiry ms>/<pathname>` (no store's id starts with `_`) lets a list leave it
//! out once it's due, and the daily retention run delete it. A marker older than its file is
//! stale (the file was written again since): the run checks the file before deleting it.
//!
//! A client token (`vercel_blob_client_...`) may only upload, within what it was signed with: its
//! pathname, content types, size, overwrite and suffix options. Its `onUploadCompleted` callback
//! is posted once the file is in, signed as `handleUpload` checks, to a public address only. A
//! presigned URL may do the one thing it was signed for, within its constraints (a presigned
//! upload's callback is signed with Ed25519, as `handleUploadPresigned` checks).
//!
//! `optimizeImage`: the install's image optimizer (`images.rs`, the function `/_vercel/image`
//! uses) resizes the image, sent up to 4 MB or fetched from a URL, and the result is kept here.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use bytes::{Bytes, BytesMut};
use forkrail_common::files::{self as wire, CONTROL_TOKEN};
use forkrail_common::prices::Meter;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::files::{Auth, Call, ClientPayload, DEFAULT_MAX_AGE, check_pathname, content_type_of, disposition, file_url, full, is_from, normalize_type, target, type_allowed, with_random_suffix};
use crate::files_bucket::{Body, Cond, Failed, Write};
use crate::proxy::ResponseBody;

/// Vercel's least `cacheControlMaxAge`.
const MIN_MAX_AGE: u64 = 60;
/// A body of unknown length is cut into parts of this size, so no more than one is held at a
/// time; S3 takes parts of 5 MiB to 5 GiB.
const PART: usize = 8 * 1024 * 1024;
/// Bodies of unknown length held at once, a part each: past it, uploads wait their turn.
static PARTS_HELD: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(16));
/// S3's largest single put.
const MAX_PUT: u64 = 5 * 1024 * 1024 * 1024;
const MAX_DELETE: usize = 1000;
/// The most `setTtl` takes at once, as Vercel's.
const MAX_SET_TTL: usize = 1000;
/// The largest image `optimizeImage` takes in a request: what the optimizer takes inline.
const MAX_OPTIMIZE: usize = crate::images::MAX_INLINE_SOURCE;
/// JSON bodies (deletes, TTLs, parts, signed tokens), at most.
const MAX_JSON: usize = 1024 * 1024;
pub const DAY_MS: u64 = 86_400_000;
pub const MAX_TTL_DAYS: u64 = 730;
/// Where the markers of files that expire are kept: `files/_ttl/<id>/<15-digit ms>/<pathname>`.
pub const TTL_PREFIX: &str = "files/_ttl/";
/// Files `_stats` counts at most, in pages of a thousand.
const STATS_PAGES: usize = 20;
/// The output types `optimizeImage` takes (`format`, as MIME types).
const FORMATS: [&str; 4] = ["image/jpeg", "image/png", "image/webp", "image/avif"];

pub fn ttl_marker(store: &str, at: u64, pathname: &str) -> String {
    format!("{TTL_PREFIX}{store}/{at:015}/{pathname}")
}

const CORS: [(&str, &str); 3] = [("access-control-allow-origin", "*"), ("access-control-allow-methods", "GET, HEAD, PUT, POST, DELETE, OPTIONS"), ("access-control-max-age", "86400")];

pub fn preflight(headers: &HeaderMap) -> Response<ResponseBody> {
    let mut response = Response::new(full(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    for (k, v) in CORS {
        response.headers_mut().insert(k, HeaderValue::from_static(v));
    }
    let asked = headers.get("access-control-request-headers").cloned().unwrap_or_else(|| HeaderValue::from_static("authorization, content-type"));
    response.headers_mut().insert("access-control-allow-headers", asked);
    response
}

pub fn json_answer(body: &Value, status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(full(body.to_string()));
    *response.status_mut() = status;
    for (k, v) in CORS {
        response.headers_mut().insert(k, HeaderValue::from_static(v));
    }
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    response.headers_mut().insert(hyper::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn ok(body: Value) -> Result<Response<ResponseBody>, String> {
    Ok(json_answer(&body, StatusCode::OK))
}

pub fn fail(status: StatusCode, code: &str, message: &str) -> Response<ResponseBody> {
    json_answer(&json!({"error": {"code": code, "message": message}}), status)
}

fn bad_request(message: &str) -> Response<ResponseBody> {
    fail(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn not_found() -> Response<ResponseBody> {
    fail(StatusCode::NOT_FOUND, "not_found", "The requested blob does not exist")
}

fn mismatch() -> Response<ResponseBody> {
    fail(StatusCode::PRECONDITION_FAILED, "precondition_failed", "Precondition failed: ETag mismatch.")
}

fn too_large(max: u64) -> Response<ResponseBody> {
    bad_request(&format!("the file length cannot be greater than {max} bytes"))
}

fn exists() -> Response<ResponseBody> {
    bad_request("This blob already exists, use `allowOverwrite: true` if you want to overwrite it. Or `addRandomSuffix: true` to generate a unique filename.")
}

fn forbidden() -> Response<ResponseBody> {
    fail(StatusCode::FORBIDDEN, "forbidden", "Access denied, please provide a valid token for this resource.")
}

/// An S3 failure the caller can't fix: the service is unavailable (never `unknown_error`).
fn s3(e: Failed) -> String {
    format!("{e:?}")
}

/// `ms` as JavaScript's `toISOString` writes it.
pub fn iso(ms: u64) -> String {
    let days = (ms / DAY_MS) as i64;
    let rem = ms % DAY_MS;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000)
}

/// `ttlDays` from a header, a query or a token: a whole number of days, none if not set, or why
/// not.
pub fn ttl_from(raw: Option<&Value>) -> Result<Option<u64>, String> {
    let err = || format!("ttlDays must be an integer between 1 and {MAX_TTL_DAYS}");
    let days = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if s.is_empty() => return Ok(None),
        Some(Value::String(s)) if s.bytes().all(|b| b.is_ascii_digit()) => s.parse::<u64>().map_err(|_| err())?,
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64).ok_or_else(err)?,
        Some(_) => return Err(err()),
    };
    if !(1..=MAX_TTL_DAYS).contains(&days) {
        return Err(err());
    }
    Ok(Some(days))
}

impl Call<'_> {
    fn store(&self) -> &str {
        self.auth.store()
    }

    fn key_of(&self, pathname: &str) -> String {
        wire::object_key(self.store(), pathname)
    }

    fn url_of(&self, pathname: &str) -> String {
        file_url(self.host, self.store(), pathname)
    }

    /// The caller's store's pathname a URL or pathname names; none if it names another store.
    fn pathname_in(&self, url_or_pathname: &str) -> Option<String> {
        let (store, pathname) = target(url_or_pathname, self.host, self.files.also_at().as_deref())?;
        (store.is_none() || store.as_deref() == Some(self.store())).then_some(pathname)
    }

    fn written(&self, pathname: &str, write: &Write, etag: &str) -> Value {
        let url = self.url_of(pathname);
        let mut answer = json!({
            "url": url,
            "downloadUrl": format!("{url}?download=1"),
            "pathname": pathname,
            "contentType": write.content_type,
            "contentDisposition": write.disposition,
            "etag": etag,
        });
        if let Some((at, _)) = write.expires {
            answer["expiresAt"] = json!(iso(at));
        }
        answer
    }
}

/// What a write may do, from its headers and, for a client token or presigned URL, what it
/// allows.
#[derive(Debug, Clone)]
struct Plan {
    pathname: String,
    content_type: String,
    max_age: u64,
    allow_overwrite: bool,
    suffix: bool,
    if_match: Option<String>,
    max: Option<u64>,
    /// Days the file lives, from now.
    ttl: Option<u64>,
}

impl Plan {
    fn write(&self, now: u64) -> Write {
        Write {
            content_type: self.content_type.clone(),
            disposition: disposition("inline", &self.pathname),
            cache_control: format!("public, max-age={}", self.max_age),
            max_age: self.max_age,
            expires: self.ttl.map(|d| (now + d * DAY_MS, d as u32)),
            born: None,
        }
    }
}

/// How a write goes: what an rw token's holder sends, or what a client token or presigned URL was
/// signed with ([`Options::signed`]).
#[derive(Debug, PartialEq)]
struct Options {
    suffix: bool,
    allow_overwrite: bool,
    if_match: Option<String>,
    max_age: f64,
    ttl: Option<Value>,
}

impl Options {
    /// A client token's or presigned URL's: what it was signed with, never what its holder sends
    /// (the SDK sends none of these with a client token but `ifMatch`), and with nothing signed
    /// Vercel's defaults. A condition the holder sends (`x-if-match`) is taken only where the
    /// token lets it overwrite, since the write it allows is an overwrite.
    fn signed(p: &ClientPayload, sent_if_match: Option<String>, default_max_age: f64) -> Self {
        let allow_overwrite = p.allow_overwrite.unwrap_or(false);
        Options {
            suffix: p.add_random_suffix.unwrap_or(false),
            allow_overwrite,
            if_match: p.if_match.clone().or(sent_if_match.filter(|_| allow_overwrite)),
            max_age: p.max_age.unwrap_or(default_max_age),
            ttl: p.ttl_days.clone(),
        }
    }
}

fn plan(call: &Call, headers: &HeaderMap, raw: Option<&str>, default_type: Option<&str>, default_max_age: Option<u64>) -> Result<Plan, Response<ResponseBody>> {
    let pathname = check_pathname(raw.unwrap_or_default()).map_err(|e| bad_request(&e))?;
    let h = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(access) = h("x-vercel-blob-access")
        && access != call.entry.access.name()
    {
        let own = call.entry.access.name();
        return Err(bad_request(&format!("Cannot use {access} access on a {own} store. The store is configured with {own} access.")));
    }
    let flag = |name: &str| h(name).map(|v| v == "1");
    let default_max_age = default_max_age.unwrap_or(DEFAULT_MAX_AGE) as f64;
    let sent = Options {
        suffix: flag("x-add-random-suffix").unwrap_or(false),
        allow_overwrite: flag("x-allow-overwrite").unwrap_or(false),
        if_match: h("x-if-match").map(str::to_owned),
        max_age: match h("x-cache-control-max-age") {
            Some(v) => v.trim().parse::<f64>().unwrap_or(f64::NAN),
            None => default_max_age,
        },
        ttl: h("x-ttl-days").map(|v| Value::String(v.to_owned())),
    };
    let sent_type = h("x-content-type").filter(|t| !t.is_empty()).map(str::to_owned).or_else(|| default_type.map(str::to_owned)).unwrap_or_else(|| content_type_of(&pathname));
    // One type, kept as the routers serve it, judged as it's kept (files.rs `normalize_type`).
    let Some(content_type) = normalize_type(&sent_type) else { return Err(bad_request("contentType isn't a content type")) };
    let mut max = None;
    let mut options = sent;
    if let Some(p) = call.auth.limits() {
        if p.pathname != pathname {
            return Err(bad_request(&format!(r#"The "pathname" "{pathname}" does not match the token payload pathname "{}""#, p.pathname)));
        }
        if let Some(allowed) = &p.allowed_content_types
            && !type_allowed(&content_type, allowed)
        {
            return Err(bad_request(&format!(r#"contentType "{content_type}" is not allowed"#)));
        }
        options = Options::signed(p, options.if_match, default_max_age);
        max = p.maximum_size;
    }
    let Options { suffix, mut allow_overwrite, if_match, max_age, ttl } = options;
    let ttl = ttl_from(ttl.as_ref()).map_err(|e| bad_request(&e))?;
    if !max_age.is_finite() || max_age < 0.0 {
        return Err(bad_request("cacheControlMaxAge must be a number of seconds"));
    }
    if if_match.is_some() {
        allow_overwrite = true;
    }
    Ok(Plan { pathname: if suffix { with_random_suffix(&pathname) } else { pathname }, content_type, max_age: (max_age as u64).max(MIN_MAX_AGE), allow_overwrite, suffix, if_match, max, ttl })
}

/// Whether the write may go ahead, and on what condition, or the refusal.
async fn guard(call: &Call<'_>, plan: &Plan, now: u64) -> Result<Result<Cond, Response<ResponseBody>>, String> {
    if plan.suffix && plan.if_match.is_none() {
        return Ok(Ok(Cond::Absent));
    }
    let old = call.files.bucket.head(call.store(), &call.key_of(&plan.pathname)).await.map_err(s3)?;
    // An expired file is gone for writes as for reads: it's what this write replaces.
    let live = old.as_ref().filter(|m| !m.expired(now));
    if let Some(want) = &plan.if_match {
        return Ok(match live {
            Some(m) if same_etag(&m.etag, want) => Ok(Cond::Match(m.etag.clone())),
            _ => Err(mismatch()),
        });
    }
    if live.is_some() && !plan.allow_overwrite {
        return Ok(Err(exists()));
    }
    Ok(Ok(match (&old, plan.allow_overwrite) {
        (_, true) => Cond::None,
        (Some(expired), false) => Cond::Match(expired.etag.clone()),
        (None, false) => Cond::Absent,
    }))
}

fn same_etag(a: &str, b: &str) -> bool {
    let bare = |e: &str| e.trim().trim_start_matches("W/").trim_matches('"').to_owned();
    bare(a) == bare(b)
}

/// After a write: the file's expiry marker, and a client or presigned upload's callback.
async fn after(call: &Call<'_>, pathname: &str, write: &Write, answer: &Value) {
    if let Some((at, _)) = write.expires {
        let marker = ttl_marker(call.store(), at, pathname);
        if let Err(e) = call.files.bucket.put(call.store(), &marker, Body::Bytes(Bytes::new()), &Write { content_type: "application/octet-stream".into(), ..Write::default() }, &Cond::None).await {
            warn!(store = call.store(), error = ?e, "files: an expiry's marker wasn't written; the file still expires on read");
        }
    }
    let Some((url, payload)) = call.auth.limits().and_then(|p| p.callback.clone()) else { return };
    let body = json!({"type": "blob.upload-completed", "payload": {"blob": answer, "tokenPayload": payload}}).to_string();
    let signature = match &call.auth {
        Auth::Client { token, .. } => forkrail_common::hex(&wire::hmac_sha256(token.as_bytes(), body.as_bytes())),
        Auth::Presigned(_) => crate::files_presign::sign_webhook(&call.key, call.store(), body.as_bytes()),
        Auth::Rw { .. } => return,
    };
    let Some(client) = call.external.cloned() else { return };
    let store = call.store().to_owned();
    tokio::spawn(async move { deliver(client, &url, body, signature, &store).await });
}

/// `blob.upload-completed`, posted to the app as Vercel posts it: to a public address only, three
/// tries.
async fn deliver(client: crate::proxy::External, url: &str, body: String, signature: String, store: &str) {
    let Ok(uri) = url.parse::<hyper::Uri>() else { return };
    if !matches!(uri.scheme_str(), Some("https" | "http")) {
        return;
    }
    let literal = uri.host().and_then(|h| h.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().ok());
    if literal.is_some_and(|ip| !crate::proxy::is_public(ip)) {
        warn!(store, "files: an upload's callback to an address that isn't public was refused");
        return;
    }
    for attempt in 0..3u64 {
        let request = Request::post(uri.clone())
            .header(CONTENT_TYPE, "application/json")
            .header("x-vercel-signature", &signature)
            .body(http_body_util::Full::new(Bytes::from(body.clone())).map_err(|never| match never {}).boxed())
            .expect("a valid request");
        let sent = tokio::time::timeout(Duration::from_secs(15), client.request(request)).await;
        if let Ok(Ok(response)) = sent
            && response.status().is_success()
        {
            return;
        }
        tokio::time::sleep(Duration::from_secs(attempt + 1)).await;
    }
    warn!(store, "files: an upload's callback wasn't taken");
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok())
}

/// A request's body, up to `max` bytes: none if it's longer (or cut short).
async fn body_up_to(body: Incoming, max: usize) -> Option<Bytes> {
    http_body_util::Limited::new(body, max).collect().await.ok().map(|b| b.to_bytes())
}

async fn json_body(body: Incoming) -> Option<Value> {
    body_up_to(body, MAX_JSON).await.and_then(|b| serde_json::from_slice(&b).ok())
}

/// The next part of a body of unknown length: up to [`PART`] bytes, and whether it ended.
async fn next_part(body: &mut Incoming, carry: &mut BytesMut, total: &mut u64, max: Option<u64>) -> Result<(Bytes, bool), Response<ResponseBody>> {
    while carry.len() < PART {
        match body.frame().await {
            None => return Ok((carry.split().freeze(), true)),
            Some(Err(_)) => return Err(bad_request("the upload was cut short")),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    *total += data.len() as u64;
                    if let Some(max) = max
                        && *total > max
                    {
                        return Err(too_large(max));
                    }
                    carry.extend_from_slice(&data);
                }
            }
        }
    }
    Ok((carry.split_to(PART).freeze(), false))
}

/// A write of `body` (a request's) to `key`, of a known length streamed as it comes, or of
/// unknown length in parts: the ETag, or the refusal.
async fn write_body(call: &Call<'_>, key: &str, mut body: Incoming, length: Option<u64>, write: &Write, cond: &Cond, max: Option<u64>) -> Result<Result<String, Response<ResponseBody>>, String> {
    let store = call.store();
    let bucket = &call.files.bucket;
    if let Some(length) = length {
        if max.is_some_and(|m| length > m) {
            return Ok(Err(too_large(max.unwrap_or_default())));
        }
        if length > MAX_PUT {
            return Ok(Err(bad_request("A file over 5 GB goes up in parts: put it with `multipart: true`")));
        }
        let stream = ByteStream::from_body_1_x(body);
        return Ok(match bucket.put(store, key, Body::Stream(stream, length), write, cond).await {
            Ok(etag) => Ok(etag),
            Err(Failed::Precondition) => Err(if *cond == Cond::Absent { exists() } else { mismatch() }),
            Err(Failed::Body) => Err(bad_request("the upload was cut short")),
            Err(e) => return Err(s3(e)),
        });
    }
    let _held = PARTS_HELD.acquire().await.map_err(|e| e.to_string())?;
    let mut carry = BytesMut::new();
    let mut total = 0u64;
    let (first, ended) = match next_part(&mut body, &mut carry, &mut total, max).await {
        Ok(p) => p,
        Err(refused) => return Ok(Err(refused)),
    };
    if ended {
        return Ok(match bucket.put(store, key, Body::Bytes(first), write, cond).await {
            Ok(etag) => Ok(etag),
            Err(Failed::Precondition) => Err(if *cond == Cond::Absent { exists() } else { mismatch() }),
            Err(e) => return Err(s3(e)),
        });
    }
    // Parts: the condition is checked before (`guard`), as a multipart upload's is.
    let upload = bucket.create_upload(store, key, write).await.map_err(s3)?;
    let mut parts = Vec::new();
    let mut part = first;
    let result: Result<Result<String, Response<ResponseBody>>, String> = async {
        loop {
            let number = parts.len() as u32 + 1;
            let etag = bucket.upload_part(store, key, &upload, number, Body::Bytes(part)).await.map_err(s3)?;
            parts.push((number, etag));
            let (next, ended) = match next_part(&mut body, &mut carry, &mut total, max).await {
                Ok(p) => p,
                Err(refused) => return Ok(Err(refused)),
            };
            if next.is_empty() && ended {
                break;
            }
            if ended {
                let number = parts.len() as u32 + 1;
                let etag = bucket.upload_part(store, key, &upload, number, Body::Bytes(next)).await.map_err(s3)?;
                parts.push((number, etag));
                break;
            }
            part = next;
        }
        Ok(Ok(bucket.complete_upload(store, key, &upload, &parts).await.map_err(s3)?))
    }
    .await;
    if !matches!(result, Ok(Ok(_))) {
        bucket.abort_upload(key, &upload).await;
    }
    result
}

async fn put(call: &Call<'_>, req: Request<Incoming>) -> Result<Response<ResponseBody>, String> {
    let (parts, body) = req.into_parts();
    let p = match plan(call, &parts.headers, call.query.get("pathname"), None, None) {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let length = content_length(&parts.headers);
    if let (Some(max), Some(length)) = (p.max, length.or_else(|| parts.headers.get("x-content-length").and_then(|v| v.to_str().ok()?.parse().ok())))
        && length > max
    {
        return Ok(too_large(max));
    }
    let now = crate::files::now_ms();
    let cond = match guard(call, &p, now).await? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let write = p.write(now);
    let etag = match write_body(call, &call.key_of(&p.pathname), body, length, &write, &cond, p.max).await? {
        Ok(etag) => etag,
        Err(r) => return Ok(r),
    };
    let answer = call.written(&p.pathname, &write, &etag);
    after(call, &p.pathname, &write, &answer).await;
    ok(answer)
}

async fn head(call: &Call<'_>, url_or_pathname: &str) -> Result<Response<ResponseBody>, String> {
    let Some(pathname) = call.pathname_in(url_or_pathname) else { return Ok(not_found()) };
    let now = crate::files::now_ms();
    let Some(m) = call.files.bucket.head(call.store(), &call.key_of(&pathname)).await.map_err(s3)?.filter(|m| !m.expired(now)) else { return Ok(not_found()) };
    let url = call.url_of(&pathname);
    let mut answer = json!({
        "url": url,
        "downloadUrl": format!("{url}?download=1"),
        "pathname": pathname,
        "size": m.size,
        "contentType": m.content_type.clone().unwrap_or_else(|| "application/octet-stream".into()),
        "contentDisposition": m.disposition.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| disposition("inline", &pathname)),
        "cacheControl": m.cache_control.clone().filter(|c| !c.is_empty()).unwrap_or_else(|| format!("public, max-age={DEFAULT_MAX_AGE}")),
        "uploadedAt": iso(m.born()),
        "etag": m.etag,
    });
    if let Some((at, _)) = m.expires {
        answer["expiresAt"] = json!(iso(at));
    }
    ok(answer)
}

/// The store's expiry markers, earliest first: pathname → (expiry, when the marker was written).
async fn markers(call: &Call<'_>) -> Result<BTreeMap<String, (u64, u64)>, String> {
    let prefix = format!("{TTL_PREFIX}{}/", call.store());
    let listed = call.files.bucket.list(call.store(), &prefix, 1000, None, false).await.map_err(s3)?;
    let mut out = BTreeMap::new();
    for o in listed.objects {
        let Some(rest) = o.key.strip_prefix(&prefix) else { continue };
        let Some((at, pathname)) = rest.split_once('/') else { continue };
        let Ok(at) = at.parse::<u64>() else { continue };
        // The latest marker of a pathname is the one in force.
        let entry = out.entry(pathname.to_owned()).or_insert((at, o.modified_ms));
        if o.modified_ms > entry.1 {
            *entry = (at, o.modified_ms);
        }
    }
    Ok(out)
}

async fn list(call: &Call<'_>) -> Result<Response<ResponseBody>, String> {
    let q = &call.query;
    let limit = q.get("limit").and_then(|l| l.parse::<u32>().ok()).filter(|l| *l > 0).unwrap_or(1000).min(1000);
    let root = format!("{}{}/", wire::OBJECT_PREFIX, call.store());
    let prefix = format!("{root}{}", q.get("prefix").unwrap_or_default().trim_start_matches('/'));
    let folded = q.get("mode") == Some("folded");
    let listed = call.files.bucket.list(call.store(), &prefix, limit, q.get("cursor"), folded).await.map_err(s3)?;
    let expiring = markers(call).await?;
    let now = crate::files::now_ms();
    let strip = |key: &str| key.strip_prefix(&root).unwrap_or(key).to_owned();
    let mut blobs = Vec::new();
    for o in &listed.objects {
        let pathname = strip(&o.key);
        // A marker written since the file was: the file's expiry.
        let expires = expiring.get(&pathname).filter(|(_, written)| *written >= o.modified_ms).map(|(at, _)| *at);
        if expires.is_some_and(|at| at <= now) {
            continue;
        }
        let url = call.url_of(&pathname);
        let mut blob = json!({"url": url, "downloadUrl": format!("{url}?download=1"), "pathname": pathname, "size": o.size, "uploadedAt": iso(o.modified_ms), "etag": o.etag});
        if let Some(at) = expires {
            blob["expiresAt"] = json!(iso(at));
        }
        blobs.push(blob);
    }
    let mut answer = json!({"blobs": blobs, "hasMore": listed.next.is_some()});
    if let Some(cursor) = &listed.next {
        answer["cursor"] = json!(cursor);
    }
    if folded {
        answer["folders"] = json!(listed.prefixes.iter().map(|p| strip(p)).collect::<Vec<_>>());
    }
    ok(answer)
}

async fn del(call: &Call<'_>, req: Request<Incoming>) -> Result<Response<ResponseBody>, String> {
    let (parts, body) = req.into_parts();
    let Some(urls) = json_body(body).await.and_then(|b| b["urls"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(str::to_owned)).collect::<Vec<_>>())) else {
        return Ok(bad_request("urls is required"));
    };
    if urls.len() > MAX_DELETE {
        return Ok(bad_request(&format!("at most {MAX_DELETE} urls at a time")));
    }
    let mut pathnames: Vec<String> = urls.iter().filter_map(|u| call.pathname_in(u)).collect();
    pathnames.sort();
    pathnames.dedup();
    if let Some(want) = parts.headers.get("x-if-match").and_then(|v| v.to_str().ok()) {
        let [pathname] = pathnames.as_slice() else { return Ok(mismatch()) };
        let found = call.files.bucket.head(call.store(), &call.key_of(pathname)).await.map_err(s3)?;
        let Some(m) = found.filter(|m| same_etag(&m.etag, want)) else { return Ok(mismatch()) };
        return match call.files.bucket.delete(call.store(), &call.key_of(pathname), Some(&m.etag)).await {
            Ok(()) => ok(json!({})),
            Err(Failed::Precondition) => Ok(mismatch()),
            Err(e) => Err(s3(e)),
        };
    }
    let keys: Vec<String> = pathnames.iter().map(|p| call.key_of(p)).collect();
    call.files.bucket.delete_many(call.store(), &keys).await.map_err(s3)?;
    ok(json!({}))
}

/// `copy`, and with `remove` the source after, `rename`.
async fn copy(call: &Call<'_>, req: Request<Incoming>, remove: bool) -> Result<Response<ResponseBody>, String> {
    let Some(from) = call.query.get("fromUrl").and_then(|f| call.pathname_in(f)) else { return Ok(not_found()) };
    let now = crate::files::now_ms();
    let Some(source) = call.files.bucket.head(call.store(), &call.key_of(&from)).await.map_err(s3)?.filter(|m| !m.expired(now)) else { return Ok(not_found()) };
    if source.size > MAX_PUT {
        return Ok(bad_request("A file over 5 GB can't be copied yet"));
    }
    let p = match plan(call, req.headers(), call.query.get("pathname"), source.content_type.as_deref(), source.max_age) {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    if let Err(r) = guard(call, &p, now).await? {
        return Ok(r);
    }
    let write = p.write(now);
    let etag = match call.files.bucket.copy(call.store(), &call.key_of(&from), &call.key_of(&p.pathname), &source.etag, &write).await {
        Ok(etag) => etag,
        Err(Failed::Precondition | Failed::Missing) => return Ok(not_found()),
        Err(e) => return Err(s3(e)),
    };
    let answer = call.written(&p.pathname, &write, &etag);
    after(call, &p.pathname, &write, &answer).await;
    if remove && p.pathname != from {
        call.files.bucket.delete(call.store(), &call.key_of(&from), None).await.map_err(s3)?;
    }
    ok(answer)
}

/// `setTtl`: a file's TTL changed or dropped, counted from its upload. S3 changes a file's
/// metadata by copying it onto itself, which keeps its bytes (and here its upload time); a file
/// changed meanwhile is left as it is (`precondition_failed`).
async fn set_ttl(call: &Call<'_>, req: Request<Incoming>) -> Result<Response<ResponseBody>, String> {
    let Some(body) = json_body(req.into_body()).await.filter(Value::is_object) else { return Ok(bad_request("the body must be JSON: {url or urls, ttlDays}")) };
    let days = match &body["ttlDays"] {
        Value::Null => None,
        v @ Value::Number(_) => match ttl_from(Some(v)) {
            Ok(Some(d)) => Some(d),
            _ => return Ok(bad_request(&format!("ttlDays must be an integer between 1 and {MAX_TTL_DAYS}, or null"))),
        },
        _ => return Ok(bad_request(&format!("ttlDays must be an integer between 1 and {MAX_TTL_DAYS}, or null"))),
    };
    let batch = body["urls"].is_array();
    let items: Vec<String> = if batch { body["urls"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(str::to_owned)).collect()).unwrap_or_default() } else { body["url"].as_str().map(|u| vec![u.to_owned()]).unwrap_or_default() };
    if items.is_empty() {
        return Ok(bad_request("url or urls is required"));
    }
    if items.len() > MAX_SET_TTL {
        return Ok(bad_request(&format!("at most {MAX_SET_TTL} urls at a time")));
    }
    let mut results = Vec::with_capacity(items.len());
    for u in &items {
        results.push(ttl_one(call, u, days).await?);
    }
    if batch {
        return ok(json!(results));
    }
    let one = results.into_iter().next().unwrap_or(Value::Null);
    if let Some(code) = one["error"]["code"].as_str() {
        let status = match code {
            "not_found" => StatusCode::NOT_FOUND,
            "precondition_failed" => StatusCode::PRECONDITION_FAILED,
            _ => StatusCode::BAD_REQUEST,
        };
        return Ok(fail(status, code, one["error"]["message"].as_str().unwrap_or_default()));
    }
    ok(one)
}

async fn ttl_one(call: &Call<'_>, url_or_pathname: &str, days: Option<u64>) -> Result<Value, String> {
    let missing = |url: String, pathname: &str| json!({"url": url, "pathname": pathname, "error": {"code": "not_found", "message": "The requested blob does not exist"}});
    let Some(pathname) = call.pathname_in(url_or_pathname) else { return Ok(missing(url_or_pathname.to_owned(), "")) };
    let url = call.url_of(&pathname);
    let key = call.key_of(&pathname);
    let now = crate::files::now_ms();
    let Some(current) = call.files.bucket.head(call.store(), &key).await.map_err(s3)?.filter(|m| !m.expired(now)) else { return Ok(missing(url, &pathname)) };
    let born = current.born();
    let expires = days.map(|d| (born + d * DAY_MS, d as u32));
    let done = json!({"url": url, "pathname": pathname, "ttlDays": days});
    if expires.map(|(at, _)| at) == current.expires.map(|(at, _)| at) {
        return Ok(done);
    }
    if current.size > MAX_PUT {
        return Ok(json!({"url": url, "pathname": pathname, "error": {"code": "bad_request", "message": "A file over 5 GB can't change its TTL yet: copy it with ttlDays instead"}}));
    }
    let write = Write { expires, born: Some(born), ..current.as_write() };
    match call.files.bucket.copy(call.store(), &key, &key, &current.etag, &write).await {
        Ok(_) => {}
        Err(Failed::Precondition | Failed::Missing) => return Ok(json!({"url": url, "pathname": pathname, "error": {"code": "precondition_failed", "message": "The file changed while its TTL was set: try again"}})),
        Err(e) => return Err(s3(e)),
    }
    if let Some((at, _)) = expires {
        let marker = ttl_marker(call.store(), at, &pathname);
        if let Err(e) = call.files.bucket.put(call.store(), &marker, Body::Bytes(Bytes::new()), &Write { content_type: "application/octet-stream".into(), ..Write::default() }, &Cond::None).await {
            warn!(store = call.store(), error = ?e, "files: an expiry's marker wasn't written; the file still expires on read");
        }
    }
    Ok(done)
}

async fn multipart(call: &Call<'_>, req: Request<Incoming>) -> Result<Response<ResponseBody>, String> {
    let (parts, body) = req.into_parts();
    let h = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let action = h("x-mpu-action");
    let now = crate::files::now_ms();
    if action.as_deref() == Some("create") {
        let p = match plan(call, &parts.headers, call.query.get("pathname"), None, None) {
            Ok(p) => p,
            Err(r) => return Ok(r),
        };
        if let Err(r) = guard(call, &p, now).await? {
            return Ok(r);
        }
        let upload = call.files.bucket.create_upload(call.store(), &call.key_of(&p.pathname), &p.write(now)).await.map_err(s3)?;
        return ok(json!({"key": p.pathname, "uploadId": upload}));
    }
    let Some(key) = h("x-mpu-key").and_then(|k| crate::files::pathname_of(&k)) else { return Ok(bad_request("x-mpu-key can't be read")) };
    let (Ok(pathname), Some(upload)) = (check_pathname(&key), h("x-mpu-upload-id").filter(|u| !u.is_empty() && u.len() < 1024)) else {
        return Ok(bad_request("x-mpu-key and x-mpu-upload-id are required"));
    };
    let limits = call.auth.limits().cloned();
    if let Some(l) = &limits
        && (call.query.get("pathname") != Some(l.pathname.as_str()) || !is_from(&pathname, &l.pathname))
    {
        return Ok(bad_request(&format!(r#"The "pathname" "{pathname}" does not match the token payload pathname "{}""#, l.pathname)));
    }
    let object = call.key_of(&pathname);
    match action.as_deref() {
        Some("upload") => {
            let Some(number) = h("x-mpu-part-number").and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=10_000).contains(n)) else { return Ok(bad_request("x-mpu-part-number must be 1 to 10000")) };
            let body = match content_length(&parts.headers) {
                Some(length) if length <= MAX_PUT => {
                    if limits.as_ref().and_then(|l| l.maximum_size).is_some_and(|m| length > m) {
                        return Ok(too_large(limits.and_then(|l| l.maximum_size).unwrap_or_default()));
                    }
                    Body::Stream(ByteStream::from_body_1_x(body), length)
                }
                Some(_) => return Ok(bad_request("a part is at most 5 GB")),
                None => {
                    let _held = PARTS_HELD.acquire().await.map_err(|e| e.to_string())?;
                    match body_up_to(body, 4 * PART).await {
                        Some(b) => Body::Bytes(b),
                        None => return Ok(bad_request("a part sent without its length is at most 32 MB")),
                    }
                }
            };
            match call.files.bucket.upload_part(call.store(), &object, &upload, number, body).await {
                Ok(etag) => ok(json!({"etag": etag})),
                Err(Failed::Missing) => Ok(bad_request("multipart upload: there's no such upload")),
                Err(Failed::Body) => Ok(bad_request("the upload was cut short")),
                Err(e) => Err(s3(e)),
            }
        }
        Some("complete") => {
            let Some(list) = json_body(body).await.and_then(|b| b.as_array().cloned()).filter(|a| !a.is_empty() && a.len() <= 10_000) else { return Ok(bad_request("the parts are required")) };
            let parts: Option<Vec<(u32, String)>> = list.iter().map(|p| Some((p["partNumber"].as_u64()? as u32, p["etag"].as_str()?.to_owned()))).collect();
            let Some(mut parts) = parts else { return Ok(bad_request("the parts are required")) };
            // The SDK lists them as they finished; S3 takes them in order.
            parts.sort_by_key(|p| p.0);
            match call.files.bucket.complete_upload(call.store(), &object, &upload, &parts).await {
                Ok(_) => {}
                Err(Failed::Missing) => return Ok(bad_request("multipart upload: there's no such upload")),
                Err(Failed::Other(why)) if why.starts_with("InvalidPart") || why.starts_with("EntityTooSmall") || why.starts_with("InvalidPartOrder") => return Ok(bad_request(&format!("multipart upload: {why}"))),
                Err(e) => return Err(s3(e)),
            }
            let Some(meta) = call.files.bucket.head(call.store(), &object).await.map_err(s3)? else { return Ok(not_found()) };
            if let Some(max) = limits.and_then(|l| l.maximum_size)
                && meta.size > max
            {
                call.files.bucket.delete(call.store(), &object, Some(&meta.etag)).await.map_err(s3)?;
                return Ok(too_large(max));
            }
            let write = meta.as_write();
            let answer = call.written(&pathname, &write, &meta.etag);
            after(call, &pathname, &write, &answer).await;
            ok(answer)
        }
        _ => Ok(bad_request("x-mpu-action must be create, upload or complete")),
    }
}

/// Control's: empties a store being deleted, a thousand files (and expiry markers) a call.
async fn empty(call: &Call<'_>) -> Result<Response<ResponseBody>, String> {
    let bucket = &call.files.bucket;
    let files = bucket.list(call.store(), &format!("{}{}/", wire::OBJECT_PREFIX, call.store()), 1000, None, false).await.map_err(s3)?;
    let markers = bucket.list(call.store(), &format!("{TTL_PREFIX}{}/", call.store()), 1000, None, false).await.map_err(s3)?;
    let keys: Vec<String> = files.objects.iter().chain(&markers.objects).map(|o| o.key.clone()).collect();
    bucket.delete_many(call.store(), &keys).await.map_err(s3)?;
    ok(json!({"deleted": files.objects.len(), "more": files.next.is_some() || markers.next.is_some()}))
}

/// Control's, from the daily run: files whose time is up deleted with their markers, a thousand
/// markers at a time, earliest first (their keys sort by time). A file written again since,
/// without that expiry or with a later one, stays: only the marker goes. It read as gone already
/// (`head`, `list`, serving); this frees what it takes.
async fn expire(call: &Call<'_>) -> Result<Response<ResponseBody>, String> {
    let bucket = &call.files.bucket;
    let prefix = format!("{TTL_PREFIX}{}/", call.store());
    let now = crate::files::now_ms();
    let listed = bucket.list(call.store(), &prefix, 1000, None, false).await.map_err(s3)?;
    let (mut done, mut deleted, mut later) = (Vec::new(), 0u64, false);
    for o in &listed.objects {
        let Some((at, pathname)) = o.key.strip_prefix(&prefix).and_then(|r| r.split_once('/')) else {
            done.push(o.key.clone());
            continue;
        };
        match at.parse::<u64>() {
            Ok(at) if at > now => {
                later = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {
                done.push(o.key.clone());
                continue;
            }
        }
        let key = call.key_of(pathname);
        if let Some(meta) = bucket.head(call.store(), &key).await.map_err(s3)?
            && meta.expired(now)
        {
            // Only the file as it was read: one written again meanwhile stays.
            match bucket.delete(call.store(), &key, Some(&meta.etag)).await {
                Ok(()) => deleted += 1,
                Err(Failed::Precondition | Failed::Missing) => {}
                Err(e) => return Err(s3(e)),
            }
        }
        done.push(o.key.clone());
    }
    bucket.delete_many(call.store(), &done).await.map_err(s3)?;
    ok(json!({"deleted": deleted, "more": !later && listed.next.is_some()}))
}

/// Control's: what a store holds, counted from its listing (up to [`STATS_PAGES`] thousand files).
async fn stats(call: &Call<'_>) -> Result<Response<ResponseBody>, String> {
    let prefix = format!("{}{}/", wire::OBJECT_PREFIX, call.store());
    let (mut bytes, mut files, mut cursor) = (0u64, 0u64, None::<String>);
    for _ in 0..STATS_PAGES {
        let listed = call.files.bucket.list(call.store(), &prefix, 1000, cursor.as_deref(), false).await.map_err(s3)?;
        files += listed.objects.len() as u64;
        bytes += listed.objects.iter().map(|o| o.size).sum::<u64>();
        cursor = listed.next;
        if cursor.is_none() {
            break;
        }
    }
    ok(json!({"bytes": bytes, "files": files, "more": cursor.is_some()}))
}

/// `optimizeImage`: the image (sent, or one at `url` the optimizer fetches) resized by the
/// install's image optimizer, then written as `put` writes, as the type it was made in.
async fn put_optimized(call: &Call<'_>, req: Request<Incoming>, from_url: bool) -> Result<Response<ResponseBody>, String> {
    let (parts, body) = req.into_parts();
    let q = &call.query;
    let p = match plan(call, &parts.headers, q.get("pathname"), None, None) {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let Some(width) = q.get("width").and_then(|w| w.parse::<u32>().ok()).filter(|w| (1..=8192).contains(w)) else { return Ok(bad_request("optimizeImage.width must be an integer between 1 and 8192")) };
    let Some(quality) = q.get("quality").map_or(Some(75), |v| v.parse::<u32>().ok()).filter(|v| (1..=100).contains(v)) else { return Ok(bad_request("optimizeImage.quality must be an integer between 1 and 100")) };
    let format = match q.get("format").filter(|f| !f.is_empty()) {
        Some(f) if FORMATS.contains(&f) => Some(f.to_owned()),
        Some(_) => return Ok(bad_request("optimizeImage.format must be jpeg, png, webp or avif")),
        None => None,
    };
    let sent_type = parts.headers.get("x-content-type").or_else(|| parts.headers.get(CONTENT_TYPE)).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let source = if from_url {
        let url = q.get("url").unwrap_or_default().to_owned();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Ok(bad_request("the source URL must use the http(s) protocol"));
        }
        crate::images::JobSource::Url(url)
    } else {
        if let Some(t) = sent_type.as_deref().filter(|t| *t != "application/octet-stream" && !t.starts_with("image/")) {
            return Ok(bad_request(&format!(r#"optimizeImage requires an image body, but the content type is "{t}""#)));
        }
        let too_big = || bad_request("An image up to 4 MB can be optimized: put it as it is, or with putImage from a URL");
        if content_length(&parts.headers).is_some_and(|n| n > MAX_OPTIMIZE as u64) {
            return Ok(too_big());
        }
        let Some(bytes) = body_up_to(body, MAX_OPTIMIZE).await.filter(|b| !b.is_empty()) else { return Ok(too_big()) };
        crate::images::JobSource::Body(bytes)
    };
    let now = crate::files::now_ms();
    let cond = match guard(call, &p, now).await? {
        Ok(c) => c,
        Err(r) => return Ok(r),
    };
    let Some(images) = call.images else { return Ok(fail(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", "Image optimization isn't available right now. Please try again later.")) };
    // The optimizer keeps what it makes under `images/` before it answers. Here that copy is this
    // call's alone (a key of its own) and goes once it's read, so that a file deleted later, or its
    // whole store, leaves no other copy behind. One a router leaves as it dies goes with the
    // bucket's rule for `images/`.
    let mut once = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut once).expect("randomness");
    let kept = crate::images::result_key(&format!("files.{}", call.store()), "files", &forkrail_common::hex(&once), width, quality, format.as_deref());
    let owner = crate::spend::Owner::new(&wire::spend_name(call.store()), "", crate::spend::ledger().region());
    let job = crate::images::Job {
        source,
        content_type: if from_url { None } else { sent_type },
        cache_control: None,
        width,
        quality,
        format: format.clone(),
        svg: false,
        minimum_cache_ttl: 0,
        immutable: false,
        fetched: from_url,
        // Under `files.<id>` in the optimizer's store: no project's name has a dot.
        store: kept.clone(),
        loop_mark: None,
        owner: owner.clone(),
    };
    let made = images.make_once(job).await;
    if let Err(e) = call.files.bucket.delete(call.store(), &kept, None).await {
        warn!(store = call.store(), error = ?e, "files: an optimized image's first copy wasn't deleted; it goes with images/ in a month");
    }
    let made = match made {
        Ok(made) => made,
        Err(crate::images::Failure::NotAnImage) => return Ok(bad_request("optimizeImage takes a JPEG, PNG or WebP image")),
        Err(crate::images::Failure::BadUpstream) => return Ok(bad_request("The source URL didn't answer with an image")),
        Err(crate::images::Failure::Other { status, message, .. }) if status < 500 => return Ok(fail(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), "bad_request", &message)),
        Err(_) => return Ok(fail(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", "The image couldn't be optimized. Please try again.")),
    };
    crate::spend::ledger().add(&owner, Meter::S3Put, None, 1);
    if p.max.is_some_and(|m| made.bytes.len() as u64 > m) {
        return Ok(too_large(p.max.unwrap_or_default()));
    }
    let made_type = normalize_type(&made.content_type).unwrap_or_else(|| "application/octet-stream".into());
    if let Some(allowed) = call.auth.limits().and_then(|l| l.allowed_content_types.as_ref())
        && !type_allowed(&made_type, allowed)
    {
        return Ok(bad_request(&format!(r#"contentType "{made_type}" is not allowed"#)));
    }
    let write = Plan { content_type: made_type, ..p.clone() }.write(now);
    let etag = match call.files.bucket.put(call.store(), &call.key_of(&p.pathname), Body::Bytes(made.bytes.clone()), &write, &cond).await {
        Ok(etag) => etag,
        Err(Failed::Precondition) => return Ok(if cond == Cond::Absent { exists() } else { mismatch() }),
        Err(e) => return Err(s3(e)),
    };
    let answer = call.written(&p.pathname, &write, &etag);
    after(call, &p.pathname, &write, &answer).await;
    ok(answer)
}

/// A presigned `delete` URL's call (or a read-write token's): one file, by its pathname.
async fn del_one(call: &Call<'_>, raw: Option<&str>, headers: &HeaderMap) -> Result<Response<ResponseBody>, String> {
    let pathname = match check_pathname(raw.unwrap_or_default()) {
        Ok(p) => p,
        Err(e) => return Ok(bad_request(&e)),
    };
    let key = call.key_of(&pathname);
    let want = call.auth.limits().and_then(|l| l.if_match.clone()).or_else(|| headers.get("x-if-match").and_then(|v| v.to_str().ok()).map(str::to_owned));
    if let Some(want) = want {
        let now = crate::files::now_ms();
        let found = call.files.bucket.head(call.store(), &key).await.map_err(s3)?;
        let Some(m) = found.filter(|m| !m.expired(now) && same_etag(&m.etag, &want)) else { return Ok(mismatch()) };
        return match call.files.bucket.delete(call.store(), &key, Some(&m.etag)).await {
            Ok(()) => ok(json!({})),
            Err(Failed::Precondition) => Ok(mismatch()),
            Err(e) => Err(s3(e)),
        };
    }
    call.files.bucket.delete(call.store(), &key, None).await.map_err(s3)?;
    ok(json!({}))
}

/// `issueSignedToken`: a delegation for presigned URLs, with a read-write token.
async fn signed_token(call: &Call<'_>, req: Request<Incoming>) -> Result<Response<ResponseBody>, String> {
    let Auth::Rw { id, .. } = &call.auth else { return Ok(forbidden()) };
    let body = json_body(req.into_body()).await.unwrap_or_else(|| json!({}));
    match crate::files_presign::issue(&call.key, call.store(), id, &body, crate::files::now_ms()) {
        Ok(issued) => ok(issued),
        Err(e) => Ok(bad_request(&e)),
    }
}

/// Answers an API request whose token was checked (`files.rs`).
pub async fn answer(call: &Call<'_>, req: Request<Incoming>) -> Result<Response<ResponseBody>, String> {
    let path = req.uri().path()[wire::API_PATH.len()..].trim_end_matches('/').to_owned();
    let method = req.method().clone();
    let q = &call.query;
    if let Auth::Presigned(p) = &call.auth {
        return match (p.op, path.as_str(), &method) {
            ("put", "", &Method::PUT) if !q.has("fromUrl") => put(call, req).await,
            ("put", "/mpu", &Method::POST) => multipart(call, req).await,
            ("put", "/put-optimized", &Method::POST) => put_optimized(call, req, false).await,
            ("delete", "", &Method::DELETE) => {
                let pathname = p.pathname.clone();
                del_one(call, Some(&pathname), &HeaderMap::new()).await
            }
            _ => Ok(fail(StatusCode::FORBIDDEN, "forbidden", "This presigned URL doesn't allow this request.")),
        };
    }
    let client = matches!(call.auth, Auth::Client { .. });
    let only_server = || fail(StatusCode::FORBIDDEN, "client_token_not_allowed", "This operation is not available when using a client token. Use a read-write token on the server.");
    let control = matches!(&call.auth, Auth::Rw { id, .. } if id == CONTROL_TOKEN);
    match (path.as_str(), &method) {
        ("", &Method::PUT) if q.has("fromUrl") => {
            if client {
                Ok(only_server())
            } else {
                copy(call, req, false).await
            }
        }
        ("", &Method::PUT) => put(call, req).await,
        ("/mpu", &Method::POST) => multipart(call, req).await,
        ("/put-optimized", &Method::POST) => put_optimized(call, req, false).await,
        _ if client => Ok(only_server()),
        ("/put-from-url", &Method::POST) => put_optimized(call, req, true).await,
        ("", &Method::GET) => match q.get("url") {
            Some(url) => head(call, &url.to_owned()).await,
            None => list(call).await,
        },
        ("", &Method::DELETE) => {
            let pathname = q.get("pathname").map(str::to_owned);
            del_one(call, pathname.as_deref(), req.headers()).await
        }
        ("/delete", &Method::POST) => del(call, req).await,
        ("/rename", &Method::POST) => copy(call, req, true).await,
        ("/set-ttl", &Method::POST) => set_ttl(call, req).await,
        ("/signed-token", &Method::POST) => signed_token(call, req).await,
        ("/_stats", &Method::GET) if control => stats(call).await,
        ("/_empty", &Method::POST) if control => empty(call).await,
        ("/_expire", &Method::POST) if control => expire(call).await,
        ("/_stats" | "/_empty" | "/_expire", _) => Ok(forbidden()),
        _ => Ok(bad_request(&format!("{method} {}{path} isn't a Blob API call", wire::API_PATH))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttls_are_whole_days_within_limits() {
        assert_eq!(ttl_from(None), Ok(None));
        assert_eq!(ttl_from(Some(&json!("7"))), Ok(Some(7)));
        assert_eq!(ttl_from(Some(&json!(730))), Ok(Some(730)));
        for bad in [json!("0"), json!(731), json!(1.5), json!("x"), json!(-1), json!(true)] {
            assert!(ttl_from(Some(&bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn markers_sort_by_time() {
        assert_eq!(ttl_marker("store1", 1_700_000_000_000, "a/b.txt"), "files/_ttl/store1/001700000000000/a/b.txt");
        assert!(ttl_marker("s", 9, "x") < ttl_marker("s", 10, "x"));
        assert!(!wire::valid_id("_ttl"), "no store's files are under the markers");
    }

    #[test]
    fn times_are_iso() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
    }

    #[test]
    fn signed_writes_take_only_what_was_signed() {
        let payload = |v: Value| crate::files::ClientPayload::of(&v).unwrap();
        // Nothing signed: Vercel's defaults, whatever the holder sends.
        let bare = payload(json!({"pathname": "a.txt", "validUntil": 1}));
        assert_eq!(
            Options::signed(&bare, Some("\"etag\"".into()), 60.0),
            Options { suffix: false, allow_overwrite: false, if_match: None, max_age: 60.0, ttl: None },
            "no overwrite, no condition the token didn't allow"
        );
        // What was signed is kept; a condition sent is taken where overwriting is allowed.
        let signed = payload(json!({"pathname": "a.txt", "validUntil": 1, "addRandomSuffix": true, "allowOverwrite": true, "cacheControlMaxAge": 120, "ttlDays": 3}));
        assert_eq!(
            Options::signed(&signed, Some("\"etag\"".into()), 60.0),
            Options { suffix: true, allow_overwrite: true, if_match: Some("\"etag\"".into()), max_age: 120.0, ttl: Some(json!(3)) }
        );
        // A signed condition stands over a sent one.
        let conditional = payload(json!({"pathname": "a.txt", "validUntil": 1, "ifMatch": "\"one\""}));
        assert_eq!(Options::signed(&conditional, Some("\"two\"".into()), 60.0).if_match.as_deref(), Some("\"one\""));
    }

    #[test]
    fn etags_compare_bare() {
        assert!(same_etag("\"abc\"", "abc") && same_etag("W/\"abc\"", "\"abc\"") && !same_etag("\"abc\"", "\"abd\""));
    }
}
