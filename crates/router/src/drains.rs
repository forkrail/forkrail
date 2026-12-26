//! Drains (Project Settings → Drains, `forkrail drains`), as Vercel's.
//!
//! A drain sends a project's data to an HTTPS endpoint of its owners', within seconds. As on
//! Vercel, each drain is of one type:
//! - **Logs** (`log`): each request the routers answer (its access line), each line its functions
//!   print, and each line of its builds, in Vercel's log drain shape
//!   (vercel.com/docs/drains/reference/logs). Requests CloudFront answers from its cache alone
//!   never reach a router, so they aren't sent;
//! - **Web Analytics** (`analytics`): each page view and custom event kept (`insights.rs`), in
//!   Vercel's `vercel.analytics.v2` shape (vercel.com/docs/drains/reference/analytics);
//! so a service that reads Vercel's drains reads ours.
//!
//! **Where a drain is kept.** On its project's routing entry (`ProjectRouting::drains`,
//! forkrail-common `drains`), set by control from the dashboard's page or `forkrail drains` (the
//! CLI's `drains.rs`), so every router has it with the table. Its signing secret and its custom
//! headers' values are KMS ciphertext under the install's key (`drains::KEY_ALIAS`), bound to the
//! drain (`drains::context`): only the routers' role may decrypt under that binding
//! (deploy/install/install-roles.yaml), and the table never holds them in the clear.
//!
//! **What reaches it.** Its own project's data alone, and nothing while the project is paused by
//! a spend budget (`budgets.rs`). A drain whose endpoint is one of its own project's hosts gets
//! nothing: its deliveries' requests and lines would be drained again, without end (Vercel leaves
//! out the endpoint's hostname for the same reason).
//!
//! **How it's sent.** Each router sends what it logged itself: no lease, nothing read back. A
//! record is made once, as JSON, for the drains that take its source and environment (and its
//! sample, decided by the request's id, so its lines go with it, or by the visitor) and queued per
//! drain (`QUEUE_BYTES` at most; past it, records are dropped and counted). Every `FLUSH_EVERY`, or
//! once a drain has `BATCH_BYTES` waiting, it's posted: a JSON array or NDJSON, gzip if the drain
//! asks, signed like Vercel's (`x-vercel-signature`, and the same as `x-forkrail-signature`:
//! HMAC-SHA1 of the body before compression, hex), to public addresses only
//! (`proxy::PublicResolver`). One request at a time per drain; a failure that may pass is tried
//! twice more, then the batch is dropped.
//!
//! Builds don't pass through a router: their lines are in ClickHouse (`build_logs`, written by the
//! dashboard as the build runs). One router reads them (`builds`), under a lease kept beside the
//! edge stream's (`BUILDS_LEASE_KEY`), from where the last holder stopped.
//!
//! **What's charged.** What went on the wire, as egress, to the record's project, tries, tests
//! and failures included, and each secret opened (`Meter::KmsDecrypts`): spend budgets count it
//! and pause the project. Each delivery is a row in `drain_deliveries` for the Drains page.
//!
//! **Test.** Control writes a test's id on the drain; the first router to claim it (writing
//! `drains::test_key` only if it isn't there) sends one record and writes there how it went.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use bytes::Bytes;
use forkrail_common::drains::{self as common, Drain, Format, Kind, TestResult};
use forkrail_common::prices::Meter;
use forkrail_common::routes::Routes;
use http_body_util::{BodyExt, Full};
use hyper::header::{HeaderName, HeaderValue};
use hyper::{Request as HttpRequest, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use tracing::{info, warn};

use crate::BoxError;
use crate::registry::Registry;
use crate::spend::Owner;

/// How often the routing table is looked at for drains changed or tests asked for.
const READ_EVERY: Duration = Duration::from_secs(1);
/// How often what's waiting is sent, and how much one payload holds at most (Vercel's 1 MB).
const FLUSH_EVERY: Duration = Duration::from_secs(1);
const BATCH_BYTES: usize = 1 << 20;
/// What one drain may have waiting on this router: past it, records are dropped and counted.
const QUEUE_BYTES: usize = 16 << 20;
/// How long an endpoint gets to answer, and the waits before the second and third tries.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const RETRIES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];
/// A test asked longer ago than this is left alone (its asker stopped waiting): control's
/// `TEST_FRESH_MS`.
const TEST_FRESH_MS: u64 = 120_000;
/// A message longer than this is cut (Vercel's 256 KB; the runtime already cuts a line there).
const MESSAGE_MAX: usize = 256 * 1024;
/// Failures are said in the router's log at most this often.
const WARN_EVERY: Duration = Duration::from_secs(600);
/// What a test of a paused project answers.
const PAUSED: &str = "the project is paused by its spend budget: nothing is sent until it's resumed";
/// Who the requests say they are.
pub const USER_AGENT: &str = "ForkrailDrain/1.0 (+https://forkrail.com/docs/drains)";

// ── what a drain is ────────────────────────────────────────────────────────────────────────────

/// Where a record comes from: Vercel's log sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    /// A function's request or line (Lambda).
    Lambda,
    /// Vercel's Edge runtime: a name a drain may keep, which nothing here sends.
    Edge,
    /// A request the router answered from the deployment's files.
    Static,
    /// A request rewritten to another site.
    External,
    /// A request the firewall stopped.
    Firewall,
    /// A request a redirect rule answered.
    Redirect,
    /// A line of a build.
    Build,
}

impl Source {
    pub const ALL: [Source; 7] = [Source::Lambda, Source::Edge, Source::Static, Source::External, Source::Firewall, Source::Redirect, Source::Build];

    pub fn name(self) -> &'static str {
        match self {
            Source::Lambda => "lambda",
            Source::Edge => "edge",
            Source::Static => "static",
            Source::External => "external",
            Source::Firewall => "firewall",
            Source::Redirect => "redirect",
            Source::Build => "build",
        }
    }

    fn named(name: &str) -> Option<Source> {
        Source::ALL.into_iter().find(|s| s.name() == name)
    }

    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// What the routers need of a drain, checked, its secret and headers opened.
#[derive(Debug)]
pub struct Settings {
    pub id: String,
    /// Its project.
    pub project: String,
    pub kind: Kind,
    pub url: Uri,
    /// Its host, lower case, without a port.
    pub host: String,
    pub format: Format,
    pub gzip: bool,
    sources: u8,
    production: bool,
    preview: bool,
    /// Out of 10,000.
    share: u32,
    pub paused: bool,
    secret: Vec<u8>,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl Settings {
    /// `drain`, of `project`, as the routers use it, with its secret and headers opened; why it
    /// can't be used if it can't.
    pub fn of(drain: &Drain, project: &str, secret: Vec<u8>, headers: Vec<(String, String)>) -> Result<Settings, String> {
        drain.validate()?;
        let (url, host) = endpoint(&drain.url)?;
        let mut sources = 0u8;
        for name in &drain.sources {
            sources |= Source::named(name).ok_or_else(|| format!("no source {name}"))?.bit();
        }
        if drain.sources.is_empty() {
            sources = Source::ALL.iter().fold(0, |all, s| all | s.bit());
        }
        if secret.is_empty() {
            return Err("no secret".into());
        }
        let mut named = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            if let Some(why) = common::header_problem(&name, &value) {
                return Err(why);
            }
            let name = HeaderName::from_bytes(name.trim().to_ascii_lowercase().as_bytes()).map_err(|_| format!("header name {name}"))?;
            let value = HeaderValue::from_str(value.trim()).map_err(|_| format!("header {name}'s value"))?;
            named.push((name, value));
        }
        Ok(Settings {
            id: drain.id.clone(),
            project: project.to_owned(),
            kind: drain.kind,
            url,
            host,
            format: drain.format,
            gzip: drain.gzip,
            sources,
            production: drain.takes_environment("production"),
            preview: drain.takes_environment("preview"),
            share: u32::from(drain.sample.unwrap_or(100).min(100)) * 100,
            paused: drain.paused,
            secret,
            headers: named,
        })
    }

    /// Whether it takes logs from `source`.
    fn takes(&self, source: Source) -> bool {
        self.kind == Kind::Log && self.sources & source.bit() != 0
    }

    fn analytics(&self) -> bool {
        self.kind == Kind::Analytics
    }

    /// Whether a record of `environment` whose request (or visitor) is `sample` (0 to 9,999) is
    /// kept.
    fn keeps(&self, environment: &str, sample: u32) -> bool {
        let taken = if environment == "preview" { self.preview } else { self.production };
        taken && sample < self.share
    }
}

/// The endpoint `url` names, if it's one a drain may send to: HTTPS, a public name or address.
pub fn endpoint(url: &str) -> Result<(Uri, String), String> {
    if let Some(why) = common::url_problem(url.trim()) {
        return Err(why.to_owned());
    }
    let uri: Uri = url.trim().parse().map_err(|_| "not a URL".to_owned())?;
    let host = uri.host().ok_or("no host")?.trim_matches(['[', ']']).to_ascii_lowercase();
    if let Ok(ip) = host.parse::<std::net::IpAddr>()
        && !crate::proxy::is_public(ip)
    {
        return Err("a private address".into());
    }
    Ok((uri, host))
}

// ── who gets what ──────────────────────────────────────────────────────────────────────────────

/// One drain's place on this router: its settings, as last read, and what waits for it.
pub struct Target {
    pub settings: Arc<Settings>,
    outbox: Arc<Outbox>,
}

