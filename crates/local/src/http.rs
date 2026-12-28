//! Requests in, answers out: each one's signature checked, then handed to the service it names.

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::{Request, Response, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, warn};

use crate::access::{Access, Part};
use crate::sigv4;
use crate::store::Store;
use crate::{dynamodb, kms, lambda, s3, scheduler, sqs, ssm, sts, time};

/// The longest request to anything but S3 (DynamoDB's own limit is 16 MB for a batch).
const MAX_JSON: usize = 16 << 20;
const CHUNK: usize = 64 << 10;
/// How long the end of `serve` waits for files on their way: visitors wait for the next one.
const ENDING: Duration = Duration::from_secs(3);

pub fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// One request, its signature checked.
pub struct Ask {
    pub part: Part,
    pub method: hyper::Method,
    /// As it was sent, still percent-encoded.
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: hyper::HeaderMap,
    pub signed_body: sigv4::Body,
}

impl Ask {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// An answer's body: what's in memory, or part of a file.
pub enum Answer {
    Whole(Option<Bytes>),
    File { chunks: mpsc::Receiver<std::io::Result<Bytes>>, left: u64 },
}

impl Answer {
    pub fn empty() -> Self {
        Self::Whole(None)
    }

    pub fn of(bytes: impl Into<Bytes>) -> Self {
        Self::Whole(Some(bytes.into()))
    }

    /// `len` bytes of a file from `start`. It's open before this returns, so it can be replaced or
    /// removed while it's read.
    pub async fn file(path: &Path, start: u64, len: u64) -> std::io::Result<Self> {
        let mut file = tokio::fs::File::open(path).await?;
        if start > 0 {
            file.seek(std::io::SeekFrom::Start(start)).await?;
        }
        let (send, chunks) = mpsc::channel(2);
        tokio::spawn(async move {
            let mut left = len;
            while left > 0 {
                let mut chunk = Vec::with_capacity(CHUNK.min(left as usize));
                let read = (&mut file).take(CHUNK.min(left as usize) as u64).read_to_end(&mut chunk).await;
                let part = match read {
                    Ok(0) => Err(std::io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => {
                        left -= n as u64;
                        Ok(Bytes::from(chunk))
                    }
                    Err(e) => Err(e),
                };
                let failed = part.is_err();
                if send.send(part).await.is_err() || failed {
                    return;
                }
            }
        });
        Ok(Self::File { chunks, left: len })
    }
}

impl Body for Answer {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        match &mut *self {
            Self::Whole(bytes) => Poll::Ready(bytes.take().filter(|b| !b.is_empty()).map(|b| Ok(Frame::data(b)))),
            Self::File { chunks, left } => chunks.poll_recv(cx).map(|chunk| {
                chunk.map(|chunk| {
                    chunk.map(|bytes| {
                        *left -= bytes.len() as u64;
                        Frame::data(bytes)
                    })
                })
            }),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Whole(bytes) => bytes.as_ref().is_none_or(Bytes::is_empty),
            Self::File { left, .. } => *left == 0,
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(match self {
            Self::Whole(bytes) => bytes.as_ref().map_or(0, |b| b.len() as u64),
            Self::File { left, .. } => *left,
        })
    }
}

/// An answer that `serve` waits for as it ends: S3's, so that a file isn't cut off on its way.
struct Underway {
    answer: Answer,
    _counted: Option<watch::Receiver<bool>>,
}

impl Body for Underway {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        Pin::new(&mut self.answer).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.answer.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.answer.size_hint()
    }
}

/// An error of a service that speaks JSON, as the SDKs read it.
#[derive(Debug)]
pub struct Refusal {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// More fields of the error.
    pub more: Value,
}

impl Refusal {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, code, message: message.into(), more: json!({}) }
    }
}

impl From<rusqlite::Error> for Refusal {
    fn from(e: rusqlite::Error) -> Self {
        error!(error = %e, "the store's database");
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, ..Self::new("InternalServerError", "the store couldn't read or write its database") }
    }
}

/// A part asked for what it may not have (`access.rs`): AWS's word for it, and a line in the journal,
/// since nothing of forkrail's asks for that.
pub(crate) fn denied(part: Part, what: &str) -> Refusal {
    warn!(?part, what, "refused: this part of forkrail may not do that");
    Refusal::new("AccessDeniedException", format!("this key may not do {what}"))
}

/// Answer requests on `listener` until `stop`, then let the files that are on their way arrive, for
/// at most `ENDING`. Who waits for a message or for a file to change isn't waited for: they ask the
/// next one.
pub async fn serve(listener: TcpListener, store: Arc<Store>, access: Arc<Access>, mut stop: watch::Receiver<bool>) {
    // Every request to S3 holds a receiver until its answer is out.
    let (underway, _) = watch::channel(false);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = stop.wait_for(|stop| *stop) => break,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(e) => {
                warn!(error = %e, "accepting a connection");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let (store, access, underway, mut stop) = (store.clone(), access.clone(), underway.clone(), stop.clone());
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let (store, access) = (store.clone(), access.clone());
                let waits = request.headers().contains_key(forkrail_common::STORE_WAIT_HEADER);
                let counted = (for_s3(&request) && !waits).then(|| underway.subscribe());
                async move { Ok::<_, std::convert::Infallible>(answer(request, store, access).await.map(|answer| Underway { answer, _counted: counted })) }
            });
            let connection = hyper::server::conn::http1::Builder::new().timer(hyper_util::rt::TokioTimer::new()).serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            let mut connection = std::pin::pin!(connection);
            let stopped = async { drop(stop.wait_for(|stop| *stop).await) };
            let ended = tokio::select! {
                ended = connection.as_mut() => ended,
                () = stopped => {
                    // Its next request is for another connection, with the next program.
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(e) = ended {
                debug!(error = %e, "a connection ended early");
            }
        });
    }
    drop(listener);
    let _ = tokio::time::timeout(ENDING, underway.closed()).await;
}

