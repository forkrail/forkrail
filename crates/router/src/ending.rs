//! The end of an answer on HTTP/2, in the same frame as its last piece.
//!
//! An answer whose end isn't known with its last piece ends in an empty DATA frame of its own, and
//! some clients take only so many of those on a connection: CloudFront ends one after a hundred, in
//! all the time it's open (`GOAWAY`, `too_many_empty_data_frames`), with every request still on it.
//! Those are many viewers', of any project: until 2026-12-25 they were cut short or answered 503 by
//! CloudFront, while this router had them down as answered.
//!
//! So each piece is looked behind before it goes: when its answer is over, it says so itself. Only
//! an answer that ends some time after its last piece still needs the empty frame. A connection of
//! CloudFront's that has had `WORN` of those takes no more requests (a `GOAWAY` with no error: what's
//! on it is finished, and the client opens another), and until it's done, a piece waits up to `HOLD`
//! for the end that may follow it. Anybody else's goes on: they count no frames, and Node's own
//! `fetch` fails what's under way when it's told to go.
//!
//! It also knows when a connection has nothing under way (`Ends::unused`): one that asks for nothing
//! is somebody's place for nothing, and on HTTP/2 nobody else ends it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use hyper::{HeaderMap, Response, Version};
use tokio::sync::Notify;
use tokio::time::Sleep;

use crate::BoxError;
use crate::front::EDGE_ID;
use crate::proxy::ResponseBody;

/// Empty frames a connection sends before it's let go: well under a hundred, since the answers
/// still on it may need one each.
const WORN: u32 = 40;
/// How long a piece on such a connection waits for its answer's end.
const HOLD: Duration = Duration::from_millis(10);

/// The empty frames a connection has sent, and what's under way on it.
pub struct Ends {
    empty: AtomicU32,
    /// Whether CloudFront has the connection, ours or one that somebody put in front of their app.
    counted: AtomicBool,
    worn: Notify,
    /// It speaks HTTP/2, as its first request says.
    http2: AtomicBool,
    /// Requests whose answers aren't over, and since when there's been another number of them.
    under_way: Mutex<(u32, Instant)>,
}

impl Default for Ends {
    fn default() -> Self {
        Self { empty: AtomicU32::default(), counted: AtomicBool::default(), worn: Notify::default(), http2: AtomicBool::default(), under_way: Mutex::new((0, Instant::now())) }
    }
}

/// A request that came on a connection, until its answer is over or given up.
pub struct Asked(Arc<Ends>);

impl Drop for Asked {
    fn drop(&mut self) {
        self.0.count(|n| n.saturating_sub(1));
    }
}

impl Ends {
    /// A request came on it.
    pub fn asked(self: &Arc<Self>, version: Version, headers: &HeaderMap) -> Asked {
        if version == Version::HTTP_2 {
            self.http2.store(true, Ordering::Relaxed);
        }
        if headers.contains_key(EDGE_ID) {
            self.counted.store(true, Ordering::Relaxed);
        }
        self.count(|n| n.saturating_add(1));
        Asked(self.clone())
    }

    fn count(&self, now: impl FnOnce(u32) -> u32) {
        let mut under_way = self.under_way.lock().unwrap();
        *under_way = (now(under_way.0), Instant::now());
    }

    pub fn is_http2(&self) -> bool {
        self.http2.load(Ordering::Relaxed)
    }

    /// How long nothing has been under way on it. On HTTP/1 an answer counts only until it begins.
    pub fn quiet(&self) -> Option<Duration> {
        let (n, since) = *self.under_way.lock().unwrap();
        (n == 0).then(|| since.elapsed())
    }

    /// Once nothing has been under way for as long as `most` says then.
    pub async fn unused(&self, most: impl Fn() -> Duration) {
        loop {
            let left = most().saturating_sub(self.quiet().unwrap_or_default());
            if left.is_zero() {
                return;
            }
            tokio::time::sleep(left).await;
        }
    }

    pub fn empty(&self) -> u32 {
        self.empty.load(Ordering::Relaxed)
    }

    fn is_worn(&self) -> bool {
        self.empty() >= WORN && self.counted.load(Ordering::Relaxed)
    }

    fn sent(&self) {
        self.empty.fetch_add(1, Ordering::Relaxed);
        if self.is_worn() {
            self.worn.notify_one();
        }
    }

    /// Once the connection should take no more requests.
    pub async fn worn(&self) {
        self.worn.notified().await;
    }
}

/// `response`, with its end in its last frame wherever that's known in time.
pub fn with_last(response: Response<ResponseBody>, version: Version, asked: Asked) -> Response<ResponseBody> {
    if version != Version::HTTP_2 || response.body().is_end_stream() {
        return response;
    }
    response.map(|inner| Ending { inner, piece: None, next: None, ended: false, hold: None, ends: asked.0.clone(), _asked: asked }.boxed())
}

