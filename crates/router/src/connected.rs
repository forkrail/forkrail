//! On a server of one's own that's connected to Forkrail Cloud (`forkrail_common::connected`): the
//! visitors that Cloud sends here. Off, and everything it says taken off, unless the routing table
//! names the server's place there.
//!
//! Cloud's router stands at each visitor's side and knows every project's rules, so it has judged a
//! request before it comes: the firewall, protection and redirects are its own, and nobody is judged
//! here twice. What's left to this router is what it alone knows: which app is meant, and whether
//! there's time for it. Such a request carries Cloud's pass, and names the app, the host the visitor
//! asked for and the visitor's address. From its first line on it's a request of that visitor for
//! that app's own host here, and the app sees the host the visitor sees (`ports::Visible`).
//!
//! Every answer says what share of new visitors should go elsewhere for now (`Spill`), so that the app
//! keeps a tenth of its processor for those who are here already. A request that Cloud can run
//! elsewhere isn't kept waiting either: it hears at once that there's no time for it. What wasn't
//! run says so (`Refused`): it can then run elsewhere, even an order.
//!
//! An app may take minutes for an answer, and a request on its way may get lost, and the two look the
//! same from afar. So an answer that takes longer than `LATE_AFTER` begins without the app: from
//! then on a line break every now and then says that it's still being worked on (`Late`).

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use bytes::Bytes;
use forkrail_common::connected::{APP, CACHING, CLIENT, Connected, ENCODING, HOST, LATE, LateHead, MAY_LEAVE, NEW, PASS, PREFIX, REFUSED, REQUEST, SHARE, TOOK};
use forkrail_common::firewall::{Cidr, IpSet};
use forkrail_common::install::DASHBOARD_PROJECT;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame};
use hyper::header::{ACCEPT_ENCODING, CACHE_CONTROL, HeaderMap, HeaderName, HeaderValue, PRAGMA};
use hyper::{Request, Response};
use tokio::sync::watch;

use crate::BoxError;
use crate::pool::Pool;
use crate::proxy::ResponseBody;

/// An answer that hasn't begun by then begins without the app. Cloud's router takes a request that
/// it hears nothing of for longer as lost.
pub const LATE_AFTER: Duration = Duration::from_secs(3);
/// How often a late answer says that it's still being worked on: Cloudflare ends one that's silent for
/// 100 seconds.
const STILL: Duration = Duration::from_secs(15);
/// Cloud's connections come from Cloudflare, which keeps an unused one for 15 minutes: this side lets
/// go of it later, so that no request is sent on one that just closed.
pub const IDLE: Duration = Duration::from_secs(930);
/// Of an app's processor, in thousandths: what the visitors here may take. The rest is for what they do
/// next.
const TARGET: f64 = 900.0;
/// Of new visitors, always sent here: how else would it show that there's time again.
const LEAST_HERE: f64 = 0.02;
/// How often the share is worked out, and how much of the way it goes at once.
const LOOK_EVERY: Duration = Duration::from_millis(500);
const STEP: f64 = 0.4;

/// Where Cloudflare's connections come from (cloudflare.com/ips, December 2026).
const EDGES: [&str; 22] = [
    "173.245.48.0/20", "103.21.244.0/22", "103.22.200.0/22", "103.31.4.0/22", "141.101.64.0/18", "108.162.192.0/18", "190.93.240.0/20", "188.114.96.0/20",
    "197.234.240.0/22", "198.41.128.0/17", "162.158.0.0/15", "104.16.0.0/13", "104.24.0.0/14", "172.64.0.0/13", "131.0.72.0/22", "2400:cb00::/32",
    "2606:4700::/32", "2803:f800::/32", "2405:b500::/32", "2405:8100::/32", "2a06:98c0::/29", "2c0f:f248::/32",
];

/// What the routing table says of Cloud, and what's known of it.
pub struct Cloud {
    now: ArcSwapOption<Connected>,
    /// The same, for whoever waits for a change (`link.rs`).
    changes: watch::Sender<Option<Arc<Connected>>>,
    /// Passes proven lately, and until when each is good: every router of Cloud's shows the same one
    /// for a minute.
    proven: ArcSwap<Vec<(String, For, u64)>>,
    /// How many seconds Cloud's clock is ahead of this server's (`link.rs`).
    pub clock: Arc<AtomicI64>,
    edges: IpSet<()>,
}

