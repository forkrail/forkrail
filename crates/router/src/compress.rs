//! Compressing answers on their way to the client, as Vercel's CDN does.
//!
//! An app's answer that isn't compressed already goes out Brotli-compressed to a client that takes
//! Brotli, else gzip-compressed to one that takes gzip: pages, JSON, scripts, styles, XML, SVG and
//! other text (`forkrail_common::statics::compressible`). Frameworks that render on the server
//! (Nitro's TanStack Start, Nuxt and SolidStart, SvelteKit, Astro, Remix) send their pages as they
//! are and leave compression to the platform; Next.js gzips its own, which is left alone.
//!
//! Measured 2026-11-30 on a server-rendered home page: 189,718 bytes as the app sent it, 30,147 in
//! Brotli from Vercel. At 255 ms from the router, the plain page took one more round trip after
//! its first byte, and the files the page asked for meanwhile queued behind it on the connection.
//!
//! A streamed answer stays streamed: each part the app sends is compressed and flushed as it
//! comes, so a page's head reaches the browser before its slow parts (a flush ends a Brotli
//! meta-block and costs a few bytes; the window carries on). A large part goes a slice at a time,
//! so one answer never holds the router's thread long. Flushing each part also keeps the access
//! log right: an answer's line is written when the app's last part has been read, and by then
//! all but the stream's last few bytes have gone out. (An answer served from the router's cache
//! is logged before it goes out, with its size as kept.)
//!
//! Left as they are, as on Vercel:
//! - answers with a `Content-Encoding` already, `identity` among them (an app's way to turn it off);
//! - `Cache-Control: no-transform`, ranges (206, `Content-Range`), HEAD, and answers with no body
//!   (1xx, 204, 304);
//! - types that are compressed already (images, fonts, video, archives) or unknown, and
//!   `text/event-stream`, whose events go out one by one with nothing to gain;
//! - answers that say they're under `MIN_BYTES`;
//! - the deployment's own files (`statics.rs`), which have their Brotli and gzip copies from the
//!   build and are marked `AsIs`.
//!
//! A compressed answer says `Vary: Accept-Encoding`, loses its `Content-Length` (it goes chunked
//! on HTTP/1.1) and `Accept-Ranges`, and a strong `ETag` becomes weak (`W/`), as nginx does: the
//! bytes are no longer the ones it named.
//!
//! Brotli at quality 4 with a 256 KiB window. Measured 2026-11-30 on a TanStack Start page (the
//! dashboard's home, 97,359 bytes as its server rendered it), flushed every 16 KB, on one 2.1 GHz
//! Xeon core: 10.8% of its size in 0.85 ms (quality 5: 10.0%, 1.2 ms; quality 11, what builds then
//! made: 9.3%, 86 ms; gzip at level 4: 11.3%, 0.9 ms). It holds 1.3 MB of memory while an answer
//! is being compressed (gzip, 0.35 MB): at most `MAX_BROTLI` answers are compressed with Brotli
//! at once and `MAX_ACTIVE` in all; past those, gzip, then the answer as it is.

use std::io::Write;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use bytes::Bytes;
use forkrail_common::statics::Encoding;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{ACCEPT_ENCODING, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, VARY};
use hyper::{Method, Response, StatusCode};

use crate::BoxError;
use crate::proxy::ResponseBody;

/// Answers that say they're smaller than this go as they are: a packet or so either way.
pub const MIN_BYTES: u64 = 1024;
/// Brotli's quality and window (log2 bytes) for answers compressed as they go out.
const BROTLI_QUALITY: u32 = 4;
const BROTLI_WINDOW: u32 = 18;
/// gzip's level, for clients that don't take Brotli.
const GZIP_LEVEL: u32 = 4;
/// At most this much of an answer's part is compressed in one go.
const SLICE: usize = 64 << 10;
/// Answers being compressed at once: with Brotli, and in all.
const MAX_BROTLI: usize = 64;
const MAX_ACTIVE: usize = 256;

/// Answers being compressed now: with Brotli, and in all.
struct Counts {
    brotli: AtomicUsize,
    all: AtomicUsize,
}

