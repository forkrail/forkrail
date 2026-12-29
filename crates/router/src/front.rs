//! Requests that come through CloudFront (`FORKRAIL_CLOUDFRONT_SECRET`), for installs that put a
//! CloudFront distribution in front of their routers. Off by default: without a secret nothing
//! is trusted, but the edge headers are still taken off: a client must not be able to hand an
//! app a made-up viewer on an install that has no distribution at all.
//!
//! The distribution has one origin, the routers' own name (`origin.forkrail.com`), so every app
//! shares the same warm connections from each edge. Its viewer-request function puts the viewer's
//! `Host` in `x-forkrail-host`, their address in `x-forkrail-viewer` and their JA4 (where the
//! function sees it) in `x-forkrail-ja4`, and `x-forkrail-no-ua` when they sent no `User-Agent`
//! (CloudFront then sends `Amazon CloudFront`, which the router takes off), each set on every
//! request whatever the viewer sent; the origin has a custom header with the secret. CloudFront's own `CloudFront-Viewer-Address` and
//! `CloudFront-Viewer-JA4-Fingerprint` are read where the origin request policy passes them.
//!
//! A request is CloudFront's only when it carries the secret and comes from one of CloudFront's
//! origin-facing addresses (AWS's `ip-ranges.json`, `CLOUDFRONT_ORIGIN_FACING`; until the list is
//! first read, the secret alone). Then, before the shield or anything else looks at it, the
//! router reads it as the viewer's: their address, the host they asked for and their fingerprint.
//! Its connections aren't held to one address's connection limit (an edge carries many viewers)
//! and stay open while idle as long as CloudFront keeps them (`IDLE`).
//!
//! Whether it's CloudFront's or not, the secret, the copied headers and every `cloudfront-*`
//! header are taken off, so an app sees what it sees on a direct request, and nobody can pass a
//! made-up viewer to it.
//!
//! The ranges are kept like the crawler lists (`bots.rs`): saved in `FORKRAIL_BOTS_DIR`, read
//! again once a day.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use forkrail_common::firewall::{Cidr, IpSet};
use hyper::header::{HOST, HeaderValue, USER_AGENT};
use hyper::{Request, Uri};
use tracing::{info, warn};

/// The secret CloudFront sends as a custom origin header.
pub const SECRET_HEADER: &str = "x-forkrail-origin-secret";
/// The viewer's `Host`, copied by the distribution's viewer-request function.
pub const HOST_HEADER: &str = "x-forkrail-host";
/// The viewer's address (`event.viewer.ip`), set the same way.
pub const VIEWER_HEADER: &str = "x-forkrail-viewer";
/// The viewer's JA4 fingerprint, copied the same way.
pub const JA4_HEADER: &str = "x-forkrail-ja4";
/// Set by the function when the viewer sent no `User-Agent`: CloudFront then sends its own.
pub const NO_UA_HEADER: &str = "x-forkrail-no-ua";
/// The `User-Agent` CloudFront sends for a viewer that sent none.
const EDGE_UA: &str = "Amazon CloudFront";
const VIEWER_ADDRESS: &str = "cloudfront-viewer-address";
const VIEWER_JA4: &str = "cloudfront-viewer-ja4-fingerprint";
/// CloudFront's id for the request, as its logs name it.
pub const EDGE_ID: &str = "x-amz-cf-id";

/// How long an idle HTTP/1 connection from CloudFront is kept: past the longest keep-alive a
/// distribution can ask for (300 s), so CloudFront is always the one that closes it.
pub const IDLE: Duration = Duration::from_secs(310);
/// The shortest secret taken.
const MIN_SECRET: usize = 32;

pub const RANGES_URL: &str = "https://ip-ranges.amazonaws.com/ip-ranges.json";
const FILE: &str = "cloudfront.json";
const EVERY: Duration = Duration::from_secs(24 * 3600);
const RETRY: Duration = Duration::from_secs(3600);
/// `ip-ranges.json` is 2.8 MB (December 2026) and grows.
const MAX_BYTES: usize = 32 << 20;

/// What a request through CloudFront says of its viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    /// The viewer's address, and port where CloudFront said it (0 where not).
    pub addr: SocketAddr,
    /// CloudFront's id for the request (`x-amz-cf-id`).
    pub edge_id: Option<String>,
}

/// Which request this is on its connection, from 1: whether an edge's connection is reused.
#[derive(Debug, Clone, Copy)]
pub struct ConnSeq(pub u32);