impl Default for Cloud {
    fn default() -> Self {
        let mut edges = IpSet::default();
        for cidr in EDGES.iter().filter_map(|cidr| Cidr::parse(cidr).ok()) {
            edges.insert(cidr, ());
        }
        Self { now: ArcSwapOption::empty(), changes: watch::channel(None).0, proven: ArcSwap::default(), clock: Arc::default(), edges }
    }
}

/// What one of Cloud's passes is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum For {
    Visitor,
    /// A request of its own to the dashboard, which holds it to what that pass is for.
    Itself,
    /// How busy this server is (`load.rs`), which this router says itself.
    Load,
}

/// On a request that Cloud sent (its extension): whose it is.
#[derive(Clone)]
pub struct Visit {
    /// Cloud's own, for this server's dashboard: no visitor's.
    pub own: bool,
    /// It may only ask how busy this server is, and gets no further than this router.
    pub load: bool,
    /// The visitor.
    pub client: Option<SocketAddr>,
    /// What the visitor asked for.
    pub host: Arc<str>,
    /// Cloud can run it elsewhere.
    pub may_leave: bool,
    pub new: bool,
    /// The request's id at Cloud, which is its id here.
    pub request: Option<Arc<str>>,
    /// The app's pool, once it's known: its answer says that one's share.
    pub pool: Arc<OnceLock<Arc<Pool>>>,
    /// When it came: its answer says how long it was here.
    pub came: tokio::time::Instant,
}

/// On an answer in place of the app's (its extension): the request wasn't run, and why.
#[derive(Clone, Copy)]
pub struct Refused(pub &'static str);

impl Cloud {
    pub fn set(&self, connected: Option<&Connected>) {
        if self.now.load().as_deref() == connected {
            return;
        }
        let connected = connected.cloned().map(Arc::new);
        self.now.store(connected.clone());
        self.proven.store(Arc::default());
        self.changes.send_replace(connected);
    }

    pub fn changes(&self) -> watch::Receiver<Option<Arc<Connected>>> {
        self.changes.subscribe()
    }

    /// Whether a connection from `ip` may be Cloud's, and so carry many visitors. Others send from
    /// Cloudflare's addresses too: it's Cloud's once it asks for this server's own name (`is_front`).
    pub fn is_edge(&self, ip: IpAddr) -> bool {
        self.now.load().is_some() && self.edges.contains(ip.to_canonical())
    }

    /// Whether `name` is this server's own at Cloud, where its visitors come in.
    pub fn is_front(&self, name: Option<&str>) -> bool {
        let now = self.now.load();
        now.as_deref().is_some_and(|now| name.is_some() && now.host.as_deref() == name)
    }

    fn unix_now(&self) -> u64 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        now.saturating_add_signed(self.clock.load(Ordering::Relaxed))
    }

    /// What `pass` is for, if it's one of Cloud's.
    fn proves(&self, pass: &str) -> Option<For> {
        let connected = self.now.load_full()?;
        let now = self.unix_now();
        let proven = self.proven.load();
        if let Some((_, what, _)) = proven.iter().find(|(p, _, until)| p == pass && *until >= now) {
            return Some(*what);
        }
        let (what, until) = match (connected.passes(pass, now), connected.looks(pass, now)) {
            (Some(until), _) => (For::Visitor, until),
            (_, Some(until)) => (For::Load, until),
            _ => (For::Itself, connected.commands(pass, now).or_else(|| connected.reads(pass, now))?),
        };
        let mut kept: Vec<_> = proven.iter().filter(|(.., until)| *until >= now).take(32).cloned().collect();
        kept.push((pass.to_owned(), what, until));
        self.proven.store(Arc::new(kept));
        Some(what)
    }

    /// Whose request `req` is, if Cloud sent it: from here on it's one for the app's own host under
    /// `base`. Whoever sent it, what only Cloud may say is taken off.
    pub fn take<B>(&self, req: &mut Request<B>, base: Option<&str>) -> Option<Visit> {
        let headers = req.headers_mut();
        let names: Vec<HeaderName> = headers.keys().filter(|name| name.as_str().starts_with(PREFIX)).cloned().collect();
        if names.is_empty() {
            return None;
        }
        let all: Vec<(HeaderName, HeaderValue)> = names.into_iter().filter_map(|name| headers.remove(&name).map(|value| (name, value))).collect();
        let said = |name: &str| all.iter().find(|(n, _)| n == name).and_then(|(_, v)| v.to_str().ok());
        let what = self.proves(said(PASS)?)?;
        let own = what != For::Visitor;
        let base = base?;
        let app = match own {
            true => DASHBOARD_PROJECT.to_owned(),
            false => said(APP).and_then(label).unwrap_or_else(|| "-".to_owned()),
        };
        let host: Option<Arc<str>> = said(HOST).and_then(crate::front::viewer_host).map(Into::into);
        // What's said to Cloudflare, or by it, isn't the visitor's.
        let theirs: Vec<HeaderName> = req.headers().keys().filter(|name| name.as_str().starts_with("cf-") || *name == "cdn-loop").cloned().collect();
        let headers = req.headers_mut();
        theirs.iter().chain([&CACHE_CONTROL, &PRAGMA, &ACCEPT_ENCODING]).for_each(|name| drop(headers.remove(name)));
        for (name, value) in &all {
            match name.as_str() {
                CACHING => headers.insert(CACHE_CONTROL, value.clone()),
                ENCODING => headers.insert(ACCEPT_ENCODING, value.clone()),
                _ => None,
            };
        }
        crate::front::set_host(req, &format!("{app}.{base}"));
        if let Some(host) = &host {
            req.extensions_mut().insert(crate::ports::Visible(host.clone()));
        }
        // The visitor's own handshake was with Cloud.
        req.extensions_mut().remove::<crate::proxy::Ja4>();
        let visit = Visit {
            own,
            load: what == For::Load,
            client: said(CLIENT).and_then(|ip| ip.trim().parse::<IpAddr>().ok()).map(|ip| SocketAddr::new(ip, 0)),
            host: host.unwrap_or_default(),
            may_leave: !own && said(MAY_LEAVE) == Some("1"),
            new: !own && said(NEW) == Some("1"),
            request: said(REQUEST).filter(|id| !own && request_id(id)).map(Into::into),
            pool: Arc::default(),
            came: tokio::time::Instant::now(),
        };
        req.extensions_mut().insert(visit.clone());
        Some(visit)
    }
}

