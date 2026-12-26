//! A project's drains (Project Settings → Drains), as Vercel's: where the routers send its logs or
//! its Web Analytics events, within seconds (the router's `drains.rs`).
//!
//! A drain is kept on its project's routing entry (`ProjectRouting::drains`), so every router has
//! it with the table. Its signing secret and its custom headers are KMS ciphertext under the
//! install's own key (`KEY_ALIAS`, deploy/install/install-secrets.yaml), bound to the drain
//! ([`context`]): control encrypts them when they're set (the CLI's `drains.rs`), and only the
//! routers' role may decrypt with that context (deploy/install/install-roles.yaml), so the table
//! holds neither in the clear, and the dashboard, control, builds and apps can't open them.

use serde::{Deserialize, Serialize};

/// The key drains' secrets are sealed with: the install's own (its secrets in SSM use it too).
/// Control encrypts with it under [`context`]; only the routers' role decrypts with that context.
pub const KEY_ALIAS: &str = "alias/forkrail-install";
/// The encryption context's `forkrail` value every drain's ciphertext carries: what the roles'
/// policies name (control may encrypt with it, the routers decrypt).
pub const CONTEXT: &str = "drain-secret";
/// At most this many drains a project.
pub const MAX_PER_PROJECT: usize = 5;
/// A URL's, a name's and a ciphertext's longest.
pub const MAX_URL: usize = 2048;
pub const MAX_NAME: usize = 64;
pub const MAX_CIPHERTEXT: usize = 8192;
/// At most this many custom headers, each name and value at most this long.
pub const MAX_HEADERS: usize = 10;
pub const MAX_HEADER_NAME: usize = 64;
pub const MAX_HEADER_VALUE: usize = 1024;
/// A signing secret's shortest and longest.
pub const SECRET_MIN: usize = 16;
pub const SECRET_MAX: usize = 256;

/// The log sources a log drain may take (Vercel's names). `edge` is Vercel's Edge runtime: kept so
/// a drain set for it reads, though nothing here sends from it.
pub const SOURCES: [&str; 7] = ["lambda", "edge", "static", "external", "firewall", "redirect", "build"];
/// The environments a drain may take.
pub const ENVIRONMENTS: [&str; 2] = ["production", "preview"];
/// Headers a drain may not set: the request's own, and the routers'.
pub const RESERVED_HEADERS: [&str; 10] = ["host", "content-length", "content-type", "content-encoding", "transfer-encoding", "connection", "user-agent", "x-vercel-signature", "x-forkrail-signature", "x-forkrail-drain"];

/// What a drain carries: one type each, as Vercel's (`schemas`: `log` v1, `analytics` v2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Requests, functions' lines, builds' lines.
    #[default]
    Log,
    /// Page views and custom events.
    Analytics,
}

/// How a payload's records are laid out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// One JSON array of records.
    #[default]
    Json,
    /// One record a line.
    Ndjson,
}

/// A project's drain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drain {
    /// `drn_` and 16 hex digits.
    pub id: String,
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: Kind,
    /// Where it's sent: HTTPS.
    pub url: String,
    #[serde(default)]
    pub format: Format,
    /// Payloads gzipped (`content-encoding: gzip`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gzip: bool,
    /// A log drain's sources ([`SOURCES`]); none: every one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Its environments ([`ENVIRONMENTS`]); none: both.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments: Vec<String>,
    /// Percent of requests (and their lines) or of visitors kept, 1 to 100; none: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<u8>,
    /// The signing secret, KMS ciphertext (base64) under [`KEY_ALIAS`], [`context`] `secret`.
    pub secret: String,
    /// The custom headers, a JSON list of `[name, value]`, KMS ciphertext (base64), [`context`]
    /// `headers`; none: no headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<String>,
    /// Their names, for the page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header_names: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// When it was made (RFC 3339), and by whom.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// The latest test asked for: a router sends one record and writes how it went
    /// ([`test_key`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<Test>,
    /// What a newer forkrail wrote here that this one doesn't know: written back as it was.
    #[serde(flatten)]
    pub unknown: crate::unknown::Unknown,
}

