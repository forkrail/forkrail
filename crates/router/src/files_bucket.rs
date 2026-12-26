//! Files' objects in the install's bucket (`files.rs` has the design): `files/<id>/<pathname>`,
//! with what `@vercel/blob` reads back kept on each object (its type, disposition and caching as
//! S3's own headers; its `cacheControlMaxAge`, expiry and first upload time as metadata).
//!
//! Every call names the store it's for, so its S3 requests are that store's spend (`files:<id>`):
//! GETs and HEADs as `S3Get`, writes, lists and multipart calls as `S3Put` (S3 prices them so),
//! deletes free; bytes between a router and the bucket in another region as `InterRegionBytes`.

use std::collections::HashMap;

use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::{ByteStream, DateTime};
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, Delete, MetadataDirective, ObjectIdentifier};
use bytes::Bytes;
use forkrail_common::prices::Meter;
use tracing::warn;

use crate::spend::{Owner, ledger};

/// Metadata names (S3 keeps them as `x-amz-meta-<name>`).
const MAX_AGE: &str = "max-age";
const EXPIRES: &str = "expires-at";
const TTL_DAYS: &str = "ttl-days";
const BORN: &str = "born";

/// What a write says of a file, besides its bytes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Write {
    pub content_type: String,
    pub disposition: String,
    pub cache_control: String,
    pub max_age: u64,
    /// When it expires (ms) and the TTL that set it.
    pub expires: Option<(u64, u32)>,
    /// Its first upload (ms), kept when `setTtl` writes it again.
    pub born: Option<u64>,
}

impl Write {
    fn metadata(&self) -> HashMap<String, String> {
        let mut m = HashMap::from([(MAX_AGE.to_owned(), self.max_age.to_string())]);
        if let Some((at, days)) = self.expires {
            m.insert(EXPIRES.to_owned(), at.to_string());
            m.insert(TTL_DAYS.to_owned(), days.to_string());
        }
        if let Some(born) = self.born {
            m.insert(BORN.to_owned(), born.to_string());
        }
        m
    }
}

/// A file as S3 has it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meta {
    pub size: u64,
    /// Quoted, as S3 sends it.
    pub etag: String,
    pub content_type: Option<String>,
    pub disposition: Option<String>,
    pub cache_control: Option<String>,
    pub modified_ms: u64,
    pub max_age: Option<u64>,
    pub expires: Option<(u64, u32)>,
    pub born: Option<u64>,
}

impl Meta {
    /// When it was uploaded: its first upload, through `setTtl`'s writes.
    pub fn born(&self) -> u64 {
        self.born.unwrap_or(self.modified_ms)
    }

    pub fn expired(&self, now: u64) -> bool {
        self.expires.is_some_and(|(at, _)| at <= now)
    }

    /// What a write of it again keeps (`setTtl`, `copy`'s source type).
    pub fn as_write(&self) -> Write {
        Write {
            content_type: self.content_type.clone().unwrap_or_else(|| "application/octet-stream".into()),
            disposition: self.disposition.clone().unwrap_or_default(),
            cache_control: self.cache_control.clone().unwrap_or_default(),
            max_age: self.max_age.unwrap_or(crate::files::DEFAULT_MAX_AGE),
            expires: self.expires,
            born: self.born,
        }
    }

    fn of(size: Option<i64>, etag: Option<&str>, content_type: Option<&str>, disposition: Option<&str>, cache_control: Option<&str>, modified: Option<&DateTime>, metadata: Option<&HashMap<String, String>>) -> Self {
        let get = |k: &str| metadata.and_then(|m| m.get(k));
        let expires = get(EXPIRES).and_then(|v| v.parse::<u64>().ok()).map(|at| (at, get(TTL_DAYS).and_then(|d| d.parse().ok()).unwrap_or(0)));
        Meta {
            size: size.unwrap_or(0).max(0) as u64,
            etag: etag.unwrap_or_default().to_owned(),
            content_type: content_type.map(str::to_owned),
            disposition: disposition.map(str::to_owned),
            cache_control: cache_control.map(str::to_owned),
            modified_ms: modified.map_or(0, |d| d.to_millis().unwrap_or(0).max(0) as u64),
            max_age: get(MAX_AGE).and_then(|v| v.parse().ok()),
            expires,
            born: get(BORN).and_then(|v| v.parse().ok()),
        }
    }
}

/// A file listed: what S3's list gives.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub key: String,
    pub size: u64,
    pub etag: String,
    pub modified_ms: u64,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub objects: Vec<Listed>,
    pub prefixes: Vec<String>,
    pub next: Option<String>,
}

