//! Apps by port, on a server of one's own that has no domain for them: the routing table names an
//! HTTPS port for each host (`Routes::ports`), and `https://203.0.113.7:5001` is
//! `shop.forkrail.internal`. The certificate is the address's own (`certs.rs`).
//!
//! From its first line a request that came in on such a port is one for the port's host, so the
//! firewall, protection, the cache and the routes know it by the name the table has. Only the app
//! is told what the visitor sees: the address and the port (`Visible`).
//!
//! Browsers don't tell ports apart for cookies: what the dashboard sets on the address is sent to
//! every app on it. So its cookies are taken off requests to any other project, and no other
//! project may set one of their names. The router's own (a protected deployment's sign-in, a passed
//! challenge) are one app's each, and have its port in their name (`OWN`).

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use forkrail_common::boxes::{Job, ask};
use forkrail_common::kept;
use forkrail_common::routes::normalize_host;
use hyper::header::{COOKIE, HOST, HeaderMap, HeaderValue, SET_COOKIE};
use hyper::{Request, StatusCode, Uri};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

use crate::proxy::Proxy;

/// What the visitor asked for, where that isn't the host the request is routed by.
#[derive(Clone)]
pub struct Visible(pub Arc<str>);

/// Make `req`, which came in on `port`, a request for that port's `host`. Refused when it names
/// anything but the server's own address and the port: a page of `evil.example`, pointed at this
/// server, must never be answered as an app's own.
pub fn enter<B>(req: &mut Request<B>, address: IpAddr, port: u16, host: Option<&str>) -> Result<(), StatusCode> {
    let host = host.ok_or(StatusCode::NOT_FOUND)?;
    let visible = format!("{address}:{port}");
    let named = match req.uri().authority() {
        Some(authority) => authority.as_str(),
        None => req.headers().get(HOST).and_then(|h| h.to_str().ok()).unwrap_or_default().trim(),
    };
    // Both, when both are there: `handle` compares them only after this.
    let same = |name: &str| name == visible;
    if !same(named) || !req.headers().get(HOST).is_none_or(|h| h.to_str().is_ok_and(|h| same(h.trim()))) {
        return Err(StatusCode::MISDIRECTED_REQUEST);
    }
    if req.uri().authority().is_some() {
        let mut parts = req.uri().clone().into_parts();
        parts.authority = Some(host.parse().map_err(|_| StatusCode::NOT_FOUND)?);
        *req.uri_mut() = Uri::from_parts(parts).map_err(|_| StatusCode::BAD_REQUEST)?;
    }
    req.headers_mut().insert(HOST, HeaderValue::from_str(host).map_err(|_| StatusCode::NOT_FOUND)?);
    req.extensions_mut().insert(Visible(visible.into()));
    Ok(())
}

/// Whether `host`, without its port, is the server's own `address`.
pub fn is_address(host: &str, address: Option<IpAddr>) -> bool {
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    address.is_some_and(|a| host.parse() == Ok(a))
}

/// Whether a cookie's name is one of the dashboard's (forkrail-web, src/server/auth.ts).
fn dashboards(name: &str) -> bool {
    let name = name.trim();
    let bare = name.strip_prefix("__Host-").or_else(|| name.strip_prefix("__Secure-")).unwrap_or(name);
    bare.starts_with("forkrail_") || bare.starts_with("forkrail-")
}

/// The cookies the router itself sets for one host. A browser would send them to every port of the
/// address, and keep only the last app's: there `NAME` is `NAME_5001`.
const OWN: [&str; 5] =
    [crate::protection::TOKEN_COOKIE, crate::protection::BYPASS_COOKIE, crate::protection::NONCE_COOKIE, crate::challenge::COOKIE_NAME, crate::overflow::COOKIE];

/// On an answer whose cookies are the router's own, not an app's.
#[derive(Clone)]
pub struct Own;

