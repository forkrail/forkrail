//! WebSockets (`forkrail_common::websocket`). The router sends each socket as one extended CONNECT
//! stream (RFC 8441) on the tunnel. Here it becomes an HTTP/1.1 upgrade on a connection of its own
//! to the app, as a browser would ask it, with the visitor's headers as the router passed them on
//! and a key of the runtime's own. The app's `101` goes back as a `200` with the app's headers
//! (its protocol, its extensions, its cookies); anything else the app answers goes back as any
//! answer does. Once both are open, bytes go through as they are until either side ends.
//!
//! A socket isn't a request: it holds no request slot, and keeps the invocation from going idle
//! while it's open (`worker.rs`). It ends with the invocation, if the router hasn't closed it by then.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use forkrail_common::websocket::{self, End, Plain, Room, Signal, Source, pump};
use forkrail_common::{InflightGuard, strip_hop_by_hop};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::header::{CONNECTION, CONTENT_LENGTH, HeaderName, HeaderValue, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, TRANSFER_ENCODING, UPGRADE};
use hyper::upgrade::OnUpgrade;
use hyper::{Method, Request, Response, StatusCode, Version};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::app::AppBody;

/// How long the app has to answer an upgrade, from the connection on.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes the runtime holds, over all its sockets, for apps that aren't reading what the tunnel
/// brings them.
const ROOM: usize = 64 << 20;
const REPLY_HEADER: &str = "x-forkrail-reply-to";

/// Whether the router's request is a socket: an extended CONNECT for `websocket`.
pub fn asked(req: &Request<Incoming>) -> bool {
    req.method() == Method::CONNECT && req.extensions().get::<hyper::ext::Protocol>().is_some_and(|p| p.as_str().eq_ignore_ascii_case(websocket::PROTOCOL))
}

fn room() -> &'static Arc<Room> {
    static ROOM_: OnceLock<Arc<Room>> = OnceLock::new();
    ROOM_.get_or_init(|| Room::new(ROOM))
}

/// `Sec-WebSocket-Accept` for `key` (RFC 6455 4.2.2).
pub fn accept(key: &[u8]) -> String {
    let mut input = key.to_vec();
    input.extend_from_slice(websocket::GUID.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
    base64::engine::general_purpose::STANDARD.encode(digest.as_ref())
}

fn empty() -> AppBody {
    Empty::<Bytes>::new().map_err(|never| match never {}).boxed()
}

fn plain(status: StatusCode, text: &'static str) -> Response<AppBody> {
    let mut response = Response::new(http_body_util::Full::new(Bytes::from_static(text.as_bytes())).map_err(|never| match never {}).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(hyper::header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response
}

/// Open a socket on the app listening at `authority`, for the router's request whose head is
/// `parts` (already pointed at the app: `UserApp::prepare`). `on_router` is the tunnel stream's
/// side, `guard` counts the socket as open until it ends, and `closing` ends it with the invocation.
pub async fn open(mut parts: hyper::http::request::Parts, on_router: OnUpgrade, authority: String, guard: InflightGuard, closing: watch::Receiver<bool>) -> Response<AppBody> {
    let path = parts.uri.path_and_query().map_or("/", |pq| pq.as_str()).to_owned();
    parts.method = Method::GET;
    parts.version = Version::HTTP_11;
    parts.uri = match path.parse() {
        Ok(uri) => uri,
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Bad request\n"),
    };
    let headers = &mut parts.headers;
    strip_hop_by_hop(headers);
    for name in [CONTENT_LENGTH, TRANSFER_ENCODING, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_ACCEPT] {
        headers.remove(name);
    }
    let mut key = [0u8; 16];
    getrandom_fill(&mut key);
    let key = base64::engine::general_purpose::STANDARD.encode(key);
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(SEC_WEBSOCKET_KEY, HeaderValue::from_str(&key).expect("base64 is a valid header"));
    if !headers.contains_key(SEC_WEBSOCKET_VERSION) {
        headers.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
    }
    let request = Request::from_parts(parts, empty());

    let handshake = async {
        let tcp = TcpStream::connect(&authority).await?;
        let _ = tcp.set_nodelay(true);
        let (mut sender, conn) = hyper::client::conn::http1::Builder::new().handshake(TokioIo::new(tcp)).await?;
        // Polled for its life: the upgrade hands the connection over once the head is read.
        tokio::spawn(async move {
            if let Err(e) = conn.with_upgrades().await {
                debug!(error = %e, "app socket connection ended");
            }
        });
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(sender.send_request(request).await?)
    };
    let mut response = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            warn!(error = %e, "the app's connection failed before it answered the WebSocket");
            return plain(StatusCode::BAD_GATEWAY, "The app didn't answer the WebSocket upgrade.\n");
        }
        Err(_) => return plain(StatusCode::GATEWAY_TIMEOUT, "The app didn't answer the WebSocket upgrade in time.\n"),
    };
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        // Refused, or answered as a page: that answer goes back as it is.
        let (mut parts, body) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers);
        parts.headers.remove(REPLY_HEADER);
        parts.headers.remove(websocket::ANSWER_STATUS);
        if parts.status.is_success() {
            // A 2xx here is the socket opening: the router gets the app's status beside a 502.
            parts.headers.insert(websocket::ANSWER_STATUS, HeaderValue::from(parts.status.as_u16()));
            parts.status = StatusCode::BAD_GATEWAY;
        }
        parts.version = Version::HTTP_2;
        return Response::from_parts(parts, body.boxed());
    }
    let accepted = response.headers().get(SEC_WEBSOCKET_ACCEPT).is_some_and(|v| v.as_bytes() == accept(key.as_bytes()).as_bytes());
    let upgraded = response.headers().get(UPGRADE).is_some_and(|v| websocket::names(v.as_bytes(), "websocket"));
    if !accepted || !upgraded {
        warn!(accepted, upgraded, "the app's 101 isn't a WebSocket's");
        return plain(StatusCode::BAD_GATEWAY, "The app's answer to the WebSocket upgrade wasn't one.\n");
    }
    let on_app = hyper::upgrade::on(&mut response);
    let (mut parts, _) = response.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    parts.headers.remove(SEC_WEBSOCKET_ACCEPT);
    parts.headers.remove(REPLY_HEADER);
    parts.headers.remove(websocket::ANSWER_STATUS);
    parts.headers.remove(CONTENT_LENGTH);
    parts.status = StatusCode::OK;
    parts.version = Version::HTTP_2;
    tokio::spawn(carry(on_router, on_app, guard, closing));
    Response::from_parts(parts, empty())
}