/// A GET's outcome.
pub enum Got {
    Missing,
    NotModified,
    BadRange,
    Body { meta: Meta, range: Option<String>, length: u64, body: ByteStream },
}

/// Why a write didn't happen.
#[derive(Debug)]
pub enum Failed {
    /// A condition (`If-Match`, `If-None-Match: *`, a copy's source) didn't hold.
    Precondition,
    /// What it names isn't there (a copy's source, a multipart upload).
    Missing,
    /// The body was cut short or over its limit: the caller knows which.
    Body,
    Other(String),
}

pub type Done<T> = Result<T, Failed>;

/// A write's body.
pub enum Body {
    Bytes(Bytes),
    /// A stream of a known length.
    Stream(ByteStream, u64),
}

impl Body {
    fn parts(self) -> (ByteStream, u64) {
        match self {
            Body::Bytes(b) => {
                let n = b.len() as u64;
                (ByteStream::from(b), n)
            }
            Body::Stream(s, n) => (s, n),
        }
    }
}

/// A write's condition.
#[derive(Debug, Clone, PartialEq)]
pub enum Cond {
    None,
    /// Only if nothing is there.
    Absent,
    /// Only over this version.
    Match(String),
}

/// The bucket, in the home region.
pub struct Bucket {
    pub s3: aws_sdk_s3::Client,
    pub bucket: String,
    /// The home region, where the bucket is; and this router's.
    pub home: String,
    pub here: String,
}

fn status<E, R>(e: &SdkError<E, R>) -> Option<u16>
where
    R: HttpStatus,
{
    e.raw_response().map(HttpStatus::status_code)
}

/// The status of S3's raw answer.
pub trait HttpStatus {
    fn status_code(&self) -> u16;
}

impl HttpStatus for aws_sdk_s3::config::http::HttpResponse {
    fn status_code(&self) -> u16 {
        self.status().as_u16()
    }
}

fn text<E: ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug>(e: &SdkError<E, R>) -> String {
    match e.code() {
        Some(code) => format!("{code}: {}", e.message().unwrap_or_default()),
        None => aws_sdk_s3::error::DisplayErrorContext(e).to_string(),
    }
}

fn failed<E: ProvideErrorMetadata + std::error::Error + 'static>(e: SdkError<E, aws_sdk_s3::config::http::HttpResponse>, what: &str) -> Failed {
    match (status(&e), e.code()) {
        (Some(412), _) | (_, Some("PreconditionFailed")) => Failed::Precondition,
        (Some(404), _) | (_, Some("NoSuchKey" | "NoSuchUpload")) => Failed::Missing,
        (Some(409), _) | (_, Some("ConditionalRequestConflict")) => Failed::Precondition,
        _ => {
            let why = text(&e);
            warn!(what, error = %why, "files: S3");
            Failed::Other(why)
        }
    }
}

impl Bucket {
    fn owner(&self, store: &str, region: &str) -> Owner {
        Owner::new(&forkrail_common::files::spend_name(store), "", region)
    }

    /// S3 requests of `meter`, for `store`.
    pub fn count(&self, store: &str, meter: Meter, n: u64) {
        ledger().add(&self.owner(store, &self.home), meter, None, n);
    }

    /// Bytes between this router and the bucket, when they're in different regions: priced where
    /// they leave (`up`: from here to the bucket).
    pub fn moved(&self, store: &str, bytes: u64, up: bool) {
        if self.home != self.here && bytes > 0 {
            let from = if up { self.here.clone() } else { self.home.clone() };
            ledger().add(&self.owner(store, &from), Meter::InterRegionBytes, None, bytes);
        }
    }

    pub async fn head(&self, store: &str, key: &str) -> Done<Option<Meta>> {
        self.count(store, Meter::S3Get, 1);
        match self.s3.head_object().bucket(&self.bucket).key(key).send().await {
            Ok(o) => Ok(Some(Meta::of(o.content_length(), o.e_tag(), o.content_type(), o.content_disposition(), o.cache_control(), o.last_modified(), o.metadata()))),
            Err(e) => match failed(e, "head") {
                Failed::Missing => Ok(None),
                other => Err(other),
            },
        }
    }

