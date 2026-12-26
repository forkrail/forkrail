//! A streamed body's small pieces, sent on together.
//!
//! An app that writes a long answer piece by piece (a CSV export row by row, a model's words)
//! makes each piece an HTTP/2 DATA frame of its own. h2 bounds what a connection may hold of unread
//! small ones, each counted as 256 bytes, to half its window, and past that ends the connection
//! with every stream on it (`too_many_data_frames`). A few visitors slower than such an app were
//! enough: every download on its instance was cut off (seen 2026-12-25, five visitors, rows of 100
//! bytes), and on the link between two regions' routers it would have been every project's.
//!
//! So whatever is there at once goes as one frame, and nothing waits for it. An end that sends to
//! a tunnel or a link (`Gather::sending`) also makes sure few small ones are left: past the first
//! `SMALL_FRAMES` of an answer, one waits up to `WAIT` for more to go with it.

use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http_body::{Body, Frame, SizeHint};
use tokio::time::Sleep;

/// Frames are gathered up to this size, HTTP/2's own for a DATA frame.
const WHOLE: usize = 16 << 10;
/// h2 counts frames below this towards what may be unread.
const SMALL: usize = 256;
/// Small frames an answer may send as they come.
const SMALL_FRAMES: u32 = 1000;
/// How long a small frame past those waits for more.
const WAIT: Duration = Duration::from_millis(10);

pub struct Gather<B: Body> {
    inner: B,
    /// Read from `inner` and not passed on yet: in one piece, or copied together.
    one: Bytes,
    many: BytesMut,
    /// What `inner` gave after those, when it couldn't join them.
    next: Option<Result<Frame<Bytes>, B::Error>>,
    ended: bool,
    /// For an end that sends: the small frames it may still send as they come.
    small_left: Option<u32>,
    wait: Option<Pin<Box<Sleep>>>,
}

impl<B: Body<Data = Bytes>> Gather<B> {
    /// Only what's there at once goes together.
    pub fn new(inner: B) -> Self {
        Self { inner, one: Bytes::new(), many: BytesMut::new(), next: None, ended: false, small_left: None, wait: None }
    }

    /// The same, for the end that sends.
    pub fn sending(inner: B) -> Self {
        Self { small_left: Some(SMALL_FRAMES), ..Self::new(inner) }
    }

    fn held(&self) -> usize {
        self.one.len() + self.many.len()
    }

    fn take(&mut self) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        self.wait = None;
        let data = if self.many.is_empty() { std::mem::take(&mut self.one) } else { self.many.split().freeze() };
        if data.len() < SMALL
            && let Some(left) = &mut self.small_left
        {
            *left = left.saturating_sub(1);
        }
        Poll::Ready(Some(Ok(Frame::data(data))))
    }
}

