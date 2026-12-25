//! What an answer may say beyond its own host.
//!
//! Every project's host under the install's base domain (`<project>.<base>`, previews and any
//! other name there) shares one site with the dashboard (`dashboard.<base>`) and every other
//! project, and so does the base domain itself. A cookie an app sets for the whole domain
//! (`Domain=<base>`) would reach all of them, and could stand in for their own. So a `Set-Cookie`
//! answered for such a host leaves without its `Domain` (`own_cookies`): the cookie stays the
//! host's own, and a `Clear-Site-Data` there clears no cookies (a browser clears them for the whole
//! registered domain: the dashboard's sign-in and every other app's). An app on a domain of its
//! own outside the base domain sets what it likes there, as on Vercel, where `*.vercel.app` hosts
//! can't share a cookie either.
//!
//! Every HTTPS answer tells browsers to come back over HTTPS alone (`https_only`), as Vercel's do.

use hyper::header::{HeaderMap, HeaderName, HeaderValue, SET_COOKIE};

/// Whether `host` is one of the hosts under `base` that every project shares.
pub fn shared_host(host: &str, base: Option<&str>) -> bool {
    base.is_some_and(|base| host.len() > base.len() + 1 && host.ends_with(base) && host.as_bytes()[host.len() - base.len() - 1] == b'.')
}

/// Whether an answer for `host` keeps its cookies to it (`own_cookies`): one under the install's
/// base domain `base` (`FORKRAIL_BASE_DOMAIN`), or `base` itself, whose `Domain=<base>` cookies
/// would reach every host under it just the same.
pub fn held(host: &str, base: Option<&str>) -> bool {
    shared_host(host, base) || base.is_some_and(|base| host == base)
}

/// Vercel's `Strict-Transport-Security` for a custom domain: two years, for the host alone, never
/// the names beside or under it (an owner's other subdomains may not be served over HTTPS).
const HTTPS_ONLY: &str = "max-age=63072000";

/// Every HTTPS answer tells browsers to come back over HTTPS alone, as Vercel's do, unless the
/// answer says it itself (the app's own words, `vercel.json`'s headers or a route's, win, as on
/// Vercel, `max-age=0` included). Every host here is HTTPS already (port 80 sends plain HTTP on to
/// HTTPS), so it changes no answer; a browser just never tries plain HTTP first, where a network
/// could answer in the app's name.
pub fn https_only(headers: &mut HeaderMap) {
    let name = HeaderName::from_static("strict-transport-security");
    if !headers.contains_key(&name) {
        headers.insert(name, HeaderValue::from_static(HTTPS_ONLY));
    }
}

/// Each `Set-Cookie` in `headers` without its `Domain` attribute, so it is its host's alone. One
/// that can't be written back without it is dropped. And a `Clear-Site-Data` without `"cookies"`
/// (nor `"*"`, which has it): a browser clears cookies for the whole registered domain, the
/// dashboard's sign-in and every other app's included.
pub fn own_cookies(headers: &mut HeaderMap) {
    own_clearing(headers);
    if !headers.contains_key(SET_COOKIE) {
        return;
    }
    let kept: Vec<HeaderValue> = headers.get_all(SET_COOKIE).iter().filter_map(own_cookie).collect();
    headers.remove(SET_COOKIE);
    for v in kept {
        headers.append(SET_COOKIE, v);
    }
}

/// `Clear-Site-Data` without what clears cookies: `"cookies"` goes, and `"*"` becomes what else it
/// stands for, which is the origin's own. Gone if nothing is left.
fn own_clearing(headers: &mut HeaderMap) {
    let name = HeaderName::from_static("clear-site-data");
    if !headers.contains_key(&name) {
        return;
    }
    let mut kept: Vec<String> = Vec::new();
    for value in headers.get_all(&name) {
        for part in value.as_bytes().split(|&b| b == b',') {
            let token = String::from_utf8_lossy(part).trim().trim_matches('"').trim().to_ascii_lowercase();
            let add: &[&str] = match token.as_str() {
                "cookies" | "" => &[],
                "*" => &["cache", "storage", "executionContexts"],
                "cache" => &["cache"],
                "storage" => &["storage"],
                "executioncontexts" => &["executionContexts"],
                "prefetchcache" => &["prefetchCache"],
                "prerendercache" => &["prerenderCache"],
                _ => &[],
            };
            for a in add {
                if !kept.iter().any(|k| k == a) {
                    kept.push((*a).to_owned());
                }
            }
        }
    }
    headers.remove(&name);
    if !kept.is_empty() {
        let value = kept.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(", ");
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    }
}

/// `cookie` without any `Domain` attribute, read as bytes as a browser reads it (any text, not only
/// ASCII); None if what's left isn't a header value.
fn own_cookie(cookie: &HeaderValue) -> Option<HeaderValue> {
    let mut parts = cookie.as_bytes().split(|&b| b == b';');
    let first = parts.next().unwrap_or_default();
    let rest: Vec<&[u8]> = parts.collect();
    if !rest.iter().any(|a| is_domain(a)) {
        return Some(cookie.clone());
    }
    let mut out = first.to_vec();
    for a in rest.into_iter().filter(|a| !is_domain(a)) {
        out.push(b';');
        out.extend_from_slice(a);
    }
    HeaderValue::from_bytes(&out).ok()
}