/// Whether `id` can be a request's.
fn request_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The host's first label for `app` (`forkrail_common::connected::APP`): `shop`, or `shop-abc123` for
/// `shop/abc123`.
fn label(app: &str) -> Option<String> {
    let part = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    match app.split_once('/') {
        Some((project, deployment)) => (part(project) && part(deployment)).then(|| format!("{project}-{deployment}")),
        None => part(app).then(|| app.to_owned()),
    }
}

/// The answer to `visit`, as Cloud's router reads it: with what it should know, and early when the app
/// takes its time, unless it has to be the app's own as a `whole`.
pub async fn answer<F>(visit: Visit, whole: bool, answer: F) -> Response<ResponseBody>
where
    F: Future<Output = Response<ResponseBody>> + Send + 'static,
{
    let mut answer: Answer = Box::pin(answer);
    // What Cloud asks for itself it asks as any client does.
    if whole || visit.own {
        return visit.said(answer.await);
    }
    match tokio::time::timeout(LATE_AFTER, &mut answer).await {
        Ok(response) => visit.said(response),
        Err(_) => {
            let mut early = Response::new(Late { visit: visit.clone(), at: Mutex::new(At::Work(answer)), still: tokio::time::interval(STILL) }.boxed());
            early.headers_mut().insert(HeaderName::from_static(LATE), HeaderValue::from_static("1"));
            early.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store, no-transform"));
            visit.mark(early.headers_mut());
            early
        }
    }
}

impl Visit {
    /// Whether it may be for `project`, which is Cloud's or not (`from_cloud`): a visitor who comes
    /// through Cloud has no business in the dashboard, nor in what else runs here, and Cloud itself
    /// has none in any of the apps.
    pub fn may_ask(&self, project: &str, from_cloud: bool) -> bool {
        match project == DASHBOARD_PROJECT {
            true => self.own,
            false => !self.own && from_cloud,
        }
    }

