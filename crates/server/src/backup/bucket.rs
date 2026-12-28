//! Where backups are kept: a folder in a bucket of any storage that speaks S3's protocol (Amazon's,
//! Cloudflare R2, Backblaze B2, Hetzner, MinIO on another machine…). Everything there is sealed on
//! its way out and opened on its way in (`seal.rs`), a piece at a time, however large it is.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::seal::{Opener, Recovery, Sealer};

/// A part of a large object. S3 takes 10,000, so one object may have 80 GB.
const PART: usize = 8 << 20;

/// Where: everything but what's secret of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// `https://ACCOUNT.r2.cloudflarestorage.com`; Amazon's own without one.
    #[serde(default)]
    pub endpoint: Option<String>,
    pub region: String,
    pub bucket: String,
    /// What this server's backups are under there, and nobody else's.
    pub folder: String,
}

/// The access key for it.
#[derive(Clone, Serialize, Deserialize)]
pub struct Access {
    pub key_id: String,
    pub key: String,
}

#[derive(Clone)]
pub struct Bucket {
    client: Client,
    place: Place,
}

/// Why the storage didn't, in a line for people.
fn said<E: ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug + 'static>(e: SdkError<E, R>) -> String {
    match (e.code(), e.message()) {
        (Some("NoSuchBucket"), _) => "there's no bucket of that name".to_owned(),
        (Some("InvalidAccessKeyId" | "SignatureDoesNotMatch"), _) => "the storage doesn't know this access key, or its secret is another one".to_owned(),
        (Some("AccessDenied" | "Forbidden"), _) => "this access key isn't allowed to".to_owned(),
        (Some(code), message) => format!("{code}: {}", message.unwrap_or("the storage gave no reason")),
        // It wasn't reached: each cause names the one below it.
        (None, _) => {
            let (mut text, mut next) = (String::new(), std::error::Error::source(&e));
            while let Some(cause) = next {
                text = cause.to_string();
                next = cause.source();
            }
            if text.is_empty() { "the storage doesn't answer as one that speaks S3's protocol".to_owned() } else { format!("the storage can't be reached: {text}") }
        }
    }
}

impl Bucket {
    pub fn new(place: Place, access: &Access) -> Self {
        let config = aws_sdk_s3::Config::builder()
            .behavior_version_latest()
            .region(Region::new(place.region.clone()))
            .credentials_provider(Credentials::new(&access.key_id, &access.key, None, None, "forkrail-backups"))
            // Not everyone that speaks S3 has names under the bucket's, or knows the newer checksums.
            .force_path_style(place.endpoint.is_some())
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        let config = match &place.endpoint {
            Some(endpoint) => config.endpoint_url(endpoint),
            None => config,
        };
        Self { client: Client::from_conf(config.build()), place }
    }

    fn key(&self, name: &str) -> String {
        format!("{}/{name}", self.place.folder)
    }

