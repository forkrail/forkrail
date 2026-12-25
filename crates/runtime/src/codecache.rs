//! A Node app's code cache: V8's compiled code of the modules the app loads, so that a cold start
//! reads compiled code instead of compiling every module again (what Vercel calls bytecode
//! caching). Starting a Node app is mostly compiling: tens of thousands of lines of a framework
//! and its packages, before the first request, in a new environment every time.
//!
//! The cache is made after the app has run, as Vercel makes theirs: what V8 compiled to start the
//! app and to answer the requests since, the functions it compiles only when a request first calls
//! them included (most of a framework's code: Node's own compile cache has only what ran as the
//! modules loaded). The shim compiles each CommonJS module itself (Next.js's server and pages, most
//! packages) and keeps it; asked for the cache (`{"code_cache": true}`, with the version's token:
//! main.rs `code_cache_asked`), the runtime asks the shim
//! on a request of its own, with the secret the app started with (`HEADER`), and answers with the
//! pack of every module's compiled code as it stands then.
//!
//! The deploy asks for it in the background, once a deployment is live, and ships it with the
//! project's next deployment, as a layer: at `/opt/forkrail-cache` (the CLI's codecache.rs). Each
//! module's cache is named by a hash of its source, so a module that deployment changed is compiled
//! as before, and one it kept (a framework, the packages) is read compiled. Deploys take no longer.
//! V8 takes a cache only from the same V8 with the same flags: after Lambda moves the runtime to a
//! newer Node, V8 turns the cache down and the app starts as it would without one, until the next
//! cache is made there.
//!
//! A production deployment has a second cache, its own: made from it while it runs, added to as its
//! requests reach more of its code, and downloaded by each new environment (livecache.rs). The
//! shim reads a module from that one, and from the shipped one until it arrives.
//!
//! V8 runs a cache as it finds it, so one that's wrong can crash the app. An app that doesn't start
//! with its caches, or crashes later, is started without them from then on (`failed_to_start`,
//! `exited`), and the next cache made there replaces the deployment's own (`CodeCacheReport::fresh`).
//!
//! ES modules have none: Node compiles them itself. Its own compile cache, one file per module,
//! made cold starts on Lambda slower, not faster (a new environment reads each file slowly the
//! first time), which is also why this cache is one file.
//!
//! A project that sets `NODE_COMPILE_CACHE` (or `NODE_DISABLE_COMPILE_CACHE`) keeps its own
//! setting and has none of this, and `FORKRAIL_CODE_CACHE=0` in its env vars turns it off.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use forkrail_common::CodeCacheReport;

use crate::app::UserApp;

/// Where a deployment's cache is: its layer, under `/opt` (forkrail_common's `CODE_CACHE_ZIP_DIR`),
/// one file read whole.
const SHIPPED: &str = "/opt/forkrail-cache/cjs.pack";
/// The request header the shim answers with the cache, its value the secret (shim.mjs). Taken off
/// every request the router sends.
pub const HEADER: &str = "x-forkrail-code-cache";
/// The most of a cache an invocation answers with: base64 in JSON, under Lambda's 6 MB. The shim
/// leaves out what doesn't fit, smallest first.
const MAX_SENT_BYTES: usize = 4 << 20;
/// How long the shim may take to serialize and zip it.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Not for this app: why.
    Off(&'static str),
    /// The shim compiles CommonJS modules with the deployment's cache, if it was shipped one, and
    /// keeps them for the next.
    On,
}

/// What this environment does with the cache.
pub fn mode() -> &'static Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    MODE.get_or_init(|| mode_with(crate::userenv::is_set, crate::userenv::var("FORKRAIL_CODE_CACHE").as_deref()))
}

fn mode_with(is_set: impl Fn(&str) -> bool, setting: Option<&str>) -> Mode {
    if is_set("NODE_COMPILE_CACHE") || is_set("NODE_DISABLE_COMPILE_CACHE") {
        return Mode::Off("the project sets Node's compile cache itself");
    }
    if setting.is_some_and(|s| s.trim() == "0") {
        return Mode::Off("FORKRAIL_CODE_CACHE=0");
    }
    Mode::On
}

/// The secret the runtime asks the shim for the cache with: this environment's own.
fn secret() -> &'static str {
    static SECRET: OnceLock<String> = OnceLock::new();
    SECRET.get_or_init(|| forkrail_common::random_hex(16))
}

/// The env vars a Node app starts with for `mode`: `FORKRAIL_CODE_CACHE_SECRET` turns the shim's
/// part on, `FORKRAIL_CJS_CACHE` is the shipped cache, and `FORKRAIL_CJS_LIVE` where the
/// deployment's own will be.
pub fn node_env(mode: &Mode) -> Vec<(&'static str, String)> {
    let (shipped, live) = given();
    node_env_with(mode, secret(), shipped, live.then(crate::livecache::file))
}

fn node_env_with(mode: &Mode, secret: &str, shipped: bool, live: Option<PathBuf>) -> Vec<(&'static str, String)> {
    if *mode != Mode::On {
        return Vec::new();
    }
    let mut env = vec![("FORKRAIL_CODE_CACHE_SECRET", secret.to_owned())];
    if shipped {
        env.push(("FORKRAIL_CJS_CACHE", SHIPPED.to_owned()));
    }
    if let Some(live) = live {
        env.push(("FORKRAIL_CJS_LIVE", live.to_string_lossy().into_owned()));
    }
    env
}