    /// A GET, as a request asked it (its range and conditions).
    pub async fn get(&self, store: &str, key: &str, range: Option<&str>, if_none_match: Option<&str>, if_modified_since: Option<&str>) -> Done<Got> {
        self.count(store, Meter::S3Get, 1);
        let mut call = self.s3.get_object().bucket(&self.bucket).key(key);
        if let Some(r) = range {
            call = call.range(r);
        }
        if let Some(v) = if_none_match {
            call = call.if_none_match(v);
        }
        if let Some(v) = if_modified_since.and_then(|v| DateTime::from_str(v, aws_sdk_s3::primitives::DateTimeFormat::HttpDate).ok()) {
            call = call.if_modified_since(v);
        }
        match call.send().await {
            Ok(o) => {
                let meta = Meta::of(o.content_length(), o.e_tag(), o.content_type(), o.content_disposition(), o.cache_control(), o.last_modified(), o.metadata());
                let length = meta.size;
                let range = o.content_range().map(str::to_owned);
                Ok(Got::Body { meta, range, length, body: o.body })
            }
            Err(e) => match (status(&e), e.code()) {
                (Some(304), _) => Ok(Got::NotModified),
                (Some(416), _) | (_, Some("InvalidRange")) => Ok(Got::BadRange),
                _ => match failed(e, "get") {
                    Failed::Missing => Ok(Got::Missing),
                    other => Err(other),
                },
            },
        }
    }

    /// A write of `body` as `key`, if `cond` holds: its ETag.
    pub async fn put(&self, store: &str, key: &str, body: Body, write: &Write, cond: &Cond) -> Done<String> {
        self.count(store, Meter::S3Put, 1);
        let (stream, length) = body.parts();
        let mut call = self
            .s3
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(stream)
            .content_length(length as i64)
            .content_type(&write.content_type)
            .content_disposition(&write.disposition)
            .cache_control(&write.cache_control)
            .set_metadata(Some(write.metadata()));
        match cond {
            Cond::None => {}
            Cond::Absent => call = call.if_none_match("*"),
            Cond::Match(etag) => call = call.if_match(etag),
        }
        let out = call.send().await;
        self.moved(store, length, true);
        match out {
            Ok(o) => Ok(o.e_tag().unwrap_or_default().to_owned()),
            Err(e) if matches!(&e, SdkError::DispatchFailure(_) | SdkError::ResponseError(_)) && status(&e).is_none() => Err(Failed::Body),
            Err(e) => Err(failed(e, "put")),
        }
    }

    /// `from` written again as `to` inside S3, with `write`'s headers and metadata, only while
    /// `from` is still `etag`.
    pub async fn copy(&self, store: &str, from: &str, to: &str, etag: &str, write: &Write) -> Done<String> {
        self.count(store, Meter::S3Put, 1);
        let source = format!("{}/{}", self.bucket, encode_key(from));
        let out = self
            .s3
            .copy_object()
            .bucket(&self.bucket)
            .key(to)
            .copy_source(source)
            .copy_source_if_match(etag)
            .metadata_directive(MetadataDirective::Replace)
            .content_type(&write.content_type)
            .content_disposition(&write.disposition)
            .cache_control(&write.cache_control)
            .set_metadata(Some(write.metadata()))
            .send()
            .await;
        match out {
            Ok(o) => Ok(o.copy_object_result().and_then(|r| r.e_tag()).unwrap_or_default().to_owned()),
            Err(e) => Err(failed(e, "copy")),
        }
    }

    pub async fn delete(&self, store: &str, key: &str, if_match: Option<&str>) -> Done<()> {
        let _ = store;
        let mut call = self.s3.delete_object().bucket(&self.bucket).key(key);
        if let Some(etag) = if_match {
            call = call.if_match(etag);
        }
        match call.send().await {
            Ok(_) => Ok(()),
            Err(e) => match failed(e, "delete") {
                Failed::Missing => Ok(()),
                other => Err(other),
            },
        }
    }

    /// Up to 1,000 keys at once.
    pub async fn delete_many(&self, store: &str, keys: &[String]) -> Done<()> {
        let _ = store;
        for chunk in keys.chunks(1000) {
            let objects = chunk.iter().filter_map(|k| ObjectIdentifier::builder().key(k).build().ok()).collect::<Vec<_>>();
            if objects.is_empty() {
                continue;
            }
            let delete = Delete::builder().set_objects(Some(objects)).quiet(true).build().map_err(|e| Failed::Other(e.to_string()))?;
            let out = self.s3.delete_objects().bucket(&self.bucket).delete(delete).send().await.map_err(|e| failed(e, "delete"))?;
            if let Some(err) = out.errors().first() {
                warn!(key = err.key().unwrap_or_default(), code = err.code().unwrap_or_default(), "files: a delete failed");
                return Err(Failed::Other(err.message().unwrap_or("a delete failed").to_owned()));
            }
        }
        Ok(())
    }

