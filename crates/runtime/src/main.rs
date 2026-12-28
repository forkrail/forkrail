//! Lambda worker runtime. Each invocation dials the router, then serves HTTP/2
//! requests the router sends over that connection until the router retires it.
//! A warm invocation (`{"warm": true}`) only makes sure the app has started and
//! returns, leaving the environment frozen for the first worker that needs it. A code cache
//! invocation (`{"code_cache": true}`, sent by control once a deployment is live, with the token
//! only control and this version know) answers with the code cache of what the app has compiled by
//! then (`codecache.rs`).
//! In a box for a program that always runs (`daemon.rs`), the one invocation is that program's life.
//! Requests go to the user's app, Node or Python (see `app.rs` for its configuration), or
//! to the built-in echo app when none is configured.

mod codecache;
mod cpu;
mod daemon;
mod echo;
mod egress;
mod livecache;
mod logs;
mod mem;
mod modulepack;
mod net;
mod nextcache;
mod ownhosts;
mod edgeconfig;
mod purge;
mod queue;
mod rolekeys;
mod app;
mod tls;
mod userenv;
mod websocket;
mod worker;

use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use forkrail_common::{APP_START_FAILED, CodeCacheReport, EndReason, InvokePayload, LOCAL_PAYLOAD_ENV, WARM_HOLD_MAX_MS, WarmReport, WarmRequest, random_hex};
use lambda_runtime::{Diagnostic, Error, LambdaEvent, service_fn};
use tracing::{debug, error, info};
use tracing_subscriber::EnvFilter;

use crate::app::Supervisor;
use crate::worker::App;

/// Lambda's maximum function timeout, used as the deadline in local mode.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(1800);

static ENV_ID: OnceLock<String> = OnceLock::new();
static INVOCATIONS: AtomicU64 = AtomicU64::new(0);

/// Random id for this execution environment. It survives freeze/thaw, so a
/// repeated id across invocations means Lambda reused a warm environment.
pub fn env_id() -> &'static str {
    ENV_ID.get_or_init(|| random_hex(6))
}

fn next_invocation() -> u64 {
    INVOCATIONS.fetch_add(1, Ordering::Relaxed) + 1
}

fn main() -> Result<(), Error> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .without_time()
        .init();

    // Before anything else: nothing of this process should be read by the app, which runs as the
    // same user. Not dumpable, its /proc files (`environ`, `mem`) belong to root. The app's own
    // process, started by exec, is dumpable again (its memory figures keep coming from /proc).
    // Lambda refuses the call, though: there the app can read all of this process. So nothing may
    // be left in it that's worth more than what the app has anyway, as its worker's token is (good
    // for this worker, of its own project) and the role's keys aren't: those go, below.
    #[cfg(target_os = "linux")]
    // SAFETY: a plain syscall on this process.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        debug!(error = %std::io::Error::last_os_error(), "the runtime stays dumpable");
    }
    // The deployment's sealed env file, when its variables didn't fit Lambda's environment.
    match userenv::load() {
        Ok(0) => {}
        Ok(count) => info!(count, "env vars from the deployment's sealed file"),
        Err(e) => {
            error!(error = %e, "the deployment's env vars can't be read: not starting its app without them");
            return Err(e.into());
        }
    }
    // SAFETY: this is the only thread until the async runtime is made, below.
    let cache = unsafe { livecache::asked() };
    if rolekeys::shared_role() {
        // SAFETY: as above.
        unsafe { rolekeys::forget() };
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run(cache))
}

async fn run(cache: Option<livecache::Asked>) -> Result<(), Error> {
    let daemon = daemon::asked();
    // First of all, for it to arrive as Node is ready to load the app: it runs beside all that follows.
    livecache::start(cache.filter(|_| daemon.is_none()));
    // Before the app starts, which is told where the listeners are.
    egress::start();
    purge::start();
    queue::start();
    nextcache::start();
    // Kept up to date by the requests a daemon doesn't get: it reads them from the network.
    if daemon.is_none() {
        edgeconfig::start();
    }
    let supervisor = app::Config::from_env().filter(|_| daemon.is_none()).map(|config| Arc::new(Supervisor::new(config)));
    if let Some(supervisor) = &supervisor {
        // Start the app during init, so the first invocation finds it ready. If it fails,
        // the invocation tries again and returns the error to the router.
        supervisor.ready_ahead().await;
    }

    if let Ok(raw) = std::env::var(LOCAL_PAYLOAD_ENV) {
        let local: serde_json::Value = serde_json::from_str(&raw)?;
        if let Some(request) = warm_request(&local) {
            println!("{}", serde_json::to_string(&warm(&supervisor, &request).await)?);
            return Ok(());
        }
        if let Some(allowed) = code_cache_asked(&local) {
            println!("{}", serde_json::to_string(&code_cache(&supervisor, allowed).await)?);
            return Ok(());
        }
        let payload: InvokePayload = serde_json::from_str(&raw)?;
        let app = match current_app(&supervisor).await {
            Ok(app) => app,
            // As Lambda's answer would say it, for the router's local spawner; then exits with 1.
            Err(e) => {
                println!("{}", serde_json::to_string(&app_start_failed(&e))?);
                return Err(e);
            }
        };
        let report = worker::run(payload, SystemTime::now() + LOCAL_TIMEOUT, app).await?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }

    lambda_runtime::run(service_fn(|event: LambdaEvent<serde_json::Value>| {
        let (supervisor, daemon) = (supervisor.clone(), daemon.clone());
        async move {
            if let Some(request) = warm_request(&event.payload) {
                return Ok(serde_json::to_value(warm(&supervisor, &request).await).map_err(Error::from)?);
            }
            if let Some(allowed) = code_cache_asked(&event.payload) {
                return Ok(serde_json::to_value(code_cache(&supervisor, allowed).await).map_err(Error::from)?);
            }
            let deadline = event.context.deadline();
            let payload: InvokePayload = serde_json::from_value(event.payload).map_err(Error::from)?;
            let app = match daemon {
                Some(run) => App::Daemon(daemon::Daemon::new(run)),
                None => current_app(&supervisor).await.map_err(|e| app_start_failed(&e))?,
            };
            let report = worker::run(payload, deadline, app).await?;
            if let (EndReason::AppExited, Some(supervisor)) = (report.end_reason, &supervisor) {
                // Restart now rather than in the next invocation, which then starts warm.
                supervisor.ready_ahead().await;
            }
            Ok::<_, Diagnostic>(serde_json::to_value(report).map_err(Error::from)?)
        }
    }))
    .await
}

