//! What CloudFront may keep of the routers' answers (CloudFront in front of the routers,
//! `front.rs`, with a cache policy that stores: `deploy/aws/cloudfront.sh cache`).
//!
//! As on Vercel, the app's own headers decide, and nothing in a dashboard: a deployment's files
//! are kept without asking, and a function's answer when it says so (`s-maxage`, or one of the
//! CDN-Cache-Control headers: `cache.rs`). The routers' own response cache already goes by those
//! rules. CloudFront is told the outcome, never the rules: it has one header to read,
//! `Cache-Control`, the same one the browser reads, and it stores by it far more freely than
//! Vercel's CDN does (`max-age` alone, any status, an answer with `Set-Cookie`, and a copy with no
//! time left is still kept, asked about, and served when the router answers an error). So every
//! answer to a GET or a HEAD that goes out through CloudFront leaves in one of two ways, and there
//! is no third (with the switch off, always the second):
//!
//! - **Kept**: the router has said every visitor asking for this gets the same ([`Keep`], put in
//!   the answer's extensions where that is known). `s-maxage=<seconds>` is added for CloudFront,
//!   with the time the router's own copy has left. `stale-while-revalidate` and `stale-if-error`
//!   are taken off (the routers serve stale themselves, and CloudFront's would add to it), and
//!   `stale-if-error=0` put on: left to itself CloudFront answers with a copy whose time is up
//!   whenever a router answers a `5xx`. `age` and `x-vercel-cache` go too: CloudFront would
//!   repeat the first visitor's to everyone (its own `age` and `x-cache` say what it did).
//! - **Not kept**: `private` in place of `public`, unless the answer says `private`, `no-store`
//!   or `no-cache` itself. A browser treats the two alike; CloudFront stores nothing.
//!
//! What is never kept, whatever the app says ([`may_keep`], and `AccessLog::edge_ok`): an answer
//! that sets a cookie, one that varies by anything CloudFront doesn't keep copies apart by
//! (`forkrail_common::EDGE_KEY_HEADERS`), one with cache tags (a purge by tag reaches the
//! routers' copies only), a page Next.js or a prerender made (the routers revalidate those), and
//! any answer to a request the router looks at the visitor for: attack mode, deployment
//! protection, a request that names a deployment (skew protection), Routing Middleware, a route
//! that asks about a cookie or a header, and a firewall rule that could answer the next visitor
//! of the same URL differently (a block or a challenge by address, country or browser, on the
//! paths it covers: `Firewall::tells_visitors_apart`). CloudFront answers from a copy without
//! asking a router, so none of those would be looked at. A firewall rule about the path alone
//! treats every visitor alike and keeps nothing from CloudFront; nor does a rate limit, which
//! counts what reaches the routers (an answer given from a kept copy is not counted, and an
//! address a limit holds off still gets what CloudFront kept).
//!
//! The switch is [`ENV`], `FORKRAIL_EDGE_CACHE`: `all`, or project names with commas between:
//! those projects' answers may be kept, and every other answer through CloudFront is marked not
//! to be. Unset (or `off`), no answer is marked, so every answer through CloudFront goes out
//! `private` and CloudFront keeps nothing: a router started without the switch (a new one, a
//! lost setting) never lets CloudFront store by the app's headers alone, whatever the
//! distribution's cache policy. Answers that don't come through CloudFront are never changed.
//!
//! A stored copy is dropped by its tags (`forkrail_common::EDGE_TAG_HEADER`): on a pause, a
//! deploy, a rollback and a change of what a project's requests are held to
//! (`crates/cli/src/edge.rs`), and when an app purges everything of its own while it runs
//! ([`purged`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use hyper::header::{AGE, CACHE_CONTROL, HeaderMap, HeaderValue, SET_COOKIE, VARY};
use hyper::{Response, StatusCode};
use serde_json::json;

/// Which projects' answers CloudFront may keep: unset or `off` (none, and no answer is touched),
/// `all`, or their names with commas between.
pub const ENV: &str = "FORKRAIL_EDGE_CACHE";

/// How long CloudFront keeps a deployment's file that may change with the next deployment, in
/// seconds: it asks a router again after that (a `304`, most times). Short, so that a copy a
/// purge missed is not served for long; a file's every request still stops at CloudFront.
pub const FILE_S: u64 = 300;
/// The longest it keeps a file the app itself lets browsers keep for a day or more (a hashed
/// asset's `max-age=31536000, immutable`): as long as Vercel's CDN keeps a file.
pub const LONG_FILE_S: u64 = 31 * 86_400;
/// From this `max-age` on a file counts as one that doesn't change under its URL.
const LONG_MAX_AGE_S: u64 = 86_400;

