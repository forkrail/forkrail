//! A project's drains (Project Settings → Drains in the dashboard, `forkrail drains`), kept on its
//! routing entry (forkrail-common `drains`), where every router reads them with the table and
//! sends what they say (the router's `drains.rs`).
//!
//! Control encrypts a drain's signing secret and custom headers with the install's key as they're
//! set, bound to the drain, and keeps only the ciphertext: what is listed never holds them, and a
//! secret is shown once, when it's made. Only the routers' role may decrypt under that binding. A
//! test is asked for on the drain itself; a router sends it and writes how it went beside the
//! routers' other state (`drains::test_key`), which `Tested` reads back.

use anyhow::{Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use forkrail_common::drains::{self as d, Drain, Format, Kind, Test, TestResult};
use forkrail_common::routes::Routes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::deploy::{Ctx, check_project};
use crate::state::{self, Project, ROUTES_KEY, now_ms, now_rfc3339};

/// A test older than this has no answer to wait for: the routers leave it.
pub const TEST_FRESH_MS: u64 = 120_000;

/// A custom header, as the page sends it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: String,
}

/// What may be asked of a project's drains.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DrainsOp {
    /// Its drains, without their secrets.
    List { project: String },
    /// A new drain; its secret, made when none is given, is in the answer this once.
    Create {
        project: String,
        name: String,
        #[serde(rename = "type", default)]
        kind: Kind,
        url: String,
        #[serde(default)]
        format: Format,
        #[serde(default)]
        gzip: bool,
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default)]
        environments: Vec<String>,
        #[serde(default)]
        sample: Option<u8>,
        #[serde(default)]
        secret: Option<String>,
        #[serde(default)]
        headers: Vec<Header>,
    },
    /// Change what's given; `headers` replaces them all; `secret` sets a new one.
    Update {
        project: String,
        id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        format: Option<Format>,
        #[serde(default)]
        gzip: Option<bool>,
        #[serde(default)]
        sources: Option<Vec<String>>,
        #[serde(default)]
        environments: Option<Vec<String>>,
        /// 100 for all.
        #[serde(default)]
        sample: Option<u8>,
        #[serde(default)]
        paused: Option<bool>,
        #[serde(default)]
        secret: Option<String>,
        #[serde(default)]
        headers: Option<Vec<Header>>,
    },
    Delete { project: String, id: String },
    /// Send it one record now; the answer's `test` is what `Tested` takes.
    Test { project: String, id: String },
    /// How that test went: `pending` until a router has sent it.
    Tested { project: String, id: String, test: String },
}

/// Never a secret or a header's value, whoever prints it.
impl std::fmt::Debug for DrainsOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DrainsOp::{} {{ project: {:?}, id: {:?} }}", self.name(), self.project(), self.id())
    }
}

impl DrainsOp {
    pub fn name(&self) -> &'static str {
        match self {
            DrainsOp::List { .. } => "list",
            DrainsOp::Create { .. } => "create",
            DrainsOp::Update { .. } => "update",
            DrainsOp::Delete { .. } => "delete",
            DrainsOp::Test { .. } => "test",
            DrainsOp::Tested { .. } => "tested",
        }
    }

    pub fn changes(&self) -> bool {
        !matches!(self, DrainsOp::List { .. } | DrainsOp::Tested { .. })
    }

    pub fn project(&self) -> &str {
        match self {
            DrainsOp::List { project }
            | DrainsOp::Create { project, .. }
            | DrainsOp::Update { project, .. }
            | DrainsOp::Delete { project, .. }
            | DrainsOp::Test { project, .. }
            | DrainsOp::Tested { project, .. } => project,
        }
    }

    /// The same op on `project` (a renamed project's id, say).
    pub fn with_project(mut self, to: String) -> Self {
        match &mut self {
            DrainsOp::List { project }
            | DrainsOp::Create { project, .. }
            | DrainsOp::Update { project, .. }
            | DrainsOp::Delete { project, .. }
            | DrainsOp::Test { project, .. }
            | DrainsOp::Tested { project, .. } => *project = to,
        }
        self
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            DrainsOp::Update { id, .. } | DrainsOp::Delete { id, .. } | DrainsOp::Test { id, .. } | DrainsOp::Tested { id, .. } => Some(id),
            _ => None,
        }
    }
}