/// The invocation's error when the app couldn't start: named so the router tells it from a
/// failure of its own (`APP_START_FAILED`).
fn app_start_failed(error: &Error) -> Diagnostic {
    Diagnostic { error_type: APP_START_FAILED.to_owned(), error_message: error.to_string() }
}

/// The payload as a warm request, if it is one.
fn warm_request(payload: &serde_json::Value) -> Option<WarmRequest> {
    if payload.get("warm").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    serde_json::from_value(payload.clone()).ok()
}

/// A warm invocation: the app is started if it isn't running (init started it in a new
/// environment), nothing is sent to it, and the invocation stays a moment so that others sent
/// with it land in environments of their own.
async fn warm(supervisor: &Option<Arc<Supervisor>>, request: &WarmRequest) -> WarmReport {
    let env_invocations = next_invocation();
    let (ok, app_start_ms, error) = match supervisor {
        None => (true, 0, None),
        Some(supervisor) => match supervisor.ready().await {
            Ok(app) => (true, app.take_start_ms(), None),
            Err(e) => (false, 0, Some(e.to_string())),
        },
    };
    // Frozen before its cache arrived, the environment would be left with half of one.
    tokio::join!(tokio::time::sleep(Duration::from_millis(request.hold_ms.min(WARM_HOLD_MAX_MS))), livecache::ended());
    WarmReport { warm: true, ok, env_id: env_id().to_owned(), env_invocations, app_start_ms, error }
}

/// Whether the payload asks for the code cache (None if it doesn't), and with the token this
/// version was published with: anything else that may invoke the function (a router) gets none of
/// its compiled code.
fn code_cache_asked(payload: &serde_json::Value) -> Option<bool> {
    if payload.get("code_cache").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let token = payload.get("token").and_then(serde_json::Value::as_str);
    Some(token_matches(std::env::var(forkrail_common::codecache::TOKEN_ENV).ok().as_deref(), token))
}

/// A version published without a token takes no code cache request at all.
fn token_matches(own: Option<&str>, given: Option<&str>) -> bool {
    match (own.filter(|own| !own.is_empty()), given) {
        (Some(own), Some(given)) => worker::constant_time_eq(own.as_bytes(), given.as_bytes()),
        _ => false,
    }
}

/// A code cache invocation: the app's code cache as it stands, made by the app (started in init,
/// as always, and in an environment that has served requests, what they compiled too). Not
/// `allowed` (`code_cache_asked`), nothing; nor is the app started for it.
async fn code_cache(supervisor: &Option<Arc<Supervisor>>, allowed: bool) -> CodeCacheReport {
    let mut report = CodeCacheReport { code_cache: true, ..Default::default() };
    if !allowed {
        report.error = Some("refused: a code cache request needs this deployment's token".to_owned());
        // As after any invocation, the environment may freeze next: not with half a cache.
        livecache::ended().await;
        return report;
    }
    let Some(supervisor) = supervisor else {
        report.error = Some("the deployment has no app of its own".to_owned());
        return report;
    };
    let app = match supervisor.ready().await {
        Ok(app) => app,
        Err(e) => {
            report.error = Some(format!("the app didn't start: {}", e.to_string().chars().take(1000).collect::<String>()));
            return report;
        }
    };
    report.app_start_ms = app.take_start_ms();
    if let Err(e) = codecache::collect(&app, &mut report).await {
        report.error = Some(e);
    }
    livecache::ended().await;
    report
}

async fn current_app(supervisor: &Option<Arc<Supervisor>>) -> Result<App, Error> {
    Ok(match supervisor {
        Some(supervisor) => App::User(supervisor.ready().await?),
        None => App::Echo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_cache_request_needs_the_versions_token() {
        assert!(token_matches(Some("abc123"), Some("abc123")));
        assert!(!token_matches(Some("abc123"), Some("abc124")));
        assert!(!token_matches(Some("abc123"), Some("abc12")));
        assert!(!token_matches(Some("abc123"), None));
        // Published without one: none is right.
        assert!(!token_matches(None, Some("")));
        assert!(!token_matches(Some(""), Some("")));
        assert!(!token_matches(None, None));
        assert_eq!(code_cache_asked(&serde_json::json!({"warm": true})), None);
        assert_eq!(code_cache_asked(&serde_json::json!({"code_cache": false})), None);
        assert_eq!(code_cache_asked(&serde_json::json!({"code_cache": true, "token": "x"})), Some(false));
    }
}