    pub async fn list(&self, store: &str, prefix: &str, limit: u32, cursor: Option<&str>, folded: bool) -> Done<Listing> {
        self.count(store, Meter::S3Put, 1);
        let mut call = self.s3.list_objects_v2().bucket(&self.bucket).prefix(prefix).max_keys(limit.clamp(1, 1000) as i32);
        if let Some(c) = cursor.filter(|c| !c.is_empty()) {
            call = call.continuation_token(c);
        }
        if folded {
            call = call.delimiter("/");
        }
        let out = call.send().await.map_err(|e| failed(e, "list"))?;
        Ok(Listing {
            objects: out
                .contents()
                .iter()
                .map(|o| Listed {
                    key: o.key().unwrap_or_default().to_owned(),
                    size: o.size().unwrap_or(0).max(0) as u64,
                    etag: o.e_tag().unwrap_or_default().to_owned(),
                    modified_ms: o.last_modified().map_or(0, |d| d.to_millis().unwrap_or(0).max(0) as u64),
                })
                .collect(),
            prefixes: out.common_prefixes().iter().filter_map(|p| p.prefix().map(str::to_owned)).collect(),
            next: out.is_truncated().unwrap_or(false).then(|| out.next_continuation_token().map(str::to_owned)).flatten(),
        })
    }

    pub async fn create_upload(&self, store: &str, key: &str, write: &Write) -> Done<String> {
        self.count(store, Meter::S3Put, 1);
        let out = self
            .s3
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .content_type(&write.content_type)
            .content_disposition(&write.disposition)
            .cache_control(&write.cache_control)
            .set_metadata(Some(write.metadata()))
            .send()
            .await
            .map_err(|e| failed(e, "create upload"))?;
        out.upload_id().map(str::to_owned).ok_or_else(|| Failed::Other("S3 gave no upload id".into()))
    }

    pub async fn upload_part(&self, store: &str, key: &str, upload: &str, number: u32, body: Body) -> Done<String> {
        self.count(store, Meter::S3Put, 1);
        let (stream, length) = body.parts();
        let out = self.s3.upload_part().bucket(&self.bucket).key(key).upload_id(upload).part_number(number as i32).body(stream).content_length(length as i64).send().await;
        self.moved(store, length, true);
        match out {
            Ok(o) => Ok(o.e_tag().unwrap_or_default().to_owned()),
            Err(e) if matches!(&e, SdkError::DispatchFailure(_) | SdkError::ResponseError(_)) && status(&e).is_none() => Err(Failed::Body),
            Err(e) => Err(failed(e, "upload part")),
        }
    }

    pub async fn complete_upload(&self, store: &str, key: &str, upload: &str, parts: &[(u32, String)]) -> Done<String> {
        self.count(store, Meter::S3Put, 1);
        let parts = parts.iter().map(|(n, etag)| CompletedPart::builder().part_number(*n as i32).e_tag(etag).build()).collect::<Vec<_>>();
        let out = self
            .s3
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload)
            .multipart_upload(CompletedMultipartUpload::builder().set_parts(Some(parts)).build())
            .send()
            .await
            .map_err(|e| failed(e, "complete upload"))?;
        Ok(out.e_tag().unwrap_or_default().to_owned())
    }

    pub async fn abort_upload(&self, key: &str, upload: &str) {
        if let Err(e) = self.s3.abort_multipart_upload().bucket(&self.bucket).key(key).upload_id(upload).send().await {
            warn!(error = %text(&e), "files: aborting an upload failed");
        }
    }
}

/// A key as a copy's source names it: each byte but `/` and the unreserved ones percent-encoded.
pub fn encode_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for b in key.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_round_trips() {
        let write = Write { content_type: "text/plain".into(), disposition: "inline".into(), cache_control: "public, max-age=60".into(), max_age: 60, expires: Some((1_000, 2)), born: Some(5) };
        let m = write.metadata();
        let meta = Meta::of(Some(3), Some("\"e\""), Some("text/plain"), Some("inline"), Some("public, max-age=60"), None, Some(&m));
        assert_eq!((meta.max_age, meta.expires, meta.born, meta.born()), (Some(60), Some((1_000, 2)), Some(5), 5));
        assert!(meta.expired(1_000) && !meta.expired(999));
        assert_eq!(meta.as_write(), write);
        let plain = Meta::of(Some(3), Some("\"e\""), None, None, None, Some(&DateTime::from_millis(7_000)), None);
        assert_eq!((plain.born(), plain.expires, plain.expired(u64::MAX)), (7_000, None, false));
    }

    #[test]
    fn copy_sources_are_encoded() {
        assert_eq!(encode_key("files/s1/a b/ü+x.png"), "files/s1/a%20b/%C3%BC%2Bx.png");
    }
}