fn getrandom_fill(buf: &mut [u8]) {
    use ring::rand::SecureRandom;
    ring::rand::SystemRandom::new().fill(buf).expect("OS random source unavailable");
}

/// Bytes both ways until both have ended, either fails, or the invocation ends.
async fn carry(on_router: OnUpgrade, on_app: OnUpgrade, guard: InflightGuard, mut closing: watch::Receiver<bool>) {
    let _guard = guard;
    let (router, app) = match tokio::join!(on_router, on_app) {
        (Ok(router), Ok(app)) => (router, app),
        (router, app) => {
            debug!(router = router.is_ok(), app = app.is_ok(), "a socket ended before it opened");
            return;
        }
    };
    let (mut router_r, mut router_w) = tokio::io::split(TokioIo::new(router));
    let (mut app_r, mut app_w) = tokio::io::split(TokioIo::new(app));
    let (_signal, watch) = watch::channel(Signal::default());
    let activity = websocket::Activity::new();
    let (mut plain_in, mut plain_out) = (Plain, Plain);
    // The tunnel's side is an HTTP/2 stream: always read (see `forkrail_common::websocket`).
    let rooms = [&**room()];
    let to_app = pump(&mut router_r, &mut app_w, Source::Stream { high_water: websocket::HIGH_WATER }, &rooms, &mut plain_in, watch.clone(), &activity);
    let to_router = pump(&mut app_r, &mut router_w, Source::Plain, &rooms, &mut plain_out, watch, &activity);
    tokio::pin!(to_app, to_router);
    let (mut app_done, mut router_done) = (false, false);
    while !(app_done && router_done) {
        tokio::select! {
            (end, _) = &mut to_app, if !app_done => {
                app_done = true;
                if end != End::Done {
                    debug!(?end, "socket ended toward the app");
                    break;
                }
            }
            (end, _) = &mut to_router, if !router_done => {
                router_done = true;
                if end != End::Done {
                    debug!(?end, "socket ended toward the router");
                    break;
                }
            }
            _ = closing.wait_for(|closing| *closing) => break,
        }
    }
}

/// The echo app's socket (no app configured): the bytes come back as they are.
pub fn echo(req: Request<Incoming>, guard: InflightGuard) -> Response<AppBody> {
    let mut req = req;
    let on_router = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let _guard = guard;
        if let Ok(upgraded) = on_router.await {
            let (mut r, mut w) = tokio::io::split(TokioIo::new(upgraded));
            let _ = tokio::io::copy(&mut r, &mut w).await;
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut w).await;
        }
    });
    let mut response = Response::new(empty());
    response.headers_mut().insert(HeaderName::from_static("x-echo-socket"), HeaderValue::from_static("1"));
    response
}

#[cfg(test)]
mod tests {
    #[test]
    fn accept_is_rfc_6455s() {
        // RFC 6455 1.3's example.
        assert_eq!(super::accept(b"dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