impl Counts {
    const fn new() -> Self {
        Counts { brotli: AtomicUsize::new(0), all: AtomicUsize::new(0) }
    }

    /// A place among the answers being compressed now, if there's one: Brotli's if `brotli` and
    /// there's room for one more, else gzip's.
    fn take(&'static self, brotli: bool) -> Option<Slot> {
        if self.all.fetch_add(1, Ordering::Relaxed) >= MAX_ACTIVE {
            self.all.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let brotli = brotli && {
            let room = self.brotli.fetch_add(1, Ordering::Relaxed) < MAX_BROTLI;
            if !room {
                self.brotli.fetch_sub(1, Ordering::Relaxed);
            }
            room
        };
        Some(Slot { counts: self, brotli })
    }
}

static COUNTS: Counts = Counts::new();

/// On a response: the router decided its bytes already, so it goes as it is.
#[derive(Debug, Clone, Copy)]
pub struct AsIs;

/// What the client got when the router compressed its answer: its coding and the bytes that went
/// out. The access log reports these in place of the answer's own (`proxy::AccessLog`).
#[derive(Debug, Default)]
pub struct Wire {
    coding: OnceLock<&'static str>,
    bytes: AtomicU64,
}

impl Wire {
    /// The coding and the compressed bytes so far, if the answer was compressed.
    pub fn sent(&self) -> Option<(&'static str, u64)> {
        self.coding.get().map(|coding| (*coding, self.bytes.load(Ordering::Relaxed)))
    }
}

/// The codings the router makes that a client takes, by its `Accept-Encoding`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Accepts {
    pub brotli: bool,
    pub gzip: bool,
}

impl Accepts {
    pub const NONE: Accepts = Accepts { brotli: false, gzip: false };

    pub fn any(self) -> bool {
        self.brotli || self.gzip
    }
}

/// What a client's `Accept-Encoding` takes, by the rules the deployment's files are served by
/// (`forkrail_common::statics::preferred`).
pub fn accepts(headers: &HeaderMap) -> Accepts {
    let accept = headers.get_all(ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(",");
    let accept = Some(accept.as_str()).filter(|a| !a.is_empty());
    Accepts {
        brotli: forkrail_common::statics::preferred(accept, true, false) == Encoding::Brotli,
        gzip: forkrail_common::statics::preferred(accept, false, true) == Encoding::Gzip,
    }
}

/// Whether an answer is one to compress (see the module's notes).
fn wanted(method: &Method, response: &Response<ResponseBody>) -> bool {
    let headers = response.headers();
    let status = response.status();
    if *method == Method::HEAD
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::PARTIAL_CONTENT)
        || response.extensions().get::<AsIs>().is_some()
        || headers.contains_key(CONTENT_ENCODING)
        || headers.contains_key(CONTENT_RANGE)
        || response.body().is_end_stream()
    {
        return false;
    }
    let no_transform = headers.get_all(CACHE_CONTROL).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|d| d.trim().eq_ignore_ascii_case("no-transform"));
    if no_transform {
        return false;
    }
    let Some(kind) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_ascii_lowercase) else { return false };
    if kind.starts_with("text/event-stream") || !forkrail_common::statics::compressible(&kind) {
        return false;
    }
    let said = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok()).or(response.body().size_hint().exact());
    said.is_none_or(|len| len >= MIN_BYTES)
}

/// The answer for a client that takes `coding`: compressed if it's one to compress (see above),
/// with `wire` counting what goes out; otherwise as it was.
pub fn response(accepts: Accepts, method: &Method, response: Response<ResponseBody>, wire: &Arc<Wire>) -> Response<ResponseBody> {
    if !accepts.any() || !wanted(method, &response) {
        return response;
    }
    let Some((encoder, slot)) = Encoder::start(accepts, &COUNTS) else { return response };
    let (mut parts, body) = response.into_parts();
    let name = slot.name();
    let _ = wire.coding.set(name);
    headers_for(&mut parts.headers, name);
    let body = Compressed { inner: body, encoder: Some(encoder), pending: Bytes::new(), unflushed: 0, trailers: None, done: false, wire: wire.clone(), _slot: slot };
    Response::from_parts(parts, body.boxed())
}

