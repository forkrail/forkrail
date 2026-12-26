//! The install's CloudFront real-time log stream (`FORKRAIL_EDGE_STREAM`), for installs whose
//! distribution answers some requests itself: from its cache, with a redirect to HTTPS, or with an
//! error of its own. Those never reach a router, so no router's proxy can count them (the ones
//! that do are counted there: `spend::Ledger::edge_request`). CloudFront writes a line for every
//! request to a Kinesis stream within seconds; one router reads the stream and adds each request
//! no router saw to the ledger, for the project whose host it asked for: the request, the viewer
//! function's run and the bytes sent to the viewer, at CloudFront's prices for the viewer's zone.
//! The other routers see it with the next month to date they read (`budgets.rs`), like any other
//! router's spend. Off by default: without `FORKRAIL_EDGE_STREAM` nothing here runs.
//!
//! **One reader.** Reading a provisioned shard costs nothing, and a shard takes five reads a
//! second, so one router reads and no function sits in between. Which one is a lease in the
//! install's bucket (`LEASE_KEY`): a router takes it when nobody holds it or the holder's time
//! has run out, by a write S3 only accepts if the file is still as it was read (`If-Match`), so
//! two routers can't both take it. The holder writes it again every `RENEW_EVERY` with where each
//! shard has been read up to, and stops reading the moment a write is refused. A router that
//! takes over starts after the last position written, so at most `RENEW_EVERY` of lines are
//! counted twice, and none are lost: the stream keeps a day of them. The lease's own reads and
//! writes (a write every `RENEW_EVERY`, about $1.30 a month) are counted as the install's.
//!
//! **What a line holds.** The fields the real-time log configuration must have, `FIELDS`
//! (`deploy/aws/edge-stream.sh config` sets exactly these). CloudFront writes them tab-separated,
//! always in its own documented order whatever order they were chosen in, `-` for none. A line
//! with another number of fields is a configuration that's changed: it's counted as a request
//! of the install's at the dearest price, and said in the log.
//!
//! **What's charged**, by how CloudFront answered (`x-edge-response-result-type`):
//! - `Miss`, or an error after the routers were reached: a router served it and counted it.
//!   Nothing more.
//! - `RefreshHit`: a router answered "not changed" and counted that; CloudFront then sent the
//!   whole page from its cache. The bytes sent are added.
//! - Anything else (`Hit`, `Redirect`, `LimitExceeded`, `CapacityExceeded`, an error of
//!   CloudFront's own or the viewer's): the request, the function's run and the bytes sent.
//! - Every line: CloudFront's charge for writing it and Kinesis's for taking it
//!   (`Meter::EdgeLogLines`), the install's.
//!
//! A host no project has is the install's (project `""`). With a sampling rate under 100
//! (`FORKRAIL_EDGE_STREAM_SAMPLE`), each line stands for 100/rate requests.
//!
//! **What it can't promise.** CloudFront delivers these lines "on a best-effort basis" and says a
//! line can, rarely, never arrive. So the guard holds the ledger's CloudFront counts against
//! CloudFront's own totals in CloudWatch every few minutes and adds what's missing to the
//! install's spend (crates/guard).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_sdk_kinesis::types::ShardIteratorType;
use forkrail_common::prices::{Meter, Zone};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::registry::Registry;
use crate::spend::{Ledger, Owner};

/// The real-time log configuration's fields, in the order CloudFront writes them: its documented
/// list's numbers 1, 5, 6, 8, 9, 11, 12, 22, 26, 33, 34 and 42 (December 2026). `cs-host` is the
/// `Host` the viewer sent in these logs (in the standard logs that's `x-host-header`).
pub const FIELDS: [&str; 12] = [
    "timestamp",
    "sc-status",
    "sc-bytes",
    "cs-protocol",
    "cs-host",
    "cs-bytes",
    "x-edge-location",
    "x-edge-response-result-type",
    "x-edge-result-type",
    "x-edge-detailed-result-type",
    "c-country",
    "origin-fbl",
];

/// The deployment the spend ledger counts a project's requests and bytes under when CloudFront
/// answered them alone, from its copy or with a redirect or an error: what the routers' request
/// logs never see. No deployment has this id (theirs are hex).
pub const EDGE_ANSWERED: &str = "edge";

/// The same with `time-to-first-byte` (the list's number 4), which `edge-stream.sh config` adds
/// since 2026-12-22 for the dashboard's CDN tab. Lines of either configuration are read, so the
/// routers that read them can be released before the configuration changes.
pub const FIELDS_TTFB: [&str; 13] = [
    "timestamp",
    "time-to-first-byte",
    "sc-status",
    "sc-bytes",
    "cs-protocol",
    "cs-host",
    "cs-bytes",
    "x-edge-location",
    "x-edge-response-result-type",
    "x-edge-result-type",
    "x-edge-detailed-result-type",
    "c-country",
    "origin-fbl",
];