/// A test asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Test {
    /// 16 hex digits.
    pub id: String,
    /// When (Unix ms): a router leaves one older than two minutes alone.
    pub at_ms: u64,
}

/// What KMS binds a drain's secret and headers to: the drain (its id is random, and stays its own
/// when its project is renamed) and which of the two it is, so a ciphertext opens as nothing else.
pub fn context(drain: &str, part: &str) -> [(&'static str, String); 3] {
    [("forkrail", CONTEXT.to_owned()), ("drain", drain.to_owned()), ("part", part.to_owned())]
}

/// Where a router writes how a test went (the state bucket): claimed first by whichever router
/// writes it first. The bucket's lifecycle deletes it a day later (the installer's
/// `bucket_rules`).
pub fn test_key(drain: &str, test: &str) -> String {
    format!("state/spend/drain-tests/{drain}/{test}.json")
}

/// How a test went, as a router writes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    /// The router that took it.
    pub router: String,
    /// Not yet sent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    #[serde(default)]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub ms: u64,
    #[serde(default)]
    pub at_ms: u64,
}

/// Why `url` can't be a drain's endpoint, if it can't: it must be HTTPS to a public name (the
/// routers also send only to public addresses whatever the name resolves to).
pub fn url_problem(url: &str) -> Option<&'static str> {
    if url.len() > MAX_URL {
        return Some("the URL is too long");
    }
    let Some(rest) = url.strip_prefix("https://") else { return Some("the URL must start with https://") };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Some("no user or password in the URL");
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.rsplit_once(':').map_or(authority, |(h, port)| if port.bytes().all(|b| b.is_ascii_digit()) { h } else { authority }),
    }
    .to_ascii_lowercase();
    if host.is_empty() || url.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
        return Some("not a URL");
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return (!is_public(ip)).then_some("a private address");
    }
    if !host.contains('.') || host.ends_with(".internal") || host.ends_with(".local") || host.ends_with(".localhost") || host == "localhost" {
        return Some("not a public name");
    }
    None
}

/// Whether `ip` is on the public internet, as the routers' `proxy::is_public` (keep the two in
/// step) decides when they connect: not this machine, a private or shared network, link-local (the instance metadata
/// service), multicast or reserved, nor one of those inside an IPv6 address (mapped, NAT64, 6to4).
pub fn is_public(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    let v4 = |v4: Ipv4Addr| {
        let [a, b, c, _] = v4.octets();
        !(a == 0
            || a == 10
            || a == 127
            || (a == 169 && b == 254)
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 100 && (64..=127).contains(&b))
            || (a == 192 && b == 0 && c == 0)
            || (a == 198 && (b == 18 || b == 19))
            || a >= 224)
    };
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return v4(mapped);
            }
            let s = ip.segments();
            let embedded = |hi: u16, lo: u16| v4(Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8));
            if s[0] == 0x64 && s[1] == 0xff9b {
                return embedded(s[6], s[7]);
            }
            if s[0] == 0x2002 {
                return embedded(s[1], s[2]);
            }
            !(s[..6].iter().all(|&x| x == 0)
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xff00) == 0xff00
                || (s[0] == 0x2001 && s[1] < 0x0200)
                || (s[0] == 0x2001 && s[1] == 0x0db8))
        }
    }
}

/// Where `url` sends to, as `host:port` in lower case (443 when no port is given). A drain's header
/// values go only there: they must be given again before the drain may send to another origin.
pub fn origin(url: &str) -> String {
    let rest = url.trim().strip_prefix("https://").unwrap_or(url.trim());
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default().to_ascii_lowercase();
    let has_port = match authority.rfind(']') {
        Some(end) => authority[end..].contains(':'),
        None => authority.contains(':'),
    };
    if has_port { authority } else { format!("{authority}:443") }
}

/// Why `(name, value)` can't be a custom header, if it can't.
pub fn header_problem(name: &str, value: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.len() > MAX_HEADER_NAME || !lower.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
        return Some(format!("header name {name:?}: letters, digits, - and _"));
    }
    if RESERVED_HEADERS.contains(&lower.as_str()) {
        return Some(format!("{lower} is set by Forkrail"));
    }
    if value.len() > MAX_HEADER_VALUE || value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return Some(format!("header {lower}'s value is too long or has a line break"));
    }
    None
}