/// A compressed answer's headers, from the app's.
fn headers_for(headers: &mut HeaderMap, coding: &'static str) {
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static(coding));
    headers.remove(CONTENT_LENGTH);
    headers.remove(ACCEPT_RANGES);
    let varies = headers.get_all(VARY).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|n| {
        let n = n.trim();
        n == "*" || n.eq_ignore_ascii_case("accept-encoding")
    });
    if !varies {
        headers.append(VARY, HeaderValue::from_static("accept-encoding"));
    }
    if let Some(tag) = headers.get(ETAG).and_then(|v| v.to_str().ok()).filter(|t| t.starts_with('"'))
        && let Ok(weak) = HeaderValue::from_str(&format!("W/{tag}"))
    {
        headers.insert(ETAG, weak);
    }
}

/// One of the answers being compressed now, counted while it lives.
struct Slot {
    counts: &'static Counts,
    brotli: bool,
}

impl Slot {
    fn name(&self) -> &'static str {
        if self.brotli { "br" } else { "gzip" }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.brotli {
            self.counts.brotli.fetch_sub(1, Ordering::Relaxed);
        }
        self.counts.all.fetch_sub(1, Ordering::Relaxed);
    }
}

enum Encoder {
    Brotli(Box<brotli::CompressorWriter<Vec<u8>>>),
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
}

impl Encoder {
    /// Brotli's encoder for a client that takes it while there's room for one more, else gzip's
    /// for one that takes gzip; none when too many answers are being compressed at all.
    fn start(accepts: Accepts, counts: &'static Counts) -> Option<(Self, Slot)> {
        let slot = counts.take(accepts.brotli)?;
        let encoder = match slot.brotli {
            true => Encoder::Brotli(Box::new(brotli::CompressorWriter::new(Vec::new(), 4096, BROTLI_QUALITY, BROTLI_WINDOW))),
            false if accepts.gzip => Encoder::Gzip(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(GZIP_LEVEL))),
            false => return None,
        };
        Some((encoder, slot))
    }

    /// Take `data` in. What it makes comes out as the encoder sees fit, or at the next `flush`.
    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Encoder::Brotli(w) => w.write_all(data),
            Encoder::Gzip(w) => w.write_all(data),
        }
    }

    /// Everything taken in so far, compressed: the client can read all of it once it has this.
    fn flush(&mut self) -> std::io::Result<Bytes> {
        match self {
            Encoder::Brotli(w) => {
                w.flush()?;
                Ok(Bytes::from(std::mem::take(w.get_mut())))
            }
            Encoder::Gzip(w) => {
                w.flush()?;
                Ok(Bytes::from(std::mem::take(w.get_mut())))
            }
        }
    }

    /// The end of the stream.
    fn finish(self) -> std::io::Result<Bytes> {
        match self {
            Encoder::Brotli(w) => Ok(Bytes::from(w.into_inner())),
            Encoder::Gzip(w) => Ok(Bytes::from(w.finish()?)),
        }
    }
}

/// An answer's body, compressed as it goes.
struct Compressed {
    inner: ResponseBody,
    /// Until the stream's end is written.
    encoder: Option<Encoder>,
    /// What's left of the part being compressed.
    pending: Bytes,
    /// Bytes taken in since the last flush.
    unflushed: usize,
    /// The answer's trailers, sent after the end of the compressed stream.
    trailers: Option<HeaderMap>,
    done: bool,
    wire: Arc<Wire>,
    _slot: Slot,
}

type Polled = Poll<Option<Result<Frame<Bytes>, BoxError>>>;

impl Compressed {
    fn out(&self, bytes: Bytes) -> Polled {
        self.wire.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Poll::Ready(Some(Ok(Frame::data(bytes))))
    }

    fn fail(&mut self, e: BoxError) -> Polled {
        self.done = true;
        self.encoder = None;
        Poll::Ready(Some(Err(e)))
    }