    fn mark(&self, headers: &mut HeaderMap) {
        let share = self.pool.get().map_or(0, |pool| pool.spill.share());
        headers.insert(HeaderName::from_static(SHARE), HeaderValue::from(share));
    }

    /// Only this router says what Cloud reads.
    fn said(&self, mut response: Response<ResponseBody>) -> Response<ResponseBody> {
        let refused = response.extensions().get::<Refused>().copied();
        let headers = response.headers_mut();
        let theirs: Vec<HeaderName> = headers.keys().filter(|name| name.as_str().starts_with(PREFIX)).cloned().collect();
        for name in theirs {
            headers.remove(name);
        }
        self.mark(headers);
        headers.insert(HeaderName::from_static(TOOK), HeaderValue::from(self.came.elapsed().as_millis() as u64));
        if let Some(Refused(why)) = refused {
            headers.insert(HeaderName::from_static(REFUSED), HeaderValue::from_static(why));
        }
        response
    }
}

type Answer = Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send>>;

/// An answer that began before the app's (`forkrail_common::connected::LATE`).
struct Late {
    visit: Visit,
    /// Behind a lock that's never waited for: only so that whoever holds the answer may share it.
    at: Mutex<At>,
    still: tokio::time::Interval,
}

enum At {
    Work(Answer),
    Body(ResponseBody),
}

impl Body for Late {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        let at = this.at.get_mut().unwrap();
        let answer = match at {
            At::Body(body) => {
                // Trailers have no place in it.
                return match std::task::ready!(Pin::new(body).poll_frame(cx)) {
                    Some(Ok(frame)) => Poll::Ready(Some(Ok(Frame::data(frame.into_data().unwrap_or_default())))),
                    other => Poll::Ready(other),
                };
            }
            At::Work(answer) => answer,
        };
        if let Poll::Ready(response) = answer.as_mut().poll(cx) {
            let (parts, body) = this.visit.said(response).into_parts();
            let headers = parts.headers.iter().map(|(name, value)| (name.as_str().to_owned(), String::from_utf8_lossy(value.as_bytes()).into_owned())).collect();
            let mut head = serde_json::to_vec(&LateHead { status: parts.status.as_u16(), headers }).unwrap_or_default();
            head.push(b'\n');
            *at = At::Body(body);
            return Poll::Ready(Some(Ok(Frame::data(head.into()))));
        }
        std::task::ready!(this.still.poll_tick(cx));
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"\n")))))
    }
}

/// How many of an app's new visitors should go elsewhere: as many as keep its processor just below all
/// it has. Those who are here stay.
#[derive(Default)]
pub struct Spill {
    known: AtomicU32,
    new: AtomicU32,
    /// Of the new ones: those who had to be sent away from here.
    refused: AtomicU32,
    /// In thousandths.
    share: AtomicU32,
    looked: Mutex<Option<Instant>>,
}

impl Spill {
    /// A visitor's request for the app is here.
    pub fn came(&self, new: bool) {
        if new { &self.new } else { &self.known }.fetch_add(1, Ordering::Relaxed);
    }

    /// And there was no time for it.
    pub fn refused(&self) {
        self.refused.fetch_add(1, Ordering::Relaxed);
    }

    pub fn share(&self) -> u32 {
        self.share.load(Ordering::Relaxed)
    }

    /// `load` thousandths of what the app's copies can use of the processors they use now, all of them
    /// if the server is short of memory.
    pub fn look(&self, load: impl FnOnce() -> Option<u64>, now: Instant) {
        {
            let mut looked = self.looked.lock().unwrap();
            if looked.is_some_and(|at| now.saturating_duration_since(at) < LOOK_EVERY) {
                return;
            }
            *looked = Some(now);
        }
        let take = |n: &AtomicU32| f64::from(n.swap(0, Ordering::Relaxed));
        let (known, new, refused) = (take(&self.known), take(&self.new), take(&self.refused));
        let share = f64::from(self.share()) / 1000.0;
        if share == 0.0 && new == 0.0 {
            return;
        }
        let next = next_share(share, load().unwrap_or(0) as f64, known, new, refused);
        self.share.store((next * 1000.0).round() as u32, Ordering::Relaxed);
    }
}