/// Where the lease is kept in the install's bucket: beside the ledgers the routers publish, which
/// their role may already write.
pub const LEASE_KEY: &str = "state/spend/edge-stream.json";
/// How long a lease lasts without being written again, and how often its holder writes it.
const LEASE_S: u64 = 30;
const RENEW_EVERY: Duration = Duration::from_secs(10);
/// How often a router without the lease looks at it.
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// How often the stream's shards are listed again (a stream that's been resized has new ones).
const SHARDS_EVERY: Duration = Duration::from_secs(60);
/// Between reads of a shard: a second when it's up to date, a quarter while it's behind (a shard
/// takes five reads a second).
const IDLE: Duration = Duration::from_secs(1);
const BEHIND: Duration = Duration::from_millis(250);
/// The most records one read asks for (Kinesis's own most).
const RECORDS: i32 = 10_000;

/// How CloudFront answered a request, as far as the ledger cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// A router served it (and counted it).
    Router,
    /// A router said "not changed" and CloudFront sent its copy.
    Refreshed,
    /// CloudFront answered alone: from its cache, a redirect, an error of its own.
    Edge,
}

/// One request, from its log line.
#[derive(Debug, Clone, PartialEq)]
pub struct Line<'a> {
    /// The `Host` the viewer asked for, as sent.
    pub host: &'a str,
    /// Bytes sent to the viewer, headers included.
    pub sent: u64,
    /// The viewer's country (ISO 3166-1 alpha-2), if CloudFront knew it.
    pub country: Option<&'a str>,
    pub answer: Answer,
    /// When CloudFront had it (Unix seconds, to the millisecond), and the status it answered.
    pub time: f64,
    pub status: u16,
    /// The edge location that answered (`IAD89-P1`: the airport code first), and how
    /// (`x-edge-response-result-type`: `Hit`, `Miss`, `RefreshHit`, `Redirect`, `Error`, ...).
    pub location: &'a str,
    pub result: &'a str,
    /// From the request to the answer's first byte at the edge, in ms; only from a configuration
    /// with `FIELDS_TTFB`.
    pub ttfb_ms: Option<f64>,
}

/// A log line's request; None for a line that doesn't have exactly `FIELDS` or `FIELDS_TTFB`.
pub fn parse(line: &str) -> Option<Line<'_>> {
    let mut fields = [""; FIELDS_TTFB.len()];
    let mut n = 0;
    for field in line.trim_end_matches(['\n', '\r']).split('\t') {
        if n == fields.len() {
            return None;
        }
        fields[n] = field;
        n += 1;
    }
    let names: &[&str] = match n {
        n if n == FIELDS.len() => &FIELDS,
        n if n == FIELDS_TTFB.len() => &FIELDS_TTFB,
        _ => return None,
    };
    let field = |name: &str| -> &str { names.iter().position(|f| *f == name).map_or("-", |i| fields[i]) };
    let (status, sent, host, location, response, detailed, country) =
        (field("sc-status"), field("sc-bytes"), field("cs-host"), field("x-edge-location"), field("x-edge-response-result-type"), field("x-edge-detailed-result-type"), field("c-country"));
    // A status that isn't one, or a size that isn't a number, is some other file's line.
    let sent = if sent == "-" { 0 } else { sent.parse().ok()? };
    let status = if status == "-" { 0 } else { status.parse().ok()? };
    let country = (country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic())).then_some(country);
    let time = field("timestamp").parse::<f64>().ok().filter(|t| t.is_finite()).unwrap_or(0.0);
    let ttfb_ms = field("time-to-first-byte").parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0).map(|s| s * 1000.0);
    Some(Line { host, sent, country, answer: answer(response, detailed, field("origin-fbl")), time, status, location, result: response, ttfb_ms })
}

/// Whether a router saw the request. `origin_fbl` is how long the origin took to begin its
/// answer, so a number there is a request a router answered.
fn answer(response: &str, detailed: &str, origin_fbl: &str) -> Answer {
    match response {
        "RefreshHit" => Answer::Refreshed,
        "Miss" => Answer::Router,
        _ if origin_fbl.parse::<f64>().is_ok() => Answer::Router,
        // An error CloudFront names as the origin's, after it had the request.
        "Error" if ORIGIN_SAW.contains(&detailed) => Answer::Router,
        _ => Answer::Edge,
    }
}

/// `x-edge-detailed-result-type`'s errors of a request the origin had received. Not
/// `OriginConnectError` or `OriginDnsError`: those never reached a router.
const ORIGIN_SAW: [&str; 10] = [
    "AbortedOrigin",
    "OriginCommError",
    "OriginContentRangeLengthError",
    "OriginError",
    "OriginHeaderTooBigError",
    "OriginInvalidResponseError",
    "OriginReadError",
    "OriginWriteError",
    "OriginZeroSizeObjectError",
    "SlowReaderOriginError",
];

/// A viewer's `Host` as the routing table has hosts: lower case, no port, no last dot.
pub(crate) fn host_of(sent: &str) -> String {
    let host = sent.rsplit_once(':').filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())).map_or(sent, |(h, _)| h);
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// What each line stands for when only `percent` of requests are logged: 100/`percent` requests,
/// the remainder carried to the next line, so the total is right however it divides.
#[derive(Debug)]
pub struct Scale {
    percent: u64,
    carried: u64,
}