struct Ending {
    inner: ResponseBody,
    /// Read, and not passed on until what follows it is known.
    piece: Option<Bytes>,
    /// What does.
    next: Option<Result<Frame<Bytes>, BoxError>>,
    ended: bool,
    hold: Option<Pin<Box<Sleep>>>,
    ends: Arc<Ends>,
    _asked: Asked,
}

impl Ending {
    fn poll_inner(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        loop {
            match Pin::new(&mut self.inner).poll_frame(cx) {
                // Nothing, and a frame all the same if it went.
                Poll::Ready(Some(Ok(frame))) if frame.data_ref().is_some_and(Bytes::is_empty) => {
                    if self.inner.is_end_stream() {
                        return Poll::Ready(None);
                    }
                }
                polled => return polled,
            }
        }
    }
}

impl Body for Ending {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if this.piece.is_none() {
            let frame = match this.next.take() {
                Some(next) => Some(next),
                None if this.ended => return Poll::Ready(None),
                None => std::task::ready!(this.poll_inner(cx)),
            };
            match frame {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => this.piece = Some(data),
                    // Trailers, which end it.
                    Err(frame) => return Poll::Ready(Some(Ok(frame))),
                },
                Some(Err(e)) => return Poll::Ready(Some(Err(e))),
                None => {
                    // Its last piece went without a word of it.
                    this.ended = true;
                    this.ends.sent();
                    return Poll::Ready(None);
                }
            }
        }
        if this.inner.is_end_stream() {
            this.ended = true;
        } else {
            match this.poll_inner(cx) {
                Poll::Ready(None) => this.ended = true,
                Poll::Ready(next) => this.next = next,
                Poll::Pending if this.ends.is_worn() => {
                    std::task::ready!(this.hold.get_or_insert_with(|| Box::pin(tokio::time::sleep(HOLD))).as_mut().poll(cx));
                }
                Poll::Pending => {}
            }
        }
        this.hold = None;
        Poll::Ready(this.piece.take().map(|data| Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.piece.is_none() && self.next.is_none() && (self.ended || self.inner.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        // Asked before the first piece; after it, what's read ahead isn't the inner body's any more.
        if self.piece.is_none() && self.next.is_none() { self.inner.size_hint() } else { SizeHint::default() }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use hyper::Request;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::sync::mpsc;

    use super::*;

    /// A body that says nothing of its end: its pieces, each after a wait of so many ms, and the
    /// end after the last wait.
    struct Pieces(mpsc::Receiver<Bytes>);

    impl Body for Pieces {
        type Data = Bytes;
        type Error = BoxError;

        fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
            self.0.poll_recv(cx).map(|piece| piece.map(|piece| Ok(Frame::data(piece))))
        }
    }

    fn pieces(pieces: Vec<(u64, &'static str)>, end: u64) -> ResponseBody {
        let (tx, rx) = mpsc::channel(8);
        let send = async move {
            for (wait, piece) in pieces {
                if wait > 0 {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
                let _ = tx.send(Bytes::from_static(piece.as_bytes())).await;
            }
            if end > 0 {
                tokio::time::sleep(Duration::from_millis(end)).await;
            }
        };
        let mut send = Box::pin(send);
        // What needs no wait is there before the answer is.
        if send.as_mut().poll(&mut Context::from_waker(std::task::Waker::noop())).is_pending() {
            tokio::spawn(send);
        }
        Pieces(rx).boxed()
    }

    /// A connection as `main.rs` serves one: `/now` is an answer whose end is there with it, and
    /// `/later` one that ends 5 ms after its last piece.
    fn serve(ends: Arc<Ends>) -> tokio::io::DuplexStream {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let of_each = ends.clone();
            let service = service_fn(move |req: Request<Incoming>| {
                let asked = of_each.asked(req.version(), req.headers());
                async move {
                    let body = match req.uri().path() {
                        "/now" => pieces(vec![(0, "one "), (0, "two "), (0, ""), (0, "three")], 0),
                        "/later" => pieces(vec![(0, "one "), (20, "two "), (20, "three")], 5),
                        _ => pieces(vec![(0, "one "), (20, "two "), (20, "three")], 100),
                    };
                    Ok::<_, std::convert::Infallible>(with_last(Response::new(body), req.version(), asked))
                }
            });
            let server = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            let (_finish, told) = tokio::sync::watch::channel(false);
            let _ = crate::carry(server.serve_connection(TokioIo::new(theirs), service).into_owned(), told, ends, &Default::default(), false, Instant::now()).await;
        });
        ours
    }

    /// The answer to `path`, when each piece came, and the empty frames in it.
    async fn get(send: &mut h2::client::SendRequest<Bytes>, path: &str) -> Result<(String, Vec<Duration>, usize), h2::Error> {
        ask(send, Request::get(format!("http://app.test{path}")).body(()).unwrap()).await
    }

    async fn ask(send: &mut h2::client::SendRequest<Bytes>, request: Request<()>) -> Result<(String, Vec<Duration>, usize), h2::Error> {
        let asked = Instant::now();
        let mut body = send.send_request(request, true)?.0.await?.into_body();
        let (mut whole, mut at, mut empty) = (String::new(), Vec::new(), 0);
        while let Some(piece) = body.data().await {
            let piece = piece?;
            let _ = body.flow_control().release_capacity(piece.len());
            if piece.is_empty() {
                empty += 1;
            } else {
                whole.push_str(std::str::from_utf8(&piece).unwrap());
                at.push(asked.elapsed());
            }
        }
        Ok((whole, at, empty))
    }

    #[tokio::test]
    async fn an_end_thats_there_goes_with_the_last_piece() {
        let ends = Arc::new(Ends::default());
        let (send, connection) = h2::client::handshake(serve(ends.clone())).await.unwrap();
        tokio::spawn(connection);
        let mut send = send.ready().await.unwrap();
        for _ in 0..300 {
            let (whole, _, empty) = get(&mut send, "/now").await.unwrap();
            assert_eq!((whole.as_str(), empty), ("one two three", 0));
        }
        assert_eq!(ends.empty(), 0);
    }

    #[tokio::test]
    async fn no_piece_waits_for_what_follows_it() {
        let ends = Arc::new(Ends::default());
        let (send, connection) = h2::client::handshake(serve(ends.clone())).await.unwrap();
        tokio::spawn(connection);
        let mut send = send.ready().await.unwrap();
        let (whole, at, empty) = get(&mut send, "/much-later").await.unwrap();
        assert_eq!((whole.as_str(), empty, ends.empty()), ("one two three", 1, 1));
        assert!(at[0] < Duration::from_millis(15) && at[2] < Duration::from_millis(100), "{at:?}");
    }

    #[tokio::test]
    async fn a_visitors_own_connection_goes_on() {
        let ends = Arc::new(Ends::default());
        let (send, connection) = h2::client::handshake(serve(ends.clone())).await.unwrap();
        tokio::spawn(connection);
        let mut visitors = tokio::task::JoinSet::new();
        for _ in 0..WORN * 3 {
            let send = send.clone();
            visitors.spawn(async move { get(&mut send.ready().await.unwrap(), "/later").await.unwrap().0 });
        }
        while let Some(whole) = visitors.join_next().await {
            assert_eq!(whole.unwrap(), "one two three");
        }
        assert!(ends.empty() > WORN, "{}", ends.empty());
        let mut send = send.ready().await.unwrap();
        assert_eq!(get(&mut send, "/now").await.unwrap().0, "one two three");
    }

    #[tokio::test]
    async fn it_knows_when_nothing_is_under_way() {
        let ends = Arc::new(Ends::default());
        let (send, connection) = h2::client::handshake(serve(ends.clone())).await.unwrap();
        tokio::spawn(connection);
        assert!(ends.quiet().is_some());
        let most = || Duration::from_millis(60);
        let (visitor, ended) = (tokio::spawn(async move { get(&mut send.ready().await.unwrap(), "/much-later").await.unwrap().0 }), Instant::now());
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(ends.quiet().is_none(), "its answer isn't over");
        ends.unused(most).await;
        // The answer takes 140 ms.
        assert!(ended.elapsed() >= Duration::from_millis(190), "{:?}", ended.elapsed());
        assert_eq!(visitor.await.unwrap(), "one two three");
    }

    /// CloudFront's rule, a hundred empty frames to a connection, against answers that all end late,
    /// 60 at a time.
    #[tokio::test]
    async fn a_worn_connection_is_let_go_and_cuts_nothing_short() {
        let (mut connections, mut answered) = (0, 0);
        while answered < 600 {
            connections += 1;
            assert!(connections < 30, "a connection carries a fair number of answers");
            let ends = Arc::new(Ends::default());
            let (send, connection) = h2::client::handshake(serve(ends.clone())).await.unwrap();
            let ended = tokio::spawn(connection);
            let whole = Arc::new(AtomicUsize::new(0));
            let mut visitors = Vec::new();
            for _ in 0..60 {
                let (send, whole) = (send.clone(), whole.clone());
                visitors.push(tokio::spawn(async move {
                    // Until the connection takes no more, which a request that never went says.
                    while let Ok(mut send) = send.clone().ready().await {
                        let request = Request::get("http://app.test/later").header(EDGE_ID, "abc123==").body(()).unwrap();
                        match ask(&mut send, request).await {
                            Ok((text, _, _)) => assert_eq!(text, "one two three"),
                            Err(e) => {
                                assert!(e.is_go_away() && e.is_remote() && e.reason() == Some(h2::Reason::NO_ERROR), "{e:?}");
                                break;
                            }
                        }
                        whole.fetch_add(1, Ordering::Relaxed);
                    }
                }));
            }
            drop(send);
            for visitor in visitors {
                visitor.await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), ended).await.expect("it ends once they have their answers").unwrap().unwrap();
            let empty = ends.empty();
            assert!((WORN..=100).contains(&empty), "{empty} empty frames");
            answered += whole.load(Ordering::Relaxed);
        }
    }
}
