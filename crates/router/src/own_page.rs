//! What one of this server's own addresses answers, read by the router itself, for the image
//! optimizer: an image of an app at the storage host, say, or at another app's domain.
//!
//! The optimizer goes to public addresses alone (`deploy/image/index.mjs`), and a server at home
//! or in an office has a private one, often with a certificate of its own making. So a server's
//! own images are asked for inside this process, over a pipe instead of the network. They're asked
//! for as a visitor asks, on the HTTPS entry, so the host's firewall, protection and routes hold.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use forkrail_common::routes::normalize_host;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Incoming;
use hyper::header::{ACCEPT, HOST, HeaderMap, LOCATION, USER_AGENT};
use hyper::{Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;

use crate::proxy::{self, Entry, Proxy};

/// As the optimizer follows them.
const MAX_REDIRECTS: usize = 3;
/// How long an address may take, redirects and all: the optimizer's own wait for one elsewhere.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What reading an address came to.
#[derive(Debug, PartialEq)]
pub enum Read {
    Here { status: StatusCode, headers: HeaderMap, body: Bytes },
    /// It isn't this server's, or redirected to this one, which isn't.
    Elsewhere(String),
}

/// Reads an address (`read`), for who has no proxy at hand. Its second argument is the loop
/// guard's mark (`loops.rs`), its third the most bytes a body may have.
pub type Reader = Box<dyn Fn(String, Option<String>, usize) -> std::pin::Pin<Box<dyn Future<Output = Result<Read, String>> + Send>> + Send + Sync>;

pub fn reader(proxy: Arc<Proxy>) -> Reader {
    Box::new(move |url, mark, most| {
        let proxy = proxy.clone();
        Box::pin(async move { tokio::time::timeout(TIMEOUT, read(proxy, url, mark, most)).await.unwrap_or_else(|_| Err("the source took too long".to_owned())) })
    })
}

/// How a request comes to one of this server's hosts.
#[derive(Clone, Copy)]
enum Place {
    /// At 443, by its name.
    Name,
    /// At the server's address, on the host's own port (`ports.rs`).
    Port(u16),
}

/// GET `url` if it's this server's, following redirects for as long as they stay here.
async fn read(proxy: Arc<Proxy>, mut url: String, mark: Option<String>, most: usize) -> Result<Read, String> {
    for _ in 0..=MAX_REDIRECTS {
        let Ok(uri) = url.parse::<Uri>() else { return Ok(Read::Elsewhere(url)) };
        let Some(place) = place(&proxy, &uri).await else { return Ok(Read::Elsewhere(url)) };
        let (status, headers, body) = ask(proxy.clone(), &uri, place, mark.as_deref(), most).await?;
        let to = headers.get(LOCATION).and_then(|l| l.to_str().ok());
        match to {
            Some(to) if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) => url = joined(&uri, to),
            _ => return Ok(Read::Here { status, headers, body }),
        }
    }
    Err("too many redirects".to_owned())
}

/// Where on this server `url` is, if it's here at all: a name under the base domain may be another
/// machine's.
async fn place(proxy: &Proxy, url: &Uri) -> Option<Place> {
    let (host, port) = (url.host()?, url.port_u16());
    let https = match url.scheme_str()? {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    if crate::ports::is_address(host, proxy.address) {
        let port = port.filter(|_| https)?;
        return proxy.registry.port_host(port).map(|_| Place::Port(port));
    }
    if port.is_some_and(|p| p != if https { 443 } else { 80 }) {
        return None;
    }
    let host = normalize_host(host);
    let files = crate::files::get().is_some_and(|files| files.answers(&host));
    let here = files || proxy.registry.domain_redirect(&host).is_some() || proxy.registry.resolve(&host, false).await.is_some();
    here.then_some(Place::Name)
}

/// One request, over a pipe to this process's own HTTPS entry.
async fn ask(proxy: Arc<Proxy>, url: &Uri, place: Place, mark: Option<&str>, most: usize) -> Result<(StatusCode, HeaderMap, Bytes), String> {
    let peer = SocketAddr::new(proxy.address.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)), 0);
    let (near, far) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |req: Request<Incoming>| {
            let proxy = proxy.clone();
            async move {
                match place {
                    Place::Name => proxy::handle(req, proxy, peer, Entry::Https).await,
                    Place::Port(port) => proxy::handle_port(req, proxy, peer, port).await,
                }
                .map_err(|e: Infallible| e)
            }
        });
        let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(far), service).await;
    });
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(near)).await.map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let host = match place {
        Place::Name => url.host().unwrap_or_default().to_owned(),
        Place::Port(port) => format!("{}:{port}", url.host().unwrap_or_default()),
    };
    // What the optimizer asks a source elsewhere with, but for compression.
    let mut request = Request::get(url.path_and_query().map_or("/", |p| p.as_str()))
        .header(HOST, host)
        .header(ACCEPT, "image/avif,image/webp,image/png,image/jpeg,*/*;q=0.8")
        .header(USER_AGENT, "forkrail-image");
    if let Some(mark) = mark {
        request = request.header(crate::loops::HEADER, mark);
    }
    let request = request.body(Empty::<Bytes>::new()).map_err(|e| e.to_string())?;
    let (parts, body) = sender.send_request(request).await.map_err(|e| e.to_string())?.into_parts();
    let body = Limited::new(body, most).collect().await.map_err(|e| match e.is::<http_body_util::LengthLimitError>() {
        true => format!("the source is over {} MB", most >> 20),
        false => e.to_string(),
    })?;
    Ok((parts.status, parts.headers, body.to_bytes()))
}