#[derive(Default)]
pub struct Front {
    /// None: off.
    secret: Option<Vec<u8>>,
    edges: RwLock<Arc<IpSet<()>>>,
}

impl Front {
    /// On, with `secret`; None if it's too short to be one.
    pub fn new(secret: &str) -> Option<Self> {
        let secret = secret.trim();
        (secret.len() >= MIN_SECRET && secret.bytes().all(|b| b.is_ascii_graphic())).then(|| Self { secret: Some(secret.as_bytes().to_vec()), edges: RwLock::default() })
    }

    pub fn enabled(&self) -> bool {
        self.secret.is_some()
    }

    /// Whether `ip` is one of CloudFront's origin-facing addresses (false while off, or before
    /// the list is read).
    pub fn is_edge(&self, ip: IpAddr) -> bool {
        if !self.enabled() {
            return false;
        }
        let edges = self.edges.read().unwrap().clone();
        !edges.is_empty() && edges.contains(ip.to_canonical())
    }

    /// Whether a request from `ip` with the secret is taken as CloudFront's.
    fn from_an_edge(&self, ip: IpAddr) -> bool {
        let edges = self.edges.read().unwrap().clone();
        edges.is_empty() || edges.contains(ip.to_canonical())
    }

    /// Whether CloudFront sent `req`: it carries the secret, from one of CloudFront's addresses.
    /// Asked before `take` takes the secret off.
    pub fn sent<B>(&self, req: &Request<B>, peer: SocketAddr) -> bool {
        let Some(secret) = self.secret.as_deref() else { return false };
        req.headers().get(SECRET_HEADER).is_some_and(|p| constant_time_eq(p.as_bytes(), secret)) && self.from_an_edge(peer.ip())
    }

    /// The host a request's viewer asked for, as `take` will put it back: only on a request
    /// proven to be CloudFront's (the secret, from one of its addresses, with the viewer's
    /// address), asked before `take`. None for anyone else's, whatever `x-forkrail-host` it sends.
    pub fn viewer_host_of<B>(&self, req: &Request<B>, peer: SocketAddr) -> Option<String> {
        if !self.sent(req, peer) {
            return None;
        }
        let headers = req.headers();
        let viewer = headers.get(VIEWER_HEADER).and_then(|v| v.to_str().ok()?.trim().parse::<IpAddr>().ok()).is_some()
            || headers.get(VIEWER_ADDRESS).and_then(|v| viewer_address(v.to_str().ok()?)).is_some();
        if !viewer {
            return None;
        }
        headers.get(HOST_HEADER)?.to_str().ok().and_then(viewer_host)
    }

    /// The viewer of a request through CloudFront, with its host and JA4 put back as the viewer
    /// sent them; None for anyone else's. Either way the edge's headers are taken off.
    pub fn take<B>(&self, req: &mut Request<B>, peer: SocketAddr) -> Option<Viewer> {
        // The edge headers come off whether or not a secret is set (below): with
        // none set nothing is trusted, but a client's made-up viewer headers
        // must still never reach the app.
        let headers = req.headers_mut();
        let presented = headers.remove(SECRET_HEADER);
        let host = headers.remove(HOST_HEADER);
        let ja4 = headers.remove(JA4_HEADER);
        let no_ua = headers.remove(NO_UA_HEADER).is_some();
        let viewer = headers.remove(VIEWER_HEADER).and_then(|v| v.to_str().ok()?.trim().parse::<IpAddr>().ok()).map(|ip| SocketAddr::new(ip, 0));
        let address = viewer.or_else(|| headers.get(VIEWER_ADDRESS).and_then(|v| viewer_address(v.to_str().ok()?)));
        let edge_ja4 = headers.get(VIEWER_JA4).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let edge_id = headers.get(EDGE_ID).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let theirs: Vec<_> = headers.keys().filter(|k| k.as_str().starts_with("cloudfront-")).cloned().collect();
        for name in theirs {
            headers.remove(name);
        }
        let secret = self.secret.as_deref()?;
        let trusted = presented.is_some_and(|p| constant_time_eq(p.as_bytes(), secret)) && self.from_an_edge(peer.ip());
        let addr = address.filter(|_| trusted)?;
        if let Some(host) = host.as_ref().and_then(|h| h.to_str().ok()).and_then(viewer_host) {
            set_host(req, &host);
        }
        // A viewer without a User-Agent reaches the app without one, as it would directly.
        if no_ua && req.headers().get(USER_AGENT).is_some_and(|ua| ua == EDGE_UA) {
            req.headers_mut().remove(USER_AGENT);
        }
        // The edge's own handshake isn't the viewer's: without theirs, there's none.
        match ja4.as_ref().and_then(|v| v.to_str().ok()).map(str::to_owned).or(edge_ja4).filter(|j| valid_ja4(j)) {
            Some(j) => req.extensions_mut().insert(crate::proxy::Ja4(j.into())),
            None => req.extensions_mut().remove::<crate::proxy::Ja4>(),
        };
        Some(Viewer { addr, edge_id })
    }

