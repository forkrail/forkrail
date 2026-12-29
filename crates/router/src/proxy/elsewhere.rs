//! On a server of one's own: a request that its app has no time for, answered by the other address
//! where the app runs (`overflow.rs`).
//!
//! It goes there as the visitor sent it, before anything of the deployment changed it, and its answer
//! comes back as it arrives: what's there has the same routes and headers of its own. Only what names
//! the address is put right, both ways, so the visitor stays on the site they came to. Nothing of
//! these answers is kept here.
//!
//! What's there may be another build of the app, whose pages ask for its own files and actions. So a
//! page from there says so (`overflow::COOKIE`), and what's asked from it goes there first; and what a
//! page from here asks of its build stays here.
//!
//! WebSockets, schedules' runs and queues' deliveries stay on the server, and so does what another
//! server sent on: that one hears at once when this app has no time for it either.

use hyper::header::{ACCEPT, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, ORIGIN, STRICT_TRANSPORT_SECURITY};

use super::*;
use crate::overflow::{Address, COOKIE};

/// On a request that this router sends to another address: it goes no further from there.
const HEADER: HeaderName = HeaderName::from_static("x-forkrail-overflow");
/// How long what's asked from a page goes to where the page came from.
const COOKIE_S: u32 = 30 * 60;
/// An answer's headers that are about the address or its platform.
const THEIRS: [&str; 9] = ["alt-svc", "nel", "report-to", "server", "via", "x-vercel-id", "x-vercel-cache", "x-forkrail-id", "x-forkrail-error"];

/// What becomes of a request that the app here has no time for, before it stands in line.
pub(super) enum Leave {
    /// It goes to the other address.
    When(Box<Away>),
    /// It goes there first: the page it's asked from is from there.
    Now(Box<Away>),
    /// It's from there: the router there hears at once that there's no time for it here.
    Back,
}

pub(super) struct Away {
    address: Arc<Address>,
    /// The request as its visitor sent it.
    head: UpstreamHead,
}

impl Leave {
    /// Whether the app's pool is to say so when it has no time (`Pool::acquire_for`).
    pub(super) fn may(leave: Option<&Leave>, body: &UpstreamBody) -> bool {
        match leave {
            // What can't be sent twice stays: it may have to come back.
            Some(Leave::When(away)) => body.replayable() && away.address.open(),
            Some(Leave::Back) => true,
            _ => false,
        }
    }
}

/// What may become of the request `head`, which is as its visitor sent it.
pub(super) async fn leave(proxy: &Proxy, target: &Target, head: &mut UpstreamHead, log: &AccessLog, from: Option<String>, socket: bool) -> Option<Leave> {
    let sent_on = head.headers.remove(HEADER).is_some();
    let pool = target.pool.as_ref().filter(|pool| pool.config().on_server && !log.internal() && !socket)?;
    if sent_on {
        return Some(Leave::Back);
    }
    // Where else it may run is Forkrail Cloud's to say, not this server's.
    if let Some(visit) = &log.visit {
        return visit.may_leave.then_some(Leave::Back);
    }
    let address = pool.outlet().address?;
    let from_there = from.is_some_and(|mark| mark == address.mark()) && !is_page(&head.method, &head.headers);
    // A file is the same by its name wherever it is, and this one is here.
    if from_there && !has_file(proxy, target, head.uri.path()).await {
        return address.open().then(|| Leave::Now(Box::new(Away { address, head: head.clone() })));
    }
    (from_there || !of_this_build(head, log)).then(|| Leave::When(Box::new(Away { address, head: head.clone() })))
}

/// Whether only the build that the visitor's page is from can answer it: Next's own requests, and
/// one that names its deployment.
fn of_this_build(head: &UpstreamHead, log: &AccessLog) -> bool {
    log.skew.is_some() || head.uri.path().contains("/_next/") || ["next-action", "rsc"].iter().any(|name| head.headers.contains_key(*name))
}

/// Whether a request is for a page of its own rather than for something that a page needs.
fn is_page(method: &Method, headers: &HeaderMap) -> bool {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    matches!(*method, Method::GET | Method::HEAD)
        && match text("sec-fetch-dest") {
            Some(dest) => matches!(dest, "document" | "iframe" | "frame"),
            None => text(ACCEPT.as_str()).is_some_and(|accept| accept.contains("text/html")) && text("rsc").is_none(),
        }
}