/// The address a redirect from `from` names.
fn joined(from: &Uri, to: &str) -> String {
    let scheme = from.scheme_str().unwrap_or("https");
    let origin = format!("{scheme}://{}", from.authority().map_or("", |a| a.as_str()));
    let to = to.split('#').next().unwrap_or_default();
    match to {
        _ if to.starts_with("http://") || to.starts_with("https://") => to.to_owned(),
        _ if to.starts_with("//") => format!("{scheme}:{to}"),
        _ if to.starts_with('/') => format!("{origin}{to}"),
        _ if to.starts_with('?') => format!("{origin}{}{to}", from.path()),
        _ => format!("{origin}{}/{to}", from.path().rsplit_once('/').map_or("", |(folder, _)| folder)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Geo;
    use crate::pool::Pool;
    use crate::registry::{Backend, Registry};

    /// A server at a private address with one app, paused, so that it answers without a worker.
    /// The app has a name, a port and two domains that redirect.
    fn server() -> Arc<Proxy> {
        let (spawner, _) = crate::pool::tests::hanging_spawner();
        let registry = Registry::new(None, Backend::Local("/nonexistent".into()), crate::pool::tests::single(), Some(Pool::new(crate::pool::tests::single(), spawner)), Some("home.example".into()));
        let table = serde_json::json!({
            "deployments": { "aaaa1111": { "project": "shop", "function": "forkrail-fn-shop", "qualifier": "1", "created_at": "2026-12-28T00:00:00Z" } },
            "hosts": { "shop.home.example": "aaaa1111" },
            "ports": { "shop.home.example": 5001 },
            "projects": { "shop": { "paused": { "at": "2026-12-28T00:00:00Z" } } },
            "domains": {
                "www.shop.example": { "project": "shop", "redirect": { "to": "shop.home.example", "status": 308 } },
                "old.shop.example": { "project": "shop", "redirect": { "to": "cdn.example.com", "status": 308 } },
            },
        });
        registry.apply(serde_json::from_value(table).unwrap());
        let mut proxy = Proxy::new(registry, 1 << 20, 64 << 20, Geo::open("/nonexistent".into()), None);
        proxy.address = Some("192.168.1.20".parse().unwrap());
        Arc::new(proxy)
    }

    #[tokio::test]
    async fn the_servers_own_addresses_are_read_as_a_visitor_reads_them() {
        let proxy = server();
        for url in ["https://shop.home.example/a.png", "https://192.168.1.20:5001/a.png", "https://www.shop.example/a.png"] {
            match read(proxy.clone(), url.to_owned(), None, 1 << 20).await {
                Ok(Read::Here { status, .. }) => assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{url}"),
                other => panic!("{url}: {other:?}"),
            }
        }
        assert_eq!(read(proxy, "https://shop.home.example/a.png".to_owned(), None, 1).await, Err("the source is over 0 MB".to_owned()));
    }

    #[tokio::test]
    async fn what_isnt_this_servers_is_left_to_the_optimizer() {
        let proxy = server();
        // Another machine's name, though under the base domain; a port that no host has; other schemes.
        for url in ["https://cdn.example.com/a.png", "https://nas.home.example/a.png", "https://192.168.1.20/a.png", "https://192.168.1.20:5002/a.png", "http://192.168.1.20:5001/a.png", "https://192.168.1.21:5001/a.png", "ftp://shop.home.example/a.png", "not a url"] {
            assert_eq!(read(proxy.clone(), url.to_owned(), None, 1 << 20).await, Ok(Read::Elsewhere(url.to_owned())), "{url}");
        }
        assert_eq!(read(proxy, "https://old.shop.example/a.png?w=1".to_owned(), None, 1 << 20).await, Ok(Read::Elsewhere("https://cdn.example.com/a.png?w=1".to_owned())));
    }

    #[test]
    fn a_redirects_address_is_read_as_a_browser_reads_it() {
        let from: Uri = "https://shop.example.com:8443/a/b.png?w=1".parse().unwrap();
        for (to, whole) in [
            ("https://cdn.example.com/x.png", "https://cdn.example.com/x.png"),
            ("//cdn.example.com/x.png", "https://cdn.example.com/x.png"),
            ("/x.png#top", "https://shop.example.com:8443/x.png"),
            ("x.png", "https://shop.example.com:8443/a/x.png"),
            ("?w=2", "https://shop.example.com:8443/a/b.png?w=2"),
        ] {
            assert_eq!(joined(&from, to), whole);
        }
    }
}