impl Scale {
    pub fn new(percent: u32) -> Self {
        Scale { percent: u64::from(percent.clamp(1, 100)), carried: 0 }
    }

    fn requests(&mut self) -> u64 {
        let n = 100 + self.carried;
        self.carried = n % self.percent;
        n / self.percent
    }

    fn bytes(&self, bytes: u64) -> u64 {
        bytes.saturating_mul(100) / self.percent
    }
}

/// What a batch of lines came to, for the log and the lease.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    pub lines: u64,
    /// Lines of requests no router saw: charged here.
    pub edge: u64,
    /// Lines that weren't `FIELDS`.
    pub bad: u64,
}

/// Add what `text`'s lines cost to `ledger`: `project_of` a host is its project, if one has it.
pub fn charge(ledger: &Ledger, project_of: &dyn Fn(&str) -> Option<String>, text: &str, scale: &mut Scale, tally: &mut Tally) {
    let region = ledger.region().to_owned();
    let install = Owner::new("", "", &region);
    for raw in text.split('\n').filter(|l| !l.trim().is_empty()) {
        tally.lines += 1;
        ledger.add(&install, Meter::EdgeLogLines, None, 1);
        let Some(line) = parse(raw) else {
            // Not a line this reads: still a request CloudFront billed, at the dearest price.
            tally.bad += 1;
            let requests = scale.requests();
            ledger.add(&install, Meter::EdgeRequests, None, requests);
            ledger.add(&install, Meter::EdgeFunctions, None, requests);
            continue;
        };
        if line.answer == Answer::Router {
            continue;
        }
        // Under a deployment of its own name, so the dashboard's CDN page counts what no router's
        // request log has, apart from the CloudFront requests a router served.
        let owner = project_of(&host_of(line.host)).map_or_else(|| install.clone(), |project| Owner::new(&project, EDGE_ANSWERED, &region));
        let zone = line.country.and_then(Zone::of_country);
        ledger.add(&owner, Meter::EdgeBytes, zone, scale.bytes(line.sent));
        if line.answer == Answer::Edge {
            tally.edge += 1;
            let requests = scale.requests();
            ledger.add(&owner, Meter::EdgeRequests, zone, requests);
            ledger.add(&owner, Meter::EdgeFunctions, None, requests);
        }
    }
}

/// Every request a line stands for, as a row of `forkrail.edge_requests` (`JSONEachRow`), for
/// the dashboard's CDN tab: where each was answered and how, with the edge's time to first byte.
/// One row a line, `requests` the lines it stands for (sampling: [`Scale`]). A host no project
/// has is left out.
pub fn rows(project_of: &dyn Fn(&str) -> Option<String>, text: &str, scale: &mut Scale, out: &mut Vec<u8>) {
    use std::io::Write as _;
    for raw in text.split('\n').filter(|l| !l.trim().is_empty()) {
        let Some(line) = parse(raw) else { continue };
        let Some(project) = project_of(&host_of(line.host)) else { continue };
        let requests = scale.requests();
        let country = line.country.unwrap_or("");
        let ttfb = line.ttfb_ms.map_or_else(|| "null".to_owned(), |ms| format!("{ms:.1}"));
        let _ = write!(out, "{{\"time\":{:.3},\"project\":", line.time);
        let _ = serde_json::to_writer(&mut *out, &project);
        let _ = write!(out, ",\"location\":");
        let _ = serde_json::to_writer(&mut *out, line.location);
        let _ = write!(out, ",\"result\":");
        let _ = serde_json::to_writer(&mut *out, line.result);
        let _ = write!(out, ",\"status\":{},\"ttfb_ms\":{ttfb},\"bytes\":{},\"country\":", line.status, line.sent);
        let _ = serde_json::to_writer(&mut *out, country);
        let _ = writeln!(out, ",\"requests\":{requests}}}");
    }
}

/// Who reads the stream, until when, and how far (`LEASE_KEY`). The dashboard and the guard read
/// it too: `at` and `behind_ms` say whether the count is current.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// The reader: its region and an id made when it started.
    pub holder: String,
    /// When its time runs out unless it writes again (unix seconds).
    pub until: u64,
    /// When it last wrote (unix seconds).
    #[serde(default)]
    pub at: u64,
    /// Each shard's last record read (its sequence number).
    #[serde(default)]
    pub shards: BTreeMap<String, String>,
    /// How far behind the stream's newest record the last read was.
    #[serde(default)]
    pub behind_ms: i64,
    /// Lines read since this holder took it: in all, of requests no router saw, and unreadable.
    #[serde(default)]
    pub lines: u64,
    #[serde(default)]
    pub edge: u64,
    #[serde(default)]
    pub bad: u64,
}

impl Lease {
    /// Whether `me` may take it at `now`: nobody has, it's `me`'s already, or its time is up.
    pub fn open_to(&self, me: &str, now: u64) -> bool {
        self.holder.is_empty() || self.holder == me || self.until <= now
    }