/// In an answer's extensions, from where the router knows every visitor asking this gets the
/// same: CloudFront may keep it. Taken out, and turned into `Cache-Control`, by [`finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// For this many seconds: what the router's own copy of a function's answer has left.
    For(u64),
    /// One of the deployment's files: for as long as its own `Cache-Control` suggests
    /// ([`file_seconds`]), read once the routes' headers are on it.
    File,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Projects {
    #[default]
    Off,
    All,
    Named(BTreeSet<String>),
}

/// The switch ([`ENV`]), as the proxy holds it.
#[derive(Default)]
pub struct Switch(RwLock<Projects>);

impl Switch {
    /// Set it from [`ENV`]'s value. What it now is, in words for the log.
    pub fn set(&self, value: &str) -> String {
        let value = value.trim();
        let (projects, said) = match value.to_ascii_lowercase().as_str() {
            "" | "off" | "0" | "none" => (Projects::Off, "off: no answer is changed".to_owned()),
            "all" | "*" => (Projects::All, "every project's answers may be kept".to_owned()),
            _ => {
                let names: BTreeSet<String> = value.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect();
                let said = format!("the answers of {} may be kept", names.iter().cloned().collect::<Vec<_>>().join(", "));
                (Projects::Named(names), said)
            }
        };
        *self.0.write().unwrap() = projects;
        said
    }

    /// Whether the routers say what CloudFront keeps at all.
    pub fn on(&self) -> bool {
        *self.0.read().unwrap() != Projects::Off
    }

    /// Whether `project`'s answers may be kept.
    pub fn keeps(&self, project: &str) -> bool {
        match &*self.0.read().unwrap() {
            Projects::Off => false,
            Projects::All => !project.is_empty(),
            Projects::Named(names) => names.contains(project),
        }
    }
}

/// The router's own switch: the one its proxy holds (`main.rs`), for the code with no proxy at
/// hand (a function's purge, `tunnel.rs`).
pub fn switch() -> &'static std::sync::Arc<Switch> {
    static SWITCH: OnceLock<std::sync::Arc<Switch>> = OnceLock::new();
    SWITCH.get_or_init(Default::default)
}

/// One header's directives as written, with their lowercase names.
fn directives(value: &str) -> impl Iterator<Item = (String, &str)> {
    value.split(',').map(str::trim).filter(|d| !d.is_empty()).map(|d| (d.split('=').next().unwrap_or("").trim().to_ascii_lowercase(), d))
}

fn cache_control(headers: &HeaderMap) -> Option<String> {
    let values: Vec<&str> = headers.get_all(CACHE_CONTROL).iter().filter_map(|v| v.to_str().ok()).collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// Whether the answer's own `Cache-Control` keeps it out of every shared cache: `private`,
/// `no-store`, or `no-cache` with no field named (`no-cache="set-cookie"` only keeps that header
/// out, and CloudFront stores the rest).
fn says_private(value: &str) -> bool {
    directives(value).any(|(name, written)| matches!(name.as_str(), "private" | "no-store") || (name == "no-cache" && !written.contains('=')))
}

/// How long CloudFront keeps a file whose `Cache-Control` (for browsers) is `value`.
pub fn file_seconds(value: Option<&str>) -> u64 {
    let max_age = value.and_then(|v| directives(v).find(|(name, _)| name == "max-age").and_then(|(_, written)| written.split_once('=')?.1.trim().trim_matches('"').parse::<u64>().ok()));
    match max_age {
        Some(seconds) if seconds >= LONG_MAX_AGE_S => seconds.min(LONG_FILE_S),
        _ => FILE_S,
    }
}

/// Whether an answer the router would let CloudFront keep can be kept as it now is, with every
/// header on it: a status CloudFront may store (Vercel's seven, a file's part, and a `304` to a
/// copy CloudFront asked about), no cookie, nothing that keeps it out of shared caches, and no
/// `Vary` by a header CloudFront doesn't keep copies apart by.
pub fn may_keep(status: StatusCode, headers: &HeaderMap) -> bool {
    kept_but_for(status, headers).is_none()
}

/// What keeps an answer the router would let CloudFront keep from being kept as it now is
/// ([`may_keep`]), in the access log's words: `error` (a status CloudFront isn't to store),
/// `cookie`, `private` (or `no-store`, `no-cache`), or `visitor` (a `Vary` by a header CloudFront
/// doesn't keep copies apart by). None: nothing does.
fn kept_but_for(status: StatusCode, headers: &HeaderMap) -> Option<&'static str> {
    if !matches!(status.as_u16(), 200 | 206 | 301 | 302 | 304 | 307 | 308 | 404 | 410) {
        return Some("error");
    }
    if headers.contains_key(SET_COOKIE) {
        return Some("cookie");
    }
    if cache_control(headers).is_some_and(|v| says_private(&v)) {
        return Some("private");
    }
    let varies = !headers.get_all(VARY).iter().all(|value| {
        value.to_str().is_ok_and(|v| {
            v.split(',').map(|n| n.trim().to_ascii_lowercase()).filter(|n| !n.is_empty()).all(|n| n == "accept-encoding" || forkrail_common::EDGE_KEY_HEADERS.contains(&n.as_str()))
        })
    });
    varies.then_some("visitor")
}