pub async fn run(ctx: &Ctx, op: DrainsOp, actor: Option<&str>) -> Result<Value> {
    check_project(op.project())?;
    if let Some(id) = op.id()
        && !id.strip_prefix("drn_").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        bail!("{id:?} isn't a drain's id");
    }
    match op {
        DrainsOp::List { project } => {
            let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
            let drains = routes.projects.get(&project).map(|p| p.drains.clone()).unwrap_or_default();
            // None at all: a project without drains, or a name that's no project's.
            if drains.is_empty() && ctx.store.get_value::<Project>(&state::project_key(&project)).await?.is_none() {
                bail!("there's no project {project}");
            }
            Ok(json!({"drains": drains.iter().map(view).collect::<Vec<_>>()}))
        }
        DrainsOp::Create { project, name, kind, url, format, gzip, sources, environments, sample, secret, headers } => {
            // A project of this install: its routing entry may not be there yet.
            if ctx.store.get_value::<Project>(&state::project_key(&project)).await?.is_none() {
                bail!("there's no project {project}");
            }
            let id = format!("drn_{}", forkrail_common::random_hex(8));
            let secret = match secret {
                Some(s) => checked_secret(s)?,
                None => forkrail_common::random_hex(24),
            };
            let (headers_ct, header_names) = sealed_headers(ctx, &id, &headers).await?;
            let drain = Drain {
                id: id.clone(),
                name: name.trim().to_owned(),
                kind,
                url: url.trim().to_owned(),
                format,
                gzip,
                sources: if kind == Kind::Analytics { Vec::new() } else { normalized(sources) },
                environments: normalized(environments),
                sample: sample.filter(|&p| p < 100),
                secret: seal(ctx, &id, "secret", secret.as_bytes()).await?,
                headers: headers_ct,
                header_names,
                paused: false,
                created_at: now_rfc3339(),
                created_by: actor.map(str::to_owned),
                // A new drain is tested at once, as Vercel's are.
                test: Some(Test { id: forkrail_common::random_hex(8), at_ms: now_ms() }),
                unknown: Default::default(),
            };
            drain.validate().map_err(anyhow::Error::msg)?;
            let kept = drain.clone();
            crate::edge::update_routes(ctx, |routes| {
                let mut routes = routes.unwrap_or_default();
                let entry = routes.projects.entry(project.clone()).or_default();
                if entry.drains.len() >= d::MAX_PER_PROJECT {
                    bail!("a project has at most {} drains", d::MAX_PER_PROJECT);
                }
                entry.drains.push(kept.clone());
                d::validate(&project, &entry.drains).map_err(anyhow::Error::msg)?;
                Ok(routes)
            })
            .await?;
            Ok(json!({"drain": view(&drain), "secret": secret}))
        }
        DrainsOp::Update { project, id, name, url, format, gzip, sources, environments, sample, paused, secret, headers } => {
            let secret_ct = match secret {
                Some(s) => Some(seal(ctx, &id, "secret", checked_secret(s)?.as_bytes()).await?),
                None => None,
            };
            let headers_ct = match &headers {
                Some(h) => Some(sealed_headers(ctx, &id, h).await?),
                None => None,
            };
            let mut changed = None;
            crate::edge::update_routes(ctx, |routes| {
                let mut routes = routes.unwrap_or_default();
                let entry = routes.projects.get_mut(&project);
                let Some(entry) = entry else { bail!("no drain {id} in {project}") };
                let Some(drain) = entry.drains.iter_mut().find(|d| d.id == id) else { bail!("no drain {id} in {project}") };
                if let Some(n) = &name {
                    drain.name = n.trim().to_owned();
                }
                if let Some(u) = &url {
                    headers_stay(drain, u, headers_ct.is_some())?;
                    drain.url = u.trim().to_owned();
                }
                if let Some(f) = format {
                    drain.format = f;
                }
                if let Some(g) = gzip {
                    drain.gzip = g;
                }
                if let Some(s) = &sources {
                    drain.sources = normalized(s.clone());
                }
                if let Some(e) = &environments {
                    drain.environments = normalized(e.clone());
                }
                if let Some(p) = sample {
                    drain.sample = Some(p).filter(|&p| p < 100);
                }
                if let Some(p) = paused {
                    drain.paused = p;
                }
                if let Some(ct) = &secret_ct {
                    drain.secret = ct.clone();
                }
                if let Some((ct, names)) = &headers_ct {
                    drain.headers = ct.clone();
                    drain.header_names = names.clone();
                }
                changed = Some(drain.clone());
                d::validate(&project, &entry.drains).map_err(anyhow::Error::msg)?;
                Ok(routes)
            })
            .await?;
            Ok(json!({"drain": changed.as_ref().map(view)}))
        }
        DrainsOp::Delete { project, id } => {
            let mut found = false;
            crate::edge::update_routes(ctx, |routes| {
                let mut routes = routes.unwrap_or_default();
                if let Some(entry) = routes.projects.get_mut(&project) {
                    let before = entry.drains.len();
                    entry.drains.retain(|d| d.id != id);
                    found = entry.drains.len() < before;
                    if entry.is_empty() && entry.unknown.is_empty() {
                        routes.projects.remove(&project);
                    }
                }
                Ok(routes)
            })
            .await?;
            if !found {
                bail!("no drain {id} in {project}");
            }
            Ok(json!({"deleted": id}))
        }
        DrainsOp::Test { project, id } => {
            let test = Test { id: forkrail_common::random_hex(8), at_ms: now_ms() };
            let asked = test.clone();
            crate::edge::update_routes(ctx, |routes| {
                let mut routes = routes.unwrap_or_default();
                let drain = routes.projects.get_mut(&project).and_then(|p| p.drains.iter_mut().find(|d| d.id == id));
                let Some(drain) = drain else { bail!("no drain {id} in {project}") };
                drain.test = Some(asked.clone());
                Ok(routes)
            })
            .await?;
            Ok(json!({"test": test.id}))
        }
        DrainsOp::Tested { project, id, test } => {
            if test.len() != 16 || !test.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("{test:?} isn't a test");
            }
            // Only a test of this project's drain: another's drain's test file reads as none.
            let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
            let asked = routes.projects.get(&project).and_then(|p| p.drains.iter().find(|d| d.id == id)).and_then(|d| d.test.clone());
            let Some(asked) = asked.filter(|t| t.id == test) else { return Ok(json!({"pending": false, "ok": false, "error": "this test was replaced by a newer one"})) };
            match ctx.store.get_bytes(&d::test_key(&id, &test)).await? {
                Some(bytes) => {
                    let r: TestResult = serde_json::from_slice(&bytes).unwrap_or_default();
                    Ok(json!({"pending": r.pending, "ok": r.ok, "status": r.status, "error": r.error, "ms": r.ms, "at": r.at_ms}))
                }
                None if now_ms().saturating_sub(asked.at_ms) > TEST_FRESH_MS => Ok(json!({"pending": false, "ok": false, "error": "no router took the test: are the routers on a release with drains?"})),
                None => Ok(json!({"pending": true})),
            }
        }
    }
}