fn for_s3<B>(request: &Request<B>) -> bool {
    sigv4::service(request.headers()).is_none_or(|service| service == "s3")
}

async fn answer(request: Request<Incoming>, store: Arc<Store>, access: Arc<Access>) -> Response<Answer> {
    // Before anything is checked, only to answer in the form the caller reads.
    let for_s3 = for_s3(&request);
    let (parts, body) = request.into_parts();
    let refuse = |status: StatusCode, code: &'static str, message: &str| {
        if for_s3 { s3::refuse(status, code, message) } else { json_refusal(Refusal { status, ..Refusal::new(code, message) }) }
    };
    let Some(query) = sigv4::query(parts.uri.query()) else { return refuse(StatusCode::BAD_REQUEST, "InvalidURI", "the address isn't text") };
    // S3 says the body's hash in a header, so it's checked before a big one is read. For the others
    // the body is part of what was signed.
    let mut body = Some(body);
    let mut whole = None;
    if !for_s3 {
        match Limited::new(body.take().expect("not read yet"), MAX_JSON).collect().await {
            Ok(read) => whole = Some(read.to_bytes()),
            Err(_) => return refuse(StatusCode::PAYLOAD_TOO_LARGE, "RequestEntityTooLargeException", "the request is too long, or was cut off"),
        }
    }
    let hash = whole.as_ref().map(|b| sigv4::sha256(b));
    let signed = match sigv4::check(&access, &parts, &query, hash.as_deref(), time::now_ms() / 1000) {
        Ok(signed) => signed,
        Err(code) => {
            warn!(code, path = parts.uri.path(), "a request refused");
            return refuse(StatusCode::FORBIDDEN, code, "the request's signature isn't one this store takes");
        }
    };
    if let (Some(hash), sigv4::Body::Hash(told)) = (&hash, &signed.body)
        && hash != told
    {
        return refuse(StatusCode::BAD_REQUEST, "XAmzContentSHA256Mismatch", "the body isn't the one that was signed");
    }
    let ask = Ask { part: signed.part, method: parts.method, path: parts.uri.path().to_owned(), query, headers: parts.headers, signed_body: signed.body };
    match (signed.service.as_str(), body, whole) {
        ("s3", Some(body), _) => s3::answer(&store, &ask, body).await,
        (name @ "dynamodb", _, Some(body)) => json_answer(&ask, name, &body, async |operation, input| dynamodb::answer(&store, operation, input).await).await,
        (name @ "ssm", _, Some(body)) => json_answer(&ask, name, &body, async |operation, input| ssm::answer(&store, operation, input).await).await,
        (name @ "kms", _, Some(body)) => json_answer(&ask, name, &body, async |operation, input| kms::answer(&store, operation, input).await).await,
        (name @ "sqs", _, Some(body)) => json_answer(&ask, name, &body, async |operation, input| sqs::answer(&store, operation, input).await).await,
        ("lambda", _, Some(body)) => lambda::answer(&store, &ask, body).await.unwrap_or_else(json_refusal),
        ("scheduler", _, Some(body)) => scheduler::answer(&store, &ask, &body).await.unwrap_or_else(json_refusal),
        ("sts", _, Some(body)) => sts::answer(&ask, &body).unwrap_or_else(json_refusal),
        _ => refuse(StatusCode::BAD_REQUEST, "UnknownOperationException", "a server has no such service"),
    }
}

/// Services that are told their operation in a header and everything else in JSON.
async fn json_answer(ask: &Ask, name: &str, body: &[u8], service: impl AsyncFnOnce(&str, Value) -> Result<Value, Refusal>) -> Response<Answer> {
    let operation = ask.header("x-amz-target").and_then(|t| t.rsplit_once('.')).map_or("", |(_, operation)| operation);
    let Ok(input) = serde_json::from_slice::<Value>(body) else { return json_refusal(Refusal::new("SerializationException", "the request isn't JSON")) };
    if !ask.part.may_ask(name, operation, &input) {
        return json_refusal(denied(ask.part, &format!("{name}:{operation}")));
    }
    match service(operation, input).await {
        Ok(out) => json_response(StatusCode::OK, &out, "application/x-amz-json-1.0"),
        Err(refusal) => json_refusal(refusal),
    }
}

pub fn json_response(status: StatusCode, body: &Value, kind: &'static str) -> Response<Answer> {
    let mut response = Response::new(Answer::of(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert("content-type", hyper::header::HeaderValue::from_static(kind));
    response
}

fn json_refusal(refusal: Refusal) -> Response<Answer> {
    let mut body = refusal.more;
    body["__type"] = json!(refusal.code);
    body["message"] = json!(refusal.message);
    // Lambda's and Scheduler's word for it.
    body["Message"] = body["message"].clone();
    let mut response = json_response(refusal.status, &body, "application/x-amz-json-1.0");
    response.headers_mut().insert("x-amzn-errortype", hyper::header::HeaderValue::from_static(refusal.code));
    // SQS had other names for these before it spoke JSON, and the Rust SDK still goes by them.
    let before = match refusal.code {
        "QueueDoesNotExist" => Some("AWS.SimpleQueueService.NonExistentQueue;Sender"),
        "MessageNotInflight" => Some("AWS.SimpleQueueService.MessageNotInflight;Sender"),
        _ => None,
    };
    if let Some(before) = before {
        response.headers_mut().insert("x-amzn-query-error", hyper::header::HeaderValue::from_static(before));
    }
    response
}