/// In an answer's extensions, why the router lets CloudFront keep nothing of an answer it
/// otherwise would: a `page` Next.js or a prerender made (the routers revalidate those), or an
/// answer with cache `tags` (a purge by tag reaches the routers' copies only). Only for the
/// access log: an answer without a [`Keep`] isn't kept either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Why(pub &'static str);

/// What became of an answer to a request through CloudFront, for the access log's `edge`
/// (`verdict`): set by [`finish`] as the answer leaves, read when the request's line is written,
/// which for an answer the router passes on from a function is once its body has gone.
#[derive(Debug, Clone, Default)]
pub struct Verdict(std::sync::Arc<OnceLock<&'static str>>);

impl Verdict {
    pub fn get(&self) -> Option<&'static str> {
        self.0.get().copied()
    }

    fn set(&self, said: &'static str) {
        let _ = self.0.set(said);
    }
}

/// Whether CloudFront may keep an answer to a GET or a HEAD through it, in the access log's words
/// (`requests.edge`): `kept`, or why not. With a [`Keep`]: `kept` unless [`kept_but_for`] names
/// something, or the time it would be kept is none (`no_header`). Without one: what the answer
/// itself says (a cookie, `private`, an error), else what the router said ([`Why`]), else
/// `no_header`: nothing told shared caches they may keep it (no `s-maxage` or CDN header, or the
/// response cache didn't keep it). Empty for a protocol switch.
pub fn verdict(status: StatusCode, headers: &HeaderMap, keep: Option<Keep>, why: Option<Why>) -> &'static str {
    if status.is_informational() {
        return "";
    }
    let but = kept_but_for(status, headers);
    let Some(keep) = keep else {
        return match but {
            Some("visitor") | None => why.map_or("no_header", |w| w.0),
            Some(other) => other,
        };
    };
    if let Some(but) = but {
        return but;
    }
    let seconds = match keep {
        Keep::For(seconds) => seconds,
        Keep::File => file_seconds(cache_control(headers).as_deref()),
    };
    if seconds > 0 { "kept" } else { "no_header" }
}

/// On every kept answer: when its time is up and a router answers an error, CloudFront gives
/// the error, not the copy it has (which it does by itself otherwise, for as long as it likes).
const NO_STALE: &str = "stale-if-error=0";

/// An answer CloudFront keeps for `seconds`: see the module's words.
fn kept(headers: &mut HeaderMap, seconds: u64) {
    let current = cache_control(headers);
    let mut out: Vec<&str> = current
        .as_deref()
        .map(|v| directives(v).filter(|(name, _)| !matches!(name.as_str(), "s-maxage" | "stale-while-revalidate" | "stale-if-error")).map(|(_, written)| written).collect())
        .unwrap_or_default();
    // Nothing for the browser: what Vercel answers then, so that it doesn't keep it by guesswork.
    if out.is_empty() {
        out.push(crate::cache::DEFAULT_CACHE_CONTROL);
    }
    let value = format!("{}, s-maxage={seconds}, {NO_STALE}", out.join(", "));
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(CACHE_CONTROL, value);
    }
    headers.remove(AGE);
    headers.remove(crate::cache::STATUS_HEADER);
}