impl Drain {
    /// Whether it's set as a project's may be.
    pub fn validate(&self) -> Result<(), String> {
        let id_ok = self.id.strip_prefix("drn_").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if !id_ok {
            return Err(format!("drain id {:?}", self.id));
        }
        if self.name.trim().is_empty() || self.name.len() > MAX_NAME {
            return Err(format!("drain {}: a name of 1 to {MAX_NAME} characters", self.id));
        }
        if let Some(why) = url_problem(&self.url) {
            return Err(format!("drain {}: {why}", self.id));
        }
        if let Some(s) = self.sources.iter().find(|s| !SOURCES.contains(&s.as_str())) {
            return Err(format!("drain {}: no source {s:?}", self.id));
        }
        if self.kind == Kind::Analytics && !self.sources.is_empty() {
            return Err(format!("drain {}: a Web Analytics drain has no sources", self.id));
        }
        if let Some(e) = self.environments.iter().find(|e| !ENVIRONMENTS.contains(&e.as_str())) {
            return Err(format!("drain {}: no environment {e:?}", self.id));
        }
        if self.sample.is_some_and(|p| !(1..=100).contains(&p)) {
            return Err(format!("drain {}: sampling from 1 to 100 percent", self.id));
        }
        if self.secret.is_empty() || self.secret.len() > MAX_CIPHERTEXT || self.headers.as_ref().is_some_and(|h| h.is_empty() || h.len() > MAX_CIPHERTEXT) {
            return Err(format!("drain {}: its secret or headers", self.id));
        }
        if self.header_names.len() > MAX_HEADERS {
            return Err(format!("drain {}: at most {MAX_HEADERS} headers", self.id));
        }
        if let Some(t) = &self.test
            && (t.id.len() != 16 || !t.id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(format!("drain {}: test id", self.id));
        }
        Ok(())
    }

    /// Whether it takes `environment`.
    pub fn takes_environment(&self, environment: &str) -> bool {
        self.environments.is_empty() || self.environments.iter().any(|e| e == environment)
    }
}