/// A drain as it's listed: no ciphertext.
fn view(d: &Drain) -> Value {
    json!({
        "id": d.id, "name": d.name, "type": d.kind, "url": d.url, "format": d.format, "gzip": d.gzip,
        "sources": d.sources, "environments": d.environments, "sample": d.sample.unwrap_or(100),
        "headers": d.header_names, "paused": d.paused, "created_at": d.created_at, "created_by": d.created_by,
        "test": d.test.as_ref().map(|t| json!({"id": t.id, "at": t.at_ms})),
    })
}

fn normalized(mut list: Vec<String>) -> Vec<String> {
    list.iter_mut().for_each(|s| *s = s.trim().to_ascii_lowercase());
    list.sort();
    list.dedup();
    list
}

fn checked_secret(s: String) -> Result<String> {
    let s = s.trim().to_owned();
    if !(d::SECRET_MIN..=d::SECRET_MAX).contains(&s.len()) || s.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        bail!("a signing secret is {} to {} characters, without spaces", d::SECRET_MIN, d::SECRET_MAX);
    }
    Ok(s)
}

/// The headers sealed, and their names; none for none.
/// Whether `drain` may send to `url` with the header values it has. They (an API key, usually)
/// were given for its endpoint and never follow the drain to another host unless given again, or
/// whoever may edit a drain could read a key they were never shown.
fn headers_stay(drain: &d::Drain, url: &str, replaced: bool) -> Result<()> {
    if drain.headers.is_some() && !replaced && d::origin(url) != d::origin(&drain.url) {
        bail!("header values go only to the host they were added for: give them again (or none) to send to {}", d::origin(url));
    }
    Ok(())
}

async fn sealed_headers(ctx: &Ctx, id: &str, headers: &[Header]) -> Result<(Option<String>, Vec<String>)> {
    if headers.len() > d::MAX_HEADERS {
        bail!("at most {} headers", d::MAX_HEADERS);
    }
    let pairs = header_pairs(headers)?;
    if pairs.is_empty() {
        return Ok((None, Vec::new()));
    }
    let names = pairs.iter().map(|(n, _)| n.clone()).collect();
    Ok((Some(seal(ctx, id, "headers", &serde_json::to_vec(&pairs)?).await?), names))
}

/// The headers as they're sealed: checked, names in lower case, each once.
fn header_pairs(headers: &[Header]) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::with_capacity(headers.len());
    for h in headers {
        if let Some(why) = d::header_problem(&h.name, &h.value) {
            bail!("{why}");
        }
        pairs.push((h.name.trim().to_ascii_lowercase(), h.value.trim().to_owned()));
    }
    pairs.sort();
    pairs.dedup_by(|a, b| a.0 == b.0);
    Ok(pairs)
}

