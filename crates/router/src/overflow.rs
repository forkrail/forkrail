//! What a server of one's own does with visitors an app has no time for, beyond its line
//! (`forkrail_common::busy`): their requests go to another address where the same app runs, when its
//! project names one. The app's pool (`pool.rs`) says which requests go, `proxy/elsewhere.rs` sends
//! them, and this file knows how that address does. What runs there, and what it reaches, is its
//! owner's matter.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hyper::Uri;
use serde_json::json;
use tracing::{info, warn};

/// Requests that are at one address at once. Past it they stand in line: it doesn't keep up either.
const MOST: usize = 500;
/// After so many failures in a row it's left alone for this long: requests stand in line meanwhile.
const FAILURES: u32 = 3;
const SHUT: Duration = Duration::from_secs(30);
/// The owner hears of an app that turns visitors away, and of an address that doesn't answer, at most
/// this often.
const TELL_EVERY: u64 = 6 * 3600;

/// Says that the page a visitor is on is from the other address (its `Address::mark`), so what the page
/// asks for goes there as well: its files and its actions are that build's.
pub const COOKIE: &str = "_forkrail_overflow";

const APP_BUSY: &str = "server.app.busy";
const ADDRESS_FAILED: &str = "server.overflow.failed";

/// Where else a project's app runs.
pub struct Address {
    /// `https://host[:port]`.
    origin: String,
    project: String,
    there: AtomicUsize,
    health: Mutex<Health>,
}

#[derive(Default)]
struct Health {
    failures: u32,
    shut: Option<Instant>,
}

/// A request that's there; the address has room for another once it's dropped.
pub struct Going(std::sync::Arc<Address>);

impl Drop for Going {
    fn drop(&mut self) {
        self.0.there.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Address {
    pub fn new(origin: String, project: String) -> Self {
        Self { origin, project, there: AtomicUsize::new(0), health: Mutex::default() }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// What `COOKIE` says for it: another address of the project's isn't the one the page is from.
    pub fn mark(&self) -> String {
        use sha2::Digest;
        forkrail_common::hex(&sha2::Sha256::digest(&self.origin))[..12].to_owned()
    }

    /// The page there that `uri` is here.
    pub fn uri(&self, uri: &Uri) -> Option<Uri> {
        format!("{}{}", self.origin, uri.path_and_query().map_or("/", |pq| pq.as_str())).parse().ok()
    }

    /// Whether a request could go there now.
    pub fn open(&self) -> bool {
        self.there.load(Ordering::Relaxed) < MOST && !self.health.lock().unwrap().shut.is_some_and(|until| Instant::now() < until)
    }

    /// One goes there, if it may.
    pub fn go(self: &std::sync::Arc<Self>) -> Option<Going> {
        if !self.open() {
            return None;
        }
        self.there.fetch_add(1, Ordering::Relaxed);
        Some(Going(self.clone()))
    }

    pub fn answered(&self) {
        *self.health.lock().unwrap() = Health::default();
    }

    /// It didn't answer, or said that it can't: `why` is for its owner.
    pub fn failed(&self, why: &str) {
        let mut health = self.health.lock().unwrap();
        health.failures += 1;
        // Once it was shut, a single failure shuts it again.
        if health.failures < FAILURES || health.shut.is_some_and(|until| Instant::now() < until) {
            return;
        }
        health.shut = Some(Instant::now() + SHUT);
        drop(health);
        warn!(project = self.project, address = self.origin, why, "the app's other address doesn't answer; its requests stay here for a while");
        tell(ADDRESS_FAILED, &self.project, kind(why), json!({"project": {"name": self.project}, "address": self.origin, "why": why}));
    }
}

/// `project` turned a visitor away, since it had no time for more.
pub fn busy(project: &str, elsewhere: bool) {
    if tell(APP_BUSY, project, "", json!({"project": {"name": project}, "overflow": elsewhere})) {
        info!(project, "the app is busy: visitors are turned away");
    }
}

/// What kind of failure `why` is: an address that limits this server and is gone an hour later is two
/// things to do for its owner. `it answered 429 TOO_MANY_REQUESTS` is its status, no answer is one kind.
fn kind(why: &str) -> &str {
    why.strip_prefix("it answered ").and_then(|rest| rest.split(' ').next()).unwrap_or("")
}

/// Send an event of `project`'s, unless one of this kind was in this period.
fn tell(event: &'static str, project: &str, kind: &str, payload: serde_json::Value) -> bool {
    static TOLD: Mutex<BTreeMap<(&str, String), u64>> = Mutex::new(BTreeMap::new());
    let about = format!("{project} {kind}");
    let period = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) / TELL_EVERY;
    if TOLD.lock().unwrap().insert((event, about.clone()), period) == Some(period) {
        return false;
    }
    crate::events::send_as(event, Some(crate::events::id_of(&format!("{event} {about} {period}"))), payload);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn one_that_fails_is_left_alone_for_a_while() {
        let address = Arc::new(Address::new("https://shop.example.com".into(), "shop".into()));
        assert_eq!(address.uri(&"/a?b=1".parse().unwrap()).unwrap(), "https://shop.example.com/a?b=1");
        address.failed("no answer");
        address.failed("no answer");
        address.answered();
        address.failed("no answer");
        address.failed("no answer");
        assert!(address.open(), "an answer in between counts");
        address.failed("no answer");
        assert!(!address.open() && address.go().is_none());
        address.health.lock().unwrap().shut = Some(Instant::now());
        assert!(address.open());
        address.failed("no answer");
        assert!(!address.open(), "one more failure is enough then");
    }

    #[test]
    fn a_new_reason_is_told_at_once() {
        let kinds = ["it answered 429 TOO_MANY_REQUESTS", "it answered 429 ", "it answered 404 NOT_FOUND", "it answered 503", "it sends visitors back to https://a", "tcp connect error"];
        assert_eq!(kinds.map(kind), ["429", "429", "404", "503", "", ""]);
        assert!(tell(ADDRESS_FAILED, "told", "429", json!({})) && !tell(ADDRESS_FAILED, "told", "429", json!({})));
        assert!(tell(ADDRESS_FAILED, "told", "404", json!({})));
    }

    #[test]
    fn it_gets_only_so_many_at_once() {
        let address = Arc::new(Address::new("https://shop.example.com".into(), "shop".into()));
        let mut going: Vec<Going> = (0..MOST).map(|_| address.go().unwrap()).collect();
        assert!(address.go().is_none());
        going.pop();
        assert!(address.go().is_some());
    }
}