    /// As `me` holds it from `now`: the positions kept, the counts begun again for a new holder.
    pub fn held_by(&self, me: &str, now: u64) -> Lease {
        let mine = self.holder == me;
        Lease {
            holder: me.to_owned(),
            until: now + LEASE_S,
            at: now,
            shards: self.shards.clone(),
            behind_ms: self.behind_ms,
            lines: if mine { self.lines } else { 0 },
            edge: if mine { self.edge } else { 0 },
            bad: if mine { self.bad } else { 0 },
        }
    }
}

/// The stream to read, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Its name, or its ARN.
    pub stream: String,
    /// Its region, where that isn't the routing table's.
    pub region: Option<String>,
    /// The log configuration's sampling rate, 1 to 100.
    pub sample: u32,
}

impl Config {
    /// `FORKRAIL_EDGE_STREAM` (none: off), `FORKRAIL_EDGE_STREAM_REGION`, `FORKRAIL_EDGE_STREAM_SAMPLE`.
    pub fn from_env() -> Result<Option<Self>, String> {
        let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let Some(stream) = var("FORKRAIL_EDGE_STREAM") else { return Ok(None) };
        let sample = match var("FORKRAIL_EDGE_STREAM_SAMPLE") {
            None => 100,
            Some(v) => v.parse::<u32>().ok().filter(|p| (1..=100).contains(p)).ok_or("FORKRAIL_EDGE_STREAM_SAMPLE: a whole number from 1 to 100")?,
        };
        // An ARN names its region: arn:aws:kinesis:<region>:<account>:stream/<name>.
        let region = var("FORKRAIL_EDGE_STREAM_REGION").or_else(|| stream.strip_prefix("arn:").and_then(|a| a.split(':').nth(2)).filter(|r| !r.is_empty()).map(str::to_owned));
        Ok(Some(Config { stream, region, sample }))
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The lease's file and what S3 calls this copy of it (its ETag), if there's one.
async fn read_lease(s3: &aws_sdk_s3::Client, bucket: &str) -> Result<Option<(Lease, String)>, String> {
    crate::spend::ledger().s3(Meter::S3Get);
    match s3.get_object().bucket(bucket).key(LEASE_KEY).send().await {
        Ok(out) => {
            let etag = out.e_tag().unwrap_or_default().to_owned();
            let bytes = out.body.collect().await.map_err(|e| format!("reading the lease: {e}"))?.into_bytes();
            // A file that isn't a lease is as good as none, replaced by the same guarded write.
            Ok(Some((serde_json::from_slice(&bytes).unwrap_or_default(), etag)))
        }
        Err(e) if e.as_service_error().is_some_and(|s| s.is_no_such_key()) => Ok(None),
        Err(e) => Err(format!("reading the lease: {}", aws_sdk_s3::error::DisplayErrorContext(&e))),
    }
}

/// Write `lease` if the file is still the copy `etag` names (None: if there's no file). The new
/// copy's name, or None when S3 refused because another router wrote first.
async fn write_lease(s3: &aws_sdk_s3::Client, bucket: &str, lease: &Lease, etag: Option<&str>) -> Result<Option<String>, String> {
    let body = serde_json::to_vec(lease).map_err(|e| e.to_string())?;
    // S3 charges for a write it refuses too.
    crate::spend::ledger().s3(Meter::S3Put);
    let put = s3.put_object().bucket(bucket).key(LEASE_KEY).content_type("application/json").body(body.into());
    let put = match etag {
        Some(etag) => put.if_match(etag),
        None => put.if_none_match("*"),
    };
    match put.send().await {
        Ok(out) => Ok(Some(out.e_tag().unwrap_or_default().to_owned())),
        // 412: the file changed (or exists); 409: another write was in flight.
        Err(e) if e.raw_response().is_some_and(|r| matches!(r.status().as_u16(), 409 | 412)) => Ok(None),
        Err(e) => Err(format!("writing the lease: {}", aws_sdk_s3::error::DisplayErrorContext(&e))),
    }
}

/// Take the lease for `me` if it's open: it as held, and its copy's name.
async fn take(s3: &aws_sdk_s3::Client, bucket: &str, me: &str) -> Result<Option<(Lease, String)>, String> {
    let now = unix_now();
    let (lease, etag) = match read_lease(s3, bucket).await? {
        Some((lease, etag)) => {
            if !lease.open_to(me, now) {
                return Ok(None);
            }
            (lease.held_by(me, now), Some(etag))
        }
        None => (Lease::default().held_by(me, now), None),
    };
    Ok(write_lease(s3, bucket, &lease, etag.as_deref()).await?.map(|etag| (lease, etag)))
}

struct Reader {
    kinesis: aws_sdk_kinesis::Client,
    stream: String,
}

impl Reader {
    fn named<B>(&self, name: impl FnOnce(String) -> B, arn: impl FnOnce(String) -> B) -> B {
        if self.stream.starts_with("arn:") { arn(self.stream.clone()) } else { name(self.stream.clone()) }
    }

    /// The stream's shards, by id.
    async fn shards(&self) -> Result<Vec<String>, String> {
        let mut ids = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let call = self.kinesis.list_shards();
            // A next page is asked for by its token alone.
            let call = match &token {
                Some(t) => call.next_token(t),
                None => self.named(|n| call.clone().stream_name(n), |a| call.clone().stream_arn(a)),
            };
            let page = call.send().await.map_err(|e| format!("listing the shards: {}", aws_sdk_kinesis::error::DisplayErrorContext(&e)))?;
            ids.extend(page.shards().iter().map(|s| s.shard_id().to_owned()));
            token = page.next_token().map(str::to_owned);
            if token.is_none() {
                return Ok(ids);
            }
        }
    }

    /// Where to read `shard` from: after `seq`, the last record read, or its oldest record.
    async fn iterator(&self, shard: &str, seq: Option<&str>) -> Result<String, String> {
        let call = self.kinesis.get_shard_iterator().shard_id(shard);
        let call = self.named(|n| call.clone().stream_name(n), |a| call.clone().stream_arn(a));
        let call = match seq {
            Some(seq) => call.shard_iterator_type(ShardIteratorType::AfterSequenceNumber).starting_sequence_number(seq),
            None => call.shard_iterator_type(ShardIteratorType::TrimHorizon),
        };
        let out = call.send().await.map_err(|e| format!("{shard}'s place: {}", aws_sdk_kinesis::error::DisplayErrorContext(&e)))?;
        out.shard_iterator().map(str::to_owned).ok_or_else(|| format!("{shard}: no place to read from"))
    }
}

/// Read the stream for as long as the lease is this router's: forever, unless the stream is off.
pub async fn run(config: Config, registry: Arc<Registry>, s3: aws_sdk_s3::Client, bucket: String, kinesis: aws_sdk_kinesis::Client) {
    let me = format!("{}/{}", registry.here(), forkrail_common::random_hex(6));
    let reader = Reader { kinesis, stream: config.stream.clone() };
    let ledger = crate::spend::ledger().clone();
    info!(stream = %config.stream, sample = config.sample, reader = %me, "edge stream: on");
    loop {
        match take(&s3, &bucket, &me).await {
            Ok(Some((lease, etag))) => {
                info!(reader = %me, shards = lease.shards.len(), "edge stream: this router reads it");
                let why = hold(&config, &reader, &registry, &ledger, &s3, &bucket, lease, etag).await;
                warn!(reader = %me, why = %why, "edge stream: this router stopped reading it");
            }
            Ok(None) => {}
            Err(e) => warn!(error = %e, "edge stream: the lease can't be taken"),
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

/// Read every shard while the lease can be written: why it stopped.
#[allow(clippy::too_many_arguments)]
async fn hold(config: &Config, reader: &Reader, registry: &Arc<Registry>, ledger: &Arc<Ledger>, s3: &aws_sdk_s3::Client, bucket: &str, mut lease: Lease, mut etag: String) -> String {
    let project_of = |host: &str| registry.project_of(host).map(|(project, _)| project);
    let mut scale = Scale::new(config.sample);
    let mut row_scale = Scale::new(config.sample);
    // Each open shard's place; a shard read to its end (the stream was resized) isn't read again.
    let mut places: BTreeMap<String, String> = BTreeMap::new();
    let mut ended: BTreeSet<String> = BTreeSet::new();
    let mut listed: Option<Instant> = None;
    let mut written = Instant::now();
    let mut said_bad = 0u64;
    loop {
        if listed.is_none_or(|t| t.elapsed() >= SHARDS_EVERY) {
            match reader.shards().await {
                Ok(ids) => {
                    for id in ids {
                        if places.contains_key(&id) || ended.contains(&id) {
                            continue;
                        }
                        match reader.iterator(&id, lease.shards.get(&id).map(String::as_str)).await {
                            Ok(place) => {
                                places.insert(id, place);
                            }
                            Err(e) => warn!(error = %e, "edge stream"),
                        }
                    }
                    listed = Some(Instant::now());
                }
                Err(e) => warn!(error = %e, "edge stream"),
            }
        }
        let mut behind = false;
        let mut tally = Tally::default();
        for (shard, place) in places.clone() {
            match reader.kinesis.get_records().shard_iterator(&place).limit(RECORDS).send().await {
                Ok(out) => {
                    for record in out.records() {
                        let text = String::from_utf8_lossy(record.data().as_ref());
                        charge(ledger, &project_of, &text, &mut scale, &mut tally);
                        if let Some(sink) = crate::sink::get() {
                            let mut out = Vec::with_capacity(text.len());
                            rows(&project_of, &text, &mut row_scale, &mut out);
                            sink.edge_rows(&out);
                        }
                        lease.shards.insert(shard.clone(), record.sequence_number().to_owned());
                    }
                    lease.behind_ms = out.millis_behind_latest().unwrap_or(0);
                    behind |= !out.records().is_empty() && lease.behind_ms > 0;
                    match out.next_shard_iterator() {
                        Some(next) => {
                            places.insert(shard, next.to_owned());
                        }
                        None => {
                            places.remove(&shard);
                            ended.insert(shard);
                        }
                    }
                }
                Err(e) => {
                    let service = e.as_service_error();
                    if service.is_some_and(|s| s.is_expired_iterator_exception()) {
                        // A place lasts five minutes: a new one after the last record read.
                        match reader.iterator(&shard, lease.shards.get(&shard).map(String::as_str)).await {
                            Ok(place) => {
                                places.insert(shard, place);
                            }
                            Err(e) => warn!(error = %e, "edge stream"),
                        }
                    } else if !service.is_some_and(|s| s.is_provisioned_throughput_exceeded_exception()) {
                        warn!(shard = %shard, error = %aws_sdk_kinesis::error::DisplayErrorContext(&e), "edge stream: a read failed");
                    }
                }
            }
        }
        lease.lines += tally.lines;
        lease.edge += tally.edge;
        lease.bad += tally.bad;
        if lease.bad > said_bad && (said_bad == 0 || lease.bad >= said_bad * 10) {
            said_bad = lease.bad;
            warn!(lines = lease.bad, "edge stream: lines without the {} or {} fields this reads; each is counted as a request of the install's at the dearest price. Set the log configuration's fields again (deploy/aws/edge-stream.sh config)", FIELDS.len(), FIELDS_TTFB.len());
        }
        if written.elapsed() >= RENEW_EVERY {
            let now = unix_now();
            let next = Lease { until: now + LEASE_S, at: now, ..lease.clone() };
            match write_lease(s3, bucket, &next, Some(&etag)).await {
                Ok(Some(new)) => {
                    (lease, etag) = (next, new);
                    written = Instant::now();
                }
                Ok(None) => return "another router took the lease".into(),
                // Not written, and maybe not ours any more once its time is up.
                Err(e) if now >= lease.until => return e,
                Err(e) => warn!(error = %e, "edge stream"),
            }
        }
        tokio::time::sleep(if behind { BEHIND } else { IDLE }).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forkrail_common::prices;

    fn line(host: &str, sent: u64, response: &str, detailed: &str, country: &str, origin_fbl: &str) -> String {
        format!("1796980000.123\t200\t{sent}\thttps\t{host}\t412\tFRA56-P4\t{response}\t{response}\t{detailed}\t{country}\t{origin_fbl}\n")
    }

    fn projects(host: &str) -> Option<String> {
        match host {
            "a.example.com" => Some("a".into()),
            "b.example.com" => Some("b".into()),
            _ => None,
        }
    }

    fn quantity(rows: &[crate::spend::Row], project: &str, meter: Meter) -> u64 {
        rows.iter().filter(|r| &*r.project == project && r.meter == meter).map(|r| r.quantity).sum()
    }

    #[test]
    fn a_line_is_read_by_its_fields() {
        let text = line("A.Example.com", 5120, "Hit", "Hit", "DE", "-");
        let read = Line { host: "A.Example.com", sent: 5120, country: Some("DE"), answer: Answer::Edge, time: 1796980000.123, status: 200, location: "FRA56-P4", result: "Hit", ttfb_ms: None };
        assert_eq!(parse(&text), Some(read.clone()));
        // With the edge's time to first byte (seconds) after the time: the same, and that in ms.
        let timed = text.replacen("\t200\t", "\t0.004\t200\t", 1);
        assert_eq!(parse(&timed), Some(Line { ttfb_ms: Some(4.0), ..read.clone() }));
        assert_eq!(parse(&text.replacen("\t200\t", "\t-\t200\t", 1)), Some(read));
        // No country, no size: still a request.
        let text = line("a.example.com", 0, "Redirect", "Redirect", "-", "-").replace("\t0\thttps", "\t-\thttps");
        let parsed = parse(&text).unwrap();
        assert_eq!((parsed.host, parsed.sent, parsed.country, parsed.answer, parsed.result), ("a.example.com", 0, None, Answer::Edge, "Redirect"));
        // A field more than either configuration's, or fewer, is another configuration's line.
        assert_eq!(parse(&format!("{}\textra\tmore", text.trim_end())), None);
        assert_eq!(parse("1796980000.123\t200\t512"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse(&text.replace("\t-\thttps", "\tmany\thttps")), None);
    }

    #[test]
    fn a_router_saw_a_miss_and_not_a_hit() {
        assert_eq!(answer("Miss", "Miss", "0.012"), Answer::Router);
        assert_eq!(answer("Miss", "Miss", "-"), Answer::Router);
        assert_eq!(answer("RefreshHit", "RefreshHit", "0.004"), Answer::Refreshed);
        for edge in ["Hit", "Redirect", "LimitExceeded", "CapacityExceeded", "LambdaExecutionError", "-", "SomethingNew"] {
            assert_eq!(answer(edge, edge, "-"), Answer::Edge, "{edge}");
        }
        // An error after the router answered, or one CloudFront names as the origin's.
        assert_eq!(answer("Error", "Error", "0.250"), Answer::Router);
        assert_eq!(answer("Error", "OriginCommError", "-"), Answer::Router);
        // An error before any router was reached, or of the viewer's or CloudFront's own.
        for detailed in ["OriginConnectError", "OriginDnsError", "ClientGeoBlocked", "InvalidRequest", "InternalError", "Error"] {
            assert_eq!(answer("Error", detailed, "-"), Answer::Edge, "{detailed}");
        }
    }

    #[test]
    fn a_host_is_matched_as_the_table_has_it() {
        assert_eq!(host_of("A.Example.com:443"), "a.example.com");
        assert_eq!(host_of("a.example.com."), "a.example.com");
        assert_eq!(host_of("[2001:db8::1]"), "[2001:db8::1]");
    }

    #[test]
    fn a_request_the_edge_answered_is_its_projects() {
        let ledger = Ledger::new("us-east-1".into());
        let (mut scale, mut tally) = (Scale::new(100), Tally::default());
        let text = [
            line("a.example.com", 30_000, "Hit", "Hit", "IN", "-"),
            line("a.example.com:443", 700, "Redirect", "Redirect", "IN", "-"),
            // A router served this one and counted it: only the line's own cost.
            line("a.example.com", 90_000, "Miss", "Miss", "IN", "0.120"),
            // The router said "not changed"; CloudFront sent its copy.
            line("b.example.com", 40_000, "RefreshHit", "RefreshHit", "US", "0.003"),
            // Nobody's host: the install's.
            line("unknown.example.net", 900, "Error", "InvalidRequest", "-", "-"),
        ]
        .concat();
        charge(&ledger, &projects, &text, &mut scale, &mut tally);
        assert_eq!(tally, Tally { lines: 5, edge: 3, bad: 0 });
        let rows = ledger.flush();
        assert_eq!((quantity(&rows, "a", Meter::EdgeRequests), quantity(&rows, "a", Meter::EdgeFunctions), quantity(&rows, "a", Meter::EdgeBytes)), (2, 2, 30_700));
        assert_eq!((quantity(&rows, "b", Meter::EdgeRequests), quantity(&rows, "b", Meter::EdgeFunctions), quantity(&rows, "b", Meter::EdgeBytes)), (0, 0, 40_000));
        assert_eq!((quantity(&rows, "", Meter::EdgeRequests), quantity(&rows, "", Meter::EdgeBytes), quantity(&rows, "", Meter::EdgeLogLines)), (1, 900, 5));
        // A project's rows are under the deployment the CDN page counts the edge's own answers by.
        assert!(rows.iter().filter(|r| !r.project.is_empty()).all(|r| &*r.deployment == EDGE_ANSWERED));
        // Priced by the viewer's zone, and the unknown viewer's at the dearest.
        let a = rows.iter().find(|r| &*r.project == "a" && r.meter == Meter::EdgeBytes).unwrap();
        assert_eq!(a.cost, prices::cost(Meter::EdgeBytes, "us-east-1", Some(Zone::IN), 30_000) + prices::cost(Meter::EdgeBytes, "us-east-1", Some(Zone::IN), 700));
        let install = rows.iter().find(|r| r.project.is_empty() && r.meter == Meter::EdgeRequests).unwrap();
        assert_eq!(install.cost, prices::cost(Meter::EdgeRequests, "us-east-1", None, 1));
        // Nothing as origin bytes or the routers' own traffic: no router carried these.
        assert_eq!(quantity(&rows, "a", Meter::EdgeOriginBytes) + quantity(&rows, "a", Meter::EgressBytes), 0);
    }

    #[test]
    fn each_line_of_a_project_is_a_row() {
        let text = [
            line("a.example.com", 30_000, "Hit", "Hit", "IN", "-").replacen("\t200\t", "\t0.002\t200\t", 1),
            line("b.example.com:443", 90_000, "Miss", "Miss", "-", "0.120"),
            line("unknown.example.net", 900, "Error", "InvalidRequest", "-", "-"),
            "not a line\n".to_owned(),
        ]
        .concat();
        let mut out = Vec::new();
        rows(&projects, &text, &mut Scale::new(100), &mut out);
        let got: Vec<serde_json::Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(
            got,
            vec![
                serde_json::json!({"time": 1796980000.123, "project": "a", "location": "FRA56-P4", "result": "Hit", "status": 200, "ttfb_ms": 2.0, "bytes": 30000, "country": "IN", "requests": 1}),
                serde_json::json!({"time": 1796980000.123, "project": "b", "location": "FRA56-P4", "result": "Miss", "status": 200, "ttfb_ms": null, "bytes": 90000, "country": "", "requests": 1}),
            ]
        );
        // Sampled: each row stands for its share.
        let mut out = Vec::new();
        rows(&projects, &line("a.example.com", 1, "Hit", "Hit", "US", "-"), &mut Scale::new(25), &mut out);
        assert!(String::from_utf8(out).unwrap().contains("\"requests\":4}"));
    }

    #[test]
    fn a_line_that_cant_be_read_is_still_a_request() {
        let ledger = Ledger::new("us-east-1".into());
        let (mut scale, mut tally) = (Scale::new(100), Tally::default());
        charge(&ledger, &projects, "one\ttwo\tthree\n\n", &mut scale, &mut tally);
        assert_eq!(tally, Tally { lines: 1, edge: 0, bad: 1 });
        let rows = ledger.flush();
        assert_eq!((quantity(&rows, "", Meter::EdgeRequests), quantity(&rows, "", Meter::EdgeFunctions), quantity(&rows, "", Meter::EdgeLogLines)), (1, 1, 1));
    }

    #[test]
    fn a_sampled_line_stands_for_its_share() {
        // One in four: each line is four requests. One in three: 100 lines are 3,333 or 3,334.
        let mut quarter = Scale::new(25);
        assert_eq!((quarter.requests(), quarter.requests(), quarter.bytes(1_000)), (4, 4, 4_000));
        let mut third = Scale::new(33);
        let total: u64 = (0..33).map(|_| third.requests()).sum();
        assert_eq!(total, 100);
        // Out of range is the nearest that makes sense.
        assert_eq!(Scale::new(0).requests(), 100);
        assert_eq!(Scale::new(250).requests(), 1);

        let ledger = Ledger::new("us-east-1".into());
        let (mut scale, mut tally) = (Scale::new(10), Tally::default());
        charge(&ledger, &projects, &line("a.example.com", 2_000, "Hit", "Hit", "US", "-"), &mut scale, &mut tally);
        let rows = ledger.flush();
        assert_eq!((quantity(&rows, "a", Meter::EdgeRequests), quantity(&rows, "a", Meter::EdgeBytes)), (10, 20_000));
        // The line's own cost is one line's: only one was written.
        assert_eq!(quantity(&rows, "", Meter::EdgeLogLines), 1);
    }

    #[test]
    fn the_lease_is_one_routers_at_a_time() {
        let none = Lease::default();
        assert!(none.open_to("use1/a", 100));
        let held = none.held_by("use1/a", 100);
        assert_eq!((held.holder.as_str(), held.until, held.at), ("use1/a", 100 + LEASE_S, 100));
        // Another router waits out its time; the holder itself may write it again.
        assert!(!held.open_to("usw1/b", 100 + LEASE_S - 1));
        assert!(held.open_to("usw1/b", 100 + LEASE_S));
        assert!(held.open_to("use1/a", 101));

        // Taken over: the positions stay, the counts begin again.
        let read = Lease { shards: BTreeMap::from([("shardId-000000000000".to_owned(), "4962".to_owned())]), lines: 500, edge: 20, bad: 1, behind_ms: 40, ..held.clone() };
        let taken = read.held_by("usw1/b", 200);
        assert_eq!((taken.shards.clone(), taken.lines, taken.edge, taken.bad), (read.shards.clone(), 0, 0, 0));
        let renewed = read.held_by("use1/a", 200);
        assert_eq!((renewed.lines, renewed.edge, renewed.bad, renewed.until), (500, 20, 1, 200 + LEASE_S));
        // What's written is what's read back, and an older file without the counts still reads.
        assert_eq!(serde_json::from_str::<Lease>(&serde_json::to_string(&read).unwrap()).unwrap(), read);
        let old: Lease = serde_json::from_str(r#"{"holder":"use1/a","until":130}"#).unwrap();
        assert_eq!((old.holder.as_str(), old.until, old.lines), ("use1/a", 130, 0));
    }

    #[test]
    fn the_stream_is_named_in_the_environment() {
        // One test for the three variables: tests run side by side and share the environment.
        let set = |k: &str, v: Option<&str>| unsafe {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        };
        set("FORKRAIL_EDGE_STREAM", None);
        set("FORKRAIL_EDGE_STREAM_REGION", None);
        set("FORKRAIL_EDGE_STREAM_SAMPLE", None);
        assert_eq!(Config::from_env(), Ok(None));
        set("FORKRAIL_EDGE_STREAM", Some("forkrail-edge"));
        assert_eq!(Config::from_env(), Ok(Some(Config { stream: "forkrail-edge".into(), region: None, sample: 100 })));
        set("FORKRAIL_EDGE_STREAM", Some("arn:aws:kinesis:us-east-1:123456789012:stream/forkrail-edge"));
        set("FORKRAIL_EDGE_STREAM_SAMPLE", Some("25"));
        assert_eq!(Config::from_env().unwrap().map(|c| (c.region, c.sample)), Some((Some("us-east-1".into()), 25)));
        set("FORKRAIL_EDGE_STREAM_REGION", Some("us-west-1"));
        assert_eq!(Config::from_env().unwrap().and_then(|c| c.region), Some("us-west-1".into()));
        set("FORKRAIL_EDGE_STREAM_SAMPLE", Some("0"));
        assert!(Config::from_env().is_err());
        set("FORKRAIL_EDGE_STREAM", None);
        set("FORKRAIL_EDGE_STREAM_REGION", None);
        set("FORKRAIL_EDGE_STREAM_SAMPLE", None);
    }
}