/// `plain` encrypted with the install's key for drain `id`'s `part`, as base64.
async fn seal(ctx: &Ctx, id: &str, part: &str, plain: &[u8]) -> Result<String> {
    // The key is in the install's home region, where the routers open what it sealed.
    let config = aws_sdk_kms::config::Builder::from(&ctx.config).region(aws_config::Region::new(ctx.install.home_region.clone())).build();
    let mut ask = aws_sdk_kms::Client::from_conf(config).encrypt().key_id(d::KEY_ALIAS).plaintext(aws_sdk_kms::primitives::Blob::new(plain));
    for (k, v) in d::context(id, part) {
        ask = ask.encryption_context(k, v);
    }
    let out = ask.send().await.map_err(|e| anyhow::anyhow!("sealing the drain's {part}: {}", aws_sdk_kms::error::DisplayErrorContext(&e)))?;
    let Some(blob) = out.ciphertext_blob() else { bail!("sealing the drain's {part}: KMS gave nothing") };
    Ok(STANDARD.encode(blob.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_read_as_the_page_sends_them() {
        let op: DrainsOp = serde_json::from_value(json!({"op": "create", "project": "shop", "name": "Axiom", "type": "analytics", "url": "https://api.axiom.co/v1/datasets/x/ingest", "format": "ndjson", "sample": 50, "headers": [{"name": "Authorization", "value": "Bearer t0ps3cret"}]})).unwrap();
        assert!(matches!(&op, DrainsOp::Create { kind: Kind::Analytics, format: Format::Ndjson, sample: Some(50), .. }));
        assert!(op.changes());
        assert_eq!((op.name(), op.project(), op.id()), ("create", "shop", None));
        assert!(!format!("{op:?}").contains("t0ps3cret"), "a header's value is never printed");
        let op: DrainsOp = serde_json::from_value(json!({"op": "update", "project": "shop", "id": "drn_0123456789abcdef", "paused": true, "secret": "0123456789abcdefXYZ"})).unwrap();
        assert!(op.changes());
        assert!(!format!("{op:?}").contains("XYZ"), "nor a secret");
        let op: DrainsOp = serde_json::from_value(json!({"op": "tested", "project": "shop", "id": "drn_0123456789abcdef", "test": "0123456789abcdef"})).unwrap();
        assert!(!op.changes());
        assert_eq!(op.id(), Some("drn_0123456789abcdef"));
        assert_eq!(op.with_project("shop-2".into()).project(), "shop-2");
    }

    #[test]
    fn what_is_listed_never_holds_ciphertext() {
        let drain = Drain { id: "drn_0123456789abcdef".into(), name: "x".into(), url: "https://x.example.com".into(), secret: "CIPHER".into(), headers: Some("HEADERS".into()), header_names: vec!["authorization".into()], ..Default::default() };
        let v = view(&drain).to_string();
        assert!(!v.contains("CIPHER") && !v.contains("HEADERS"), "{v}");
        assert!(v.contains("authorization") && v.contains("\"sample\":100"));
    }

    #[test]
    fn header_values_never_follow_a_drain_to_another_host() {
        let drain = Drain { id: "drn_0123456789abcdef".into(), url: "https://http-intake.logs.example.com/api/v2/logs".into(), headers: Some("SEALED".into()), header_names: vec!["dd-api-key".into()], ..Default::default() };
        assert!(headers_stay(&drain, "https://HTTP-intake.logs.example.com:443/api/v2/logs?ddsource=x", false).is_ok(), "the same host");
        assert!(headers_stay(&drain, "https://collector.attacker.example/in", false).is_err(), "another host");
        assert!(headers_stay(&drain, "https://http-intake.logs.example.com:8443/api", false).is_err(), "another port");
        assert!(headers_stay(&drain, "https://collector.attacker.example/in", true).is_ok(), "given again for it");
        assert!(headers_stay(&Drain { headers: None, ..drain }, "https://collector.attacker.example/in", false).is_ok(), "none to follow");
    }

    #[test]
    fn secrets_headers_and_lists_are_tidied() {
        assert!(checked_secret("short".into()).is_err());
        assert!(checked_secret("has a space in it ok".into()).is_err());
        assert_eq!(checked_secret("  0123456789abcdef  ".into()).unwrap(), "0123456789abcdef");
        assert_eq!(normalized(vec!["Lambda".into(), "build".into(), "lambda".into()]), ["build", "lambda"]);
        let h = |n: &str, v: &str| Header { name: n.into(), value: v.into() };
        assert_eq!(header_pairs(&[h("DD-API-KEY", " k "), h("dd-api-key", "again")]).unwrap(), [("dd-api-key".to_owned(), "again".to_owned())]);
        assert!(header_pairs(&[h("Host", "evil.example")]).is_err(), "the request's own");
        assert!(header_pairs(&[h("X-Vercel-Signature", "forged")]).is_err(), "the routers' own");
        assert!(header_pairs(&[h("X-Ok", "a\r\nInjected: 1")]).is_err(), "no line breaks");
    }
}