/// The next share of new visitors to send elsewhere, after a while in which `known` and `new` requests
/// came, `refused` of the new ones weren't run, and the others took `load`.
fn next_share(share: f64, load: f64, known: f64, new: f64, refused: f64) -> f64 {
    let ran = (known + new - refused).max(0.0);
    let want = if new == 0.0 {
        // Nobody to judge by: a few more next time, if there's time.
        if load < TARGET { share - 0.1 } else { share }
    } else if ran == 0.0 {
        1.0
    } else {
        // How many new ones would have fit, next to those who are here. With little to do, any number.
        let fit = (TARGET * ran / load.max(1.0) - known).clamp(0.0, new * 4.0);
        let fit = if refused > 0.0 { fit.min(new - refused) } else { fit };
        1.0 - (1.0 - share) * fit / new
    };
    let next = share + STEP * (want.clamp(0.0, 1.0 - LEAST_HERE) - share);
    if next < 0.01 { 0.0 } else { next }
}

#[cfg(test)]
mod tests {
    use forkrail_common::connected::{command_pass, load_pass, logs_pass, new_key, pass, read_key};

    use super::*;

    fn cloud() -> (Cloud, impl Fn(&str) -> String) {
        let (private, public) = new_key();
        let cloud = Cloud::default();
        cloud.set(Some(&Connected { server: "srv1".into(), keys: vec![public], ..Default::default() }));
        let now = cloud.unix_now();
        (cloud, move |server: &str| pass(&read_key(&private).unwrap(), server, now + 100))
    }

    fn request(headers: &[(&str, &str)]) -> Request<()> {
        let mut b = Request::get("/api/x?y=1").header("host", "s-srv1.forkrail.test");
        for (name, value) in headers {
            b = b.header(*name, *value);
        }
        b.body(()).unwrap()
    }

    #[test]
    fn clouds_request_is_the_visitors() {
        let (cloud, pass) = cloud();
        let from_cloud = |pass: &str, app: &str| request(&[(PASS, pass), (APP, app), (HOST, "shop.example.com"), (CLIENT, "203.0.113.9"), (MAY_LEAVE, "1"), (NEW, "1"), ("accept", "*/*"), ("cf-worker", "cloud.example"), ("cache-control", "no-cache"), ("pragma", "no-cache"), (CACHING, "max-age=0"), ("accept-encoding", "br, gzip"), (ENCODING, "gzip"), (REQUEST, "a721cb3d5bb22091")]);
        for (app, host) in [("shop", "shop.forkrail.internal"), ("shop/abc123", "shop-abc123.forkrail.internal"), ("a.b", "-.forkrail.internal"), ("", "-.forkrail.internal")] {
            let mut req = from_cloud(&pass("srv1"), app);
            let visit = cloud.take(&mut req, Some("forkrail.internal")).unwrap();
            assert_eq!(req.headers()["host"], host, "{app}");
            assert_eq!((visit.client.unwrap().ip().to_string().as_str(), &*visit.host, visit.may_leave, visit.new), ("203.0.113.9", "shop.example.com", true, true));
            assert_eq!(visit.request.as_deref(), Some("a721cb3d5bb22091"));
            assert_eq!(&*req.extensions().get::<crate::ports::Visible>().unwrap().0, "shop.example.com");
            assert_eq!(req.headers().keys().map(|k| k.as_str()).collect::<Vec<_>>(), ["host", "accept", "cache-control", "accept-encoding"]);
            assert_eq!((&req.headers()["cache-control"], &req.headers()["accept-encoding"]), (&HeaderValue::from_static("max-age=0"), &HeaderValue::from_static("gzip")));
        }
        // Anybody else's word is only taken off.
        for made_up in ["1", &pass("srv2")] {
            let mut req = from_cloud(made_up, "shop");
            assert!(cloud.take(&mut req, Some("forkrail.internal")).is_none());
            assert_eq!(req.headers()["host"], "s-srv1.forkrail.test");
            assert_eq!(req.headers().len(), 6);
            assert!(req.extensions().get::<Visit>().is_none());
        }
        // Nor is Cloud's, once it isn't connected.
        let good = pass("srv1");
        assert!(cloud.is_edge("172.68.1.1".parse().unwrap()) && !cloud.is_edge("203.0.113.9".parse().unwrap()));
        cloud.set(None);
        assert!(cloud.take(&mut from_cloud(&good, "shop"), Some("forkrail.internal")).is_none());
        assert!(!cloud.is_edge("172.68.1.1".parse().unwrap()));
    }