/// The app didn't start, or crashed, with the caches it was given: it gets none any more.
static WITHOUT: AtomicBool = AtomicBool::new(false);
/// It crashed as it started: worth another start at once.
static AGAIN: AtomicBool = AtomicBool::new(false);

/// Which caches the app is given: the shipped one, and the deployment's own.
fn given() -> (bool, bool) {
    if WITHOUT.load(Ordering::Relaxed) {
        return (false, false);
    }
    (Path::new(SHIPPED).is_file(), crate::livecache::started())
}

/// How a program ends that ran into something impossible, as a wrong cache makes V8: a bad
/// instruction or address, or V8 stopping itself. Not killed from outside (out of memory).
fn is_crash(signal: Option<i32>) -> bool {
    signal.is_some_and(|signal| [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGTRAP, libc::SIGABRT, libc::SIGFPE].contains(&signal))
}

/// The app ended before it listened, by `signal` if one ended it. Whatever the reason, the next
/// start is without a cache; and there's one at once (`again`) if it crashed.
pub fn failed_to_start(signal: Option<i32>) {
    if given() != (false, false) && *mode() == Mode::On {
        WITHOUT.store(true, Ordering::Relaxed);
        AGAIN.store(is_crash(signal), Ordering::Relaxed);
    }
}

/// Whether to start the app again now, once.
pub fn again() -> bool {
    AGAIN.swap(false, Ordering::Relaxed)
}

/// The running app ended, by `signal` if one ended it.
pub fn exited(signal: Option<i32>) {
    if is_crash(signal) {
        WITHOUT.store(true, Ordering::Relaxed);
    }
}

/// What the shim said of the cache when the app last started (how many modules it read compiled),
/// for the code cache's report.
static OUTCOME: Mutex<Option<String>> = Mutex::new(None);

pub fn set_outcome(outcome: Option<String>) {
    *OUTCOME.lock().unwrap() = outcome;
}

/// The app's cache as it stands, for a `CodeCacheRequest`.
pub async fn collect(app: &UserApp, report: &mut CodeCacheReport) -> Result<(), String> {
    if let Mode::Off(why) = mode() {
        report.off = true;
        return Err(format!("off: {why}"));
    }
    report.started_with = OUTCOME.lock().unwrap().clone();
    let asked = tokio::time::timeout(ASK_TIMEOUT, app.code_cache(HEADER, secret(), MAX_SENT_BYTES + (64 << 10))).await;
    let (headers, pack) = asked.map_err(|_| format!("the app took over {} s to make it", ASK_TIMEOUT.as_secs()))??;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    if pack.len() > MAX_SENT_BYTES {
        return Err(format!("the code cache is {} KB zipped, over the {} KB an answer holds", pack.len() >> 10, MAX_SENT_BYTES >> 10));
    }
    report.files = header("x-forkrail-code-cache-files").parse().unwrap_or(0);
    report.left_out = header("x-forkrail-code-cache-left").parse().unwrap_or(0);
    report.node = header("x-forkrail-code-cache-node");
    report.requests = header("x-forkrail-code-cache-requests").parse().unwrap_or(0);
    report.fresh = WITHOUT.load(Ordering::Relaxed);
    report.pack = base64::engine::general_purpose::STANDARD.encode(&pack);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_unless_the_project_says_otherwise() {
        let none = |_: &str| false;
        assert_eq!(mode_with(none, None), Mode::On);
        assert_eq!(mode_with(none, Some("1")), Mode::On);
        assert_eq!(mode_with(none, Some(" 0 ")), Mode::Off("FORKRAIL_CODE_CACHE=0"));
        let own = |name: &str| name == "NODE_COMPILE_CACHE";
        assert!(matches!(mode_with(own, None), Mode::Off(why) if !why.is_empty()));
        let disabled = |name: &str| name == "NODE_DISABLE_COMPILE_CACHE";
        assert!(matches!(mode_with(disabled, None), Mode::Off(_)));
    }

    #[test]
    fn what_a_wrong_cache_ends_an_app_with() {
        for crash in [libc::SIGSEGV, libc::SIGTRAP, libc::SIGILL, libc::SIGABRT] {
            assert!(is_crash(Some(crash)));
        }
        // An exit of its own, killed for its memory, asked to stop.
        for other in [None, Some(libc::SIGKILL), Some(libc::SIGTERM)] {
            assert!(!is_crash(other));
        }
    }

    #[test]
    fn what_the_app_starts_with() {
        assert_eq!(node_env_with(&Mode::Off("x"), "s", true, Some("/tmp/live.pack".into())), vec![]);
        assert_eq!(node_env_with(&Mode::On, "s", false, None), vec![("FORKRAIL_CODE_CACHE_SECRET", "s".to_owned())]);
        assert_eq!(node_env_with(&Mode::On, "s", true, None), vec![("FORKRAIL_CODE_CACHE_SECRET", "s".to_owned()), ("FORKRAIL_CJS_CACHE", SHIPPED.to_owned())]);
        assert_eq!(
            node_env_with(&Mode::On, "s", false, Some("/tmp/live.pack".into())),
            vec![("FORKRAIL_CODE_CACHE_SECRET", "s".to_owned()), ("FORKRAIL_CJS_LIVE", "/tmp/live.pack".to_owned())]
        );
        // Where the layer puts it.
        assert_eq!(SHIPPED, format!("/opt/{}cjs.pack", forkrail_common::CODE_CACHE_ZIP_DIR));
        assert_eq!(secret().len(), 32);
    }
}
