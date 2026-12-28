//! Files on the router (`forkrail_common::files` has the design): an install's file stores, which
//! apps use through `@vercel/blob` unchanged, served from the install's bucket.
//!
//! **Where.** The install's storage host (`Routes::storage_host`, `storage.<base domain>`) is
//! answered here: a store's files at `/<id>/<pathname>`, and the Blob API (version 13, as
//! `@vercel/blob` 3 calls it) at `/_api` (`files_api.rs`), which apps reach with
//! `VERCEL_BLOB_API_URL`. Every store shares the one host, so `get(url)` of a private file works
//! with any store's API URL (the SDK trusts file URLs on its API URL's origin). The API serves the
//! store its token (or presigned URL) names. Paths whose first part is an Edge Config's id
//! (`ecfg_...`) are Edge Config's (`edge_config.rs`), answered before this.
//!
//! **Files** are served as Vercel serves a blob: the type they were stored with, `inline` (or
//! `attachment` with `?download=1`), their ETag and Last-Modified, ranges and conditional
//! requests, `cache-control: public, max-age=<cacheControlMaxAge>`.
//! - **Private stores** answer only a request with one of the store's read-write tokens
//!   (`Authorization: Bearer`, as `get(url, { access: "private" })` sends) or a presigned URL
//!   (`files_presign.rs`); answers are `private`.
//! - **Script never runs on the storage host**, which shares the install's domain with its apps:
//!   a type is kept as one `type/subtype` (with at most a charset), never a list a browser would
//!   read otherwise (`normalize_type`); every type but a few that can't hold script (images but
//!   SVG, audio, video, fonts, plain text, PDF, archives) is served in a sandbox
//!   (`content-security-policy`), with nothing sniffed, and HTML always as a download.
//! - **An expired file** (`ttlDays`, `setTtl`) is gone at once for every read; the daily
//!   retention run deletes it from the bucket (`crates/cli/src/files.rs`).
//!
//! **Tokens** are checked against the token key (`/forkrail/files/token-key` in SSM, under the
//! install key; `FORKRAIL_FILES_TOKEN_KEY` instead on a router of one's own), kept five minutes,
//! and the store's entry in the routing table, which names the tokens that work.
//!
//! **Spend.** Each request is logged and its bytes counted as a request of `files:<id>`; its S3
//! requests and the bytes between this router and the bucket are the store's spend too
//! (`files_bucket.rs`). A store is paused (its API refuses, its files answer 503) when the
//! install's budget is reached or a person paused it; control's own token still works on a
//! paused store, so its files can be looked at and deleted.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use bytes::Bytes;
use forkrail_common::files::{self as wire, Access, CONTROL_TOKEN, StoreRef};
use forkrail_common::routes::{Routes, normalize_host};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::header::{
    ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_ORIGIN, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderName, HeaderValue, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED, RANGE,
};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::Value;
use tracing::{info, warn};

use crate::BoxError;
use crate::files_bucket::{Bucket, Got};
use crate::files_presign::{self as presign, DELEGATION, Presigned};
use crate::proxy::ResponseBody;

/// Vercel's default `cacheControlMaxAge`: a month.
pub const DEFAULT_MAX_AGE: u64 = 2_592_000;
/// The longest pathname, as Vercel's.
pub const MAX_PATHNAME: usize = 950;
const SANDBOX: &str = "sandbox; default-src 'none'; img-src * data: blob:; media-src * data: blob:; style-src 'unsafe-inline'; font-src * data:";
/// How long the token key is kept, and how soon a failed read of it is tried again.
const KEY_KEPT: Duration = Duration::from_secs(300);
const KEY_RETRY: Duration = Duration::from_secs(30);

static FILES: OnceLock<Arc<Files>> = OnceLock::new();

/// The router's Files, once `init` has run.
pub fn get() -> Option<&'static Arc<Files>> {
    FILES.get()
}

/// Serve Files from `bucket` (the home bucket, `files/`), its token key from SSM in the home
/// region (or `FORKRAIL_FILES_TOKEN_KEY`).
pub fn init(bucket: Bucket, ssm: Option<aws_sdk_ssm::Client>, routes: &Routes) {
    let source = match std::env::var("FORKRAIL_FILES_TOKEN_KEY").ok().filter(|k| !k.trim().is_empty()) {
        Some(hex) => match wire::key_from_hex(&hex) {
            Some(key) => KeySource::Fixed(Arc::new(key)),
            None => {
                warn!("files: FORKRAIL_FILES_TOKEN_KEY isn't a key (64 hex digits): Files stays off");
                KeySource::None
            }
        },
        None => ssm.map_or(KeySource::None, KeySource::Ssm),
    };
    info!(bucket = %bucket.bucket, region = %bucket.home, "files");
    let files = Arc::new(Files { table: ArcSwap::from_pointee(Table::of(routes)), bucket: Arc::new(bucket), key: TokenKey { source, kept: Mutex::new(None) } });
    let _ = FILES.set(files);
}

/// A new routing table's stores.
pub fn set_table(routes: &Routes) {
    if let Some(files) = FILES.get() {
        files.table.store(Arc::new(Table::of(routes)));
    }
}

#[derive(Default)]
struct Table {
    stores: HashMap<String, StoreRef>,
    host: Option<String>,
    /// On a server of one's own, its address and Files' port, where the host is reached too.
    at: Option<String>,
}

impl Table {
    fn of(routes: &Routes) -> Self {
        Self {
            stores: routes.files.iter().map(|(id, s)| (id.clone(), s.clone())).collect(),
            host: routes.storage_host.as_deref().map(normalize_host).filter(|h| !h.is_empty()),
            at: routes.address.as_ref().map(|address| format!("{address}:{}", forkrail_common::ports::STORAGE)),
        }
    }
}