    #[test]
    fn a_request_has_the_id_it_has_at_cloud() {
        let (cloud, pass) = cloud();
        let good = pass("srv1");
        let id = |said: &str| cloud.take(&mut request(&[(PASS, &good), (APP, "shop"), (REQUEST, said)]), Some("b.test")).unwrap().request;
        for its in ["A721cb3d5bb22091", "a721cb3d5bb22091-DAC"] {
            assert_eq!(id(its).as_deref(), Some(its));
        }
        for no in ["", "short", "a721cb3d.5bb22091", "a721cb3d 5bb22091", &"a".repeat(65)] {
            assert_eq!(id(no), None, "{no}");
        }
    }

    #[test]
    fn cloud_reads_logs_as_itself() {
        let (private, public) = new_key();
        let key = read_key(&private).unwrap();
        let cloud = Cloud::default();
        cloud.set(Some(&Connected { server: "srv1".into(), command_keys: vec![public], ..Default::default() }));
        for good in [logs_pass(&key, "srv1", cloud.unix_now() + 100), command_pass(&key, "srv1", cloud.unix_now() + 100)] {
            let visit = cloud.take(&mut request(&[(PASS, &good), (APP, "shop"), (REQUEST, "a721cb3d5bb22091")]), Some("b.test")).unwrap();
            // Only the dashboard's, which reads the pass again.
            assert!(visit.own && !visit.load && visit.request.is_none() && visit.may_ask(DASHBOARD_PROJECT, false) && !visit.may_ask("shop", true));
        }
        // How busy the server is has a pass of its own. It's asked again and again: the second time it's known.
        let load = load_pass(&key, "srv1", cloud.unix_now() + 100);
        for _ in 0..2 {
            let visit = cloud.take(&mut request(&[(PASS, &load), (APP, "shop"), (MAY_LEAVE, "1")]), Some("b.test")).unwrap();
            assert!(visit.load && visit.own && !visit.may_leave && !visit.may_ask("shop", true));
        }
        assert!(cloud.take(&mut request(&[(PASS, &logs_pass(&key, "srv2", cloud.unix_now() + 100))]), Some("b.test")).is_none());
    }

    #[test]
    fn its_front_is_its_own_name_at_cloud() {
        let cloud = Cloud::default();
        assert!(!cloud.is_front(None) && !cloud.is_front(Some("s-srv1.forkrail.test")));
        cloud.set(Some(&Connected { server: "srv1".into(), ..Default::default() }));
        assert!(!cloud.is_front(None), "a server without a name there, and a connection without one");
        cloud.set(Some(&Connected { server: "srv1".into(), host: Some("s-srv1.forkrail.test".into()), ..Default::default() }));
        assert!(cloud.is_front(Some("s-srv1.forkrail.test")) && !cloud.is_front(Some("shop.example.com")) && !cloud.is_front(None));
    }

    #[test]
    fn a_servers_clock_may_be_wrong() {
        let (cloud, pass) = cloud();
        let good = pass("srv1");
        cloud.clock.store(-3600, Ordering::Relaxed);
        assert!(cloud.take(&mut request(&[(PASS, &good), (APP, "shop")]), Some("b.test")).is_none());
        cloud.clock.store(0, Ordering::Relaxed);
        assert!(cloud.take(&mut request(&[(PASS, &good), (APP, "shop")]), Some("b.test")).is_some());
    }

    fn visit() -> Visit {
        Visit { own: false, load: false, client: Some("203.0.113.9:0".parse().unwrap()), host: "shop.example.com".into(), may_leave: true, new: true, request: None, pool: Arc::default(), came: tokio::time::Instant::now() }
    }