/// Each project's drains that send, and what the records need of the routing table.
#[derive(Default)]
pub struct Table {
    by_project: HashMap<String, Vec<Arc<Target>>>,
    /// Each deployment's environment and its own host (`<project>-<id>.<base>`), for app lines.
    deployments: HashMap<String, (String, String)>,
}

impl Table {
    /// Who gets what: each drain that sends, for its own project, if the table still has the
    /// project and its endpoint isn't one of that project's hosts. `project_of` says which
    /// project a host is.
    pub fn new(drains: &[Arc<Target>], routes: &Routes, project_of: &dyn Fn(&str) -> Option<String>) -> Table {
        let mut by_project: HashMap<String, Vec<Arc<Target>>> = HashMap::new();
        for target in drains {
            let s = &target.settings;
            if s.paused || !routes.projects.contains_key(&s.project) {
                continue;
            }
            if project_of(&s.host).as_deref() == Some(s.project.as_str()) {
                continue;
            }
            by_project.entry(s.project.clone()).or_default().push(target.clone());
        }
        let mut deployments: HashMap<String, (String, String)> = HashMap::new();
        if !by_project.is_empty() {
            for (id, d) in &routes.deployments {
                if by_project.contains_key(&d.project) {
                    deployments.insert(id.clone(), (d.target.clone().unwrap_or_else(|| "production".into()), String::new()));
                }
            }
            // A deployment's own host: the longest of the names that send to it (its own URL).
            for (host, id) in &routes.hosts {
                if let Some((_, own)) = deployments.get_mut(id)
                    && (own.is_empty() || host.len() > own.len())
                    && !host.starts_with('*')
                {
                    *own = host.clone();
                }
            }
        }
        Table { by_project, deployments }
    }

    pub fn drains_of(&self, project: &str) -> Option<&[Arc<Target>]> {
        self.by_project.get(project).map(Vec::as_slice)
    }

    fn environment(&self, deployment: &str) -> &str {
        self.deployments.get(deployment).map_or("production", |(e, _)| e.as_str())
    }

    fn host(&self, deployment: &str) -> &str {
        self.deployments.get(deployment).map_or("", |(_, h)| h.as_str())
    }

    /// The projects whose drains take builds.
    pub fn build_projects(&self) -> BTreeSet<String> {
        self.by_project.iter().filter(|(_, ts)| ts.iter().any(|t| t.settings.takes(Source::Build))).map(|(p, _)| p.clone()).collect()
    }
}

/// Whether `project` is paused by a spend budget: nothing of it is sent while it is.
fn paused(project: &str) -> bool {
    crate::budgets::paused(project).is_some()
}

// ── records ────────────────────────────────────────────────────────────────────────────────────

/// A request as its access line has it (`proxy.rs`).
pub struct Request<'a> {
    pub id: &'a str,
    pub project: &'a str,
    pub deployment: Option<&'a str>,
    pub host: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub client: &'a str,
    pub agent: Option<&'a str>,
    pub referer: Option<&'a str>,
    pub status: u16,
    /// When it came, and when its line was written (Unix ms).
    pub started_ms: i64,
    pub ended_ms: i64,
    /// Where its function ran (AWS's name).
    pub region: Option<&'a str>,
    pub environment: Option<&'a str>,
    pub entrypoint: Option<&'a str>,
    /// A worker answered it (a function).
    pub function: bool,
    /// A rewrite, a rule's or Routing Middleware's, sent it to a site elsewhere.
    pub external: bool,
    /// What the firewall did, and by which rule; the routing rule that decided; what the response
    /// cache did.
    pub firewall: Option<&'a str>,
    pub firewall_rule: Option<&'a str>,
    pub rule: Option<&'a str>,
    pub cache: Option<&'a str>,
}

impl Request<'_> {
    fn source(&self) -> Source {
        match self.firewall {
            Some("deny" | "held" | "challenge" | "rate_limit") => return Source::Firewall,
            _ => {}
        }
        if self.external {
            return Source::External;
        }
        if self.function {
            return Source::Lambda;
        }
        if (300..400).contains(&self.status) && self.rule.is_some_and(|r| r.starts_with("redirects")) {
            return Source::Redirect;
        }
        Source::Static
    }
}

/// The drains of this router, once started.
static DRAINS: OnceLock<Arc<Drains>> = OnceLock::new();

/// Whether any drain takes `project`'s records: the access log asks before it builds a `Request`.
pub fn wants(project: &str) -> bool {
    DRAINS.get().is_some_and(|d| d.table.load().by_project.contains_key(project)) && !paused(project)
}

/// A request's record, for the drains that take it.
pub fn request(r: &Request<'_>) {
    let Some(drains) = DRAINS.get() else { return };
    let table = drains.table.load();
    let Some(targets) = table.by_project.get(r.project) else { return };
    if paused(r.project) {
        return;
    }
    let source = r.source();
    let environment = r.environment.unwrap_or_else(|| r.deployment.map_or("production", |d| table.environment(d)));
    let sample = sample_of(r.id);
    let mut record = None;
    for target in targets.iter().filter(|t| t.settings.takes(source) && t.settings.keeps(environment, sample)) {
        let record = record.get_or_insert_with(|| request_record(r, source, environment, &drains.router_region));
        target.outbox.push(r.project, record, &drains.stats);
    }
}

/// One line an app printed (`sink.rs` `app_line`).
pub fn app_line(project: &str, deployment: &str, ts: f64, request: Option<&str>, stream: &str, line: &str) {
    let Some(drains) = DRAINS.get() else { return };
    let table = drains.table.load();
    let Some(targets) = table.by_project.get(project) else { return };
    if paused(project) {
        return;
    }
    let source = Source::Lambda;
    let environment = table.environment(deployment);
    let id = drains.next_id();
    // A request's lines go where its access line goes: sampled by its id.
    let sample = sample_of(request.unwrap_or(&id));
    let mut record = None;
    for target in targets.iter().filter(|t| t.settings.takes(source) && t.settings.keeps(environment, sample)) {
        let record = record.get_or_insert_with(|| {
            let line = Line { id: &id, project, deployment, host: table.host(deployment), ts_ms: (ts * 1000.0) as i64, request, stream, text: line, environment, source };
            line_record(&line)
        });
        target.outbox.push(project, record, &drains.stats);
    }
}

/// A page view or custom event kept (`insights.rs` `write`), for the Web Analytics drains.
pub fn web_event(beacon: &crate::insights::Beacon, visitor: u64, agent: &crate::insights::Agent, place: &crate::insights::Place<'_>) {
    let Some(drains) = DRAINS.get() else { return };
    let table = drains.table.load();
    let Some(targets) = table.by_project.get(place.project) else { return };
    if paused(place.project) {
        return;
    }
    let environment = if place.environment.is_empty() { "production" } else { place.environment };
    // A visitor's events go together: sampled by the visitor.
    let sample = sample_of(&visitor.to_string());
    let mut record = None;
    for target in targets.iter().filter(|t| t.settings.analytics() && t.settings.keeps(environment, sample)) {
        let record = record.get_or_insert_with(|| analytics_record(beacon, visitor, agent, place, environment, unix_ms()));
        target.outbox.push(place.project, record, &drains.stats);
    }
}

/// A page view or event in Vercel's Web Analytics drain shape (`vercel.analytics.v2`).
fn analytics_record(b: &crate::insights::Beacon, visitor: u64, agent: &crate::insights::Agent, place: &crate::insights::Place<'_>, environment: &str, now_ms: u64) -> Arc<[u8]> {
    let mut out = Vec::with_capacity(512);
    let mut o = Obj::new(&mut out);
    o.str("schema", "vercel.analytics.v2").str("eventType", if b.kind == "event" { "event" } else { "pageview" });
    if let Some(name) = b.event.as_deref() {
        o.str("eventName", name);
        if !b.properties.is_empty() {
            o.str("eventData", &serde_json::to_string(&b.properties).unwrap_or_default());
        }
    }
    o.num("timestamp", now_ms).str("projectId", place.project);
    // The day's visitor number (it changes every UTC day), within what JavaScript reads exactly.
    o.num("deviceId", visitor & ((1 << 53) - 1));
    o.str("origin", &format!("https://{}", b.host)).str("path", &b.path);
    if let Some(r) = b.referrer.as_deref().filter(|r| !r.is_empty()) {
        o.str("referrer", &format!("https://{r}"));
    }
    let query: Vec<String> = crate::insights::UTM.iter().zip(&b.utm).filter_map(|(k, v)| v.as_deref().map(|v| format!("{k}={}", query_escape(v)))).collect();
    if !query.is_empty() {
        o.str("queryParams", &query.join("&"));
    }
    o.opt("route", b.route.as_deref()).opt("country", place.country);
    o.opt("osName", Some(agent.os)).opt("clientName", Some(agent.browser)).str("clientType", "browser").opt("deviceType", Some(&agent.device.to_ascii_lowercase()));
    o.opt("sdkName", b.sdk.as_deref());
    o.str("vercelEnvironment", environment).str("vercelUrl", place.request_host);
    if !b.flags.is_empty() {
        o.str("flags", &serde_json::to_string(&b.flags).unwrap_or_default());
    }
    o.opt("deployment", place.deployment);
    o.end();
    out.into()
}

/// A query string's value, escaped.
fn query_escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Where in a drain's sample a request falls: 0 to 9,999, the same on every router.
fn sample_of(key: &str) -> u32 {
    // FNV-1a: stable across processes and releases, unlike the standard hasher.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h % 10_000) as u32
}

/// Vercel's region code for AWS's `region` (`iad1` for `us-east-1`); the name as it is otherwise.
fn region_code(region: &str) -> &str {
    forkrail_common::regions::function_region(region).map_or(region, |r| r.vercel)
}