/// Whether a project's drains are as they may be: each valid, ids unique, at most
/// [`MAX_PER_PROJECT`].
pub fn validate(project: &str, drains: &[Drain]) -> Result<(), String> {
    if drains.len() > MAX_PER_PROJECT {
        return Err(format!("project {project}: at most {MAX_PER_PROJECT} drains"));
    }
    let mut ids = std::collections::HashSet::new();
    for d in drains {
        d.validate().map_err(|e| format!("project {project}: {e}"))?;
        if !ids.insert(&d.id) {
            return Err(format!("project {project}: drain {} twice", d.id));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain() -> Drain {
        Drain { id: "drn_0123456789abcdef".into(), name: "Datadog".into(), url: "https://http-intake.logs.datadoghq.com/api/v2/logs".into(), secret: "Y2lwaGVy".into(), ..Default::default() }
    }

    #[test]
    fn a_drain_is_checked_before_it_is_kept() {
        assert!(drain().validate().is_ok());
        let with = |f: &dyn Fn(&mut Drain)| {
            let mut d = drain();
            f(&mut d);
            d.validate()
        };
        assert!(with(&|d| d.id = "drn_x".into()).is_err());
        assert!(with(&|d| d.name = " ".into()).is_err());
        assert!(with(&|d| d.url = "http://example.com".into()).is_err());
        assert!(with(&|d| d.sources = vec!["lambda".into(), "build".into()]).is_ok());
        assert!(with(&|d| d.sources = vec!["traces".into()]).is_err());
        assert!(with(&|d| {
            d.kind = Kind::Analytics;
            d.sources = vec!["lambda".into()];
        })
        .is_err());
        assert!(with(&|d| d.environments = vec!["development".into()]).is_err());
        assert!(with(&|d| d.sample = Some(0)).is_err());
        assert!(with(&|d| d.sample = Some(25)).is_ok());
        assert!(with(&|d| d.secret.clear()).is_err());
        assert!(with(&|d| d.test = Some(Test { id: "0123456789abcdef".into(), at_ms: 1 })).is_ok());
        assert!(with(&|d| d.test = Some(Test { id: "../x".into(), at_ms: 1 })).is_err());
        let six: Vec<Drain> = (0..6).map(|i| Drain { id: format!("drn_{i:016x}"), ..drain() }).collect();
        assert!(validate("shop", &six[..5]).is_ok());
        assert!(validate("shop", &six).is_err());
        assert!(validate("shop", &[drain(), drain()]).is_err(), "an id once");
    }

    #[test]
    fn endpoints_are_public_https() {
        assert_eq!(url_problem("https://in.logs.betterstack.com/?source_token=abc"), None);
        assert_eq!(url_problem("https://logs.example.com:8443/x"), None);
        assert!(url_problem("http://example.com").is_some());
        assert!(url_problem("https://10.0.0.5/in").is_some());
        assert!(url_problem("https://169.254.169.254/latest").is_some());
        assert!(url_problem("https://100.64.0.1/").is_some());
        assert!(url_problem("https://[::1]/in").is_some());
        assert!(url_problem("https://[fd00::1]:443/in").is_some());
        assert!(url_problem("https://[fe80::1]/in").is_some());
        assert!(url_problem("https://localhost/in").is_some());
        assert!(url_problem("https://metadata.internal/").is_some());
        assert!(url_problem("https://user:pw@example.com/").is_some());
        assert!(url_problem("https://exa mple.com/").is_some());
        assert_eq!(url_problem("https://8.8.8.8/"), None);
        assert_eq!(url_problem("https://[2606:4700:4700::1111]/"), None);
        assert_eq!(origin("https://Logs.Example.com/in?x=1"), "logs.example.com:443");
        assert_eq!(origin("https://logs.example.com:443/other"), "logs.example.com:443");
        assert_eq!(origin("https://logs.example.com:8443"), "logs.example.com:8443");
        assert_eq!(origin("https://[2606:4700::1]/in"), "[2606:4700::1]:443");
        assert_eq!(origin("https://[2606:4700::1]:8443/in"), "[2606:4700::1]:8443");
        // What the routers refuse when connecting is refused when saving too.
        for inside in ["198.18.0.1", "224.0.0.1", "0.1.2.3", "[::ffff:169.254.169.254]", "[64:ff9b::a9fe:a9fe]", "[2002:a9fe:a9fe::1]", "[::a00:1]", "[ff02::1]", "[2001:db8::1]"] {
            assert!(url_problem(&format!("https://{inside}/in")).is_some(), "{inside}");
        }
    }

    #[test]
    fn headers_are_the_projects_but_ours() {
        assert_eq!(header_problem("DD-API-KEY", "abc"), None);
        assert_eq!(header_problem("Authorization", "Bearer abc"), None);
        assert!(header_problem("X-Vercel-Signature", "x").is_some());
        assert!(header_problem("Host", "evil").is_some());
        assert!(header_problem("X-Bad Name", "x").is_some());
        assert!(header_problem("X-Ok", "line\r\nbreak").is_some());
    }

    #[test]
    fn it_reads_back_as_written() {
        let mut d = drain();
        d.kind = Kind::Analytics;
        d.format = Format::Ndjson;
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!((v["type"].as_str(), v["format"].as_str()), (Some("analytics"), Some("ndjson")));
        assert!(v.get("gzip").is_none() && v.get("paused").is_none(), "defaults are left out");
        assert_eq!(serde_json::from_value::<Drain>(v).unwrap(), d);
        assert_eq!(test_key("drn_1", "ab"), "state/spend/drain-tests/drn_1/ab.json");
        // A field a newer forkrail added is written back as it was.
        let newer = serde_json::json!({"id": d.id, "name": "x", "url": d.url, "secret": "c", "retry": {"max": 9}});
        let read: Drain = serde_json::from_value(newer.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap()["retry"], newer["retry"]);
    }

    #[test]
    fn secrets_are_bound_to_their_drain() {
        let c = context("drn_1", "secret");
        assert_eq!(c[0], ("forkrail", CONTEXT.to_owned()));
        assert_eq!((c[1].1.as_str(), c[2].1.as_str()), ("drn_1", "secret"));
    }
}