async fn has_file(proxy: &Proxy, target: &Target, path: &str) -> bool {
    let (Some(statics), Some(id)) = (proxy.statics.as_ref(), target.static_files.as_deref()) else { return false };
    statics.manifest(id).await.is_some_and(|manifest| manifest.files.contains_key(path))
}

/// Whether the visitor asks for a page and the last one was from another address (`is_here`).
pub(super) fn was_away<B>(req: &Request<B>) -> bool {
    crate::cache::cookie(req.headers(), COOKIE).is_some() && is_page(req.method(), req.headers())
}

/// An answer from another address.
#[derive(Clone)]
struct There;

/// Tell a visitor's browser that this page is from here, if it is: what it needs comes from here too.
pub(super) fn is_here(response: &mut Response<ResponseBody>) {
    if response.extensions().get::<There>().is_none() {
        crate::ports::refuse_dashboards(response.headers_mut());
        set_cookie(response, "", 0);
    }
}

fn set_cookie(response: &mut Response<ResponseBody>, value: &str, for_s: u32) {
    if let Ok(cookie) = HeaderValue::from_str(&format!("{COOKIE}={value}; Path=/; Max-Age={for_s}; HttpOnly; SameSite=Lax")) {
        response.headers_mut().append(SET_COOKIE, cookie);
        response.extensions_mut().insert(crate::ports::Own);
    }
}

/// Send a request there and pass its answer on. If there's none, or it says that it can't, and `again`
/// says that the request can be sent again, it's the app's here after all: its log comes back.
pub(super) async fn send(proxy: &Proxy, away: &Away, body: ProxyBody, again: bool, deadline: tokio::time::Instant, client_version: Version, mut log: AccessLog) -> Result<Response<ResponseBody>, AccessLog> {
    let Away { address, head } = away;
    let (Some(client), Some(uri), Some(going)) = (proxy.elsewhere.as_ref(), address.uri(&head.uri).filter(may_be_asked), address.go()) else {
        if again {
            return Err(log);
        }
        let response = busy_response(&head.headers, &log.request_id, Duration::from_secs(5));
        return Ok(log.finish_now(response, "busy"));
    };
    let here = Here::of(head);
    let mut request = Request::new(body);
    *request.method_mut() = head.method.clone();
    *request.uri_mut() = uri;
    *request.version_mut() = Version::HTTP_11;
    *request.headers_mut() = head.headers.clone();
    // Neither is anybody's but this server's (`loops.rs`, `visitor.rs`).
    request.headers_mut().remove(crate::loops::HEADER);
    request.headers_mut().remove(crate::visitor::HEADER);
    request.headers_mut().insert(HEADER, HeaderValue::from_static("1"));
    for name in [ORIGIN, REFERER] {
        // Apps compare it with the host they're asked for.
        replace(request.headers_mut(), &name, &here.origin, address.origin());
    }
    let started = Instant::now();
    let safe = safe_to_repeat(head);
    let answered = tokio::time::timeout_at(deadline, client.request(request)).await;
    let (why, back) = match &answered {
        Err(_) => (Some("it took too long to answer".to_owned()), false),
        Ok(Err(e)) => (Some(chain(e)), e.is_connect() || safe),
        Ok(Ok(response)) => {
            let status = response.status();
            match status {
                _ if response.headers().contains_key("x-vercel-error") || response.headers().contains_key(ERROR_HEADER) => (Some(format!("it answered {}", said(response))), status == StatusCode::NOT_FOUND || status == StatusCode::SERVICE_UNAVAILABLE || safe),
                StatusCode::SERVICE_UNAVAILABLE => (Some("it answered 503".to_owned()), true),
                StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT => (Some(format!("it answered {}", status.as_u16())), safe),
                _ if here.leads_back(response.headers(), status, head, address) => (Some(format!("it sends visitors back to {}", here.origin)), true),
                _ => (None, false),
            }
        }
    };
    match &why {
        Some(why) => address.failed(why),
        None => address.answered(),
    }
    // One visitor too many there, or a file of another build's: neither says how the address does.
    let refused = matches!(&answered, Ok(Ok(r)) if r.status() == StatusCode::TOO_MANY_REQUESTS || r.status() == StatusCode::NOT_FOUND && safe && !is_page(&head.method, &head.headers));
    if again && (back || refused) {
        debug!(request = %log.request_id, address = address.origin(), why = why.as_deref().unwrap_or("refused"), "the app's other address didn't take a request; it stays here");
        return Err(log);
    }
    log.attempts = log.attempts.max(1);
    log.region = forkrail_common::busy::ELSEWHERE.to_owned();
    log.function = None;
    log.external = true;
    let response = match answered {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => return Ok(log.finish_now(error(StatusCode::BAD_GATEWAY, "the app's other address failed"), "overflow_failed")),
        Err(_) => return Ok(log.finish_now(timed_out(), "timeout")),
    };
    let (mut parts, upstream) = response.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    crate::cache::platform_headers(&mut parts.headers);
    parts.headers.remove(STRICT_TRANSPORT_SECURITY);
    for name in THEIRS {
        parts.headers.remove(name);
    }
    for name in [LOCATION, ACCESS_CONTROL_ALLOW_ORIGIN] {
        replace(&mut parts.headers, &name, address.origin(), &here.origin);
    }
    crate::ports::refuse_own(&mut parts.headers);
    here.take_cookies(&mut parts.headers);
    parts.version = client_version;
    log.tag(&mut parts.headers);
    log.status = parts.status.as_u16();
    log.encoding = header_text(&parts.headers, CONTENT_ENCODING);
    log.ttfb = Some(started.elapsed());
    log.expected_out = parts.headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse().ok());
    let page = is_page(&head.method, &head.headers) && parts.status.is_success() && header_text(&parts.headers, CONTENT_TYPE).is_some_and(|t| t.starts_with("text/html"));
    let mut response = Response::from_parts(parts, ExternalBody { upstream, log: Some(log), outcome: "overflow", _going: Some(going) }.boxed());
    if page {
        // The next visitor's page may be from here: no cache on the way keeps this one with the cookie.
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache, max-age=0, must-revalidate"));
        set_cookie(&mut response, &address.mark(), COOKIE_S);
    }
    response.extensions_mut().insert(There);
    Ok(response)
}