/// A level for an app's line, as the Logs page reads one (ClickHouse `app_logs.level`).
fn level_of(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    let word = |w: &str| {
        lower.match_indices(w).any(|(at, _)| {
            let before = lower[..at].chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '_');
            let after = lower[at + w.len()..].chars().next().is_none_or(|c| !c.is_alphanumeric() && c != '_');
            before && after
        })
    };
    if ["error", "exception", "traceback", "fatal", "critical"].iter().any(|w| word(w)) {
        "error"
    } else if word("warn") || word("warning") {
        "warning"
    } else {
        "info"
    }
}

/// A JSON object written field by field.
struct Obj<'a> {
    out: &'a mut Vec<u8>,
    first: bool,
}

impl<'a> Obj<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Obj { out, first: true }
    }

    /// Fields only, written after others (no braces).
    fn fields(out: &'a mut Vec<u8>) -> Self {
        Obj { out, first: true }
    }

    fn key(&mut self, key: &str) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        self.out.push(b'"');
        self.out.extend_from_slice(key.as_bytes());
        self.out.extend_from_slice(b"\":");
    }

    fn str(&mut self, key: &str, value: &str) -> &mut Self {
        self.key(key);
        serde_json::to_writer(&mut *self.out, value).expect("strings serialize");
        self
    }

    fn opt(&mut self, key: &str, value: Option<&str>) -> &mut Self {
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            self.str(key, v);
        }
        self
    }

    fn num(&mut self, key: &str, value: impl std::fmt::Display) -> &mut Self {
        self.key(key);
        let _ = write!(self.out, "{value}");
        self
    }

    fn raw(&mut self, key: &str, json: &[u8]) -> &mut Self {
        self.key(key);
        self.out.extend_from_slice(json);
        self
    }

    fn end(&mut self) {
        self.out.push(b'}');
    }
}

fn request_record(r: &Request<'_>, source: Source, environment: &str, router_region: &str) -> Arc<[u8]> {
    let mut proxy = Vec::with_capacity(512);
    {
        let mut p = Obj::new(&mut proxy);
        p.num("timestamp", r.started_ms).str("method", r.method).str("host", r.host);
        let path = match r.query {
            Some(q) if !q.is_empty() => format!("{}?{q}", r.path),
            _ => r.path.to_owned(),
        };
        p.str("path", &path);
        if let Some(agent) = r.agent.filter(|a| !a.is_empty()) {
            p.key("userAgent");
            serde_json::to_writer(&mut *p.out, &[agent]).expect("strings serialize");
        }
        p.str("region", region_code(router_region));
        p.opt("referer", r.referer);
        p.num("statusCode", r.status);
        p.opt("clientIp", Some(r.client));
        p.str("scheme", "https");
        if let Some(cache) = r.cache.filter(|c| *c != "background") {
            p.str("vercelCache", &cache.to_ascii_uppercase());
        }
        if r.function {
            p.opt("lambdaRegion", r.region.map(region_code));
        }
        if let Some(action) = r.firewall {
            p.str("wafAction", if action == "held" { "deny" } else { action });
            p.opt("wafRuleId", r.firewall_rule);
        }
        p.end();
    }
    let mut out = Vec::with_capacity(proxy.len() + 512);
    let mut o = Obj::new(&mut out);
    o.str("id", r.id).opt("deploymentId", r.deployment).str("source", source.name()).str("host", r.host).num("timestamp", r.ended_ms).str("projectId", r.project).str("projectName", r.project);
    o.str("level", if r.status >= 500 { "error" } else if r.status >= 400 { "warning" } else { "info" });
    o.str("message", &format!("{} {} {}", r.method, r.path, r.status));
    o.opt("entrypoint", r.entrypoint).str("path", r.path).num("statusCode", r.status).str("requestId", r.id).str("environment", environment);
    if r.function {
        o.opt("executionRegion", r.region.map(region_code));
    }
    o.raw("proxy", &proxy);
    o.end();
    out.into()
}

/// A line of an app's output or of a build.
struct Line<'a> {
    id: &'a str,
    project: &'a str,
    deployment: &'a str,
    host: &'a str,
    ts_ms: i64,
    request: Option<&'a str>,
    stream: &'a str,
    text: &'a str,
    environment: &'a str,
    source: Source,
}

fn line_record(l: &Line<'_>) -> Arc<[u8]> {
    let text = clip(l.text, MESSAGE_MAX);
    let mut out = Vec::with_capacity(text.len() + 384);
    let mut o = Obj::new(&mut out);
    o.str("id", l.id).str("deploymentId", l.deployment).str("source", l.source.name()).str("host", l.host).num("timestamp", l.ts_ms).str("projectId", l.project).str("projectName", l.project);
    let level = level_of(text);
    o.str("level", level).str("message", text);
    if l.source == Source::Build {
        o.str("buildId", l.deployment);
        o.str("type", match l.stream {
            "stdout" | "stderr" => l.stream,
            _ => "command",
        });
    } else {
        o.str("type", if l.stream == "stderr" { "stderr" } else { "stdout" });
        o.opt("requestId", l.request);
    }
    o.str("environment", l.environment);
    o.end();
    out.into()
}

fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

// ── waiting and sending ────────────────────────────────────────────────────────────────────────

/// What waits for one drain on this router.
struct Outbox {
    pending: Mutex<Pending>,
    /// A request to the endpoint is under way.
    sending: AtomicBool,
}

#[derive(Default)]
struct Pending {
    records: Vec<(Arc<str>, Arc<[u8]>)>,
    bytes: usize,
    dropped: u64,
}

impl Outbox {
    fn new() -> Self {
        Outbox { pending: Mutex::new(Pending::default()), sending: AtomicBool::new(false) }
    }

    fn push(&self, project: &str, record: &Arc<[u8]>, stats: &Stats) {
        let mut p = self.pending.lock().unwrap();
        if p.bytes + record.len() > QUEUE_BYTES {
            p.dropped += 1;
            stats.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        p.bytes += record.len();
        p.records.push((project.into(), record.clone()));
    }

    fn waiting(&self) -> usize {
        self.pending.lock().unwrap().bytes
    }

    /// Up to a payload's worth of what waits, oldest first.
    fn take(&self) -> (Vec<(Arc<str>, Arc<[u8]>)>, u64) {
        let mut p = self.pending.lock().unwrap();
        let mut size = 0;
        let mut n = 0;
        for (_, r) in &p.records {
            if n > 0 && size + r.len() + 1 > BATCH_BYTES {
                break;
            }
            size += r.len() + 1;
            n += 1;
        }
        let batch: Vec<_> = p.records.drain(..n).collect();
        p.bytes -= batch.iter().map(|(_, r)| r.len()).sum::<usize>();
        let dropped = std::mem::take(&mut p.dropped);
        (batch, dropped)
    }
}

/// A payload's body as the drain takes it, before compression.
fn body(format: Format, records: &[(Arc<str>, Arc<[u8]>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(records.iter().map(|(_, r)| r.len() + 1).sum::<usize>() + 2);
    match format {
        Format::Json => {
            out.push(b'[');
            for (i, (_, r)) in records.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(r);
            }
            out.push(b']');
        }
        Format::Ndjson => {
            for (_, r) in records {
                out.extend_from_slice(r);
                out.push(b'\n');
            }
        }
    }
    out
}

/// The signature Vercel's drains carry: HMAC-SHA1 of the body with the drain's secret, hex.
pub fn signature(secret: &[u8], body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    forkrail_common::hex(ring::hmac::sign(&key, body).as_ref())
}

fn gzip(body: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::with_capacity(body.len() / 4 + 64), flate2::Compression::fast());
    enc.write_all(body).expect("writing to memory");
    enc.finish().expect("writing to memory")
}

type Http = Client<hyper_rustls::HttpsConnector<HttpConnector<crate::proxy::PublicResolver>>, Full<Bytes>>;

fn http_client() -> Result<Http, BoxError> {
    let mut http = HttpConnector::new_with_resolver(crate::proxy::PublicResolver);
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(5)));
    let connector = hyper_rustls::HttpsConnectorBuilder::new().with_provider_and_platform_verifier(rustls::crypto::ring::default_provider())?.https_only().enable_http1().wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new()).pool_idle_timeout(Duration::from_secs(60)).pool_max_idle_per_host(2).build(connector))
}

/// How one try went.
struct Answer {
    status: Option<u16>,
    error: Option<String>,
    ms: u64,
}

impl Answer {
    fn ok(&self) -> bool {
        self.status.is_some_and(|s| (200..300).contains(&s))
    }

    /// Worth another try: no answer, or one that says try later.
    fn again(&self) -> bool {
        match self.status {
            None => true,
            Some(s) => s == 408 || s == 429 || s >= 500,
        }
    }
}