    /// What's compressed so far, if anything was taken in since the last time.
    fn flush(&mut self) -> Option<Polled> {
        if self.unflushed == 0 {
            return None;
        }
        self.unflushed = 0;
        match self.encoder.as_mut()?.flush() {
            Ok(bytes) if bytes.is_empty() => None,
            Ok(bytes) => Some(self.out(bytes)),
            Err(e) => Some(self.fail(e.into())),
        }
    }

    /// The end of the compressed stream, then the trailers if there are any.
    fn end(&mut self) -> Polled {
        if let Some(encoder) = self.encoder.take() {
            match encoder.finish() {
                Ok(last) if !last.is_empty() => return self.out(last),
                Ok(_) => {}
                Err(e) => return self.fail(e.into()),
            }
        }
        self.done = true;
        match self.trailers.take() {
            Some(trailers) => Poll::Ready(Some(Ok(Frame::trailers(trailers)))),
            None => Poll::Ready(None),
        }
    }
}

impl Body for Compressed {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Polled {
        let this = self.get_mut();
        loop {
            if this.done {
                return Poll::Ready(None);
            }
            if this.encoder.is_none() || (this.trailers.is_some() && this.pending.is_empty()) {
                return this.end();
            }
            if !this.pending.is_empty() {
                let slice = this.pending.split_to(this.pending.len().min(SLICE));
                let encoder = this.encoder.as_mut().expect("checked above");
                if let Err(e) = encoder.write(&slice) {
                    return this.fail(e.into());
                }
                this.unflushed += slice.len();
                // The answer's last part ends the stream in the same frame.
                if this.pending.is_empty() && this.inner.is_end_stream() {
                    return this.end();
                }
                if let Some(out) = this.flush() {
                    return out;
                }
                continue;
            }
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => this.pending = data,
                    Err(frame) => {
                        // Trailers end the answer; there's nothing else a frame can be.
                        this.trailers = Some(frame.into_trailers().unwrap_or_default());
                    }
                },
                Poll::Ready(Some(Err(e))) => return this.fail(e),
                Poll::Ready(None) => return this.end(),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Full};
    use std::io::Read;

    const BR: Accepts = Accepts { brotli: true, gzip: true };
    const GZIP: Accepts = Accepts { brotli: false, gzip: true };

    fn ask(accept: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(ACCEPT_ENCODING, HeaderValue::from_str(accept).unwrap());
        h
    }