impl<B: Body<Data = Bytes> + Unpin> Body for Gather<B>
where
    B::Error: Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let this = &mut *self;
        loop {
            if this.held() > 0 && (this.next.is_some() || this.ended) {
                return this.take();
            }
            // What couldn't join the last frame may start the next.
            let polled = match this.next.take() {
                Some(next) => Poll::Ready(Some(next)),
                None if this.ended => return Poll::Ready(None),
                None => Pin::new(&mut this.inner).poll_frame(cx),
            };
            match polled {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) if this.held() == 0 && (data.is_empty() || data.len() >= WHOLE) => return Poll::Ready(Some(Ok(Frame::data(data)))),
                    Ok(data) if this.held() == 0 => this.one = data,
                    Ok(data) if this.held() + data.len() <= WHOLE => {
                        if this.many.is_empty() {
                            this.many.reserve(WHOLE);
                            this.many.extend_from_slice(&std::mem::take(&mut this.one));
                        }
                        this.many.extend_from_slice(&data);
                    }
                    Ok(data) => this.next = Some(Ok(Frame::data(data))),
                    Err(frame) if this.held() == 0 => return Poll::Ready(Some(Ok(frame))),
                    Err(frame) => this.next = Some(Ok(frame)),
                },
                Poll::Ready(Some(Err(e))) if this.held() == 0 => return Poll::Ready(Some(Err(e))),
                Poll::Ready(Some(Err(e))) => this.next = Some(Err(e)),
                Poll::Ready(None) => this.ended = true,
                Poll::Pending if this.held() == 0 => return Poll::Pending,
                Poll::Pending => {
                    if this.held() < SMALL && this.small_left == Some(0) {
                        ready!(std::future::Future::poll(this.wait.get_or_insert_with(|| Box::pin(tokio::time::sleep(WAIT))).as_mut(), cx));
                    }
                    return this.take();
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.held() == 0 && self.next.is_none() && (self.ended || self.inner.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        let inner = self.inner.size_hint();
        let next = match &self.next {
            Some(Ok(frame)) => frame.data_ref().map_or(0, Bytes::len),
            _ => 0,
        };
        let held = (self.held() + next) as u64;
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower() + held);
        if let Some(upper) = inner.upper() {
            hint.set_upper(upper + held);
        }
        hint
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::future::poll_fn;
    use tokio::sync::mpsc;

    /// A body of what's sent to it.
    struct Sent(mpsc::UnboundedReceiver<Result<Frame<Bytes>, &'static str>>);

    impl Body for Sent {
        type Data = Bytes;
        type Error = &'static str;

        fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, &'static str>>> {
            self.0.poll_recv(cx)
        }
    }

    type Tx = mpsc::UnboundedSender<Result<Frame<Bytes>, &'static str>>;

    fn sent() -> (Tx, Sent) {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Sent(rx))
    }

    fn data(tx: &Tx, len: usize) {
        tx.send(Ok(Frame::data(Bytes::from(vec![b'x'; len])))).unwrap();
    }

    async fn next<B: Body<Data = Bytes> + Unpin>(body: &mut B) -> Option<Result<Frame<Bytes>, B::Error>> {
        poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
    }

    async fn len<B: Body<Data = Bytes, Error = &'static str> + Unpin>(body: &mut B) -> usize {
        // Tokio has a task that reads much at once let others run: not here.
        tokio::task::unconstrained(next(body)).await.unwrap().unwrap().into_data().unwrap().len()
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_there_goes_together_and_nothing_waits() {
        let (tx, body) = sent();
        let mut body = Gather::new(body);
        let start = tokio::time::Instant::now();
        data(&tx, 10);
        assert_eq!(len(&mut body).await, 10);
        // 300 rows of 100 bytes: 16 KB at a time.
        for _ in 0..300 {
            data(&tx, 100);
        }
        assert_eq!((len(&mut body).await, len(&mut body).await), (16_300, 13_700));
        // A large one passes as it is, and what came before it goes first.
        data(&tx, 5);
        data(&tx, 100_000);
        data(&tx, 7);
        assert_eq!((len(&mut body).await, len(&mut body).await, len(&mut body).await), (5, 100_000, 7));
        assert!(!body.is_end_stream());
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_trailers_and_errors_come_after_the_data() {
        let (tx, body) = sent();
        let mut body = Gather::new(body);
        data(&tx, 5);
        data(&tx, 6);
        tx.send(Ok(Frame::trailers(http::HeaderMap::new()))).unwrap();
        assert_eq!(len(&mut body).await, 11);
        assert!(next(&mut body).await.unwrap().unwrap().is_trailers());
        data(&tx, 3);
        drop(tx);
        assert_eq!(len(&mut body).await, 3);
        assert!(body.is_end_stream(), "with the last frame, so its end goes with it");
        assert!(next(&mut body).await.is_none());

        let (tx, body) = sent();
        let mut body = Gather::new(body);
        data(&tx, 5);
        tx.send(Err("cut")).unwrap();
        assert_eq!(len(&mut body).await, 5);
        assert!(!body.is_end_stream());
        assert_eq!(next(&mut body).await.unwrap().unwrap_err(), "cut");
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_that_sends_leaves_few_small_frames() {
        let (tx, body) = sent();
        let mut body = Gather::sending(body);
        // A long answer, a row of 40 bytes every millisecond.
        let app = tokio::spawn(async move {
            for _ in 0..50_000 {
                data(&tx, 40);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let (mut small, mut all) = (0, 0);
        while let Some(frame) = next(&mut body).await {
            let len = frame.unwrap().into_data().unwrap().len();
            small += u32::from(len < SMALL);
            all += len;
        }
        app.await.unwrap();
        assert_eq!(all, 2_000_000);
        assert!((SMALL_FRAMES..SMALL_FRAMES + 10).contains(&small), "{small} of 50,000 small");
        // The first go as they come, and a slow one later waits for `WAIT` at most.
        let (tx, body) = sent();
        let mut body = Gather::sending(body);
        let mut took = VecDeque::new();
        for _ in 0..SMALL_FRAMES + 2 {
            let start = tokio::time::Instant::now();
            data(&tx, 20);
            assert_eq!(len(&mut body).await, 20);
            took.push_back(start.elapsed());
        }
        assert_eq!(took[999], Duration::ZERO);
        assert!(took[1000] >= WAIT && took[1001] < WAIT * 2);
    }
}