/// The router's own cookies for `port`, under the names the rest of it knows them by. Other ports'
/// are nothing to this one's app, and one without a port was never set here.
pub fn take_own(headers: &mut HeaderMap, port: u16) {
    let sent: Vec<HeaderValue> = headers.get_all(COOKIE).iter().cloned().collect();
    if !sent.iter().any(|v| v.as_bytes().windows(8).any(|w| w == b"forkrail")) {
        return;
    }
    headers.remove(COOKIE);
    let port = port.to_string();
    for value in sent {
        let mut kept: Vec<Vec<u8>> = Vec::new();
        for cookie in value.as_bytes().split(|&b| b == b';').map(<[u8]>::trim_ascii).filter(|c| !c.is_empty()) {
            let name = name_of(cookie);
            match OWN.iter().find_map(|own| Some((own, name.strip_prefix(own)?))) {
                None => kept.push(cookie.to_vec()),
                Some((own, of)) if of.strip_prefix('_') == Some(&*port) => kept.push([own.as_bytes(), &cookie[name.len()..]].concat()),
                Some(_) => {}
            }
        }
        if !kept.is_empty()
            && let Ok(value) = HeaderValue::from_bytes(&kept.join(&b"; "[..]))
        {
            headers.append(COOKIE, value);
        }
    }
}

/// The router's own cookies on their way out, with the port in their name.
pub fn name_own(headers: &mut HeaderMap, port: u16) {
    let set: Vec<HeaderValue> = headers.get_all(SET_COOKIE).iter().cloned().collect();
    headers.remove(SET_COOKIE);
    for value in set {
        let name = name_of(value.as_bytes()).into_owned();
        let named = match OWN.contains(&&*name) {
            true => HeaderValue::from_bytes(&[name.as_bytes(), format!("_{port}").as_bytes(), &value.as_bytes()[name.len()..]].concat()).unwrap_or(value),
            false => value,
        };
        headers.append(SET_COOKIE, named);
    }
}

/// Take the dashboard's cookies out of a request to another project.
pub fn strip_dashboards(headers: &mut HeaderMap) {
    let sent: Vec<HeaderValue> = headers.get_all(COOKIE).iter().cloned().collect();
    if !sent.iter().any(|v| v.as_bytes().windows(8).any(|w| w == b"forkrail")) {
        return;
    }
    headers.remove(COOKIE);
    for value in sent {
        let kept: Vec<&[u8]> = value.as_bytes().split(|&b| b == b';').map(<[u8]>::trim_ascii).filter(|c| !c.is_empty() && !dashboards(&name_of(c))).collect();
        if !kept.is_empty()
            && let Ok(value) = HeaderValue::from_bytes(&kept.join(&b"; "[..]))
        {
            headers.append(COOKIE, value);
        }
    }
}

/// Take the cookies in the router's own names, or the dashboard's, out of an answer from another
/// address: there may be a forkrail there too.
pub fn refuse_own(headers: &mut HeaderMap) {
    let set: Vec<HeaderValue> = headers.get_all(SET_COOKIE).iter().cloned().collect();
    headers.remove(SET_COOKIE);
    for value in set.into_iter().filter(|v| !OWN.contains(&&*name_of(v.as_bytes()))) {
        headers.append(SET_COOKIE, value);
    }
    refuse_dashboards(headers);
}

/// Take the cookies another project tried to set in the dashboard's name out of its answer.
pub fn refuse_dashboards(headers: &mut HeaderMap) {
    let set: Vec<HeaderValue> = headers.get_all(SET_COOKIE).iter().cloned().collect();
    if !set.iter().any(|v| dashboards(&name_of(v.as_bytes()))) {
        return;
    }
    headers.remove(SET_COOKIE);
    for value in set.into_iter().filter(|v| !dashboards(&name_of(v.as_bytes()))) {
        headers.append(SET_COOKIE, value);
    }
}

fn name_of(cookie: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(cookie.split(|&b| b == b'=').next().unwrap_or_default())
}

/// Which of the server's ports a box asked for on a connection that came to `OWN_PORT`: the kernel
/// knows, which sent it there. `None` for any other connection.
pub fn asked_for(tcp: &TcpStream) -> Option<u16> {
    let asked = socket2::SockRef::from(tcp).original_dst_v4().ok()?.as_socket()?;
    (Some(asked) != tcp.local_addr().ok()).then(|| asked.port())
}