    fn page(text: &'static str) -> Response<ResponseBody> {
        Response::builder().status(201).header("set-cookie", "a=1").header("set-cookie", "b=2").header(SHARE, "7").header(TOOK, "7").body(http_body_util::Full::new(Bytes::from_static(text.as_bytes())).map_err(|never| match never {}).boxed()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_in_time_is_the_apps() {
        let answered = answer(visit(), false, async { page("hello") }).await;
        assert_eq!((answered.status().as_u16(), &answered.headers()[SHARE], answered.headers().contains_key(LATE)), (201, &HeaderValue::from_static("0"), false));
        assert_eq!(answered.headers()[TOOK], "0", "not what the app says");
        assert_eq!(answered.into_body().collect().await.unwrap().to_bytes(), "hello");
        let came = visit();
        tokio::time::sleep(Duration::from_millis(33)).await;
        assert_eq!(answer(came, false, async { page("hello") }).await.headers()[TOOK], "33");
        let refused = answer(visit(), false, async {
            let mut busy = page("busy");
            busy.extensions_mut().insert(Refused("busy"));
            busy
        });
        assert_eq!(refused.await.headers()[REFUSED], "busy");
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_answer_shows_that_its_worked_on() {
        let slow = |s| async move {
            tokio::time::sleep(Duration::from_secs(s)).await;
            page("hello\n\nworld")
        };
        let answered = answer(visit(), false, slow(40)).await;
        assert_eq!((answered.status().as_u16(), &answered.headers()[LATE], &answered.headers()[SHARE]), (200, &HeaderValue::from_static("1"), &HeaderValue::from_static("0")));
        assert!(!answered.headers().contains_key(TOOK), "it isn't known yet");
        let text = answered.into_body().collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&text).unwrap();
        // One at once, one after 15 s, one after 30 s.
        let rest = text.strip_prefix("\n\n\n").unwrap();
        let (head, body) = rest.split_once('\n').unwrap();
        let head: LateHead = serde_json::from_str(head).unwrap();
        assert_eq!((head.status, body), (201, "hello\n\nworld"));
        assert_eq!(head.headers, [("set-cookie", "a=1"), ("set-cookie", "b=2"), (SHARE, "0"), (TOOK, "40000")].map(|(k, v)| (k.to_owned(), v.to_owned())));
        // A WebSocket's isn't begun for the app, nor is one for Cloud itself.
        assert!(!answer(visit(), true, slow(9)).await.headers().contains_key(LATE));
        assert!(!answer(Visit { own: true, ..visit() }, false, slow(9)).await.headers().contains_key(LATE));
    }

    /// Visitors who come `rate` times a look, `known` of them for a while already, to an app that has
    /// time for `room`.
    fn settles(rate: f64, known: f64, room: f64, mut share: f64) -> (f64, f64) {
        let mut load = 0.0;
        for _ in 0..60 {
            let here = (rate * (1.0 - share)).round();
            let ran = here.min((room - known).max(0.0));
            load = ((known + ran) / room * 1000.0).min(1000.0);
            share = next_share(share, load, known, here, here - ran);
        }
        (share, load)
    }

    #[test]
    fn new_visitors_go_elsewhere_as_there_are_too_many() {
        // Room for all: nobody does.
        assert_eq!(settles(50.0, 20.0, 200.0, 0.0).0, 0.0);
        assert_eq!(settles(50.0, 20.0, 200.0, 0.9).0, 0.0);
        // Twice what fits: about nine tenths of the room are used.
        let (share, load) = settles(400.0, 0.0, 200.0, 0.0);
        assert!((0.5..0.6).contains(&share) && (850.0..950.0).contains(&load), "{share} {load}");
        // Those who are here take all of it: as good as every new one goes.
        let (share, _) = settles(100.0, 200.0, 200.0, 0.0);
        assert!(share > 0.95, "{share}");
        // They're gone: back within a few looks, also when nobody new was sent here.
        assert_eq!(settles(100.0, 0.0, 200.0, 0.98).0, 0.0);
        let mut share = 0.98;
        for _ in 0..60 {
            share = next_share(share, 100.0, 5.0, 0.0, 0.0);
        }
        assert_eq!(share, 0.0);
    }
}