/// Whether a directive gives an answer time in a cache: a `max-age` or an `s-maxage` of
/// anything but a plain 0.
fn gives_time(name: &str, written: &str) -> bool {
    matches!(name, "max-age" | "s-maxage") && written.split_once('=').is_none_or(|(_, seconds)| seconds.trim().trim_matches('"').parse::<u64>() != Ok(0))
}

/// An answer CloudFront keeps nothing of. An error's `max-age` becomes 0 too: CloudFront keeps
/// an error for the longest of its own least time for one (0, as `deploy/aws/cloudfront.sh cache`
/// sets it) and the answer's `max-age` or `s-maxage`, and its documentation doesn't say that
/// `private` stops that. (An error that already says `max-age=0` is left its words.)
fn not_kept(status: StatusCode, headers: &mut HeaderMap) {
    let current = cache_control(headers);
    let error = status.is_client_error() || status.is_server_error();
    if current.as_deref().is_some_and(|v| says_private(v) && !(error && directives(v).any(|(name, written)| gives_time(&name, written)))) {
        return;
    }
    let mut out = Vec::new();
    if !current.as_deref().is_some_and(says_private) {
        out.push("private");
    }
    if let Some(value) = current.as_deref() {
        out.extend(directives(value).filter(|(name, _)| !matches!(name.as_str(), "public" | "s-maxage")).map(|(name, written)| if error && gives_time(&name, written) { "max-age=0" } else { written }));
    }
    if let Ok(value) = HeaderValue::from_str(&out.join(", ")) {
        headers.insert(CACHE_CONTROL, value);
    }
}

/// The last word on an answer to a GET or a HEAD that goes out through CloudFront, the switch on
/// or off: kept, or not (the module's words). Whether the router would let it be kept is in the
/// answer's extensions ([`Keep`]); without one (always, with the switch off), it isn't.
pub fn finish<B>(response: &mut Response<B>) {
    let keep = response.extensions_mut().remove::<Keep>();
    let why = response.extensions_mut().remove::<Why>();
    let status = response.status();
    // What the access log says of it, when the request's line is still to be written.
    if let Some(slot) = response.extensions_mut().remove::<Verdict>() {
        slot.set(verdict(status, response.headers(), keep, why));
    }
    // A protocol switch (a WebSocket's 101) is nothing a cache looks at.
    if status.is_informational() {
        return;
    }
    let headers = response.headers_mut();
    let seconds = keep.filter(|_| may_keep(status, headers)).map(|keep| match keep {
        Keep::For(seconds) => seconds,
        Keep::File => file_seconds(cache_control(headers).as_deref()),
    });
    match seconds {
        Some(seconds) if seconds > 0 => kept(headers, seconds),
        _ => not_kept(status, headers),
    }
}

/// How often, at most, control is told that one project's app purged everything
/// ([`purged`]): CloudFront bills each call, and an app may purge on every write.
const PURGE_EVERY: Duration = Duration::from_secs(60);

/// When each project's last word to control was, and whether another is waiting to be sent.
static PURGES: OnceLock<Mutex<HashMap<String, (Instant, bool)>>> = OnceLock::new();

/// What to do about a purge of `project` now, given its last one: send at once, send after a
/// wait, or nothing (one is already waiting, and will drop what this one would).
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Now,
    After(Duration),
    Waiting,
}

fn next(last: Option<(Instant, bool)>, now: Instant) -> Next {
    match last {
        None => Next::Now,
        Some((_, true)) => Next::Waiting,
        Some((at, false)) => match PURGE_EVERY.checked_sub(now.saturating_duration_since(at)) {
            None => Next::Now,
            Some(left) if left.is_zero() => Next::Now,
            Some(left) => Next::After(left),
        },
    }
}