/// Never an address that isn't on the public internet: a name's are looked at as it's dialed
/// (`PublicResolver`), and one written out is here.
fn may_be_asked(uri: &Uri) -> bool {
    let literal = uri.host().and_then(|h| h.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().ok());
    cfg!(test) || literal.is_none_or(is_public)
}

/// An error with what caused it: hyper's client only says "client error" itself.
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let causes: Vec<String> = std::iter::successors(Some(error), |e| e.source()).skip(1).map(ToString::to_string).collect();
    if causes.is_empty() { error.to_string() } else { causes.join(": ") }
}

/// A platform's own answer in place of the app's, for the address's owner.
fn said(response: &Response<Incoming>) -> String {
    let code = ["x-vercel-error", ERROR_HEADER.as_str()].iter().find_map(|name| response.headers().get(*name)?.to_str().ok()).unwrap_or_default();
    format!("{} {}", response.status().as_u16(), code.chars().take(80).collect::<String>())
}

/// `to` for `from` where the URL in `headers`' `name` begins with it.
fn replace(headers: &mut HeaderMap, name: &HeaderName, from: &str, to: &str) {
    let rest = headers.get(name).and_then(|v| v.to_str().ok()).filter(|url| url.get(..from.len()).is_some_and(|start| start.eq_ignore_ascii_case(from))).map(|url| url[from.len()..].to_owned());
    if let Some(rest) = rest.filter(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
        && let Ok(value) = HeaderValue::from_str(&format!("{to}{rest}"))
    {
        headers.insert(name, value);
    }
}

/// The site as its visitor knows it.
struct Here {
    /// `https://shop.example.com`.
    origin: String,
    host: String,
}

impl Here {
    fn of(head: &UpstreamHead) -> Self {
        let scheme = head.headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).unwrap_or("https");
        Self { origin: format!("{scheme}://{}", head.host), host: normalize_host(&head.host) }
    }

    /// Whether an answer only sends the visitor to where they are, for ever: the app there, or its
    /// platform, takes this host for the site's right one. (With a cookie, the next try is another.)
    fn leads_back(&self, headers: &HeaderMap, status: StatusCode, head: &UpstreamHead, address: &Address) -> bool {
        let Some(to) = headers.get(LOCATION).and_then(|v| v.to_str().ok()).filter(|_| status.is_redirection() && !headers.contains_key(SET_COOKIE)) else { return false };
        let path = head.uri.path_and_query().map_or("/", |pq| pq.as_str());
        let path_there = [&self.origin, address.origin()].iter().find_map(|origin| to.strip_prefix(*origin)).unwrap_or(to);
        path_there == path || path_there.is_empty() && path == "/"
    }

    /// A cookie for the address's own domain would be refused by the browser: it's this host's.
    fn take_cookies(&self, headers: &mut HeaderMap) {
        let set: Vec<HeaderValue> = headers.get_all(SET_COOKIE).iter().cloned().collect();
        headers.remove(SET_COOKIE);
        for value in set {
            let mine = value.to_str().ok().and_then(|text| {
                let theirs = |part: &&str| {
                    let domain = part.split_once('=').filter(|(name, _)| name.trim().eq_ignore_ascii_case("domain")).map(|(_, d)| d.trim().trim_start_matches('.').to_ascii_lowercase());
                    domain.is_some_and(|d| self.host != d && !self.host.ends_with(&format!(".{d}")))
                };
                HeaderValue::from_str(&text.split(';').enumerate().filter(|(i, part)| *i == 0 || !theirs(part)).map(|(_, part)| part).collect::<Vec<_>>().join(";")).ok()
            });
            headers.append(SET_COOKIE, mine.unwrap_or(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    fn head(method: Method, path: &str, headers: &[(&'static str, &str)]) -> UpstreamHead {
        let mut head = UpstreamHead { host: "shop.example.com".into(), method, uri: path.parse().unwrap(), headers: HeaderMap::new(), payload: 0 };
        for (name, value) in headers {
            head.headers.append(*name, value.parse().unwrap());
        }
        head
    }

    /// The app at its other address: it answers what each path says, and with what it was asked.
    async fn there() -> Arc<Address> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let service = hyper::service::service_fn(move |req: Request<Incoming>| async move {
                    let own = format!("http://127.0.0.1:{port}");
                    let asked = |name: &str| req.headers().get(name).map_or("-".to_owned(), |v| v.to_str().unwrap().to_owned());
                    let said = format!("{} {} origin={} referer={} marked={}", req.method(), req.uri(), asked("origin").replace(&own, "OWN"), asked("referer").replace(&own, "OWN"), asked("x-forkrail-overflow"));
                    let answer = Response::builder().header("strict-transport-security", "max-age=9").header("x-vercel-id", "abc");
                    let answer = match req.uri().path() {
                        "/busy" => answer.status(503),
                        "/gone" => answer.status(404),
                        "/no-app" => answer.status(404).header("x-vercel-error", "DEPLOYMENT_NOT_FOUND"),
                        "/moved" => answer.status(307).header("location", format!("{own}/new?a=1")),
                        "/canonical" => answer.status(308).header("location", "https://shop.example.com/canonical"),
                        "/page" => answer.header("content-type", "text/html; charset=utf-8").header("set-cookie", "a=1; Domain=127.0.0.1; Path=/").header("set-cookie", "__Host-forkrail_jwt=x"),
                        _ => answer,
                    };
                    Ok::<_, Infallible>(answer.body(Full::new(Bytes::from(said))).unwrap())
                });
                tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(tcp), service));
            }
        });
        Arc::new(Address::new(format!("http://127.0.0.1:{port}"), "shop".into()))
    }

    fn proxy() -> Proxy {
        let registry = Registry::new(None, crate::registry::Backend::Local(std::path::PathBuf::new()), crate::pool::tests::single(), None, None);
        Proxy::new(registry, 1 << 20, 64 << 20, Geo::open(std::path::PathBuf::from("/nonexistent")), None)
    }

    async fn ask(proxy: &Proxy, address: &Arc<Address>, head: UpstreamHead, again: bool) -> Option<(StatusCode, HeaderMap, String)> {
        let body = Full::new(Bytes::new()).map_err(|never| match never {}).boxed();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let response = send(proxy, &Away { address: address.clone(), head }, body, again, deadline, Version::HTTP_2, AccessLog::spent()).await.ok()?;
        let (parts, body) = response.into_parts();
        Some((parts.status, parts.headers, String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap()))
    }

    #[tokio::test]
    async fn an_answer_from_there_is_this_sites() {
        let (proxy, address) = (proxy(), there().await);
        let browser = [("accept", "text/html"), ("origin", "https://shop.example.com"), ("referer", "https://shop.example.com/a?b")];
        let (status, headers, body) = ask(&proxy, &address, head(Method::GET, "/page?x=1", &browser), true).await.unwrap();
        assert_eq!((status.as_u16(), body.as_str()), (200, "GET /page?x=1 origin=OWN referer=OWN/a?b marked=1"));
        assert!(!headers.contains_key("strict-transport-security") && !headers.contains_key("x-vercel-id"));
        let cookies: Vec<&str> = headers.get_all(SET_COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(cookies, ["a=1; Path=/", &format!("_forkrail_overflow={}; Path=/; Max-Age=1800; HttpOnly; SameSite=Lax", address.mark())]);
        let (status, headers, _) = ask(&proxy, &address, head(Method::POST, "/moved", &[]), true).await.unwrap();
        assert_eq!((status.as_u16(), headers["location"].to_str().unwrap()), (307, "https://shop.example.com/new?a=1"));
        // Not a page: nothing is said of it.
        let (_, headers, _) = ask(&proxy, &address, head(Method::GET, "/page", &[("sec-fetch-dest", "empty")]), true).await.unwrap();
        assert_eq!(headers.get_all(SET_COOKIE).iter().count(), 1);
    }

    #[tokio::test]
    async fn what_it_cant_answer_stays_here() {
        let proxy = proxy();
        for (path, shuts) in [("/busy", true), ("/no-app", true), ("/canonical", true), ("/gone", false)] {
            let address = there().await;
            for _ in 0..3 {
                assert!(ask(&proxy, &address, head(Method::GET, path, &[]), true).await.is_none(), "{path}");
            }
            assert_eq!(address.open(), !shuts, "{path}");
        }
        let address = there().await;
        // A page that isn't there is the app's word. So is any answer to what can't be sent again.
        assert_eq!(ask(&proxy, &address, head(Method::GET, "/gone", &[("accept", "text/html")]), true).await.unwrap().0, 404);
        assert_eq!(ask(&proxy, &address, head(Method::POST, "/busy", &[]), false).await.unwrap().0, 503);
        // Nobody is there.
        let nobody = Arc::new(Address::new("http://127.0.0.1:9".into(), "shop".into()));
        assert!(ask(&proxy, &nobody, head(Method::POST, "/", &[]), true).await.is_none());
        assert_eq!(ask(&proxy, &nobody, head(Method::POST, "/", &[]), false).await.unwrap().0, 502);
    }

    #[test]
    fn a_page_is_what_a_visitor_opens() {
        let page = |method, headers: &[(&'static str, &str)]| is_page(&method, &head(Method::GET, "/", headers).headers);
        assert!(page(Method::GET, &[("sec-fetch-dest", "document")]) && page(Method::GET, &[("accept", "text/html,*/*")]));
        assert!(!page(Method::GET, &[("sec-fetch-dest", "script"), ("accept", "text/html")]) && !page(Method::GET, &[("accept", "*/*")]));
        assert!(!page(Method::POST, &[("sec-fetch-dest", "document")]) && !page(Method::GET, &[("accept", "text/html"), ("rsc", "1")]));
    }

    #[test]
    fn some_requests_are_one_builds() {
        let log = AccessLog::spent();
        assert!(!of_this_build(&head(Method::GET, "/api/a", &[]), &log));
        for of_it in [head(Method::GET, "/shop/_next/static/a.js", &[]), head(Method::POST, "/", &[("next-action", "ab")]), head(Method::GET, "/a", &[("rsc", "1")])] {
            assert!(of_this_build(&of_it, &log), "{}", of_it.uri);
        }
    }

    #[test]
    fn a_page_from_here_ends_the_mark() {
        let mut response = Response::new(Full::new(Bytes::new()).map_err(|never| match never {}).boxed());
        is_here(&mut response);
        assert_eq!(response.headers()[SET_COOKIE], "_forkrail_overflow=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax");
        assert!(response.extensions().get::<crate::ports::Own>().is_some());
    }
}