    fn install(&self, ranges: &[String]) -> usize {
        let mut set = IpSet::default();
        let mut n = 0;
        for cidr in ranges.iter().filter_map(|c| Cidr::parse(c).ok()) {
            set.insert(cidr, ());
            n += 1;
        }
        *self.edges.write().unwrap() = Arc::new(set);
        n
    }

    /// Keep CloudFront's origin-facing ranges until the router exits: the saved copy first, then
    /// fresh ones every day.
    pub async fn follow(self: Arc<Self>, dir: PathBuf) {
        if !self.enabled() {
            return;
        }
        let path = dir.join(FILE);
        let saved: Vec<String> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if !saved.is_empty() {
            let n = self.install(&saved);
            info!(ranges = n, "CloudFront's addresses from the saved copy");
            let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if let Some(age) = age.filter(|a| *a < EVERY) {
                tokio::time::sleep(EVERY - age).await;
            }
        }
        let client = match crate::bots::https_client() {
            Ok(client) => client,
            Err(e) => {
                warn!(error = %e, "no HTTPS client for CloudFront's addresses; the secret alone says a request is CloudFront's");
                return;
            }
        };
        loop {
            let got = crate::bots::fetch(&client, RANGES_URL, MAX_BYTES).await.and_then(|body| origin_facing(&body));
            let wait = match got {
                Ok(ranges) => {
                    let n = self.install(&ranges);
                    save(&path, &ranges);
                    info!(ranges = n, "CloudFront's addresses updated");
                    EVERY
                }
                Err(e) => {
                    warn!(error = %e, "CloudFront's addresses not updated; keeping the last");
                    RETRY
                }
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// `CloudFront-Viewer-Address`: `198.51.100.10:46532`, or an IPv6 address and its port after the
/// last colon (`2001:db8::1:46532`), unbracketed.
fn viewer_address(text: &str) -> Option<SocketAddr> {
    let text = text.trim();
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Some(addr);
    }
    let (ip, port) = text.rsplit_once(':')?;
    Some(SocketAddr::new(ip.trim_matches(|c| c == '[' || c == ']').parse().ok()?, port.parse().ok()?))
}

/// The viewer's host as the router takes one: a name or address, with a port at most.
pub(crate) fn viewer_host(text: &str) -> Option<String> {
    let authority: hyper::http::uri::Authority = text.trim().parse().ok()?;
    (!authority.as_str().contains('@') && !authority.host().is_empty()).then(|| authority.as_str().to_owned())
}

/// A JA4 fingerprint's shape (`t13d1516h2_8daaf6152771_02713d6af862`): letters, digits and `_`.
fn valid_ja4(text: &str) -> bool {
    (10..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `Host`, and the request's authority if it has one (HTTP/2's `:authority`), say `host`.
pub(crate) fn set_host<B>(req: &mut Request<B>, host: &str) {
    let Ok(value) = HeaderValue::from_str(host) else { return };
    if req.uri().authority().is_some() {
        let mut parts = req.uri().clone().into_parts();
        match host.parse() {
            Ok(authority) => parts.authority = Some(authority),
            Err(_) => return,
        }
        match Uri::from_parts(parts) {
            Ok(uri) => *req.uri_mut() = uri,
            Err(_) => return,
        }
    }
    req.headers_mut().insert(HOST, value);
}

/// The `CLOUDFRONT_ORIGIN_FACING` ranges in `ip-ranges.json`.
fn origin_facing(body: &[u8]) -> Result<Vec<String>, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
    let mut out = Vec::new();
    for (list, key) in [("prefixes", "ip_prefix"), ("ipv6_prefixes", "ipv6_prefix")] {
        for p in v.get(list).and_then(|l| l.as_array()).into_iter().flatten() {
            if p.get("service").and_then(|s| s.as_str()) == Some("CLOUDFRONT_ORIGIN_FACING")
                && let Some(c) = p.get(key).and_then(|c| c.as_str())
                && Cidr::parse(c).is_ok()
            {
                out.push(c.to_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err("no CLOUDFRONT_ORIGIN_FACING ranges".into());
    }
    Ok(out)
}

fn save(path: &Path, ranges: &[String]) {
    let Some(dir) = path.parent() else { return };
    let tmp = dir.join(format!(".{FILE}.{}", std::process::id()));
    let written = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&tmp, serde_json::to_vec(ranges).unwrap_or_default())).and_then(|_| std::fs::rename(&tmp, path));
    if let Err(e) = written {
        std::fs::remove_file(&tmp).ok();
        warn!(path = %path.display(), error = %e, "couldn't keep CloudFront's addresses on disk");
    }
}

/// Compares secrets without stopping at the first difference.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn edge() -> SocketAddr {
        "130.176.88.10:40000".parse().unwrap()
    }

    fn request(headers: &[(&str, &str)]) -> Request<()> {
        let mut b = Request::get("/api/x?y=1");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap()
    }

    fn through_cloudfront(extra: &[(&str, &str)]) -> Request<()> {
        let mut h = vec![
            ("host", "origin.forkrail.com"),
            (SECRET_HEADER, SECRET),
            (HOST_HEADER, "api.example.com"),
            (JA4_HEADER, "t13d1516h2_8daaf6152771_02713d6af862"),
            ("cloudfront-viewer-address", "203.0.113.9:51515"),
            ("cloudfront-viewer-country", "BD"),
            ("x-amz-cf-id", "abc123=="),
            ("accept", "application/json"),
        ];
        h.extend_from_slice(extra);
        request(&h)
    }

    #[test]
    fn off_trusts_nothing_but_still_strips_the_edge_headers() {
        let front = Front::default();
        assert!(!front.enabled());
        let mut req = through_cloudfront(&[]);
        assert_eq!(front.take(&mut req, edge()), None);
        // The made-up viewer goes, everything else (host included) is untouched:
        // an app on an install without CloudFront must not see client-forged
        // x-forkrail-viewer/host headers.
        for gone in [SECRET_HEADER, HOST_HEADER, JA4_HEADER, "cloudfront-viewer-address", "cloudfront-viewer-country"] {
            assert!(!req.headers().contains_key(gone), "{gone}");
        }
        assert_eq!(req.headers()["host"], "origin.forkrail.com");
        assert_eq!(req.headers()["accept"], "application/json");
        assert!(!front.is_edge(edge().ip()));
        assert!(Front::new("short").is_none());
    }

    #[test]
    fn cloudfronts_request_is_the_viewers() {
        let front = Front::new(SECRET).unwrap();
        let mut req = through_cloudfront(&[]);
        req.extensions_mut().insert(crate::proxy::Ja4("t13d0000h2_cloudfronts_own".into()));
        let viewer = front.take(&mut req, edge()).unwrap();
        assert_eq!(viewer.addr, "203.0.113.9:51515".parse().unwrap());
        assert_eq!(viewer.edge_id.as_deref(), Some("abc123=="));
        assert_eq!(req.headers()[HOST], "api.example.com");
        assert_eq!(&*req.extensions().get::<crate::proxy::Ja4>().unwrap().0, "t13d1516h2_8daaf6152771_02713d6af862");
        for gone in [SECRET_HEADER, HOST_HEADER, JA4_HEADER, "cloudfront-viewer-address", "cloudfront-viewer-country"] {
            assert!(!req.headers().contains_key(gone), "{gone}");
        }
        assert_eq!(req.headers()["accept"], "application/json");
        assert_eq!(req.uri().path_and_query().unwrap().as_str(), "/api/x?y=1");
    }

    #[test]
    fn http2s_authority_is_the_viewers_too() {
        let front = Front::new(SECRET).unwrap();
        let mut req = Request::get("https://origin.forkrail.com/a?b")
            .header(SECRET_HEADER, SECRET)
            .header(HOST_HEADER, "api.example.com")
            .header("cloudfront-viewer-address", "2001:db8::7:443")
            .body(())
            .unwrap();
        req.extensions_mut().insert(crate::proxy::Ja4("t13d0000h2_cloudfronts_own".into()));
        let viewer = front.take(&mut req, edge()).unwrap();
        assert_eq!(viewer.addr, "[2001:db8::7]:443".parse().unwrap());
        assert_eq!(req.uri().to_string(), "https://api.example.com/a?b");
        assert_eq!(req.headers()[HOST], "api.example.com");
        // No JA4 from the viewer: not CloudFront's own either.
        assert!(req.extensions().get::<crate::proxy::Ja4>().is_none());
    }

    #[test]
    fn a_viewer_without_a_user_agent_still_has_none() {
        let front = Front::new(SECRET).unwrap();
        let mut req = through_cloudfront(&[("user-agent", EDGE_UA), (NO_UA_HEADER, "1")]);
        front.take(&mut req, edge()).unwrap();
        assert!(!req.headers().contains_key(USER_AGENT));
        assert!(!req.headers().contains_key(NO_UA_HEADER));
        // A viewer's own User-Agent stays, whatever the flag says.
        let mut req = through_cloudfront(&[("user-agent", "curl/8.7.1"), (NO_UA_HEADER, "1")]);
        front.take(&mut req, edge()).unwrap();
        assert_eq!(req.headers()[USER_AGENT], "curl/8.7.1");
        // Without the flag, CloudFront's stays: the viewer may have sent it.
        let mut req = through_cloudfront(&[("user-agent", EDGE_UA)]);
        front.take(&mut req, edge()).unwrap();
        assert_eq!(req.headers()[USER_AGENT], EDGE_UA);
        // Not from CloudFront: the flag is taken off and changes nothing.
        let mut req = request(&[("user-agent", EDGE_UA), (NO_UA_HEADER, "1")]);
        assert_eq!(front.take(&mut req, "198.51.100.7:5000".parse().unwrap()), None);
        assert_eq!(req.headers()[USER_AGENT], EDGE_UA);
        assert!(!req.headers().contains_key(NO_UA_HEADER));
    }

    #[test]
    fn the_functions_viewer_address_comes_first() {
        let front = Front::new(SECRET).unwrap();
        let mut req = through_cloudfront(&[(VIEWER_HEADER, "2001:db8::9")]);
        let viewer = front.take(&mut req, edge()).unwrap();
        assert_eq!(viewer.addr, "[2001:db8::9]:0".parse().unwrap());
        assert!(!req.headers().contains_key(VIEWER_HEADER));
        // Without CloudFront's header, the function's alone does.
        let mut req = request(&[(SECRET_HEADER, SECRET), (HOST_HEADER, "api.example.com"), (VIEWER_HEADER, "203.0.113.4")]);
        assert_eq!(front.take(&mut req, edge()).unwrap().addr, "203.0.113.4:0".parse().unwrap());
        // Not an address: CloudFront's header then.
        let mut req = through_cloudfront(&[(VIEWER_HEADER, "nope")]);
        assert_eq!(front.take(&mut req, edge()).unwrap().addr, "203.0.113.9:51515".parse().unwrap());
    }

    #[test]
    fn anyone_elses_is_their_own() {
        let front = Front::new(SECRET).unwrap();
        // Wrong secret, no secret: the headers go, nothing else changes.
        for secret in [Some("0123456789abcdef0123456789abcdeX"), None] {
            let mut h = vec![(HOST_HEADER, "victim.example.com"), (VIEWER_HEADER, "1.2.3.4"), ("cloudfront-viewer-address", "1.2.3.4:5"), ("host", "origin.forkrail.com")];
            if let Some(s) = secret {
                h.push((SECRET_HEADER, s));
            }
            let mut req = request(&h);
            assert_eq!(front.take(&mut req, edge()), None);
            assert_eq!(req.headers()[HOST], "origin.forkrail.com");
            for gone in [HOST_HEADER, SECRET_HEADER, VIEWER_HEADER, "cloudfront-viewer-address"] {
                assert!(!req.headers().contains_key(gone), "{gone}");
            }
        }
        // The right secret from an address that isn't CloudFront's, once the list is in.
        assert_eq!(front.install(&["130.176.88.0/21".to_owned()]), 1);
        let mut req = through_cloudfront(&[]);
        assert_eq!(front.take(&mut req, "198.51.100.1:4000".parse().unwrap()), None);
        assert!(front.take(&mut through_cloudfront(&[]), edge()).is_some());
        assert!(front.is_edge(edge().ip()));
        assert!(front.is_edge("::ffff:130.176.88.10".parse().unwrap()));
        assert!(!front.is_edge("198.51.100.1".parse().unwrap()));
        // Without the viewer's address it isn't taken as CloudFront's.
        let mut req = request(&[(SECRET_HEADER, SECRET), (HOST_HEADER, "api.example.com")]);
        assert_eq!(front.take(&mut req, edge()), None);
    }

    /// The host a request's cookies are kept to comes from the edge's word only when the request
    /// is proven to be the edge's, as `take` puts it back: anyone else's `x-forkrail-host` is not
    /// read, so an app under the base domain can't be passed off as a custom domain's.
    #[test]
    fn the_viewers_host_is_read_only_from_cloudfronts_own_requests() {
        let front = Front::new(SECRET).unwrap();
        assert_eq!(front.viewer_host_of(&through_cloudfront(&[]), edge()).as_deref(), Some("api.example.com"));
        let mut req = through_cloudfront(&[]);
        assert_eq!(front.take(&mut req, edge()).is_some(), true);
        assert_eq!(req.headers()[HOST], "api.example.com", "the same host as `take` puts back");
        // The wrong secret, no secret, no viewer's address: not read.
        let forged = request(&[(SECRET_HEADER, "0123456789abcdef0123456789abcdeX"), (HOST_HEADER, "api.example.com"), ("cloudfront-viewer-address", "203.0.113.9:1")]);
        assert_eq!(front.viewer_host_of(&forged, edge()), None);
        let bare = request(&[(HOST_HEADER, "api.example.com"), ("cloudfront-viewer-address", "203.0.113.9:1")]);
        assert_eq!(front.viewer_host_of(&bare, edge()), None);
        let no_viewer = request(&[(SECRET_HEADER, SECRET), (HOST_HEADER, "api.example.com")]);
        assert_eq!(front.viewer_host_of(&no_viewer, edge()), None);
        // Off: nothing is CloudFront's.
        assert_eq!(Front::default().viewer_host_of(&through_cloudfront(&[]), edge()), None);
        // The right secret from an address that isn't CloudFront's, once the list is in.
        assert_eq!(front.install(&["130.176.88.0/21".to_owned()]), 1);
        assert_eq!(front.viewer_host_of(&through_cloudfront(&[]), "198.51.100.1:4000".parse().unwrap()), None);
        assert_eq!(front.viewer_host_of(&through_cloudfront(&[]), edge()).as_deref(), Some("api.example.com"));
    }

    #[test]
    fn odd_values_are_refused() {
        assert_eq!(viewer_address("198.51.100.10:46532"), Some("198.51.100.10:46532".parse().unwrap()));
        assert_eq!(viewer_address("2001:db8::1:46532"), Some("[2001:db8::1]:46532".parse().unwrap()));
        assert_eq!(viewer_address("[2001:db8::1]:46532"), Some("[2001:db8::1]:46532".parse().unwrap()));
        assert_eq!(viewer_address("nope"), None);
        assert_eq!(viewer_address("1.2.3.4"), None);
        assert_eq!(viewer_host("api.example.com").as_deref(), Some("api.example.com"));
        assert_eq!(viewer_host("api.example.com:443").as_deref(), Some("api.example.com:443"));
        assert_eq!(viewer_host("user@api.example.com"), None);
        assert_eq!(viewer_host("bad host"), None);
        assert!(valid_ja4("t13d1516h2_8daaf6152771_02713d6af862"));
        assert!(!valid_ja4("t13d<script>"));
    }

    #[test]
    fn reads_aws_published_ranges() {
        let body = br#"{"syncToken":"1","prefixes":[{"ip_prefix":"130.176.88.0/21","region":"GLOBAL","service":"CLOUDFRONT_ORIGIN_FACING"},{"ip_prefix":"3.5.140.0/22","region":"ap-northeast-2","service":"AMAZON"},{"ip_prefix":"13.32.0.0/15","service":"CLOUDFRONT"}],
            "ipv6_prefixes":[{"ipv6_prefix":"2600:9000:1000::/36","service":"CLOUDFRONT_ORIGIN_FACING"}]}"#;
        assert_eq!(origin_facing(body).unwrap(), vec!["130.176.88.0/21", "2600:9000:1000::/36"]);
        assert!(origin_facing(br#"{"prefixes":[]}"#).is_err());
        assert!(origin_facing(b"<html>").is_err());
        let dir = std::env::temp_dir().join(format!("forkrail-front-{}", forkrail_common::random_hex(4)));
        save(&dir.join(FILE), &["130.176.88.0/21".to_owned()]);
        let back: Vec<String> = serde_json::from_slice(&std::fs::read(dir.join(FILE)).unwrap()).unwrap();
        assert_eq!(back, vec!["130.176.88.0/21"]);
        std::fs::remove_dir_all(dir).ok();
    }
}