    fn page(body: &'static str, headers: &[(&str, &str)]) -> Response<ResponseBody> {
        let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())).map_err(|never| match never {}).boxed());
        for (k, v) in headers {
            response.headers_mut().append(hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        response
    }

    fn html() -> &'static str {
        static PAGE: OnceLock<String> = OnceLock::new();
        PAGE.get_or_init(|| {
            let mut s = String::from("<!doctype html><html><head><title>Ship your API</title></head><body>");
            for i in 0..3000 {
                s.push_str(&format!("<div class=\"relative flex items-center gap-2 rounded-md px-3 py-2\" data-row=\"{i}\">Row {i}</div>"));
            }
            s.push_str("</body></html>");
            s
        })
    }

    fn unbrotli(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        brotli::Decompressor::new(bytes, 4096).read_to_end(&mut out).unwrap();
        out
    }

    fn ungzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
        out
    }

    /// A body whose frames the test sends one by one.
    struct Parts(tokio::sync::mpsc::Receiver<Frame<Bytes>>);

    impl Body for Parts {
        type Data = Bytes;
        type Error = BoxError;

        fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
            self.0.poll_recv(cx).map(|f| f.map(Ok))
        }
    }

    #[test]
    fn what_a_client_takes() {
        assert_eq!(accepts(&ask("gzip, deflate, br, zstd")), BR);
        assert_eq!(accepts(&ask("gzip, deflate")), GZIP);
        assert_eq!(accepts(&ask("br;q=0, gzip")), GZIP);
        assert_eq!(accepts(&ask("br")), Accepts { brotli: true, gzip: false });
        assert_eq!(accepts(&ask("*")), BR);
        assert_eq!(accepts(&ask("identity")), Accepts::NONE);
        assert_eq!(accepts(&ask("zstd")), Accepts::NONE);
        assert_eq!(accepts(&HeaderMap::new()), Accepts::NONE);
        let mut two = ask("gzip");
        two.append(ACCEPT_ENCODING, HeaderValue::from_static("br"));
        assert_eq!(accepts(&two), BR);
    }

    #[tokio::test]
    async fn a_page_goes_out_compressed_and_comes_back_the_same() {
        let wire = Arc::new(Wire::default());
        let length = html().len().to_string();
        let r = response(BR, &Method::GET, page(html(), &[("content-type", "text/html; charset=utf-8"), ("content-length", &length), ("etag", "\"abc\""), ("accept-ranges", "bytes")]), &wire);
        let h = r.headers().clone();
        assert_eq!(h[CONTENT_ENCODING], "br");
        assert_eq!(h[VARY], "accept-encoding");
        assert_eq!(h[ETAG], "W/\"abc\"");
        assert!(h.get(CONTENT_LENGTH).is_none() && h.get(ACCEPT_RANGES).is_none());
        let sent = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(unbrotli(&sent), html().as_bytes());
        assert!(sent.len() * 10 < html().len(), "{} of {} bytes", sent.len(), html().len());
        assert_eq!(wire.sent(), Some(("br", sent.len() as u64)));

        let wire = Arc::new(Wire::default());
        let r = response(GZIP, &Method::GET, page(html(), &[("content-type", "application/json"), ("vary", "Origin"), ("etag", "W/\"x\"")]), &wire);
        assert_eq!(r.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(r.headers()[ETAG], "W/\"x\"", "a weak tag stays as it was");
        assert_eq!(r.headers().get_all(VARY).iter().collect::<Vec<_>>(), ["Origin", "accept-encoding"]);
        let sent = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(ungzip(&sent), html().as_bytes());
        assert_eq!(wire.sent(), Some(("gzip", sent.len() as u64)));

        // A page in one large part goes out a slice at a time, each its own frame.
        let wire = Arc::new(Wire::default());
        let mut body = response(BR, &Method::GET, page(html(), &[("content-type", "text/html"), ("vary", "Accept-Encoding")]), &wire).into_body();
        let mut frames = 0;
        let mut sent = Vec::new();
        while let Some(frame) = body.frame().await {
            sent.extend_from_slice(&frame.unwrap().into_data().unwrap());
            frames += 1;
        }
        assert!(html().len() > 2 * SLICE && frames > 2, "{frames} frames");
        assert_eq!(unbrotli(&sent), html().as_bytes());
    }

    #[tokio::test]
    async fn answers_left_as_they_are() {
        let html_type = ("content-type", "text/html");
        let status = |status: StatusCode| {
            let mut r = page(html(), &[html_type]);
            *r.status_mut() = status;
            r
        };
        let mut file = page(html(), &[html_type]);
        file.extensions_mut().insert(AsIs);
        let cases: Vec<(&str, Accepts, Method, Response<ResponseBody>)> = vec![
            ("compressed by the app", BR, Method::GET, page(html(), &[html_type, ("content-encoding", "gzip")])),
            ("identity by the app", BR, Method::GET, page(html(), &[html_type, ("content-encoding", "identity")])),
            ("no-transform", BR, Method::GET, page(html(), &[html_type, ("cache-control", "public, No-Transform")])),
            ("an image", BR, Method::GET, page(html(), &[("content-type", "image/png")])),
            ("no type", BR, Method::GET, page(html(), &[])),
            ("events", BR, Method::GET, page(html(), &[("content-type", "text/event-stream; charset=utf-8")])),
            ("small", BR, Method::GET, page("<p>hi</p>", &[html_type])),
            ("small by its length", BR, Method::GET, page(html(), &[html_type, ("content-length", "1023")])),
            ("a range", BR, Method::GET, page(html(), &[html_type, ("content-range", "bytes 0-9/100")])),
            ("HEAD", BR, Method::HEAD, page(html(), &[html_type])),
            ("empty", BR, Method::GET, page("", &[html_type])),
            ("304", BR, Method::GET, status(StatusCode::NOT_MODIFIED)),
            ("206", BR, Method::GET, status(StatusCode::PARTIAL_CONTENT)),
            ("the deployment's file", BR, Method::GET, file),
            ("a client that takes neither", Accepts::NONE, Method::GET, page(html(), &[html_type])),
        ];
        for (why, accepts, method, r) in cases {
            let wire = Arc::new(Wire::default());
            let before = r.headers().clone();
            let r = response(accepts, &method, r, &wire);
            assert_eq!(r.headers(), &before, "{why}");
            assert_eq!(wire.sent(), None, "{why}");
        }
    }

    #[tokio::test]
    async fn a_stream_goes_out_part_by_part() {
        // Each part the app sends can be read as soon as it's out, before the next one comes.
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut r = Response::new(Parts(rx).boxed());
        r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
        let wire = Arc::new(Wire::default());
        let mut body = response(BR, &Method::GET, r, &wire).into_body();
        let head = b"<html><head><title>first</title></head>";
        let mut decoder = brotli::DecompressorWriter::new(Vec::new(), 4096);
        tx.send(Frame::data(Bytes::from_static(head))).await.unwrap();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        decoder.write_all(&first).unwrap();
        decoder.flush().unwrap();
        assert_eq!(decoder.get_ref().as_slice(), head);
        // Each part can be read as soon as it's out, whatever comes after it.
        let mut together = 0;
        for part in [&b"<p>a</p>"[..], b"", b"<p>b</p>", b"<p>c</p>"] {
            tx.send(Frame::data(Bytes::from_static(part))).await.unwrap();
        }
        for read in ["<p>a</p>", "<p>a</p><p>b</p>", "<p>a</p><p>b</p><p>c</p>"] {
            let part = body.frame().await.unwrap().unwrap().into_data().unwrap();
            together += part.len();
            decoder.write_all(&part).unwrap();
            decoder.flush().unwrap();
            assert_eq!(&decoder.get_ref()[head.len()..], read.as_bytes());
        }
        tx.send(Frame::data(Bytes::from_static(html().as_bytes()))).await.unwrap();
        let mut trailers = HeaderMap::new();
        trailers.insert("x-done", HeaderValue::from_static("1"));
        tx.send(Frame::trailers(trailers)).await.unwrap();
        drop(tx);
        let mut got_trailers = false;
        let mut sent = (first.len() + together) as u64;
        while let Some(frame) = body.frame().await {
            let frame = frame.unwrap();
            assert!(!got_trailers, "trailers come last");
            match frame.into_data() {
                Ok(data) => {
                    sent += data.len() as u64;
                    decoder.write_all(&data).unwrap();
                }
                Err(frame) => got_trailers = frame.into_trailers().is_ok_and(|t| t["x-done"] == "1"),
            }
        }
        assert!(got_trailers && body.is_end_stream());
        let all = decoder.into_inner().unwrap();
        assert_eq!(&all[..head.len()], head);
        assert_eq!(&all[head.len() + 24..], html().as_bytes());
        assert_eq!(wire.sent(), Some(("br", sent)));
    }

    #[test]
    fn past_the_limits_gzip_then_as_it_is() {
        let counts: &'static Counts = Box::leak(Box::new(Counts::new()));
        let held: Vec<Slot> = (0..MAX_BROTLI).map(|_| counts.take(true).unwrap()).collect();
        assert!(held.iter().all(|s| s.brotli));
        assert!(!counts.take(true).unwrap().brotli, "gzip once Brotli is full");
        assert!(matches!(Encoder::start(BR, counts), Some((Encoder::Gzip(_), _))));
        assert!(Encoder::start(Accepts { brotli: true, gzip: false }, counts).is_none(), "as it is to a client that takes Brotli alone");
        let more: Vec<Slot> = (MAX_BROTLI..MAX_ACTIVE).map(|_| counts.take(false).unwrap()).collect();
        assert!(counts.take(false).is_none(), "nothing past MAX_ACTIVE");
        drop(more);
        drop(held);
        assert_eq!((counts.all.load(Ordering::Relaxed), counts.brotli.load(Ordering::Relaxed)), (0, 0));
        assert!(counts.take(true).unwrap().brotli);
    }
}