/// Whether a cookie attribute is `Domain`, as a browser reads its name (RFC 6265 5.2: trimmed, any
/// case). Any byte but a letter is left out first, so no space or odd byte a browser might trim
/// keeps one in.
fn is_domain(attribute: &[u8]) -> bool {
    let name = attribute.split(|&b| b == b'=').next().unwrap_or_default();
    name.iter().filter(|b| b.is_ascii_alphabetic()).map(u8::to_ascii_lowercase).eq(b"domain".iter().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_hosts_keep_their_cookies() {
        let base = Some("acme.test");
        assert!(shared_host("shop.acme.test", base));
        assert!(shared_host("shop-git-main.acme.test", base));
        assert!(shared_host("a.b.acme.test", base));
        assert!(!shared_host("acme.test", base));
        assert!(!shared_host("shopacme.test", base));
        assert!(!shared_host("shop.example.com", base));
        assert!(!shared_host("shop.acme.test", None));
        // The base domain itself too: its `Domain=acme.test` reaches every host under it.
        for host in ["shop.acme.test", "dashboard.acme.test", "acme.test"] {
            assert!(held(host, base), "{host}");
        }
        // A domain of the app's own, outside the base domain, sets what it likes.
        for host in ["example.com", "www.example.com", "acme.test.example.com", "notacme.test"] {
            assert!(!held(host, base), "{host}");
        }
        assert!(!held("acme.test", None));
    }

    #[test]
    fn a_shared_hosts_cookies_stay_its_own() {
        let mut h = HeaderMap::new();
        for c in ["sid=1; Path=/; Domain=acme.test; HttpOnly", "a=2; domain=.Acme.Test", "b=3; Path=/", "c=4;Domain=shop.acme.test;Secure", "d=5; DOMAIN = x"] {
            h.append(SET_COOKIE, HeaderValue::from_static(c));
        }
        h.insert("x-other", HeaderValue::from_static("Domain=acme.test"));
        own_cookies(&mut h);
        let got: Vec<&str> = h.get_all(SET_COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(got, ["sid=1; Path=/; HttpOnly", "a=2", "b=3; Path=/", "c=4;Secure", "d=5"]);
        assert_eq!(h["x-other"], "Domain=acme.test", "other headers as they were");

        // Bytes past ASCII anywhere in it (a value, the name, round the attribute's name): still read.
        let mut h = HeaderMap::new();
        for c in [&b"sid=caf\xc3\xa9; Domain=acme.test; Path=/"[..], b"x=1; \xa0Domain=acme.test", b"y=\xff; Path=/"] {
            h.append(SET_COOKIE, HeaderValue::from_bytes(c).unwrap());
        }
        own_cookies(&mut h);
        let got: Vec<&[u8]> = h.get_all(SET_COOKIE).iter().map(HeaderValue::as_bytes).collect();
        assert_eq!(got, [&b"sid=caf\xc3\xa9; Path=/"[..], b"x=1", b"y=\xff; Path=/"]);
    }

    #[test]
    fn an_app_clears_no_one_elses_cookies() {
        let cleared = |values: &[&str]| {
            let mut h = HeaderMap::new();
            for v in values {
                h.append("clear-site-data", HeaderValue::from_str(v).unwrap());
            }
            own_cookies(&mut h);
            h.get_all("clear-site-data").iter().map(|v| v.to_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        assert!(cleared(&["\"cookies\""]).is_empty());
        assert!(cleared(&["\"Cookies\" ,"]).is_empty());
        assert_eq!(cleared(&["\"*\""]), ["\"cache\", \"storage\", \"executionContexts\""]);
        assert_eq!(cleared(&["\"cache\", \"cookies\"", "\"storage\""]), ["\"cache\", \"storage\""]);
        assert!(cleared(&["\"something-new\""]).is_empty(), "what it doesn't know, it doesn't pass on");
        let mut h = HeaderMap::new();
        own_cookies(&mut h);
        assert!(h.is_empty());
    }

    #[test]
    fn https_answers_say_https_only_as_vercels_do_unless_the_app_said_it() {
        let mut h = HeaderMap::new();
        https_only(&mut h);
        assert_eq!(h["strict-transport-security"], "max-age=63072000");
        // The app's own word wins, turning it off included.
        for own in ["max-age=300", "max-age=0", "max-age=31536000; includeSubDomains; preload"] {
            let mut h = HeaderMap::new();
            h.insert("strict-transport-security", HeaderValue::from_static(own));
            https_only(&mut h);
            assert_eq!(h.get_all("strict-transport-security").iter().collect::<Vec<_>>(), [own]);
        }
    }
}