async fn post(client: &Http, s: &Settings, plain: &[u8], wire: &Bytes) -> Answer {
    let started = Instant::now();
    let sig = signature(&s.secret, plain);
    let mut req = HttpRequest::post(s.url.clone())
        .header(hyper::header::CONTENT_TYPE, if s.format == Format::Ndjson { "application/x-ndjson" } else { "application/json" })
        .header(hyper::header::USER_AGENT, USER_AGENT)
        .header("x-vercel-signature", &sig)
        .header("x-forkrail-signature", &sig)
        .header("x-forkrail-drain", &s.id);
    if s.gzip {
        req = req.header(hyper::header::CONTENT_ENCODING, "gzip");
    }
    let mut req = match req.body(Full::new(wire.clone())) {
        Ok(r) => r,
        Err(e) => return Answer { status: None, error: Some(e.to_string()), ms: 0 },
    };
    for (name, value) in &s.headers {
        req.headers_mut().insert(name.clone(), value.clone());
    }
    let ms = || started.elapsed().as_millis() as u64;
    match tokio::time::timeout(SEND_TIMEOUT, client.request(req)).await {
        Err(_) => Answer { status: None, error: Some(format!("no answer in {} s", SEND_TIMEOUT.as_secs())), ms: ms() },
        Ok(Err(e)) => Answer { status: None, error: Some(short_error(&e)), ms: ms() },
        Ok(Ok(res)) => {
            let status = res.status().as_u16();
            // The body is read (a little of it) so the connection can be used again.
            let said = match tokio::time::timeout(Duration::from_secs(2), res.into_body().collect()).await {
                Ok(Ok(b)) => String::from_utf8_lossy(&b.to_bytes()[..]).chars().take(200).collect::<String>(),
                _ => String::new(),
            };
            let error = (!(200..300).contains(&status)).then(|| if said.trim().is_empty() { format!("answered {status}") } else { format!("answered {status}: {}", said.trim()) });
            Answer { status: Some(status), error, ms: ms() }
        }
    }
}

/// An error of the client's, without the chain of causes hyper wraps it in.
fn short_error(e: &(dyn std::error::Error + 'static)) -> String {
    let mut deepest: &dyn std::error::Error = e;
    while let Some(next) = deepest.source() {
        deepest = next;
    }
    let text = deepest.to_string();
    if text.contains("no public address") { "the name has no public address".into() } else { clip(&text, 200).to_owned() }
}

// ── the drains ─────────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Stats {
    dropped: AtomicU64,
}

pub struct Drains {
    table: ArcSwap<Table>,
    /// Each drain's place by its id: its settings as last read, and its outbox, kept across reads.
    targets: Mutex<HashMap<String, Arc<Target>>>,
    /// Opened secrets and headers by drain, with the ciphertext they came from.
    opened: Mutex<HashMap<String, Opened>>,
    stats: Stats,
    seq: AtomicU64,
    /// This router, for records' ids and tests' answers.
    router: String,
    router_region: String,
    wake: tokio::sync::Notify,
}

/// A drain's secret and headers, opened, and the ciphertext they came from.
#[derive(Clone)]
struct Opened {
    secret_ct: String,
    headers_ct: Option<String>,
    secret: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Drains {
    fn next_id(&self) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{}-{}-{n}", self.router, unix_ms())
    }
}

/// The AWS side: the drains' key, and the state bucket where tests are claimed and answered.
pub struct Aws {
    pub kms: aws_sdk_kms::Client,
    pub s3: aws_sdk_s3::Client,
    pub bucket: String,
}

/// Start the drains: look for changes every `READ_EVERY`, send what waits every `FLUSH_EVERY`.
pub fn start(registry: Arc<Registry>, aws: Aws, router: String, router_region: String) -> Result<(), BoxError> {
    let client = http_client()?;
    let drains = Arc::new(Drains {
        table: ArcSwap::from_pointee(Table::default()),
        targets: Mutex::new(HashMap::new()),
        opened: Mutex::new(HashMap::new()),
        stats: Stats::default(),
        seq: AtomicU64::new(0),
        router,
        router_region,
        wake: tokio::sync::Notify::new(),
    });
    DRAINS.set(drains.clone()).map_err(|_| "the drains were started twice")?;
    let aws = Arc::new(aws);
    tokio::spawn(read(drains.clone(), registry, aws.clone(), client.clone()));
    tokio::spawn(send(drains, client));
    Ok(())
}

/// Work out who gets what whenever the routing table changes, and take the tests asked for.
async fn read(drains: Arc<Drains>, registry: Arc<Registry>, aws: Arc<Aws>, client: Http) {
    let mut warned: Option<Instant> = None;
    let mut retry_at: Option<Instant> = None;
    let mut seen: Option<Arc<Routes>> = None;
    // Tests this router has looked at, by their ids: each is claimed once.
    let mut tried: HashSet<String> = HashSet::new();
    let mut ticker = tokio::time::interval(READ_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let routes = registry.current_routes();
        // Again with each new table; a drain that couldn't be opened, again a minute later too.
        let unchanged = seen.as_ref().is_some_and(|s| Arc::ptr_eq(s, &routes));
        if unchanged && retry_at.is_none_or(|at| Instant::now() < at) {
            continue;
        }
        seen = Some(routes.clone());
        let mut settings = Vec::new();
        let mut failed = false;
        for (project, entry) in &routes.projects {
            for drain in &entry.drains {
                match open(&drains, &aws, project, drain).await.and_then(|o| Settings::of(drain, project, o.secret, o.headers)) {
                    Ok(s) => settings.push(s),
                    Err(e) => {
                        failed = true;
                        if warned.is_none_or(|at| at.elapsed() > WARN_EVERY) {
                            warn!(%project, drain = %drain.id, error = %e, "drains: one can't be used");
                            warned = Some(Instant::now());
                        }
                    }
                }
            }
        }
        retry_at = failed.then(|| Instant::now() + Duration::from_secs(60));
        let targets: Vec<Arc<Target>> = {
            let mut kept = drains.targets.lock().unwrap();
            let mut next = HashMap::with_capacity(settings.len());
            for s in settings {
                let outbox = kept.get(&s.id).map(|t| t.outbox.clone()).unwrap_or_else(|| Arc::new(Outbox::new()));
                next.insert(s.id.clone(), Arc::new(Target { settings: Arc::new(s), outbox }));
            }
            *kept = next;
            kept.values().cloned().collect()
        };
        drains.opened.lock().unwrap().retain(|id, _| targets.iter().any(|t| t.settings.id == *id));
        let table = Table::new(&targets, &routes, &|host| registry.project_of(host).map(|(p, _)| p));
        drains.table.store(Arc::new(table));
        // Tests asked for: each sent by the router that claims it first.
        let now = unix_ms();
        for (project, entry) in &routes.projects {
            for drain in &entry.drains {
                let Some(test) = drain.test.as_ref().filter(|t| now.saturating_sub(t.at_ms) < TEST_FRESH_MS) else { continue };
                if !tried.insert(test.id.clone()) {
                    continue;
                }
                let Some(target) = targets.iter().find(|t| t.settings.id == drain.id) else { continue };
                if target.settings.project != *project {
                    continue;
                }
                let (aws, client, settings, test, router, region) = (aws.clone(), client.clone(), target.settings.clone(), test.id.clone(), drains.router.clone(), drains.router_region.clone());
                tokio::spawn(async move { run_test(&aws, &client, &settings, &test, &router, &region).await });
            }
        }
        if tried.len() > 10_000 {
            tried.clear();
        }
    }
}

/// `drain`'s secret and headers, opened (once per ciphertext).
async fn open(drains: &Drains, aws: &Aws, project: &str, drain: &Drain) -> Result<Opened, String> {
    let known = drains.opened.lock().unwrap().get(&drain.id).filter(|o| o.secret_ct == drain.secret && o.headers_ct == drain.headers).cloned();
    if let Some(o) = known {
        return Ok(o);
    }
    let secret = decrypt(aws, project, &drain.id, "secret", &drain.secret).await?;
    let headers: Vec<(String, String)> = match &drain.headers {
        None => Vec::new(),
        Some(ct) => {
            let plain = decrypt(aws, project, &drain.id, "headers", ct).await?;
            serde_json::from_slice(&plain).map_err(|e| format!("headers: {e}"))?
        }
    };
    let o = Opened { secret_ct: drain.secret.clone(), headers_ct: drain.headers.clone(), secret, headers };
    drains.opened.lock().unwrap().insert(drain.id.clone(), o.clone());
    Ok(o)
}

async fn decrypt(aws: &Aws, project: &str, drain: &str, part: &str, b64: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    let blob = base64::engine::general_purpose::STANDARD.decode(b64.trim()).map_err(|_| format!("{part}: not base64"))?;
    crate::spend::ledger().add(&Owner::new(project, "drains", crate::spend::ledger().region()), Meter::KmsDecrypts, None, 1);
    let mut ask = aws.kms.decrypt().key_id(common::KEY_ALIAS).ciphertext_blob(aws_sdk_kms::primitives::Blob::new(blob));
    for (k, v) in common::context(drain, part) {
        ask = ask.encryption_context(k, v);
    }
    let out = ask.send().await.map_err(|e| format!("opening its {part}: {}", aws_sdk_kms::error::DisplayErrorContext(&e)))?;
    out.plaintext().map(|b| b.as_ref().to_vec()).ok_or_else(|| format!("{part}: KMS gave nothing"))
}

/// Send what waits, every `FLUSH_EVERY` or once a drain has a payload's worth.
async fn send(drains: Arc<Drains>, client: Http) {
    let mut ticker = tokio::time::interval(FLUSH_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = drains.wake.notified() => {}
        }
        let targets: Vec<Arc<Target>> = drains.targets.lock().unwrap().values().cloned().collect();
        for target in targets {
            if target.outbox.waiting() == 0 || target.outbox.sending.swap(true, Ordering::AcqRel) {
                continue;
            }
            let (drains, client) = (drains.clone(), client.clone());
            tokio::spawn(async move {
                deliver(&drains, &client, &target).await;
                target.outbox.sending.store(false, Ordering::Release);
                // More may have come while it went.
                if target.outbox.waiting() >= BATCH_BYTES {
                    drains.wake.notify_one();
                }
            });
        }
    }
}