enum KeySource {
    None,
    Fixed(Arc<Vec<u8>>),
    Ssm(aws_sdk_ssm::Client),
}

struct TokenKey {
    source: KeySource,
    /// The key and when it was read, or when reading it last failed.
    kept: Mutex<Option<(Instant, Option<Arc<Vec<u8>>>)>>,
}

impl TokenKey {
    async fn get(&self) -> Option<Arc<Vec<u8>>> {
        let ssm = match &self.source {
            KeySource::None => return None,
            KeySource::Fixed(key) => return Some(key.clone()),
            KeySource::Ssm(ssm) => ssm,
        };
        let old = {
            let kept = self.kept.lock().unwrap();
            match kept.as_ref() {
                Some((at, Some(key))) if at.elapsed() < KEY_KEPT => return Some(key.clone()),
                Some((at, None)) if at.elapsed() < KEY_RETRY => return None,
                Some((_, key)) => key.clone(),
                None => None,
            }
        };
        let read = ssm.get_parameter().name(wire::TOKEN_KEY_PARAM).with_decryption(true).send().await;
        let key = match read {
            Ok(out) => match out.parameter().and_then(|p| p.value()).and_then(wire::key_from_hex) {
                Some(key) => Some(Arc::new(key)),
                None => {
                    warn!(param = wire::TOKEN_KEY_PARAM, "files: the token key isn't a key");
                    None
                }
            },
            Err(e) => {
                warn!(param = wire::TOKEN_KEY_PARAM, error = %aws_sdk_ssm::error::DisplayErrorContext(&e), "files: reading the token key failed");
                None
            }
        };
        // A failed read keeps the key read before, if there was one.
        let key = key.or(old);
        *self.kept.lock().unwrap() = Some((Instant::now(), key.clone()));
        key
    }
}

pub struct Files {
    table: ArcSwap<Table>,
    pub bucket: Arc<Bucket>,
    key: TokenKey,
}

/// Who a call is from, its token checked.
#[derive(Debug, Clone, PartialEq)]
pub enum Auth {
    /// A read-write token (`id` its token id; [`CONTROL_TOKEN`] is control's).
    Rw { store: String, id: String, token: String },
    /// A client token, signed with read-write token `token`: it may only upload, within `payload`.
    Client { store: String, token: String, payload: ClientPayload },
    Presigned(Presigned),
}

impl Auth {
    pub fn store(&self) -> &str {
        match self {
            Auth::Rw { store, .. } | Auth::Client { store, .. } => store,
            Auth::Presigned(p) => &p.store,
        }
    }

    /// What a client token or a presigned URL lets its holder write: none for a read-write token.
    pub fn limits(&self) -> Option<&ClientPayload> {
        match self {
            Auth::Rw { .. } => None,
            Auth::Client { payload, .. } => Some(payload),
            Auth::Presigned(p) => Some(&p.payload),
        }
    }
}

/// What a client token allows (`BlobClientTokenConstraintOptions` and `pathname`), or a presigned
/// upload's constraints.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientPayload {
    pub pathname: String,
    pub valid_until: u64,
    pub maximum_size: Option<u64>,
    pub allowed_content_types: Option<Vec<String>>,
    pub add_random_suffix: Option<bool>,
    pub allow_overwrite: Option<bool>,
    pub max_age: Option<f64>,
    pub if_match: Option<String>,
    /// As given (a number, or a string from a URL), checked where it's used.
    pub ttl_days: Option<Value>,
    /// `onUploadCompleted`: where, and the token payload sent back.
    pub callback: Option<(String, Option<String>)>,
}

impl ClientPayload {
    pub(crate) fn of(v: &Value) -> Option<Self> {
        let pathname = v["pathname"].as_str()?.to_owned();
        let valid_until = v["validUntil"].as_f64().filter(|n| n.is_finite())? as u64;
        let callback = v["onUploadCompleted"]["callbackUrl"].as_str().filter(|u| !u.is_empty()).map(|u| (u.to_owned(), v["onUploadCompleted"]["tokenPayload"].as_str().map(str::to_owned)));
        Some(ClientPayload {
            pathname,
            valid_until,
            maximum_size: v["maximumSizeInBytes"].as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64),
            allowed_content_types: v["allowedContentTypes"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect()),
            add_random_suffix: v["addRandomSuffix"].as_bool(),
            allow_overwrite: v["allowOverwrite"].as_bool(),
            max_age: v["cacheControlMaxAge"].as_f64(),
            if_match: v["ifMatch"].as_str().map(str::to_owned),
            ttl_days: v.get("ttlDays").filter(|t| !t.is_null()).cloned(),
            callback,
        })
    }
}

/// Why a token was refused: the code and message `@vercel/blob` maps to its errors.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: &'static str,
}

const FORBIDDEN: Refusal = Refusal { status: StatusCode::FORBIDDEN, code: "forbidden", message: "Access denied, please provide a valid token for this resource." };

const RW_PREFIX: &str = "vercel_blob_rw_";
const CLIENT_PREFIX: &str = "vercel_blob_client_";

/// The store a token names, without checking it.
pub fn store_of(token: &str) -> Option<&str> {
    let rest = token.strip_prefix(RW_PREFIX).or_else(|| token.strip_prefix(CLIENT_PREFIX))?;
    let store = &rest[..rest.find('_')?];
    wire::valid_id(store).then_some(store)
}

/// Equal strings, in time that doesn't depend on where they differ.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// `Bearer <token>`'s token.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(char::is_whitespace)?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() && !token.contains(char::is_whitespace)).then_some(token)
}