/// An app purged everything its project's deployments kept, while it ran (`tunnel.rs`): what
/// CloudFront stored of the project goes too. Control makes the call (it holds the right to, and
/// the distribution's id): told over its queue (`events::to_control`), at most once a minute for
/// a project, the last purge of a burst always followed by one. A purge by tags says nothing
/// here: an answer with tags is never kept at CloudFront.
pub fn purged(switch: &Switch, project: &str) {
    if !switch.keeps(project) {
        return;
    }
    let tell = |project: &str| crate::events::to_control("edge.purge", json!({ "project": project }));
    let purges = PURGES.get_or_init(Mutex::default);
    let now = Instant::now();
    let mut purges = purges.lock().unwrap();
    match next(purges.get(project).copied(), now) {
        Next::Waiting => {}
        Next::Now => {
            purges.insert(project.to_owned(), (now, false));
            tell(project);
        }
        Next::After(left) => {
            if let Some(slot) = purges.get_mut(project) {
                slot.1 = true;
            }
            let project = project.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep(left).await;
                PURGES.get_or_init(Mutex::default).lock().unwrap().insert(project.clone(), (Instant::now(), false));
                tell(&project);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn answer(status: u16, pairs: &[(&str, &str)], keep: Option<Keep>) -> Response<()> {
        let mut response = Response::new(());
        *response.status_mut() = StatusCode::from_u16(status).unwrap();
        *response.headers_mut() = headers(pairs);
        if let Some(keep) = keep {
            response.extensions_mut().insert(keep);
        }
        response
    }

    fn finished(status: u16, pairs: &[(&str, &str)], keep: Option<Keep>) -> HeaderMap {
        let mut response = answer(status, pairs, keep);
        finish(&mut response);
        assert!(response.extensions().get::<Keep>().is_none(), "the mark never leaves the router");
        response.headers().clone()
    }

    #[test]
    fn the_switch() {
        let switch = Switch::default();
        assert!(!switch.on() && !switch.keeps("atlas"));
        for off in ["", " off ", "0", "none", "OFF"] {
            switch.set(off);
            assert!(!switch.on(), "{off:?}");
        }
        switch.set("all");
        assert!(switch.on() && switch.keeps("atlas") && !switch.keeps(""), "a host no project has is nobody's to keep");
        switch.set(" atlas, edge-test ,,");
        assert!(switch.on() && switch.keeps("atlas") && switch.keeps("edge-test") && !switch.keeps("other") && !switch.keeps("all"));
    }

    /// The only two ways an answer leaves: nothing a router didn't mark is left for CloudFront to
    /// decide by itself.
    #[test]
    fn an_answer_is_kept_for_what_the_router_says_or_not_at_all() {
        // A function's answer the routers' cache keeps: what the browser was told, and the time
        // left for CloudFront. Its own `age` and label go (CloudFront would repeat them).
        let h = finished(200, &[("cache-control", "public, max-age=0, must-revalidate"), ("age", "40"), ("x-vercel-cache", "HIT"), ("etag", "\"a\"")], Some(Keep::For(20)));
        assert_eq!(h["cache-control"], "public, max-age=0, must-revalidate, s-maxage=20, stale-if-error=0");
        assert!(!h.contains_key("age") && !h.contains_key("x-vercel-cache") && h.contains_key("etag"));
        // With a targeted header the app's Cache-Control went on as it was: its own word to
        // shared caches is replaced, and its stale times aren't CloudFront's to add.
        let h = finished(200, &[("cache-control", "max-age=10, s-maxage=600, stale-while-revalidate=30, stale-if-error=60")], Some(Keep::For(45)));
        assert_eq!(h["cache-control"], "max-age=10, s-maxage=45, stale-if-error=0");
        // Nothing for the browser: Vercel's default, so it doesn't guess.
        assert_eq!(finished(200, &[], Some(Keep::For(60)))["cache-control"], "public, max-age=0, must-revalidate, s-maxage=60, stale-if-error=0");
        // No time left is not kept.
        assert_eq!(finished(200, &[("cache-control", "public, max-age=0")], Some(Keep::For(0)))["cache-control"], "private, max-age=0");

        // Unmarked: `private` for `public`, and nothing else changed (the label stays: a router
        // answered).
        let h = finished(200, &[("cache-control", "public, max-age=0, must-revalidate"), ("x-vercel-cache", "MISS"), ("age", "0")], None);
        assert_eq!(h["cache-control"], "private, max-age=0, must-revalidate");
        assert_eq!((h["x-vercel-cache"].to_str().unwrap(), h["age"].to_str().unwrap()), ("MISS", "0"));
        // What CloudFront would store on its own: a browser's `max-age`, an app's `s-maxage` the
        // routers refused (a request with `Authorization`), and an answer with no word at all.
        assert_eq!(finished(200, &[("cache-control", "max-age=31536000, immutable")], None)["cache-control"], "private, max-age=31536000, immutable");
        assert_eq!(finished(200, &[("cache-control", "s-maxage=60, stale-while-revalidate=30")], None)["cache-control"], "private, stale-while-revalidate=30");
        assert_eq!(finished(404, &[], None)["cache-control"], "private");
        // An error's time is CloudFront's to keep it by whatever else it says: it goes.
        assert_eq!(finished(503, &[("cache-control", "public, max-age=5")], None)["cache-control"], "private, max-age=0");
        assert_eq!(finished(401, &[("cache-control", "public, max-age=0, must-revalidate")], None)["cache-control"], "private, max-age=0, must-revalidate");
        assert_eq!(finished(404, &[("cache-control", "private, max-age=60, must-revalidate")], None)["cache-control"], "private, max-age=0, must-revalidate");
        assert_eq!(finished(500, &[("cache-control", "no-store, max-age=0")], None)["cache-control"], "no-store, max-age=0");
        assert_eq!(finished(500, &[("cache-control", "no-store, max-age=30")], None)["cache-control"], "no-store, max-age=0");
        assert_eq!(finished(500, &[("cache-control", "no-store")], None)["cache-control"], "no-store");
        // Two Cache-Control headers are read as one.
        let mut response = answer(200, &[("cache-control", "public"), ("cache-control", "max-age=60")], None);
        finish(&mut response);
        assert_eq!(response.headers().get_all("cache-control").iter().map(|v| v.to_str().unwrap()).collect::<Vec<_>>(), ["private, max-age=60"]);
        // Already out of shared caches: as written.
        for own in ["private, max-age=60", "no-store", "no-cache", "max-age=0, No-Store"] {
            assert_eq!(finished(200, &[("cache-control", own)], None)["cache-control"], own);
        }
        // `no-cache="set-cookie"` keeps one header out, not the answer: CloudFront would store it.
        assert_eq!(finished(200, &[("cache-control", "no-cache=\"set-cookie\", max-age=60")], None)["cache-control"], "private, no-cache=\"set-cookie\", max-age=60");
        // A WebSocket's answer isn't looked at.
        assert!(!finished(101, &[("upgrade", "websocket")], None).contains_key("cache-control"));
    }

    #[test]
    fn what_is_never_kept_whatever_the_router_marked() {
        let keep = Some(Keep::For(60));
        let private = |h: HeaderMap| h["cache-control"].to_str().unwrap().starts_with("private") || h["cache-control"] == "no-store";
        // A cookie: one visitor's, never everyone's.
        assert!(private(finished(200, &[("cache-control", "public, max-age=0"), ("set-cookie", "s=1")], keep)));
        // The app's own word to shared caches wins over a targeted header's time: CloudFront has
        // only this header to read, and the browser reads it too.
        assert!(private(finished(200, &[("cache-control", "private, max-age=0")], keep)));
        assert_eq!(finished(200, &[("cache-control", "no-store")], keep)["cache-control"], "no-store");
        // A `Vary` CloudFront can't keep copies apart by; the ones it can are fine.
        for vary in ["user-agent", "Accept-Language", "*", "accept, cookie", "x-custom"] {
            assert!(private(finished(200, &[("cache-control", "public, max-age=0"), ("vary", vary)], keep)), "{vary}");
        }
        for vary in ["Accept-Encoding", "accept, origin", "RSC, Next-Router-State-Tree, Next-Router-Prefetch, Next-Router-Segment-Prefetch, Next-Url"] {
            let h = finished(200, &[("cache-control", "public, max-age=0"), ("vary", vary), ("vary", "accept-encoding")], keep);
            assert_eq!(h["cache-control"], "public, max-age=0, s-maxage=60, stale-if-error=0", "{vary}");
        }
        // Statuses: Vercel's seven, a file's part and a 304; nothing else.
        for status in [200, 206, 301, 302, 304, 307, 308, 404, 410] {
            assert!(!private(finished(status, &[("cache-control", "public, max-age=0")], keep)), "{status}");
        }
        for status in [201, 204, 303, 400, 401, 403, 500, 502, 503] {
            assert!(private(finished(status, &[("cache-control", "public, max-age=0, must-revalidate")], keep)), "{status}");
        }
    }

    #[test]
    fn a_file_is_kept_by_what_browsers_are_told() {
        // One that may change with the next deployment: a short while, then CloudFront asks again.
        for own in [None, Some("public, max-age=0, must-revalidate"), Some("max-age=3600"), Some("public")] {
            assert_eq!(file_seconds(own), FILE_S, "{own:?}");
        }
        // One browsers keep for a day or more doesn't change under its URL: up to Vercel's 31 days.
        assert_eq!(file_seconds(Some("public, max-age=31536000, immutable")), LONG_FILE_S);
        assert_eq!(file_seconds(Some("max-age=86400")), 86_400);
        assert_eq!(file_seconds(Some("public, max-age=\"604800\"")), 604_800);
        // Read once the routes' headers are on the answer.
        let h = finished(200, &[("cache-control", "public, max-age=31536000, immutable")], Some(Keep::File));
        assert_eq!(h["cache-control"], format!("public, max-age=31536000, immutable, s-maxage={LONG_FILE_S}, stale-if-error=0"));
        let h = finished(304, &[("cache-control", "public, max-age=0, must-revalidate"), ("etag", "\"f\"")], Some(Keep::File));
        assert_eq!(h["cache-control"], format!("public, max-age=0, must-revalidate, s-maxage={FILE_S}, stale-if-error=0"));
        // A route's `no-store` on a file stands.
        assert_eq!(finished(200, &[("cache-control", "no-store")], Some(Keep::File))["cache-control"], "no-store");
    }

    #[test]
    fn a_burst_of_purges_is_one_call_now_and_one_after() {
        let start = Instant::now();
        assert_eq!(next(None, start), Next::Now);
        // Within the minute: one more, at its end, however many ask.
        assert_eq!(next(Some((start, false)), start + Duration::from_secs(10)), Next::After(Duration::from_secs(50)));
        assert_eq!(next(Some((start, true)), start + Duration::from_secs(20)), Next::Waiting);
        // After it: at once again.
        assert_eq!(next(Some((start, false)), start + PURGE_EVERY), Next::Now);
        assert_eq!(next(Some((start, false)), start + Duration::from_secs(600)), Next::Now);
    }

    /// What the access log says of an answer, as `finish` leaves it: `kept` exactly where
    /// CloudFront is told it may keep it, and otherwise why not.
    #[test]
    fn the_verdict_is_what_finish_did() {
        let said = |status: u16, pairs: &[(&str, &str)], keep: Option<Keep>, why: Option<Why>| {
            let mut response = answer(status, pairs, keep);
            if let Some(why) = why {
                response.extensions_mut().insert(why);
            }
            let slot = Verdict::default();
            response.extensions_mut().insert(slot.clone());
            finish(&mut response);
            assert!(response.extensions().get::<Verdict>().is_none() && response.extensions().get::<Why>().is_none());
            let kept = response.headers().get(CACHE_CONTROL).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("s-maxage"));
            let said = slot.get().unwrap();
            assert_eq!(said == "kept", kept, "{status} {pairs:?} {keep:?}: {said}");
            said
        };
        let public = [("cache-control", "public, max-age=60")];
        assert_eq!(said(200, &public, Some(Keep::For(30)), None), "kept");
        assert_eq!(said(200, &[], Some(Keep::File), None), "kept");
        assert_eq!(said(200, &public, Some(Keep::For(0)), None), "no_header");
        assert_eq!(said(200, &public, None, None), "no_header");
        assert_eq!(said(200, &public, None, Some(Why("page"))), "page");
        assert_eq!(said(200, &public, None, Some(Why("tags"))), "tags");
        assert_eq!(said(200, &[("cache-control", "private, max-age=60")], Some(Keep::For(30)), None), "private");
        assert_eq!(said(200, &[("cache-control", "no-store")], None, Some(Why("page"))), "private");
        assert_eq!(said(200, &[("set-cookie", "a=b")], Some(Keep::For(30)), None), "cookie");
        assert_eq!(said(200, &[("set-cookie", "a=b")], None, None), "cookie");
        assert_eq!(said(500, &public, Some(Keep::For(30)), None), "error");
        assert_eq!(said(503, &[], None, None), "error");
        assert_eq!(said(200, &[("vary", "cookie")], Some(Keep::For(30)), None), "visitor");
        assert_eq!(said(200, &[("vary", "accept-encoding")], Some(Keep::For(30)), None), "kept");
        // A WebSocket's switch is nothing a cache looks at.
        let mut response = answer(101, &[], None);
        let slot = Verdict::default();
        response.extensions_mut().insert(slot.clone());
        finish(&mut response);
        assert_eq!(slot.get(), Some(""));
    }
}
