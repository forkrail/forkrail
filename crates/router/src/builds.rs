//! Builds of a server's projects on GitHub's machines: a run asks at the dashboard's address, under
//! `/_forkrail/build/`, and what it asks goes to the server's own process as it is
//! (`crates/server/src/github.rs`), which knows who may have what. Bodies are streamed both ways:
//! a source or a package can be hundreds of megabytes.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use forkrail_common::boxes::{BUILD_API_PORT, HOST_ADDRESS};
use http_body_util::{BodyExt, Full};
use hyper::header::{HOST, HeaderValue};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tracing::warn;

use crate::BoxError;
use crate::proxy::{Proxy, ResponseBody};

pub const PATH: &str = "/_forkrail/build/";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `host` is the dashboard's, on a server: there alone these are answered.
pub fn is_the_dashboard(proxy: &Proxy, host: &str) -> bool {
    proxy.address.is_some()
        && proxy.registry.project_of(host).is_some_and(|(project, _)| project == forkrail_common::install::DASHBOARD_PROJECT)
}

/// `req`, which was sent to `visible`, answered by the server's own process.
pub async fn answer<B>(req: Request<B>, visible: &str) -> Response<ResponseBody>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<BoxError>,
{
    pass(req, visible, (HOST_ADDRESS, BUILD_API_PORT).into()).await.unwrap_or_else(|e| {
        warn!(error = %e, "a build on GitHub's machines couldn't ask this server");
        // Restarting, most likely: the run asks again.
        let mut response = Response::new(Full::new(Bytes::from_static(b"This server is busy; ask again.\n")).map_err(|never| match never {}).boxed());
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        response
    })
}

/// `req` as `to` answers it, asked as `visible`.
pub async fn pass<B>(mut req: Request<B>, visible: &str, to: SocketAddr) -> Result<Response<ResponseBody>, BoxError>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<BoxError>,
{
    // The path alone, as a server is asked: over HTTP/2 the host comes with it.
    *req.uri_mut() = req.uri().path_and_query().map_or("/", |p| p.as_str()).parse()?;
    *req.version_mut() = hyper::Version::HTTP_11;
    forkrail_common::strip_hop_by_hop(req.headers_mut());
    req.headers_mut().insert(HOST, HeaderValue::from_str(visible)?);
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(to)).await??;
    stream.set_nodelay(true)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut response = sender.send_request(req).await?;
    forkrail_common::strip_hop_by_hop(response.headers_mut());
    Ok(response.map(|body| body.map_err(Into::into).boxed()))
}

/// What the visitor asked for: the address and its port, where the host is one of ours.
pub fn visible<B>(req: &Request<B>, host: &str) -> Arc<str> {
    req.extensions().get::<crate::ports::Visible>().map_or_else(|| host.into(), |v| v.0.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_arrives_as_it_was_sent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (io, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(|req: Request<hyper::body::Incoming>| async move {
                let said = format!("{} {} {} {:?}", req.method(), req.uri(), req.headers()[HOST].to_str().unwrap(), req.headers().get("x-forkrail-build"));
                let body = req.into_body().collect().await.unwrap().to_bytes();
                Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(format!("{said} {}", body.len())))))
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(io), service).await;
        });
        let req = Request::put("https://forkrail-web.forkrail.internal/_forkrail/build/10001/store/b/k%20y?X-Amz-Signature=a%2Fb").header("x-forkrail-build", "t").body(Full::new(Bytes::from(vec![7; 300_000]))).unwrap();
        let answer = pass(req, "203.0.113.7:4747", at).await.unwrap();
        let text = answer.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(text, r#"PUT /_forkrail/build/10001/store/b/k%20y?X-Amz-Signature=a%2Fb 203.0.113.7:4747 Some("t") 300000"#);
    }
}