/// Checks a bearer token against the store's live tokens (`tokens`).
pub fn authorize(token: Option<&str>, tokens: &[String], key: &[u8], now: u64) -> Result<Auth, Refusal> {
    let Some(token) = token else { return Err(FORBIDDEN) };
    let Some(store) = store_of(token) else { return Err(FORBIDDEN) };
    if let Some(rest) = token.strip_prefix(RW_PREFIX) {
        let id = rest.get(store.len() + 1..store.len() + 9).unwrap_or_default();
        if !wire::valid_token_id(id) || (id != CONTROL_TOKEN && !tokens.iter().any(|t| t == id)) {
            return Err(FORBIDDEN);
        }
        return if same(token, &wire::rw_token(key, store, id)) { Ok(Auth::Rw { store: store.to_owned(), id: id.to_owned(), token: token.to_owned() }) } else { Err(FORBIDDEN) };
    }
    let encoded = &token[CLIENT_PREFIX.len() + store.len() + 1..];
    let Some(decoded) = presign::base64_decode(encoded).and_then(|d| String::from_utf8(d).ok()) else { return Err(FORBIDDEN) };
    let Some((signature, payload)) = decoded.split_once('.') else { return Err(FORBIDDEN) };
    if signature.len() != 64 || !signature.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(FORBIDDEN);
    }
    for id in tokens.iter().map(String::as_str).chain([CONTROL_TOKEN]) {
        let rw = wire::rw_token(key, store, id);
        if !same(signature, &forkrail_common::hex(&wire::hmac_sha256(rw.as_bytes(), payload.as_bytes()))) {
            continue;
        }
        let Some(payload) = presign::base64_decode(payload).and_then(|p| serde_json::from_slice::<Value>(&p).ok()).as_ref().and_then(ClientPayload::of) else { return Err(FORBIDDEN) };
        if payload.valid_until < now {
            return Err(Refusal { status: StatusCode::FORBIDDEN, code: "forbidden", message: "Token expired" });
        }
        return Ok(Auth::Client { store: store.to_owned(), token: rw, payload });
    }
    Err(FORBIDDEN)
}

/// A query string's pairs, decoded as `URLSearchParams` decodes them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query(pub Vec<(String, String)>);

impl Query {
    pub fn parse(query: Option<&str>) -> Self {
        let decode = |s: &str| {
            let s = s.replace('+', " ");
            let bytes = s.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%'
                    && let Some(h) = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(h);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            String::from_utf8_lossy(&out).into_owned()
        };
        Query(
            query
                .unwrap_or_default()
                .split('&')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let (k, v) = p.split_once('=').unwrap_or((p, ""));
                    (decode(k), decode(v))
                })
                .collect(),
        )
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(k, _)| k == name)
    }
}