    /// What's there under `under`, by name, with its size.
    pub async fn list(&self, under: &str) -> Result<BTreeMap<String, u64>> {
        let mut found = BTreeMap::new();
        let mut pages = self.client.list_objects_v2().bucket(&self.place.bucket).prefix(self.key(under)).into_paginator().send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| anyhow!("listing what's in {}: {}", self.place.bucket, said(e)))?;
            for object in page.contents() {
                if let Some(name) = object.key().and_then(|k| k.strip_prefix(&*self.place.folder)?.strip_prefix('/')) {
                    found.insert(name.to_owned(), object.size().unwrap_or_default().max(0) as u64);
                }
            }
        }
        Ok(found)
    }

    /// The folders that hold backups next to this one's: other servers', and this one's from before.
    pub async fn folders(&self) -> Result<Vec<String>> {
        let above = self.place.folder.rsplit_once('/').map_or(String::new(), |(above, _)| format!("{above}/"));
        let page = self.client.list_objects_v2().bucket(&self.place.bucket).prefix(&above).delimiter("/").send().await.map_err(|e| anyhow!("listing what's in {}: {}", self.place.bucket, said(e)))?;
        Ok(page.common_prefixes().iter().filter_map(|p| Some(p.prefix()?.trim_end_matches('/').to_owned())).collect())
    }

    /// Keep what `write` writes as `name`, sealed: how large it is there. Nothing is there until
    /// all of it is.
    pub async fn put(&self, name: &str, recovery: &Recovery, write: impl FnOnce(&mut dyn Write) -> Result<()> + Send + 'static) -> Result<u64> {
        let (parts, mut sealed) = mpsc::channel(1);
        let (recovery, object) = (recovery.clone(), name.to_owned());
        let work = tokio::task::spawn_blocking(move || -> Result<()> {
            let mut sealer = Sealer::new(Parts { to: parts, part: Vec::new() }, &recovery, &object)?;
            write(&mut sealer)?;
            sealer.finish()?.send()?;
            Ok(())
        });
        let sent = self.send(&self.key(name), &mut sealed, work).await;
        sent.with_context(|| format!("writing {name}"))
    }

    async fn send(&self, key: &str, sealed: &mut mpsc::Receiver<Vec<u8>>, work: tokio::task::JoinHandle<Result<()>>) -> Result<u64> {
        let bucket = &self.place.bucket;
        let first = sealed.recv().await;
        let Some(second) = sealed.recv().await else {
            // All of it, if it came to its end.
            work.await??;
            let first = first.context("nothing to write")?;
            let size = first.len() as u64;
            self.client.put_object().bucket(bucket).key(key).body(ByteStream::from(first)).send().await.map_err(|e| anyhow!("{}", said(e)))?;
            return Ok(size);
        };
        let upload = self.client.create_multipart_upload().bucket(bucket).key(key).send().await.map_err(|e| anyhow!("{}", said(e)))?;
        let id = upload.upload_id().context("the storage gave no upload's id")?;
        let all = async {
            let (mut done, mut size) = (Vec::new(), 0);
            let mut waiting = [first, Some(second)].into_iter().flatten().collect::<std::collections::VecDeque<_>>();
            loop {
                let Some(part) = (match waiting.pop_front() {
                    Some(part) => Some(part),
                    None => sealed.recv().await,
                }) else {
                    break;
                };
                let number = done.len() as i32 + 1;
                size += part.len() as u64;
                let sent = self.client.upload_part().bucket(bucket).key(key).upload_id(id).part_number(number).body(ByteStream::from(part)).send().await.map_err(|e| anyhow!("{}", said(e)))?;
                done.push(CompletedPart::builder().part_number(number).set_e_tag(sent.e_tag).build());
            }
            work.await??;
            let parts = CompletedMultipartUpload::builder().set_parts(Some(done)).build();
            self.client.complete_multipart_upload().bucket(bucket).key(key).upload_id(id).multipart_upload(parts).send().await.map_err(|e| anyhow!("{}", said(e)))?;
            Ok(size)
        };
        let done = all.await;
        if done.is_err() {
            let _ = self.client.abort_multipart_upload().bucket(bucket).key(key).upload_id(id).send().await;
        }
        done
    }

    /// Have `read` read what `name` holds.
    pub async fn get<T: Send + 'static>(&self, name: &str, recovery: &Recovery, read: impl FnOnce(&mut dyn Read) -> Result<T> + Send + 'static) -> Result<T> {
        let object = self.client.get_object().bucket(&self.place.bucket).key(self.key(name)).send().await;
        let mut body = match object {
            Ok(object) => object.body,
            Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_key()) => bail!("{name} isn't in the bucket"),
            Err(e) => bail!("reading {name}: {}", said(e)),
        };
        let (chunks, from) = mpsc::channel(4);
        let (recovery, object) = (recovery.clone(), name.to_owned());
        let work = tokio::task::spawn_blocking(move || -> Result<T> {
            let mut opener = Opener::new(Chunks { from, chunk: bytes::Bytes::new() }, &recovery, &object)?;
            let out = read(&mut opener)?;
            // To its end, where it says that it's whole.
            io::copy(&mut opener, &mut io::sink())?;
            Ok(out)
        });
        loop {
            let chunk = body.try_next().await.map_err(io::Error::other).transpose();
            let Some(chunk) = chunk else { break };
            let failed = chunk.is_err();
            // Whoever reads may have stopped: it says why.
            if chunks.send(chunk).await.is_err() || failed {
                break;
            }
        }
        drop(chunks);
        work.await?.with_context(|| format!("reading {name}"))
    }

    pub async fn delete(&self, name: &str) -> Result<()> {
        self.client.delete_object().bucket(&self.place.bucket).key(self.key(name)).send().await.map_err(|e| anyhow!("deleting {name}: {}", said(e)))?;
        Ok(())
    }
}

/// What's written to it, in parts, to whoever sends them.
struct Parts {
    to: mpsc::Sender<Vec<u8>>,
    part: Vec<u8>,
}

impl Parts {
    fn send(&mut self) -> io::Result<()> {
        let part = std::mem::take(&mut self.part);
        self.to.blocking_send(part).map_err(|_| io::Error::other("the storage took no more"))
    }
}

impl Write for Parts {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // R2 wants every part but the last to be as large as the others.
        if self.part.len() == PART && !data.is_empty() {
            self.send()?;
        }
        let taken = data.len().min(PART - self.part.len());
        self.part.extend_from_slice(&data[..taken]);
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Chunks {
    from: mpsc::Receiver<io::Result<bytes::Bytes>>,
    chunk: bytes::Bytes,
}

impl Read for Chunks {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.from.blocking_recv() {
                Some(chunk) => self.chunk = chunk?,
                None => return Ok(0),
            }
        }
        let read = into.len().min(self.chunk.len());
        into[..read].copy_from_slice(&self.chunk.split_to(read));
        Ok(read)
    }
}