/// The apps' own calls to the server's addresses that have no answer yet.
static CALLS: AtomicUsize = AtomicUsize::new(0);

pub fn calls() -> usize {
    CALLS.load(Ordering::Relaxed)
}

/// One of them, until it's dropped.
pub struct Call(());

impl Call {
    pub fn new() -> Self {
        CALLS.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        CALLS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The ports in use, each open while the table has it, until the router stops. `apart`: whether boxes'
/// connections to them have a listener of their own (`OWN_PORT`).
pub async fn keep(proxy: Arc<Proxy>, tls: TlsAcceptor, helper: Option<PathBuf>, apart: bool, mut stop: watch::Receiver<bool>) {
    let mut wanted = proxy.registry.ports();
    // Each port's own `stop`, and its task.
    let mut open: BTreeMap<u16, (watch::Sender<bool>, JoinHandle<()>)> = BTreeMap::new();
    let mut told: Option<Vec<u16>> = None;
    let mut tidied = false;
    loop {
        let ports = wanted.borrow_and_update().clone();
        let gone: Vec<u16> = open.keys().filter(|p| !ports.contains_key(p)).copied().collect();
        for port in gone {
            if let Some((end, _)) = open.remove(&port) {
                end.send_replace(true);
            }
            kept::forget(SocketAddr::from(([0, 0, 0, 0], port)));
        }
        let mut failed = false;
        for (port, host) in ports.iter() {
            if open.contains_key(port) {
                continue;
            }
            match crate::shared_listener(&SocketAddr::from(([0, 0, 0, 0], *port)).to_string()) {
                Ok(listener) => {
                    info!(port, %host, "port open");
                    let (end, ended) = watch::channel(false);
                    let task = tokio::spawn(crate::serve(listener, crate::Listener::Port(*port), proxy.clone(), Some(tls.clone()), ended));
                    open.insert(*port, (end, task));
                }
                Err(e) => {
                    failed = true;
                    warn!(port, %host, error = %e, "a port couldn't be opened; tried again in a minute");
                }
            }
        }
        // What the router before this one had open for others: a visitor there is refused now, not
        // left waiting. (An empty table is one that hasn't been read.)
        if !ports.is_empty() && !std::mem::replace(&mut tidied, true) {
            kept::forget_rest(forkrail_common::ports::is_a_hosts);
        }
        // Boxes may reach them too: an app calls itself by its public address.
        let now: Vec<u16> = open.keys().copied().collect();
        if let Some(helper) = &helper
            && told.as_ref() != Some(&now)
        {
            match ask(helper, &Job::Ports { ports: now.clone(), apart }).await {
                Ok(_) => told = Some(now),
                Err(e) => {
                    failed = true;
                    warn!(error = %e, "apps can't reach each other's ports yet; tried again in a minute");
                }
            }
        }
        tokio::select! {
            changed = wanted.changed() => if changed.is_err() { break },
            _ = tokio::time::sleep(std::time::Duration::from_secs(60)), if failed => {}
            _ = stop.wait_for(|stop| *stop) => break,
        }
    }
    for (end, _) in open.values() {
        end.send_replace(true);
    }
    for (_, (_, task)) in open {
        let _ = task.await;
    }
}

/// `FORKRAIL_ADDRESS`: the server's public address, for its certificate and its apps' ports.
pub fn address_from_env() -> Result<Option<IpAddr>, crate::BoxError> {
    match std::env::var("FORKRAIL_ADDRESS").ok().filter(|a| !a.is_empty()) {
        Some(a) => Ok(Some(normalize_host(&a).parse().map_err(|_| format!("FORKRAIL_ADDRESS isn't an address: {a:?}"))?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7));

    fn asked(uri: &str, host: Option<&str>) -> Request<()> {
        let mut req = Request::get(uri);
        if let Some(host) = host {
            req = req.header(HOST, host);
        }
        req.body(()).unwrap()
    }

    #[test]
    fn a_port_is_its_hosts() {
        for mut req in [asked("/a?b=1", Some("203.0.113.7:5001")), asked("https://203.0.113.7:5001/a?b=1", None), asked("https://203.0.113.7:5001/a?b=1", Some("203.0.113.7:5001"))] {
            enter(&mut req, ADDRESS, 5001, Some("shop.forkrail.internal")).unwrap();
            assert_eq!(req.headers()[HOST], "shop.forkrail.internal");
            assert!(req.uri().host().is_none_or(|h| h == "shop.forkrail.internal"));
            assert_eq!(req.uri().path_and_query().unwrap(), "/a?b=1");
            assert_eq!(&*req.extensions().get::<Visible>().unwrap().0, "203.0.113.7:5001");
        }
    }

    #[test]
    fn only_by_its_own_address() {
        for host in [None, Some("evil.example:5001"), Some("203.0.113.7"), Some("203.0.113.7:5002"), Some("shop.forkrail.internal"), Some("203.0.113.8:5001")] {
            assert_eq!(enter(&mut asked("/", host), ADDRESS, 5001, Some("shop.forkrail.internal")), Err(StatusCode::MISDIRECTED_REQUEST), "{host:?}");
        }
        assert!(enter(&mut asked("https://203.0.113.7:5001/", Some("evil.example")), ADDRESS, 5001, Some("shop.forkrail.internal")).is_err());
        assert_eq!(enter(&mut asked("/", Some("203.0.113.7:5001")), ADDRESS, 5001, None), Err(StatusCode::NOT_FOUND));
    }

    #[test]
    fn the_dashboards_cookies_stay_its_own() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, "a=1; __Host-forkrail_sid=secret; b=forkrail".parse().unwrap());
        headers.append(COOKIE, "forkrail_oauth=x".parse().unwrap());
        headers.append(COOKIE, "forkrail-view=demo;c=3".parse().unwrap());
        strip_dashboards(&mut headers);
        assert_eq!(headers.get_all(COOKIE).iter().collect::<Vec<_>>(), ["a=1; b=forkrail", "c=3"]);
        let mut headers = HeaderMap::new();
        for cookie in ["__Host-forkrail_sid=mine; Secure; Path=/", "session=1; HttpOnly", " forkrail_sid=x"] {
            headers.append(SET_COOKIE, cookie.trim_start().parse().unwrap());
        }
        refuse_dashboards(&mut headers);
        assert_eq!(headers.get_all(SET_COOKIE).iter().collect::<Vec<_>>(), ["session=1; HttpOnly"]);
    }

    #[test]
    fn the_routers_own_cookies_are_one_ports() {
        let mut headers = HeaderMap::new();
        for cookie in ["__Host-forkrail_nonce=n; Path=/; Secure", "_forkrail_challenge=a.b; Path=/", "theme=dark"] {
            headers.append(SET_COOKIE, cookie.parse().unwrap());
        }
        name_own(&mut headers, 5001);
        assert_eq!(headers.get_all(SET_COOKIE).iter().collect::<Vec<_>>(), ["__Host-forkrail_nonce_5001=n; Path=/; Secure", "_forkrail_challenge_5001=a.b; Path=/", "theme=dark"]);

        let mut headers = HeaderMap::new();
        headers.append(COOKIE, "a=1; __Host-forkrail_nonce_5001=mine; __Host-forkrail_nonce=an-apps; __Host-forkrail_jwt_5002=another's".parse().unwrap());
        headers.append(COOKIE, "__Host-forkrail_jwt_5001=x.y.z".parse().unwrap());
        headers.append(COOKIE, "__Host-forkrail_bypass=an-apps".parse().unwrap());
        take_own(&mut headers, 5001);
        assert_eq!(headers.get_all(COOKIE).iter().collect::<Vec<_>>(), ["a=1; __Host-forkrail_nonce=mine", "__Host-forkrail_jwt=x.y.z"]);
    }
}