/// A pathname the API takes, or why not. Leading slashes are dropped, as Vercel drops them.
pub fn check_pathname(raw: &str) -> Result<String, String> {
    let pathname = raw.trim_start_matches('/');
    if pathname.is_empty() {
        return Err("pathname is required".into());
    }
    if pathname.len() > MAX_PATHNAME {
        return Err(format!("pathname is too long, maximum length is {MAX_PATHNAME}"));
    }
    if pathname.contains("//") {
        return Err(r#"pathname cannot contain "//", please encode it if needed"#.into());
    }
    if pathname.chars().any(|c| c.is_control()) || pathname.contains('\\') {
        return Err("pathname cannot contain control characters or a backslash".into());
    }
    if pathname.split('/').any(|s| s == "." || s == "..") {
        return Err(r#"pathname cannot contain "." or ".." segments"#.into());
    }
    Ok(pathname.to_owned())
}

/// `encodeURIComponent` of each segment.
pub fn encode_pathname(pathname: &str) -> String {
    pathname
        .split('/')
        .map(|segment| {
            let mut out = String::with_capacity(segment.len());
            for b in segment.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
                    _ => out.push_str(&format!("%{b:02X}")),
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// `decodeURIComponent`: none for a bad escape or bytes that aren't UTF-8.
fn decode_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A request path's pathname (`a%20b/c.png` → `a b/c.png`), or none if it can't be decoded.
pub fn pathname_of(path: &str) -> Option<String> {
    path.trim_start_matches('/').split('/').map(decode_component).collect::<Option<Vec<_>>>().map(|s| s.join("/"))
}

/// A file's URL.
pub fn file_url(host: &str, store: &str, pathname: &str) -> String {
    format!("{}/{}", wire::store_url(host, store), encode_pathname(pathname))
}

/// The store and pathname a URL or a pathname names, for `head`, `del`, `copy`: a URL must be on
/// the storage host, by its name or where else it's reached (`at`).
pub fn target(url_or_pathname: &str, host: &str, at: Option<&str>) -> Option<(Option<String>, String)> {
    let lower = url_or_pathname.get(..8).unwrap_or(url_or_pathname).to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        let uri: hyper::Uri = url_or_pathname.parse().ok()?;
        let by_port = || Some(format!("{}:{}", uri.host()?, uri.port_u16()?));
        if normalize_host(uri.host()?) != host && by_port().is_none_or(|named| named != host && Some(named.as_str()) != at) {
            return None;
        }
        let path = uri.path().trim_start_matches('/');
        let (store, rest) = path.split_once('/')?;
        if !wire::valid_id(store) {
            return None;
        }
        let pathname = pathname_of(rest)?;
        return (!pathname.is_empty()).then(|| (Some(store.to_owned()), pathname));
    }
    check_pathname(url_or_pathname).ok().map(|p| (None, p))
}

/// `a/cat.png` → `a/cat-<30 random letters and digits>.png`, as Vercel's random suffix.
pub fn with_random_suffix(pathname: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0u8; 30];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("randomness");
    let suffix: String = bytes.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
    let slash = pathname.rfind('/').map_or(0, |i| i + 1);
    match pathname.rfind('.').filter(|dot| *dot > slash) {
        Some(dot) => format!("{}-{suffix}{}", &pathname[..dot], &pathname[dot..]),
        None => format!("{pathname}-{suffix}"),
    }
}

/// Whether `key` is `pathname` itself or `pathname` with a random suffix.
pub fn is_from(key: &str, pathname: &str) -> bool {
    if key == pathname {
        return true;
    }
    let slash = pathname.rfind('/').map_or(0, |i| i + 1);
    let (stem, ext) = match pathname.rfind('.').filter(|dot| *dot > slash) {
        Some(dot) => (&pathname[..dot], &pathname[dot..]),
        None => (pathname, ""),
    };
    key.len() == pathname.len() + 31
        && key.starts_with(stem)
        && key[stem.len()..].starts_with('-')
        && key.ends_with(ext)
        && key[stem.len() + 1..stem.len() + 31].bytes().all(|b| b.is_ascii_alphanumeric())
}

const TYPES: &[(&str, &str)] = &[
    ("aac", "audio/aac"),
    ("avif", "image/avif"),
    ("bmp", "image/bmp"),
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("doc", "application/msword"),
    ("docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    ("epub", "application/epub+zip"),
    ("gif", "image/gif"),
    ("gz", "application/gzip"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("ico", "image/vnd.microsoft.icon"),
    ("ics", "text/calendar"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("js", "text/javascript"),
    ("json", "application/json"),
    ("jsonld", "application/ld+json"),
    ("m4a", "audio/mp4"),
    ("md", "text/markdown"),
    ("mjs", "text/javascript"),
    ("mov", "video/quicktime"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("mpeg", "video/mpeg"),
    ("oga", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("ogv", "video/ogg"),
    ("opus", "audio/opus"),
    ("otf", "font/otf"),
    ("pdf", "application/pdf"),
    ("png", "image/png"),
    ("ppt", "application/vnd.ms-powerpoint"),
    ("pptx", "application/vnd.openxmlformats-officedocument.presentationml.presentation"),
    ("rar", "application/vnd.rar"),
    ("rtf", "application/rtf"),
    ("svg", "image/svg+xml"),
    ("tar", "application/x-tar"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("ts", "video/mp2t"),
    ("ttf", "font/ttf"),
    ("txt", "text/plain"),
    ("wasm", "application/wasm"),
    ("wav", "audio/wav"),
    ("weba", "audio/webm"),
    ("webm", "video/webm"),
    ("webmanifest", "application/manifest+json"),
    ("webp", "image/webp"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("xhtml", "application/xhtml+xml"),
    ("xls", "application/vnd.ms-excel"),
    ("xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
    ("xml", "application/xml"),
    ("yaml", "application/yaml"),
    ("yml", "application/yaml"),
    ("zip", "application/zip"),
    ("7z", "application/x-7z-compressed"),
];

/// The content type of `pathname` by its extension; octet-stream for none known.
pub fn content_type_of(pathname: &str) -> String {
    let name = pathname.rsplit('/').next().unwrap_or_default();
    match name.rfind('.').filter(|dot| *dot > 0) {
        Some(dot) => {
            let ext = name[dot + 1..].to_ascii_lowercase();
            TYPES.iter().find(|(e, _)| *e == ext).map_or("application/octet-stream", |(_, t)| t).to_owned()
        }
        None => "application/octet-stream".to_owned(),
    }
}

/// `inline` or `attachment`, with the file's name (and its UTF-8 form when it isn't ASCII).
pub fn disposition(kind: &str, pathname: &str) -> String {
    let trimmed = pathname.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or_default();
    let ascii: String = name.chars().map(|c| if (' '..='~').contains(&c) && c != '"' && c != '\\' { c } else { '_' }).collect();
    if ascii == name {
        format!(r#"{kind}; filename="{name}""#)
    } else {
        let encoded: String = name
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect();
        format!(r#"{kind}; filename="{ascii}"; filename*=UTF-8''{encoded}"#)
    }
}

fn bare_type(content_type: &str) -> String {
    content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase()
}

/// A name in a MIME type (RFC 6838's restricted name).
fn mime_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 127 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
}

/// A content type as it's stored and served: one `type/subtype`, lowercase, with its charset if
/// it has a good one; other parameters are dropped. None for what isn't one type: above all a list
/// (`image/png;,text/html`), which a check reads as its first type and a browser as its last.
pub fn normalize_type(raw: &str) -> Option<String> {
    if raw.len() > 255 || raw.contains(',') {
        return None;
    }
    let mut parts = raw.split(';');
    let essence = parts.next()?.trim().to_ascii_lowercase();
    let (kind, sub) = essence.split_once('/')?;
    if !mime_name(kind) || !mime_name(sub) {
        return None;
    }
    let mut charset = None;
    for param in parts {
        if let Some((k, v)) = param.split_once('=')
            && k.trim().eq_ignore_ascii_case("charset")
        {
            let v = v.trim().trim_matches('"');
            if !mime_name(v) || charset.is_some() {
                return None;
            }
            charset = Some(v.to_ascii_lowercase());
        }
    }
    Some(match charset {
        Some(c) => format!("{essence}; charset={c}"),
        None => essence,
    })
}

/// Types no browser runs script in, opened as a page: served as they are. Any other is served in
/// a sandbox, so a type a browser reads in a way this list doesn't foresee can't run script.
fn inert(content_type: &str) -> bool {
    let t = bare_type(content_type);
    let (kind, sub) = t.split_once('/').unwrap_or_default();
    if sub.ends_with("+xml") || sub.contains("xml") {
        return false;
    }
    matches!(kind, "image" | "audio" | "video" | "font")
        || matches!(
            t.as_str(),
            "text/plain" | "text/csv" | "text/markdown" | "application/json" | "application/pdf" | "application/octet-stream" | "application/zip" | "application/gzip" | "application/x-gzip" | "application/x-tar" | "application/x-7z-compressed" | "application/wasm"
        )
}

/// Types a browser could run script in: served inside a sandbox (`content-security-policy`).
pub fn active(content_type: &str) -> bool {
    !inert(content_type)
}

/// Pages: always a download on the storage host, sandbox or not.
fn page(content_type: &str) -> bool {
    matches!(bare_type(content_type).as_str(), "text/html" | "application/xhtml+xml")
}

/// Whether `content_type` (as `normalize_type` keeps it) is allowed by `allowed` (`image/*` takes
/// any image). A type that isn't one type is allowed by nothing.
pub fn type_allowed(content_type: &str, allowed: &[String]) -> bool {
    normalize_type(content_type).is_some_and(|t| rule_allowed(&t, allowed))
}

/// Whether the type or rule `t` (`image/png`, `image/*`) is within `allowed`: a presigned URL's
/// types within its delegation's. What's uploaded is judged again by `type_allowed`.
pub fn rule_allowed(t: &str, allowed: &[String]) -> bool {
    let t = bare_type(t);
    allowed.iter().any(|a| {
        let rule = bare_type(a);
        rule == t || rule == "*/*" || (rule.ends_with("/*") && t.starts_with(&rule[..rule.len() - 1]))
    })
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn full(bytes: impl Into<Bytes>) -> ResponseBody {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed()
}

fn empty() -> ResponseBody {
    Empty::<Bytes>::new().map_err(|never| match never {}).boxed()
}

fn text(status: StatusCode, body: &'static str) -> Response<ResponseBody> {
    let mut response = Response::new(full(body));
    *response.status_mut() = status;
    let h = response.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff"));
    response
}

fn set(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        headers.insert(name, v);
    }
}

/// A file's headers.
fn headers_of(meta: &crate::files_bucket::Meta, pathname: &str, download: bool, private: bool, now: u64) -> HeaderMap {
    let mut h = HeaderMap::new();
    // As it was stored, which the API made one type; anything else is sent as bytes.
    let kept = meta.content_type.as_deref().and_then(normalize_type);
    let content_type = kept.clone().unwrap_or_else(|| "application/octet-stream".into());
    set(&mut h, CONTENT_TYPE, &content_type);
    let disposition_value = if download || page(&content_type) { disposition("attachment", pathname) } else { meta.disposition.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| disposition("inline", pathname)) };
    set(&mut h, CONTENT_DISPOSITION, &disposition_value);
    set(&mut h, ETAG, &meta.etag);
    set(&mut h, LAST_MODIFIED, &crate::images::http_date(meta.born() / 1000));
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let mut max_age = meta.max_age.unwrap_or(DEFAULT_MAX_AGE);
    let left = meta.expires.map(|(at, _)| at.saturating_sub(now) / 1000);
    if let Some(left) = left {
        max_age = max_age.min(left);
    }
    let stored = if left.is_none() { meta.cache_control.clone().filter(|c| !c.is_empty()) } else { None };
    let cache = if private { format!("private, max-age={max_age}") } else { stored.unwrap_or_else(|| format!("public, max-age={max_age}")) };
    set(&mut h, CACHE_CONTROL, &cache);
    h.insert(HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff"));
    if kept.is_none() || active(&content_type) {
        h.insert(HeaderName::from_static("content-security-policy"), HeaderValue::from_static(SANDBOX));
    }
    if !private {
        h.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    }
    h
}

/// A file's bytes from S3, as a response body.
fn streamed(body: aws_sdk_s3::primitives::ByteStream) -> ResponseBody {
    body.into_inner().map_err(|e| e as BoxError).boxed()
}

/// A call to the API, its token checked.
pub struct Call<'a> {
    pub files: &'a Files,
    pub host: &'a str,
    pub key: Arc<Vec<u8>>,
    pub auth: Auth,
    pub entry: StoreRef,
    pub query: Query,
    pub images: Option<&'a crate::images::Images>,
    pub external: Option<&'a crate::proxy::External>,
}

impl Files {
    /// Whether this router answers `host` for Files.
    pub fn answers(&self, host: &str) -> bool {
        self.table.load().host.as_deref().is_some_and(|h| h == host)
    }

    /// Where else the storage host is reached.
    pub fn also_at(&self) -> Option<String> {
        self.table.load().at.clone()
    }

    /// The answer to a request on the storage host, and whose it is (`files:<id>`, or none).
    /// `host` is what the visitor asked for, which the URLs in the answer are at.
    pub async fn handle(&self, req: Request<Incoming>, host: &str, images: Option<&crate::images::Images>, external: Option<&crate::proxy::External>) -> (Response<ResponseBody>, String) {
        let path = req.uri().path().to_owned();
        let is_api = path == wire::API_PATH || path.starts_with(&format!("{}/", wire::API_PATH));
        if req.method() == Method::OPTIONS {
            return (crate::files_api::preflight(req.headers()), String::new());
        }
        let query = Query::parse(req.uri().query());
        let token = bearer(req.headers()).map(str::to_owned);
        let presigned = !req.headers().contains_key(AUTHORIZATION) && query.has(DELEGATION);
        // The API serves the store its token (or presigned URL) names; a file, its path's store.
        let (store, rest) = if is_api {
            let store = token.as_deref().and_then(store_of).map(str::to_owned).or_else(|| if presigned { presign::delegated_store(&query) } else { None });
            match store {
                Some(store) => (store, String::new()),
                None => return (crate::files_api::fail(FORBIDDEN.status, FORBIDDEN.code, FORBIDDEN.message), String::new()),
            }
        } else {
            let trimmed = path.trim_start_matches('/');
            let (store, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
            if !wire::valid_id(store) {
                return (text(StatusCode::NOT_FOUND, "Not Found"), String::new());
            }
            (store.to_owned(), rest.to_owned())
        };
        let Some(entry) = self.table.load().stores.get(&store).cloned() else {
            return (if is_api { crate::files_api::fail(StatusCode::NOT_FOUND, "store_not_found", "This store does not exist.") } else { text(StatusCode::NOT_FOUND, "Not Found") }, String::new());
        };
        let owner = wire::spend_name(&store);
        let paused = entry.paused || crate::budgets::paused(&owner).is_some();
        let Some(key) = self.key.get().await else {
            return (if is_api { crate::files_api::fail(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", "The blob service is currently not available. Please try again.") } else { text(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable") }, owner);
        };
        let now = now_ms();
        if is_api {
            let auth = if presigned { self.presigned_call(&req, &query, &store, &entry, &key, host, now) } else { authorize(token.as_deref(), &entry.tokens, &key, now) };
            let auth = match auth {
                Ok(auth) => auth,
                Err(r) => {
                    // Control's own token works on a paused store; nobody's else does.
                    if paused {
                        return (crate::files_api::fail(StatusCode::FORBIDDEN, "store_suspended", "This store is paused: the install's spend limit was reached."), owner);
                    }
                    return (crate::files_api::fail(r.status, r.code, r.message), owner);
                }
            };
            let control = matches!(&auth, Auth::Rw { id, .. } if id == CONTROL_TOKEN);
            if paused && !control {
                return (crate::files_api::fail(StatusCode::FORBIDDEN, "store_suspended", "This store is paused: the install's spend limit was reached."), owner);
            }
            let call = Call { files: self, host, key, auth, entry, query, images, external };
            let response = match crate::files_api::answer(&call, req).await {
                Ok(response) => response,
                Err(e) => {
                    warn!(store, path, error = %e, "files: a call failed");
                    crate::files_api::fail(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", "The blob service is currently not available. Please try again.")
                }
            };
            return (response, owner);
        }
        if paused {
            let mut response = text(StatusCode::SERVICE_UNAVAILABLE, "This store is paused.");
            response.headers_mut().insert(HeaderName::from_static("x-forkrail-error"), HeaderValue::from_static("STORE_PAUSED"));
            return (response, owner);
        }
        let Some(pathname) = pathname_of(&rest).filter(|p| !p.is_empty()) else { return (text(StatusCode::NOT_FOUND, "Not Found"), owner) };
        let private = entry.access == Access::Private;
        let mut authorized = false;
        if private && req.headers().contains_key(AUTHORIZATION) {
            authorized = matches!(authorize(token.as_deref(), &entry.tokens, &key, now), Ok(Auth::Rw { store: s, .. }) if s == store);
        } else if private && presigned {
            let op = if req.method() == Method::HEAD { "head" } else { "get" };
            let url = format!("https://{host}{path}");
            authorized = presign::verify(&presign::Request { query: &query, store: &store, op, pathname: &pathname, host, url: &url }, &entry.tokens, &key, now).is_ok();
        }
        let response = match self.serve(&req, &store, &pathname, &query, private, authorized, now).await {
            Ok(response) => response,
            Err(e) => {
                warn!(store, error = %e, "files: serving a file failed");
                text(StatusCode::BAD_GATEWAY, "Bad Gateway")
            }
        };
        (response, owner)
    }

    /// A presigned API call: an upload (`PUT /?pathname=`, multipart's `/mpu`, `/put-optimized`)
    /// or a delete.
    #[allow(clippy::too_many_arguments)]
    fn presigned_call(&self, req: &Request<Incoming>, query: &Query, store: &str, entry: &StoreRef, key: &[u8], host: &str, now: u64) -> Result<Auth, Refusal> {
        let not_this = Refusal { status: StatusCode::FORBIDDEN, code: "forbidden", message: "This presigned URL doesn't allow this request." };
        let path = req.uri().path()[wire::API_PATH.len()..].trim_end_matches('/');
        let method = req.method();
        let upload = (path.is_empty() && method == Method::PUT) || ((path == "/mpu" || path == "/put-optimized") && method == Method::POST);
        let op = if upload {
            "put"
        } else if path.is_empty() && method == Method::DELETE {
            "delete"
        } else {
            return Err(not_this);
        };
        let Some(pathname) = query.get("pathname").map(str::to_owned) else { return Err(not_this) };
        let url = format!("https://{host}{}", req.uri().path());
        match presign::verify(&presign::Request { query, store, op, pathname: &pathname, host, url: &url }, &entry.tokens, key, now) {
            Ok(p) => Ok(Auth::Presigned(p)),
            Err(r) if r.expired => Err(Refusal { status: StatusCode::FORBIDDEN, code: "forbidden", message: "Token expired" }),
            Err(_) => Err(FORBIDDEN),
        }
    }

    /// A file, as Vercel serves a blob.
    #[allow(clippy::too_many_arguments)]
    async fn serve(&self, req: &Request<Incoming>, store: &str, pathname: &str, query: &Query, private: bool, authorized: bool, now: u64) -> Result<Response<ResponseBody>, String> {
        let method = req.method();
        if method != Method::GET && method != Method::HEAD {
            return Ok(text(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"));
        }
        if private && !authorized {
            return Ok(text(StatusCode::FORBIDDEN, "Forbidden"));
        }
        let download = query.get("download") == Some("1");
        let key = wire::object_key(store, pathname);
        if method == Method::HEAD {
            let meta = self.bucket.head(store, &key).await.map_err(|e| format!("{e:?}"))?;
            let Some(meta) = meta.filter(|m| !m.expired(now)) else { return Ok(text(StatusCode::NOT_FOUND, "Not Found")) };
            let mut response = Response::new(empty());
            *response.headers_mut() = headers_of(&meta, pathname, download, private, now);
            set(response.headers_mut(), CONTENT_LENGTH, &meta.size.to_string());
            return Ok(response);
        }
        let header = |name: HeaderName| req.headers().get(name).and_then(|v| v.to_str().ok());
        // S3 takes one range at a time.
        let range = header(RANGE).filter(|r| r.starts_with("bytes=") && !r.contains(','));
        let got = self.bucket.get(store, &key, range, header(IF_NONE_MATCH), header(IF_MODIFIED_SINCE)).await.map_err(|e| format!("{e:?}"))?;
        match got {
            Got::Missing => Ok(text(StatusCode::NOT_FOUND, "Not Found")),
            Got::BadRange => Ok(text(StatusCode::RANGE_NOT_SATISFIABLE, "Range Not Satisfiable")),
            Got::NotModified => {
                let mut response = Response::new(empty());
                *response.status_mut() = StatusCode::NOT_MODIFIED;
                if let Some(etag) = req.headers().get(IF_NONE_MATCH) {
                    response.headers_mut().insert(ETAG, etag.clone());
                }
                response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(if private { "private, no-cache" } else { "public, no-cache" }));
                Ok(response)
            }
            Got::Body { meta, range: content_range, length, body } => {
                if meta.expired(now) {
                    return Ok(text(StatusCode::NOT_FOUND, "Not Found"));
                }
                self.bucket.moved(store, length, false);
                let mut response = Response::new(streamed(body));
                *response.headers_mut() = headers_of(&meta, pathname, download, private, now);
                set(response.headers_mut(), CONTENT_LENGTH, &length.to_string());
                if let Some(content_range) = content_range.filter(|_| range.is_some()) {
                    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                    set(response.headers_mut(), CONTENT_RANGE, &content_range);
                }
                Ok(response)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn tokens_are_checked_against_the_store() {
        let tokens = vec!["tok00001".to_owned()];
        let rw = wire::rw_token(KEY, "store1", "tok00001");
        assert_eq!(store_of(&rw), Some("store1"));
        assert!(matches!(authorize(Some(&rw), &tokens, KEY, 0), Ok(Auth::Rw { id, .. }) if id == "tok00001"));
        assert_eq!(authorize(Some(&rw), &[], KEY, 0).unwrap_err(), FORBIDDEN, "a token the store no longer names");
        let control = wire::rw_token(KEY, "store1", CONTROL_TOKEN);
        assert!(authorize(Some(&control), &[], KEY, 0).is_ok(), "control's always works");
        let last = if rw.ends_with('0') { '1' } else { '0' };
        let forged = format!("{}{last}", &rw[..rw.len() - 1]);
        assert!(authorize(Some(&forged), &tokens, KEY, 0).is_err(), "a forged mac");
        assert!(authorize(Some(&wire::rw_token(b"another key, another install....", "store1", "tok00001")), &tokens, KEY, 0).is_err());
        assert!(authorize(None, &tokens, KEY, 0).is_err());
        assert!(authorize(Some("vercel_blob_rw_store1_"), &tokens, KEY, 0).is_err());
        // A client token, as `generateClientTokenFromReadWriteToken` makes it.
        let client = wire::client_token(&rw, "store1", &serde_json::json!({"pathname": "a.txt", "validUntil": 5_000, "maximumSizeInBytes": 4}));
        match authorize(Some(&client), &tokens, KEY, 1_000) {
            Ok(Auth::Client { payload, token, .. }) => assert_eq!((payload.pathname.as_str(), payload.maximum_size, token), ("a.txt", Some(4), rw.clone())),
            other => panic!("{other:?}"),
        }
        assert_eq!(authorize(Some(&client), &tokens, KEY, 6_000).unwrap_err().message, "Token expired");
        assert!(authorize(Some(&client), &[], KEY, 1_000).is_err(), "signed with a token that was deleted");
        let other_store = wire::client_token(&rw, "store2", &serde_json::json!({"pathname": "a.txt", "validUntil": 5_000}));
        assert!(authorize(Some(&other_store), &tokens, KEY, 1_000).is_err());
    }

    #[test]
    fn bearer_tokens() {
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer  abc "));
        assert_eq!(bearer(&h), Some("abc"));
        h.insert(AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(bearer(&h), None);
    }

    #[test]
    fn pathnames_and_urls() {
        assert_eq!(check_pathname("/a/b.txt").unwrap(), "a/b.txt");
        for bad in ["", "/", "a//b", "a/../b", "./a", "a\u{0}b", "a\\b", &"x".repeat(951)] {
            assert!(check_pathname(bad).is_err(), "{bad:?}");
        }
        assert_eq!(encode_pathname("a b/ü?#.png"), "a%20b/%C3%BC%3F%23.png");
        assert_eq!(pathname_of("/a%20b/%C3%BC%3F%23.png").as_deref(), Some("a b/ü?#.png"));
        assert_eq!(pathname_of("/a%zz"), None);
        assert_eq!(pathname_of("/%ff"), None);
        let url = file_url("storage.example.com", "store1", "a b/c.png");
        assert_eq!(url, "https://storage.example.com/store1/a%20b/c.png");
        assert_eq!(target(&url, "storage.example.com", None), Some((Some("store1".into()), "a b/c.png".into())));
        assert_eq!(target(&url, "elsewhere.example.com", None), None);
        assert_eq!(target("https://storage.example.com/store1/", "storage.example.com", None), None);
        assert_eq!(target("https://storage.example.com/_api/x", "storage.example.com", None), None);
        assert_eq!(target("notes/a.txt", "storage.example.com", None), Some((None, "notes/a.txt".into())));
        // On a server without a domain: at its address and port, which its name can stand for later.
        let (at, by_port) = ("203.0.113.7:4748", "https://203.0.113.7:4748/store1/a.txt");
        assert_eq!(target(by_port, at, Some(at)), Some((Some("store1".into()), "a.txt".into())));
        assert_eq!(target(by_port, "storage.example.com", Some(at)), Some((Some("store1".into()), "a.txt".into())));
        assert_eq!(target("https://203.0.113.7:5001/store1/a.txt", at, Some(at)), None);
        assert_eq!(target("https://203.0.113.7/store1/a.txt", at, Some(at)), None);
    }

    #[test]
    fn random_suffixes() {
        let made = with_random_suffix("img/cat.png");
        assert!(made.starts_with("img/cat-") && made.ends_with(".png") && made.len() == "img/cat.png".len() + 31, "{made}");
        assert!(is_from(&made, "img/cat.png"));
        assert!(!is_from("img/cat-x.png", "img/cat.png"));
        let bare = with_random_suffix("a.dir/file");
        assert!(bare.starts_with("a.dir/file-") && is_from(&bare, "a.dir/file"), "{bare}");
    }

    #[test]
    fn types_dispositions_and_the_sandbox() {
        assert_eq!(content_type_of("a/b.PNG"), "image/png");
        assert_eq!(content_type_of("a/.env"), "application/octet-stream");
        assert_eq!(disposition("inline", "a/b c.txt"), r#"inline; filename="b c.txt""#);
        assert_eq!(disposition("attachment", "ü.txt"), r#"attachment; filename="_.txt"; filename*=UTF-8''%C3%BC.txt"#);
        assert_eq!(disposition("inline", r#"a/"x".txt"#), r#"inline; filename="_x_.txt"; filename*=UTF-8''%22x%22.txt"#);
        for t in ["text/html; charset=utf-8", "image/svg+xml", "application/xhtml+xml", "text/xml", "application/rss+xml", "text/xsl", "text/javascript", "application/x-unknown", "image/svg+xml; charset=utf-8"] {
            assert!(active(t), "{t}");
        }
        for t in ["image/png", "text/plain", "video/mp4", "application/pdf", "font/woff2"] {
            assert!(!active(t), "{t}");
        }
        assert!(type_allowed("image/png", &["image/*".into()]) && type_allowed("text/plain; charset=utf-8", &["text/plain".into()]));
        assert!(!type_allowed("image/png", &["text/*".into()]));
        // One type, as a browser reads it too: a list is no type at all (a browser takes its last).
        assert_eq!(normalize_type(" Text/Plain ; Charset=\"UTF-8\" ; format=flowed").as_deref(), Some("text/plain; charset=utf-8"));
        assert_eq!(normalize_type("image/png; name=a").as_deref(), Some("image/png"));
        for bad in ["image/png;,text/html", "image/png, text/html", "image/png,", "image", "image/", "/png", "*/*", "image/p ng", "text/plain; charset=a,b", "text/plain; charset=a; charset=b", "image/png\u{0}"] {
            assert_eq!(normalize_type(bad), None, "{bad}");
        }
        for sent in ["image/png;,text/html", "image/png, text/html", "image/png;,image/svg+xml"] {
            assert!(!type_allowed(sent, &["image/png".into(), "image/*".into()]), "{sent}");
        }
    }

    #[test]
    fn files_are_served_with_their_headers() {
        let meta = crate::files_bucket::Meta { size: 3, etag: "\"e\"".into(), content_type: Some("text/html".into()), disposition: Some(r#"inline; filename="a.html""#.into()), cache_control: Some("public, max-age=60".into()), modified_ms: 1_000, max_age: Some(60), ..Default::default() };
        let h = headers_of(&meta, "a.html", false, false, 0);
        assert_eq!(h[CONTENT_DISPOSITION], r#"attachment; filename="a.html""#, "a page is a download");
        assert_eq!(h["content-security-policy"], SANDBOX);
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(h[CACHE_CONTROL], "public, max-age=60");
        // A list stored some other way is sent as bytes, in the sandbox, never as the browser's last type.
        let listed = headers_of(&crate::files_bucket::Meta { content_type: Some("image/png;,text/html".into()), ..meta.clone() }, "a.png", false, false, 0);
        assert_eq!(listed[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(listed["content-security-policy"], SANDBOX);
        let private = headers_of(&crate::files_bucket::Meta { content_type: Some("image/png".into()), expires: Some((31_000, 1)), ..meta.clone() }, "a.png", false, true, 1_000);
        assert_eq!(private[CACHE_CONTROL], "private, max-age=30", "never kept past its expiry");
        assert!(!private.contains_key(ACCESS_CONTROL_ALLOW_ORIGIN) && !private.contains_key("content-security-policy"));
        assert_eq!(private[CONTENT_DISPOSITION], r#"inline; filename="a.html""#);
        let download = headers_of(&crate::files_bucket::Meta { content_type: Some("image/png".into()), ..meta }, "a.png", true, false, 0);
        assert_eq!(download[CONTENT_DISPOSITION], r#"attachment; filename="a.png""#);
    }

    #[test]
    fn queries_decode_as_url_search_params() {
        let q = Query::parse(Some("pathname=a%20b%2Fc&x=1+2&flag&bad=%zz"));
        assert_eq!((q.get("pathname"), q.get("x"), q.get("flag"), q.get("bad")), (Some("a b/c"), Some("1 2"), Some(""), Some("%zz")));
        assert!(q.has("flag") && !q.has("none"));
    }
}
