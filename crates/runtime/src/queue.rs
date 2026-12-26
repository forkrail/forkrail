//! The app's queue calls (`@vercel/queue`), sent to the router as this invocation's worker, so a
//! message is always the deployment's own project's (see `forkrail_common::queue`).
//!
//! The shim (`shim.mjs`) sends every `fetch` to a `*.vercel-queue.com` host here instead: a
//! loopback port the runtime listens on (`FORKRAIL_QUEUE`, `127.0.0.1:<port>:<secret>`, which the
//! shim takes out of the app's environment), with the secret in [`SECRET_HEADER`]. Each call is
//! then made again over a connection to the router's tunnel port, opened as the live worker with
//! its token (`FORKRAIL-QUEUE/1`): HTTP/1.1, bodies streamed both ways. The router answers it as
//! the queue service would. Between invocations Lambda freezes the environment, so a call only
//! runs while an invocation does.

use std::convert::Infallible;
use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use forkrail_common::{PurgeHello, send_queue};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, warn};

use crate::{egress, tls};

/// On each call from the shim: the secret this runtime gave it.
pub const SECRET_HEADER: &str = "x-forkrail-queue";
/// What the app is told: `FORKRAIL_QUEUE` → `127.0.0.1:<port>:<secret>`, and an OIDC token
/// `@vercel/queue` accepts as one (it only checks a JWT's shape and expiry; the router never reads it).
static APP_ENV: OnceLock<Vec<(String, String)>> = OnceLock::new();
static SECRET: OnceLock<String> = OnceLock::new();
/// How long the router has to answer a call's head (a receive may wait for messages).
const TIMEOUT: Duration = Duration::from_secs(60);

type Body = BoxBody<Bytes, hyper::Error>;

pub fn app_env() -> &'static [(String, String)] {
    APP_ENV.get().map_or(&[], Vec::as_slice)
}

/// Listen for the shim's queue calls. Called once, before the app starts.
pub fn start() {
    let listener = match std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.set_nonblocking(true).map(|()| l)).and_then(TcpListener::from_std) {
        Ok(listener) => listener,
        Err(e) => {
            warn!(error = %e, "queue listener failed: the app's queue calls fail");
            return;
        }
    };
    let Ok(addr) = listener.local_addr() else { return };
    let secret = forkrail_common::random_hex(16);
    let _ = SECRET.set(secret.clone());
    let mut env = vec![("FORKRAIL_QUEUE".to_owned(), format!("{addr}:{secret}"))];
    // `@vercel/queue` asks `@vercel/oidc` for a token before every call, which reads it from here
    // and refreshes it through Vercel when it's missing or expired: a well-formed one that never
    // expires keeps it from trying. The app's own, if it set one, stays. Other packages that read it
    // fail without it as with it, except `@vercel/blob`, which prefers it to BLOB_READ_WRITE_TOKEN
    // when BLOB_STORE_ID is set: then it isn't given.
    if !crate::userenv::is_set("VERCEL_OIDC_TOKEN") && !crate::userenv::is_set("BLOB_STORE_ID") {
        env.push(("VERCEL_OIDC_TOKEN".to_owned(), placeholder_token()));
    }
    let _ = APP_ENV.set(env);
    tokio::spawn(accept(listener));
}

/// A JWT `@vercel/oidc` takes as valid: three parts, a payload with `exp` far ahead. Unsigned and
/// meaningless; nothing on forkrail checks it.
fn placeholder_token() -> String {
    use base64::Engine;
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = enc.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = enc.encode(br#"{"iss":"forkrail","sub":"forkrail-runtime","exp":4102444800}"#);
    format!("{header}.{payload}.forkrail")
}

async fn accept(listener: TcpListener) {
    loop {
        let (app, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!(error = %e, "queue accept failed");
                continue;
            }
        };
        let _ = app.set_nodelay(true);
        tokio::spawn(async move {
            let served = hyper::server::conn::http1::Builder::new().keep_alive(true).serve_connection(TokioIo::new(app), service_fn(|req| async move { Ok::<_, Infallible>(call(req).await) }));
            if let Err(e) = served.await {
                debug!(error = %e, "queue connection ended");
            }
        });
    }
}

/// One call from the shim, made again to the router.
async fn call(mut req: Request<Incoming>) -> Response<Body> {
    let secret = req.headers_mut().remove(SECRET_HEADER);
    if !same(secret.as_ref().and_then(|v| v.to_str().ok()).unwrap_or_default(), SECRET.get().map_or("", String::as_str)) {
        return error(StatusCode::FORBIDDEN, "not this environment's queue call");
    }
    match tokio::time::timeout(TIMEOUT, forward(req)).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            warn!(error = %e, "queue call failed");
            error(StatusCode::BAD_GATEWAY, &format!("the queue call didn't reach the router: {e}"))
        }
        Err(_) => error(StatusCode::GATEWAY_TIMEOUT, "the router didn't answer the queue call in time"),
    }
}

/// The call to the router, as the invocation's worker, and its answer, streamed.
async fn forward(req: Request<Incoming>) -> Result<Response<Body>, String> {
    let session = egress::session().ok_or("no invocation is running")?;
    let tcp = TcpStream::connect(&session.router_addr).await.map_err(|e| format!("can't reach the router: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let mut router = tls::connect(&session.cert_sha256, tcp).await.map_err(|e| format!("can't reach the router: {e}"))?;
    send_queue(&mut router, &PurgeHello { worker_id: session.worker_id, token: session.token }).await.map_err(|e| e.to_string())?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(router)).await.map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            debug!(error = %e, "queue call's connection to the router ended");
        }
    });
    let response = sender.send_request(req).await.map_err(|e| e.to_string())?;
    Ok(response.map(BodyExt::boxed))
}

/// An answer of the runtime's own, in the queue service's shape (`{"error": …}`).
fn error(status: StatusCode, message: &str) -> Response<Body> {
    let body = serde_json::json!({ "error": message }).to_string();
    let mut response = Response::new(Full::new(Bytes::from(body)).map_err(|never: Infallible| match never {}).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn same(a: &str, b: &str) -> bool {
    !b.is_empty() && a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_placeholder_token_reads_as_a_jwt_that_never_expires() {
        use base64::Engine;
        let token = placeholder_token();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let payload: serde_json::Value = serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert!(payload["exp"].as_u64().unwrap() > 4_000_000_000);
    }

    #[test]
    fn secrets_compare_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abd", "abc") && !same("", ""));
    }
}