/// Post one payload of what waits for `target`, trying again on a failure that may pass.
async fn deliver(drains: &Drains, client: &Http, target: &Target) {
    let s = &target.settings;
    let (records, dropped) = target.outbox.take();
    if records.is_empty() {
        return;
    }
    // Paused by a budget since they were queued: they aren't sent.
    if paused(&s.project) {
        return;
    }
    let plain = body(s.format, &records);
    let wire = Bytes::from(if s.gzip { gzip(&plain) } else { plain.clone() });
    let mut tries = 0u32;
    let answer = loop {
        let answer = post(client, s, &plain, &wire).await;
        tries += 1;
        if answer.ok() || !answer.again() || tries as usize > RETRIES.len() {
            break answer;
        }
        tokio::time::sleep(RETRIES[tries as usize - 1]).await;
    };
    // Every try went out, delivered or not.
    let sent = wire.len() as u64 * u64::from(tries);
    charge(&records, plain.len(), sent, &drains.router_region);
    let last = Last { at: unix_ms(), ok: answer.ok(), status: answer.status, error: answer.error.clone(), records: records.len() as u64, bytes: plain.len() as u64, ms: answer.ms };
    record_delivery(s, &last, sent, tries, dropped, false);
}

/// What went on the wire (egress, what it cost) to the records' projects, each its share.
fn charge(records: &[(Arc<str>, Arc<[u8]>)], plain: usize, wire: u64, router_region: &str) {
    let mut by_project: HashMap<&str, u64> = HashMap::new();
    for (project, r) in records {
        *by_project.entry(project).or_default() += r.len() as u64 + 1;
    }
    let ledger = crate::spend::ledger();
    for (project, bytes) in by_project {
        ledger.sent_out(&Owner::new(project, "drains", router_region), wire * bytes / (plain.max(1) as u64));
    }
}

/// How one delivery went.
#[derive(Debug, Clone, PartialEq)]
struct Last {
    at: u64,
    ok: bool,
    status: Option<u16>,
    error: Option<String>,
    records: u64,
    bytes: u64,
    ms: u64,
}

/// A delivery's row in `drain_deliveries`.
fn record_delivery(s: &Settings, last: &Last, sent: u64, tries: u32, dropped: u64, test: bool) {
    if !last.ok {
        info!(drain = %s.id, project = %s.project, status = last.status, error = last.error.as_deref(), records = last.records, "drain delivery failed");
    }
    let Some(sink) = crate::sink::get() else { return };
    sink.drain_delivery(&DeliveryRow { time_ms: last.at, drain: &s.id, project: &s.project, records: last.records, bytes: last.bytes, sent, status: last.status.unwrap_or(0), ok: last.ok, ms: last.ms, tries, dropped, error: last.error.as_deref().unwrap_or(""), test });
}

/// A row of `drain_deliveries` (`sink.rs`, which adds the router's own fields).
pub struct DeliveryRow<'a> {
    pub time_ms: u64,
    pub drain: &'a str,
    pub project: &'a str,
    pub records: u64,
    pub bytes: u64,
    pub sent: u64,
    pub status: u16,
    pub ok: bool,
    pub ms: u64,
    pub tries: u32,
    pub dropped: u64,
    pub error: &'a str,
    pub test: bool,
}

impl DeliveryRow<'_> {
    /// Its fields, without braces.
    pub fn write_fields(&self, out: &mut Vec<u8>) {
        let mut o = Obj::fields(out);
        o.num("time", format_args!("{:.3}", self.time_ms as f64 / 1000.0)).str("drain", self.drain).str("project", self.project);
        o.num("records", self.records).num("bytes", self.bytes).num("sent", self.sent).num("status", self.status).num("ok", u8::from(self.ok)).num("ms", self.ms).num("tries", self.tries).num("dropped", self.dropped);
        o.str("error", self.error).num("test", u8::from(self.test));
    }
}

/// The record a test sends: a log line, or a page view.
pub fn test_record(kind: Kind, drain: &str, project: &str, router_region: &str, now_ms: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    let mut o = Obj::new(&mut out);
    if kind == Kind::Analytics {
        o.str("schema", "vercel.analytics.v2").str("eventType", "pageview").num("timestamp", now_ms).str("projectId", project).num("deviceId", 1);
        o.str("origin", "https://example.com").str("path", "/forkrail-drain-test").str("vercelEnvironment", "production");
        o.end();
        return out;
    }
    o.str("id", &format!("test-{drain}-{now_ms}")).str("deploymentId", "dpl_test").str("source", "lambda").str("host", "example.com").num("timestamp", now_ms);
    o.str("projectId", project).str("projectName", project).str("level", "info").str("message", "This is a test from your Forkrail drain.").str("type", "stdout");
    o.str("environment", "production").str("executionRegion", region_code(router_region));
    o.end();
    out
}

/// Claim test `id` of `s` (only if no router did), send its record, and write how it went.
async fn run_test(aws: &Aws, client: &Http, s: &Settings, id: &str, router: &str, router_region: &str) {
    let key = common::test_key(&s.id, id);
    let claim = TestResult { router: router.to_owned(), pending: true, at_ms: unix_ms(), ..TestResult::default() };
    crate::spend::ledger().s3(Meter::S3Put);
    let put = aws.s3.put_object().bucket(&aws.bucket).key(&key).content_type("application/json").if_none_match("*").body(serde_json::to_vec(&claim).unwrap_or_default().into()).send().await;
    let etag = match put {
        Ok(out) => out.e_tag().unwrap_or_default().to_owned(),
        // Another router took it.
        Err(e) if e.raw_response().is_some_and(|r| matches!(r.status().as_u16(), 409 | 412)) => return,
        Err(e) => {
            warn!(drain = %s.id, error = %aws_sdk_s3::error::DisplayErrorContext(&e), "drains: a test couldn't be claimed");
            return;
        }
    };
    let result = if paused(&s.project) {
        // Nothing of a paused project is sent, a test neither.
        TestResult { router: router.to_owned(), pending: false, ok: false, error: Some(PAUSED.to_owned()), at_ms: unix_ms(), ..TestResult::default() }
    } else {
        let record: Arc<[u8]> = test_record(s.kind, &s.id, &s.project, router_region, unix_ms()).into();
        let plain = body(s.format, &[(Arc::from(s.project.as_str()), record)]);
        let wire = Bytes::from(if s.gzip { gzip(&plain) } else { plain.clone() });
        let answer = post(client, s, &plain, &wire).await;
        crate::spend::ledger().sent_out(&Owner::new(&s.project, "drains", router_region), wire.len() as u64);
        let last = Last { at: unix_ms(), ok: answer.ok(), status: answer.status, error: answer.error.clone(), records: 1, bytes: plain.len() as u64, ms: answer.ms };
        record_delivery(s, &last, wire.len() as u64, 1, 0, true);
        TestResult { router: router.to_owned(), pending: false, ok: answer.ok(), status: answer.status, error: answer.error, ms: answer.ms, at_ms: last.at }
    };
    crate::spend::ledger().s3(Meter::S3Put);
    let put = aws.s3.put_object().bucket(&aws.bucket).key(&key).content_type("application/json").if_match(etag).body(serde_json::to_vec(&result).unwrap_or_default().into()).send().await;
    if let Err(e) = put {
        warn!(drain = %s.id, error = %aws_sdk_s3::error::DisplayErrorContext(&e), "drains: a test's answer couldn't be written");
    }
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

// ── builds ─────────────────────────────────────────────────────────────────────────────────────

/// Where the builds' reader keeps its lease and how far it has read: beside the routers' other
/// state.
pub const BUILDS_LEASE_KEY: &str = "state/spend/drains-builds.json";
/// How long a lease holds, and how long before it lapses its holder renews it (writing how far it
/// read): two S3 writes a minute while a drain takes builds, under $0.50 a month. A router that
/// takes over a lapsed lease reads from where it was last written, so on that rare day a few
/// seconds of build lines may be sent twice.
const BUILDS_LEASE_S: u64 = 60;
const BUILDS_RENEW_S: u64 = 30;
const BUILDS_EVERY: Duration = Duration::from_secs(2);
/// Lines this new are left for the next read: one being written may not be in ClickHouse yet. With
/// `BUILDS_EVERY`, `FLUSH_EVERY` and up to 2 s for the builder to hand its lines over, a build's
/// line arrives within 7 s of being printed.
const BUILDS_LAG_MS: u64 = 2_000;
/// At most this many lines a read; the rest wait for the next.
const BUILDS_ROWS: usize = 20_000;
/// The furthest back a holder reads: a router that stopped leaves its lease for a minute, but one
/// left while no drain took builds is old, and a drain gets no builds from before it was made.
const BUILDS_CATCH_UP_MS: u64 = 120_000;

/// Who reads the builds' lines, until when, and up to when they were read (`received`, Unix ms).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct BuildsLease {
    pub holder: String,
    pub until: u64,
    #[serde(default)]
    pub read_to_ms: u64,
}

impl BuildsLease {
    /// Whether `me` may take it at `now` (seconds). A router away from home waits a little longer,
    /// so home's takes it first: it reads ClickHouse without crossing regions.
    pub fn open_to(&self, me: &str, now: u64, home: bool) -> bool {
        let grace = if home { 0 } else { BUILDS_LEASE_S };
        self.holder.is_empty() || self.holder == me || self.until + grace <= now
    }
}

