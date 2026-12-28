//! The source of a deploy sent to a server of one's own, from a browser or a terminal: on AWS it goes
//! straight to S3, at an address signed for that one zip. Here the same address, of the server's own
//! store, is answered at the dashboard's (`/_forkrail/upload/`), since nobody outside the server
//! reaches the store. The store checks the signature as S3 does: what it wasn't signed for, it
//! refuses. Nothing but a source can be sent this way, and nothing read.

use bytes::Bytes;
use forkrail_common::boxes::{HOST_ADDRESS, STORE_PORT, UPLOADS_PATH};
use http_body_util::{BodyExt, Full};
use hyper::header::AUTHORIZATION;
use hyper::{Method, Request, Response, StatusCode};
use tracing::warn;

use crate::BoxError;
use crate::proxy::ResponseBody;

/// Where in the store `asked` (a path and its query) is: a source's zip, at an address with a signature.
fn in_the_store(asked: &str) -> Option<String> {
    let rest = asked.strip_prefix(UPLOADS_PATH)?;
    let (path, query) = rest.split_once('?')?;
    let mut parts = path.split('/');
    let source = parts.next().is_some_and(|bucket| !bucket.is_empty()) && parts.next() == Some("uploads") && parts.clone().count() == 2;
    let plain = |part: &str| !part.is_empty() && !part.starts_with('.') && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    (source && parts.all(plain) && query.contains("X-Amz-Signature=")).then(|| format!("/{rest}"))
}

/// `req`, one for the dashboard's host under `UPLOADS_PATH`, answered by the store.
pub async fn answer<B>(mut req: Request<B>) -> Response<ResponseBody>
where
    B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<BoxError>,
{
    if req.method() != Method::PUT {
        return said(StatusCode::METHOD_NOT_ALLOWED, "Only a PUT, to the address the dashboard gave.\n");
    }
    let Some(at) = req.uri().path_and_query().and_then(|asked| in_the_store(asked.as_str())).and_then(|at| at.parse().ok()) else {
        return said(StatusCode::NOT_FOUND, "No such upload.\n");
    };
    *req.uri_mut() = at;
    // The address says who may, alone.
    req.headers_mut().remove(AUTHORIZATION);
    crate::builds::pass(req, &format!("{HOST_ADDRESS}:{STORE_PORT}"), (HOST_ADDRESS, STORE_PORT).into()).await.unwrap_or_else(|e| {
        warn!(error = %e, "a source couldn't be sent to the store");
        said(StatusCode::SERVICE_UNAVAILABLE, "This server is busy; try again in a moment.\n")
    })
}

fn said(status: StatusCode, text: &'static str) -> Response<ResponseBody> {
    let mut response = Response::new(Full::new(Bytes::from_static(text.as_bytes())).map_err(|never| match never {}).boxed());
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_signed_source_is_in_the_store() {
        let zip = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb.zip";
        let signed = format!("{UPLOADS_PATH}artifacts/uploads/shop/{zip}?x-id=PutObject&X-Amz-Signature=ab");
        assert_eq!(in_the_store(&signed), Some(format!("/artifacts/uploads/shop/{zip}?x-id=PutObject&X-Amz-Signature=ab")));
        for other in [
            format!("{UPLOADS_PATH}artifacts/uploads/shop/{zip}"),
            format!("{UPLOADS_PATH}artifacts/uploads/shop/{zip}?x-id=PutObject"),
            format!("{UPLOADS_PATH}artifacts/state/shop/{zip}?X-Amz-Signature=ab"),
            format!("{UPLOADS_PATH}artifacts/uploads/../routes.json?X-Amz-Signature=ab"),
            format!("{UPLOADS_PATH}artifacts/uploads/%2e%2e/routes.json?X-Amz-Signature=ab"),
            format!("{UPLOADS_PATH}artifacts/uploads/shop/more/{zip}?X-Amz-Signature=ab"),
            format!("{UPLOADS_PATH}/uploads/shop/{zip}?X-Amz-Signature=ab"),
            format!("/elsewhere/artifacts/uploads/shop/{zip}?X-Amz-Signature=ab"),
        ] {
            assert_eq!(in_the_store(&other), None, "{other}");
        }
    }
}