/// One line of `build_logs` as read.
#[derive(Debug, Deserialize)]
struct BuildRow {
    deployment: String,
    project: String,
    seq: u32,
    t: i64,
    stream: String,
    text: String,
    r: u64,
    /// The deployment's environment, as the builds endpoint wrote it: empty from before it did.
    #[serde(default)]
    environment: String,
}

/// The query for build lines of `projects` received after `from_ms` and up to `to_ms`.
pub fn builds_sql(projects: &BTreeSet<String>, from_ms: u64, to_ms: u64) -> String {
    let names: Vec<String> = projects.iter().map(|p| format!("'{}'", p.replace('\\', "\\\\").replace('\'', "\\'"))).collect();
    format!(
        "SELECT deployment, project, seq, toUnixTimestamp64Milli(time) AS t, stream, text, toUnixTimestamp64Milli(received) AS r, environment \
         FROM forkrail.build_logs WHERE project IN ({}) AND received > fromUnixTimestamp64Milli({from_ms}) AND received <= fromUnixTimestamp64Milli({to_ms}) \
         ORDER BY received, deployment, seq LIMIT 1 BY deployment, seq LIMIT {BUILDS_ROWS} FORMAT JSONEachRow",
        names.join(",")
    )
}

/// Read builds' lines for the drains that take them, under the lease, from where it was left.
pub async fn builds(s3: aws_sdk_s3::Client, bucket: String, me: String, home: bool) {
    let mut ticker = tokio::time::interval(BUILDS_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut held: Option<(BuildsLease, String)> = None;
    // Another router holds the lease until then (Unix seconds): it isn't looked at again before.
    let mut look_at = 0u64;
    let mut warned: Option<Instant> = None;
    let mut warn = |what: &str, e: &str| {
        if warned.is_none_or(|at| at.elapsed() > WARN_EVERY) {
            warn!(error = %e, "drains: {what}");
            warned = Some(Instant::now());
        }
    };
    loop {
        ticker.tick().await;
        let Some(drains) = DRAINS.get() else { continue };
        let projects = drains.table.load().build_projects();
        if projects.is_empty() {
            // No drain takes builds: no lease, no reads, no writes. A held one lapses in a minute.
            held = None;
            continue;
        }
        let now_s = unix_ms() / 1000;
        let (mut lease, etag) = match held.take() {
            Some(got) => got,
            None if now_s < look_at => continue,
            None => match take_builds_lease(&s3, &bucket, &me, home).await {
                Ok(Taken::Got(lease, etag)) => (lease, etag),
                Ok(Taken::Held(until)) => {
                    look_at = until + if home { 0 } else { BUILDS_LEASE_S };
                    continue;
                }
                Err(e) => {
                    warn("the builds' lease", &e);
                    continue;
                }
            },
        };
        let to_ms = unix_ms().saturating_sub(BUILDS_LAG_MS);
        lease.read_to_ms = read_from(lease.read_to_ms, to_ms);
        if to_ms > lease.read_to_ms {
            match crate::sink::query(&builds_sql(&projects, lease.read_to_ms, to_ms)).await {
                Some(Ok(text)) => {
                    let rows: Vec<BuildRow> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
                    let full = rows.len() >= BUILDS_ROWS;
                    let mut upto = if full { rows.last().map_or(to_ms, |r| r.r.saturating_sub(1)) } else { to_ms };
                    upto = upto.max(lease.read_to_ms);
                    let table = drains.table.load();
                    for row in rows.iter().filter(|r| r.r <= upto) {
                        build_line(drains, &table, row);
                    }
                    lease.read_to_ms = upto;
                }
                Some(Err(e)) => warn("reading build lines", &e),
                None => {}
            }
        }
        if lease.until > unix_ms() / 1000 + BUILDS_LEASE_S - BUILDS_RENEW_S {
            held = Some((lease, etag));
            continue;
        }
        // Renew, with how far it read; a refused write means another router has it now.
        lease.until = unix_ms() / 1000 + BUILDS_LEASE_S;
        match write_builds_lease(&s3, &bucket, &lease, Some(&etag)).await {
            Ok(Some(etag)) => held = Some((lease, etag)),
            Ok(None) => held = None,
            Err(e) => {
                warn("renewing the builds' lease", &e);
                held = None;
            }
        }
    }
}

/// Where a holder reads builds' lines from: where the lease was left, but no further back than
/// `BUILDS_CATCH_UP_MS`; a first holder starts now.
fn read_from(left_at_ms: u64, to_ms: u64) -> u64 {
    if left_at_ms == 0 {
        return to_ms;
    }
    left_at_ms.max(to_ms.saturating_sub(BUILDS_CATCH_UP_MS))
}

/// A build line's environment: a building deployment isn't in the routing table yet, so its line
/// says which it is; one from before lines said is looked up.
fn build_environment<'a>(table: &'a Table, row: &'a BuildRow) -> &'a str {
    if row.environment.is_empty() { table.environment(&row.deployment) } else { &row.environment }
}

fn build_line(drains: &Drains, table: &Table, row: &BuildRow) {
    let Some(targets) = table.drains_of(&row.project) else { return };
    if paused(&row.project) {
        return;
    }
    let environment = build_environment(table, row);
    let id = format!("{}-{}", row.deployment, row.seq);
    // A build's lines go together: sampled by its deployment.
    let sample = sample_of(&row.deployment);
    let mut record = None;
    for target in targets.iter().filter(|t| t.settings.takes(Source::Build) && t.settings.keeps(environment, sample)) {
        let record = record.get_or_insert_with(|| line_record(&Line { id: &id, project: &row.project, deployment: &row.deployment, host: table.host(&row.deployment), ts_ms: row.t, request: None, stream: &row.stream, text: &row.text, environment, source: Source::Build }));
        target.outbox.push(&row.project, record, &drains.stats);
    }
}

async fn read_builds_lease(s3: &aws_sdk_s3::Client, bucket: &str) -> Result<Option<(BuildsLease, String)>, String> {
    crate::spend::ledger().s3(Meter::S3Get);
    match s3.get_object().bucket(bucket).key(BUILDS_LEASE_KEY).send().await {
        Ok(out) => {
            let etag = out.e_tag().unwrap_or_default().to_owned();
            let bytes = out.body.collect().await.map_err(|e| format!("reading the lease: {e}"))?.into_bytes();
            Ok(Some((serde_json::from_slice(&bytes).unwrap_or_default(), etag)))
        }
        Err(e) if e.as_service_error().is_some_and(|s| s.is_no_such_key()) => Ok(None),
        Err(e) => Err(format!("reading the lease: {}", aws_sdk_s3::error::DisplayErrorContext(&e))),
    }
}

/// Write `lease` if the file is still `etag` (None: if there's none). Its new etag, or None when
/// another router wrote first.
async fn write_builds_lease(s3: &aws_sdk_s3::Client, bucket: &str, lease: &BuildsLease, etag: Option<&str>) -> Result<Option<String>, String> {
    let body = serde_json::to_vec(lease).map_err(|e| e.to_string())?;
    crate::spend::ledger().s3(Meter::S3Put);
    let put = s3.put_object().bucket(bucket).key(BUILDS_LEASE_KEY).content_type("application/json").body(body.into());
    let put = match etag {
        Some(etag) => put.if_match(etag),
        None => put.if_none_match("*"),
    };
    match put.send().await {
        Ok(out) => Ok(Some(out.e_tag().unwrap_or_default().to_owned())),
        Err(e) if e.raw_response().is_some_and(|r| matches!(r.status().as_u16(), 409 | 412)) => Ok(None),
        Err(e) => Err(format!("writing the lease: {}", aws_sdk_s3::error::DisplayErrorContext(&e))),
    }
}

/// What a look at the lease found: it's this router's now, or another's until then (Unix s).
enum Taken {
    Got(BuildsLease, String),
    Held(u64),
}

async fn take_builds_lease(s3: &aws_sdk_s3::Client, bucket: &str, me: &str, home: bool) -> Result<Taken, String> {
    let now = unix_ms() / 1000;
    let (lease, etag) = match read_builds_lease(s3, bucket).await? {
        Some((lease, etag)) => {
            if !lease.open_to(me, now, home) {
                return Ok(Taken::Held(lease.until));
            }
            (BuildsLease { holder: me.to_owned(), until: now + BUILDS_LEASE_S, read_to_ms: lease.read_to_ms }, Some(etag))
        }
        None => (BuildsLease { holder: me.to_owned(), until: now + BUILDS_LEASE_S, read_to_ms: 0 }, None),
    };
    Ok(match write_builds_lease(s3, bucket, &lease, etag.as_deref()).await? {
        Some(etag) => Taken::Got(lease, etag),
        // Another router wrote first: it holds it for a lease's time.
        None => Taken::Held(now + BUILDS_LEASE_S),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn drain(id: u8) -> Drain {
        Drain { id: format!("drn_{id:016x}"), name: "x".into(), url: "https://logs.example.com/in".into(), secret: "Y3Q=".into(), ..Default::default() }
    }

    fn settings_of(d: &Drain, project: &str) -> Settings {
        Settings::of(d, project, b"s3cret".to_vec(), Vec::new()).unwrap()
    }

    fn target(s: Settings) -> Arc<Target> {
        Arc::new(Target { settings: Arc::new(s), outbox: Arc::new(Outbox::new()) })
    }

    fn routes() -> Routes {
        serde_json::from_value(serde_json::json!({
            "projects": {"shop": {}, "blog": {}, "collector": {}},
            "deployments": {"d1": {"project": "shop", "target": "preview", "region": "us-east-1"}},
            "hosts": {"shop-d1.apps.example.com": "d1", "shop.apps.example.com": "d1"},
        }))
        .unwrap()
    }

    fn names(t: &Table) -> BTreeSet<String> {
        t.by_project.keys().cloned().collect()
    }

    #[test]
    fn a_drain_gets_its_own_project_alone() {
        let r = routes();
        let t = Table::new(&[target(settings_of(&drain(1), "shop")), target(settings_of(&drain(2), "blog"))], &r, &|_| None);
        assert_eq!(names(&t), BTreeSet::from(["shop".into(), "blog".into()]));
        assert_eq!(t.drains_of("shop").unwrap().len(), 1);
        // A project the table doesn't have (deleted): nothing.
        let t = Table::new(&[target(settings_of(&drain(4), "gone"))], &r, &|_| None);
        assert!(names(&t).is_empty());
    }

    #[test]
    fn paused_drains_get_nothing() {
        let r = routes();
        let mut paused = drain(2);
        paused.paused = true;
        assert!(names(&Table::new(&[target(settings_of(&paused, "shop"))], &r, &|_| None)).is_empty());
    }


    #[test]
    fn the_project_on_the_endpoint_never_drains_to_it() {
        let r = routes();
        let mut own = drain(1);
        own.url = "https://collector.apps.example.com/ingest".into();
        let t = Table::new(&[target(settings_of(&own, "collector"))], &r, &|host| (host == "collector.apps.example.com").then(|| "collector".to_owned()));
        assert!(names(&t).is_empty());
        // Another project may send there.
        let mut other = drain(2);
        other.url = own.url.clone();
        let t = Table::new(&[target(settings_of(&other, "shop"))], &r, &|host| (host == "collector.apps.example.com").then(|| "collector".to_owned()));
        assert_eq!(names(&t), BTreeSet::from(["shop".into()]));
    }

    #[test]
    fn deployments_know_their_environment_and_own_host() {
        let r = routes();
        let t = Table::new(&[target(settings_of(&drain(1), "shop"))], &r, &|_| None);
        assert_eq!(t.environment("d1"), "preview");
        assert_eq!(t.host("d1"), "shop-d1.apps.example.com");
        assert_eq!(t.environment("unknown"), "production");
    }

    #[test]
    fn endpoints_are_public_https() {
        assert!(endpoint("https://http-intake.logs.datadoghq.com/api/v2/logs").is_ok());
        assert!(endpoint("http://example.com").is_err());
        assert!(endpoint("https://10.0.0.5/in").is_err());
        assert!(endpoint("https://169.254.169.254/latest").is_err());
        assert!(endpoint("https://[::1]/in").is_err());
        assert!(endpoint("https://[fd00:ec2::254]/in").is_err(), "the instance metadata service's IPv6 address");
        assert!(endpoint("https://[::ffff:169.254.169.254]/in").is_err(), "an IPv4 address written as IPv6");
        assert!(endpoint("https://100.64.0.1/in").is_err(), "shared address space");
        assert!(endpoint("https://0.0.0.0/in").is_err());
        assert!(endpoint("https://localhost/in").is_err());
        assert!(endpoint("https://user:pw@example.com/").is_err());
        assert_eq!(endpoint("https://Logs.Example.com:8443/x").unwrap().1, "logs.example.com");
    }

    #[test]
    fn settings_read_the_drains_choices() {
        let mut d = drain(1);
        d.format = Format::Ndjson;
        d.sources = vec!["build".into(), "lambda".into()];
        d.environments = vec!["production".into()];
        d.sample = Some(25);
        let s = Settings::of(&d, "shop", b"k".to_vec(), vec![("Authorization".into(), "Bearer t".into())]).unwrap();
        assert_eq!(s.format, Format::Ndjson);
        assert!(s.takes(Source::Lambda) && s.takes(Source::Build) && !s.takes(Source::Static));
        assert!(s.keeps("production", 2_499) && !s.keeps("production", 2_500));
        assert!(!s.keeps("preview", 0), "production only");
        assert_eq!(s.headers[0].0.as_str(), "authorization");
        // Every source when none is named, all of both environments when nothing is said.
        let s = settings_of(&drain(2), "shop");
        assert!(Source::ALL.iter().all(|&src| s.takes(src)));
        assert!(s.keeps("preview", 9_999) && s.keeps("production", 9_999));
        // Our own headers are ours.
        assert!(Settings::of(&drain(3), "shop", b"k".to_vec(), vec![("X-Vercel-Signature".into(), "x".into())]).is_err());
        assert!(Settings::of(&drain(3), "shop", b"k".to_vec(), vec![("Host".into(), "evil".into())]).is_err());
        assert!(Settings::of(&drain(3), "shop", Vec::new(), Vec::new()).is_err(), "a drain without its secret isn't used");
        // One the routers were given wrong (control checks the same) isn't used either.
        let mut wrong = drain(4);
        wrong.url = "https://169.254.169.254/latest/meta-data".into();
        assert!(Settings::of(&wrong, "shop", b"k".to_vec(), Vec::new()).is_err());
    }

    fn sample_request<'a>() -> Request<'a> {
        Request {
            id: "req1",
            project: "shop",
            deployment: Some("d1"),
            host: "shop.apps.example.com",
            method: "GET",
            path: "/api/items",
            query: Some("page=2"),
            client: "203.0.113.9",
            agent: Some("curl/8"),
            referer: None,
            status: 200,
            started_ms: 1_700_000_000_000,
            ended_ms: 1_700_000_000_120,
            region: Some("us-west-1"),
            environment: Some("production"),
            entrypoint: Some("api/index.js"),
            function: true,
            firewall: None,
            firewall_rule: None,
            rule: None,
            external: false,
            cache: Some("MISS"),
        }
    }

    #[test]
    fn a_static_hit_is_a_record_without_a_function() {
        let r = Request { function: false, region: None, entrypoint: None, cache: Some("hit"), ..sample_request() };
        assert_eq!(r.source(), Source::Static);
        let v: serde_json::Value = serde_json::from_slice(&request_record(&r, r.source(), "production", "us-east-1")).unwrap();
        assert_eq!((v["source"].as_str(), v["proxy"]["region"].as_str(), v["proxy"]["vercelCache"].as_str()), (Some("static"), Some("iad1"), Some("HIT")));
        assert!(v.get("executionRegion").is_none() && v["proxy"].get("lambdaRegion").is_none());
    }

    #[test]
    fn a_request_is_a_record_in_vercels_shape() {
        let r = sample_request();
        let v: serde_json::Value = serde_json::from_slice(&request_record(&r, r.source(), "production", "us-east-1")).unwrap();
        assert_eq!(v["source"], "lambda");
        assert_eq!(v["deploymentId"], "d1");
        assert_eq!(v["projectId"], "shop");
        assert_eq!(v["statusCode"], 200);
        assert_eq!(v["level"], "info");
        assert_eq!(v["timestamp"], 1_700_000_000_120i64);
        assert_eq!(v["executionRegion"], "sfo1");
        assert_eq!(v["proxy"]["path"], "/api/items?page=2");
        assert_eq!(v["proxy"]["region"], "iad1");
        assert_eq!(v["proxy"]["lambdaRegion"], "sfo1");
        assert_eq!(v["proxy"]["userAgent"][0], "curl/8");
        assert_eq!(v["proxy"]["vercelCache"], "MISS");
        assert_eq!(v["proxy"]["clientIp"], "203.0.113.9");
        assert_eq!(v["proxy"]["timestamp"], 1_700_000_000_000i64);
    }

    #[test]
    fn a_request_takes_its_source_from_what_answered() {
        let mut r = sample_request();
        r.firewall = Some("deny");
        r.firewall_rule = Some("rule_1");
        assert_eq!(r.source(), Source::Firewall);
        let v: serde_json::Value = serde_json::from_slice(&request_record(&r, r.source(), "production", "us-east-1")).unwrap();
        assert_eq!((v["proxy"]["wafAction"].as_str(), v["proxy"]["wafRuleId"].as_str()), (Some("deny"), Some("rule_1")));
        r.firewall = Some("log");
        assert_eq!(r.source(), Source::Lambda, "a rule that only logs stops nothing");
        r.function = false;
        assert_eq!(r.source(), Source::Static);
        r.status = 308;
        r.rule = Some("redirects[2]");
        assert_eq!(r.source(), Source::Redirect);
        r.external = true;
        assert_eq!(r.source(), Source::External);
        r.status = 503;
        let v: serde_json::Value = serde_json::from_slice(&request_record(&r, r.source(), "preview", "us-east-1")).unwrap();
        assert_eq!((v["level"].as_str(), v["environment"].as_str()), (Some("error"), Some("preview")));
    }

    #[test]
    fn lines_are_records_with_a_level() {
        let l = Line { id: "x1", project: "shop", deployment: "d1", host: "shop-d1.apps.example.com", ts_ms: 5, request: Some("req1"), stream: "stderr", text: "Error: boom", environment: "production", source: Source::Lambda };
        let v: serde_json::Value = serde_json::from_slice(&line_record(&l)).unwrap();
        assert_eq!((v["level"].as_str(), v["type"].as_str(), v["requestId"].as_str(), v["message"].as_str()), (Some("error"), Some("stderr"), Some("req1"), Some("Error: boom")));
        // As ClickHouse reads a level (`app_logs.level`): a word alone, so `TypeError` is not one.
        assert_eq!(level_of("TypeError: boom"), "info");
        let b = Line { stream: "step", source: Source::Build, request: None, text: "Installing", ..l };
        let v: serde_json::Value = serde_json::from_slice(&line_record(&b)).unwrap();
        assert_eq!((v["source"].as_str(), v["buildId"].as_str(), v["type"].as_str()), (Some("build"), Some("d1"), Some("command")));
        assert_eq!(level_of("all fine"), "info");
        assert_eq!(level_of("Warning: slow"), "warning");
        assert_eq!(level_of("errors_seen=0"), "info", "a word, not a part of one");
        assert_eq!(level_of("Unhandled Exception"), "error");
    }

    #[test]
    fn each_drain_takes_its_own_type() {
        let mut a = drain(1);
        a.kind = Kind::Analytics;
        let a = settings_of(&a, "shop");
        assert!(a.analytics() && Source::ALL.iter().all(|&src| !a.takes(src)), "an analytics drain takes no logs");
        let l = settings_of(&drain(2), "blog");
        assert!(!l.analytics() && l.takes(Source::Lambda));
        let t = Table::new(&[target(a), target(l)], &routes(), &|_| None);
        assert_eq!(t.build_projects(), BTreeSet::from(["blog".into()]), "builds go to log drains alone");
    }

    #[test]
    fn a_page_view_is_a_record_in_vercels_analytics_shape() {
        use crate::insights::{Agent, Beacon, Place};
        let beacon = Beacon {
            kind: "event",
            host: "shop.example.com".into(),
            path: "/pricing".into(),
            route: Some("/[page]".into()),
            referrer: Some("news.ycombinator.com".into()),
            utm: [Some("hn".into()), None, Some("launch day".into()), None, None],
            event: Some("signup".into()),
            properties: BTreeMap::from([("plan".into(), "pro".into())]),
            flags: BTreeMap::new(),
            sdk: Some("@vercel/analytics/next".into()),
        };
        let agent = Agent { device: "Desktop", browser: "Chrome", os: "Mac" };
        let place = Place { project: "shop", deployment: Some("d1"), environment: "production", request_host: "shop.apps.example.com", entry: "https", region: "us-east-1", country: Some("BD"), status: 204, bytes_in: 100, bytes_out: 0, total_ms: 1 };
        let v: serde_json::Value = serde_json::from_slice(&analytics_record(&beacon, u64::MAX, &agent, &place, "production", 1_700_000_000_000)).unwrap();
        assert_eq!(v["schema"], "vercel.analytics.v2");
        assert_eq!((v["eventType"].as_str(), v["eventName"].as_str(), v["eventData"].as_str()), (Some("event"), Some("signup"), Some("{\"plan\":\"pro\"}")));
        assert_eq!(v["deviceId"].as_u64(), Some((1 << 53) - 1), "within what JavaScript reads exactly");
        assert_eq!((v["origin"].as_str(), v["path"].as_str(), v["route"].as_str()), (Some("https://shop.example.com"), Some("/pricing"), Some("/[page]")));
        assert_eq!(v["referrer"], "https://news.ycombinator.com");
        assert_eq!(v["queryParams"], "utm_source=hn&utm_campaign=launch%20day");
        assert_eq!((v["country"].as_str(), v["deviceType"].as_str(), v["clientName"].as_str(), v["osName"].as_str()), (Some("BD"), Some("desktop"), Some("Chrome"), Some("Mac")));
        assert_eq!((v["vercelEnvironment"].as_str(), v["deployment"].as_str(), v["projectId"].as_str()), (Some("production"), Some("d1"), Some("shop")));
        assert!(v.get("flags").is_none());
        let view = Beacon { kind: "view", event: None, properties: BTreeMap::new(), ..beacon };
        let v: serde_json::Value = serde_json::from_slice(&analytics_record(&view, 7, &agent, &place, "preview", 1)).unwrap();
        assert_eq!((v["eventType"].as_str(), v.get("eventName"), v["vercelEnvironment"].as_str()), (Some("pageview"), None, Some("preview")));
    }

    #[test]
    fn a_requests_lines_are_sampled_with_it() {
        assert_eq!(sample_of("req-abc"), sample_of("req-abc"));
        let kept = (0..10_000).filter(|i| sample_of(&format!("r{i}")) < 2_500).count();
        assert!((2_200..2_800).contains(&kept), "{kept}");
    }

    #[test]
    fn payloads_are_json_arrays_or_ndjson_within_a_megabyte() {
        let ob = Outbox::new();
        let stats = Stats::default();
        let rec: Arc<[u8]> = Arc::from(&b"{\"a\":1}"[..]);
        ob.push("shop", &rec, &stats);
        ob.push("blog", &rec, &stats);
        let (batch, dropped) = ob.take();
        assert_eq!((batch.len(), dropped), (2, 0));
        assert_eq!(body(Format::Json, &batch), b"[{\"a\":1},{\"a\":1}]");
        assert_eq!(body(Format::Ndjson, &batch), b"{\"a\":1}\n{\"a\":1}\n");
        assert_eq!(ob.waiting(), 0);
        // A payload stops at 1 MB; the rest waits.
        let big: Arc<[u8]> = vec![b'x'; 400 << 10].into();
        for _ in 0..3 {
            ob.push("shop", &big, &stats);
        }
        assert_eq!(ob.take().0.len(), 2);
        assert_eq!(ob.take().0.len(), 1);
        // Past the queue's room, records are dropped and counted.
        let huge: Arc<[u8]> = vec![b'x'; 9 << 20].into();
        ob.push("shop", &huge, &stats);
        ob.push("shop", &huge, &stats);
        let (batch, dropped) = ob.take();
        assert_eq!((batch.len(), dropped), (1, 1));
    }

    #[test]
    fn signatures_are_vercels() {
        // RFC 2202's and the well-known pangram's: crypto.createHmac('sha1', key).update(body).digest('hex').
        assert_eq!(signature(b"Jefe", b"what do ya want for nothing?"), "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79");
        assert_eq!(signature(b"key", b"The quick brown fox jumps over the lazy dog"), "de7c9b85b8b78aa6bc8a7a36f70a90701c9db4d9");
    }

    #[test]
    fn deliveries_are_rows() {
        let mut out = b"{\"router\":\"r\",".to_vec();
        DeliveryRow { time_ms: 1_500, drain: "d", project: "shop", records: 3, bytes: 90, sent: 40, status: 200, ok: true, ms: 12, tries: 1, dropped: 0, error: "", test: false }.write_fields(&mut out);
        out.push(b'}');
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((v["time"].as_f64(), v["ok"].as_u64(), v["project"].as_str()), (Some(1.5), Some(1), Some("shop")));
    }

    #[test]
    fn a_test_sends_a_record_of_the_drains_type() {
        let v: serde_json::Value = serde_json::from_slice(&test_record(Kind::Log, "a", "shop", "us-east-1", 9)).unwrap();
        assert_eq!((v["executionRegion"].as_str(), v["projectId"].as_str()), (Some("iad1"), Some("shop")));
        let v: serde_json::Value = serde_json::from_slice(&test_record(Kind::Analytics, "a", "shop", "us-east-1", 9)).unwrap();
        assert_eq!((v["schema"].as_str(), v["eventType"].as_str()), (Some("vercel.analytics.v2"), Some("pageview")));
    }

    #[test]
    fn a_build_line_says_its_environment() {
        let row = |json: &str| serde_json::from_str::<BuildRow>(json).unwrap();
        let building = row(r#"{"deployment":"b1","project":"shop","seq":1,"t":5,"stream":"stdout","text":"hi","r":6,"environment":"preview"}"#);
        let older = row(r#"{"deployment":"b1","project":"shop","seq":2,"t":5,"stream":"stdout","text":"hi","r":6}"#);
        let empty = Table::new(&[], &Routes::default(), &|_| None);
        assert_eq!(build_environment(&empty, &building), "preview", "not in the table yet: the line says");
        assert_eq!(build_environment(&empty, &older), "production", "nothing says: production, as before");
        let preview = Settings { preview: true, production: false, ..settings_of(&drain(1), "shop") };
        assert!(preview.keeps(build_environment(&empty, &building), sample_of("b1")) && !preview.keeps(build_environment(&empty, &older), sample_of("b1")));
    }

    #[test]
    fn builds_are_read_by_received_time() {
        let sql = builds_sql(&BTreeSet::from(["shop".into(), "o'brien".into()]), 100, 200);
        assert!(sql.contains("project IN ('o\\'brien','shop')"), "{sql}");
        assert!(sql.contains("received > fromUnixTimestamp64Milli(100) AND received <= fromUnixTimestamp64Milli(200)"));
        let lease = BuildsLease { holder: "use1/a".into(), until: 100, read_to_ms: 5 };
        assert!(!lease.open_to("usw1/b", 99, true));
        assert!(lease.open_to("use1/b", 100, true));
        assert!(!lease.open_to("usw1/b", 100, false), "away from home, it waits");
        assert!(lease.open_to("usw1/b", 100 + BUILDS_LEASE_S, false));
        assert!(BUILDS_RENEW_S < BUILDS_LEASE_S && BUILDS_RENEW_S > BUILDS_EVERY.as_secs() * 3, "renewed well before it lapses");
        assert_eq!(read_from(0, 500_000), 500_000, "a first holder starts now");
        assert!(sql.contains(", environment FROM forkrail.build_logs"), "{sql}");
        assert_eq!(read_from(450_000, 500_000), 450_000, "a lease that lapsed a moment ago goes on from where it was");
        assert_eq!(read_from(10_000, 500_000), 500_000 - BUILDS_CATCH_UP_MS, "an old one reads no further back than the catch-up");
    }
}
