//! AWS's request signature, version 4, checked: that a request comes from a part of forkrail that
//! holds a key, is as it was sent, and is recent. In its headers, or in its address for the ones a
//! browser or the CLI is handed (a presigned URL).

use hyper::http::request::Parts;
use ring::{digest, hmac};

use crate::access::{Access, Part};
use crate::time;

/// How far a request's time may be from now, as at AWS.
const LEEWAY_SECS: i64 = 15 * 60;
/// The longest a presigned URL can hold.
const LONGEST_SECS: i64 = 7 * 86_400;

/// A request whose signature is right.
#[derive(Debug, PartialEq, Eq)]
pub struct Signed {
    pub part: Part,
    /// The service it's meant for, as the signature names it: `s3`, `dynamodb`.
    pub service: String,
    pub region: String,
    /// What the signature says of the body: its SHA-256, or that it isn't told.
    pub body: Body,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Body {
    /// Its SHA-256, in hex, still to be compared.
    Hash(String),
    /// Not signed: only S3 takes that.
    Unsigned,
    /// Sent in AWS's own chunks. Their own signatures and checksum aren't compared: they're for
    /// what happens to a request between two machines, and this one never leaves the server.
    Chunked,
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|b| [DIGITS[usize::from(b >> 4)] as char, DIGITS[usize::from(b & 15)] as char]).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

/// Percent-encoded as AWS wants it: everything but letters, digits and `-._~`.
pub fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || keep_slash && b == b'/' {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&hex(&[b]).to_uppercase());
        }
    }
    out
}

/// Undo percent-encoding. None when what's there isn't text.
pub fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let digits = text.get(i + 1..i + 3)?;
            if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(digits, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A query's names and values, decoded, as they came.
pub fn query(raw: Option<&str>) -> Option<Vec<(String, String)>> {
    raw.unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((decode(name)?, decode(&value.replace('+', "%20"))?))
        })
        .collect()
}

struct Claims<'a> {
    key: &'a str,
    /// `20261227/eu/s3/aws4_request`
    scope: &'a str,
    time: &'a str,
    headers: &'a str,
    signature: &'a str,
    presigned: bool,
}

/// The service a request with a signature in its headers says it's for, before that is checked.
pub fn service(headers: &hyper::HeaderMap) -> Option<&str> {
    let credential = headers.get("authorization")?.to_str().ok()?.split_once("Credential=")?.1;
    credential.split(',').next()?.split('/').nth(3)
}

/// Check a request's signature against the keys, at `now` (Unix seconds). `body` is its body's
/// SHA-256 when no header says it. The error is AWS's code for it.
pub fn check(access: &Access, parts: &Parts, query: &[(String, String)], body: Option<&str>, now: i64) -> Result<Signed, &'static str> {
    let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
    let asked = |name: &str| query.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let credential;
    let claims = if let Some(text) = header("authorization") {
        let fields = text.strip_prefix("AWS4-HMAC-SHA256 ").ok_or("IncompleteSignature")?;
        let field = |name: &str| fields.split(',').find_map(|f| f.trim().strip_prefix(name)?.strip_prefix('=')).ok_or("IncompleteSignature");
        credential = field("Credential")?;
        let (key, scope) = credential.split_once('/').ok_or("IncompleteSignature")?;
        Claims { key, scope, time: header("x-amz-date").ok_or("IncompleteSignature")?, headers: field("SignedHeaders")?, signature: field("Signature")?, presigned: false }
    } else {
        if asked("X-Amz-Algorithm") != Some("AWS4-HMAC-SHA256") {
            return Err("MissingAuthenticationToken");
        }
        let field = |name: &str| asked(name).ok_or("IncompleteSignature");
        credential = field("X-Amz-Credential")?;
        let (key, scope) = credential.split_once('/').ok_or("IncompleteSignature")?;
        Claims { key, scope, time: field("X-Amz-Date")?, headers: field("X-Amz-SignedHeaders")?, signature: field("X-Amz-Signature")?, presigned: true }
    };
    let (secret, part) = access.key(claims.key).ok_or("InvalidClientTokenId")?;
    let mut scope = claims.scope.split('/');
    let (Some(day), Some(region), Some(service), Some("aws4_request"), None) = (scope.next(), scope.next(), scope.next(), scope.next(), scope.next()) else {
        return Err("IncompleteSignature");
    };
    let signed_at = time::from_basic(claims.time).filter(|_| claims.time.starts_with(day)).ok_or("IncompleteSignature")?;
    if claims.presigned {
        let lasts = asked("X-Amz-Expires").and_then(|v| v.parse::<i64>().ok()).filter(|s| (1..=LONGEST_SECS).contains(s)).ok_or("IncompleteSignature")?;
        if service != "s3" || now > signed_at + lasts || now < signed_at - LEEWAY_SECS {
            return Err("AccessDenied");
        }
    } else if (now - signed_at).abs() > LEEWAY_SECS {
        return Err("RequestTimeTooSkewed");
    }
    let names: Vec<&str> = claims.headers.split(';').collect();
    // What decides where a request goes and what it may be must be in what was signed: whoever is
    // handed a presigned PUT could else have it copy another object there (`x-amz-copy-source`).
    let unsigned = |h: &str| h.starts_with("x-amz-") && !names.contains(&h) && !(claims.presigned && h == "x-amz-content-sha256");
    if !names.contains(&"host") || parts.headers.keys().any(|h| unsigned(h.as_str())) {
        return Err("SignatureDoesNotMatch");
    }
    let mut canonical = format!("{}\n{}\n{}\n", parts.method, path(parts.uri.path(), service), canonical_query(query));
    for name in &names {
        let values: Vec<String> = if *name == "host" && parts.headers.get("host").is_none() {
            parts.uri.authority().map(|a| a.to_string()).into_iter().collect()
        } else {
            parts.headers.get_all(*name).iter().map(|v| String::from_utf8_lossy(v.as_bytes()).split_ascii_whitespace().collect::<Vec<_>>().join(" ")).collect()
        };
        canonical.push_str(&format!("{name}:{}\n", values.join(",")));
    }
    let told = match header("x-amz-content-sha256").or(body) {
        Some(hash) => hash,
        None if claims.presigned => "UNSIGNED-PAYLOAD",
        None => return Err("IncompleteSignature"),
    };
    canonical.push_str(&format!("\n{}\n{told}", claims.headers));
    let to_sign = format!("AWS4-HMAC-SHA256\n{}\n{}\n{}", claims.time, claims.scope, sha256(canonical.as_bytes()));
    let mut key = format!("AWS4{secret}").into_bytes();
    for step in [day, region, service, "aws4_request"] {
        key = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), step.as_bytes()).as_ref().to_vec();
    }
    let signature = unhex(claims.signature).ok_or("SignatureDoesNotMatch")?;
    // Compares in the same time wherever they differ.
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, &key), to_sign.as_bytes(), &signature).map_err(|_| "SignatureDoesNotMatch")?;
    let body = match told {
        "UNSIGNED-PAYLOAD" if service == "s3" => Body::Unsigned,
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER" | "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER" | "STREAMING-AWS4-HMAC-SHA256-PAYLOAD" if service == "s3" => Body::Chunked,
        hash if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => Body::Hash(hash.to_ascii_lowercase()),
        _ => return Err("SignatureDoesNotMatch"),
    };
    Ok(Signed { part: *part, service: service.to_owned(), region: region.to_owned(), body })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

/// S3 signs the path as it's sent; every other service signs it encoded once more.
fn path(raw: &str, service: &str) -> String {
    if service == "s3" { raw.to_owned() } else { encode(raw, true) }
}

fn canonical_query(query: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = query.iter().filter(|(n, _)| n != "X-Amz-Signature").map(|(n, v)| (encode(n, false), encode(v, false))).collect();
    pairs.sort();
    pairs.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Request;

    fn access() -> Access {
        Access::new([(Part::Router, "AKIDEXAMPLE".to_owned(), "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned())])
    }

    /// AWS's own test request `get-vanilla-query-order-key-case`, with the body's hash as a header.
    fn asked(uri: &str) -> Parts {
        let (parts, ()) = Request::get(uri).header("host", "example.amazonaws.com").header("x-amz-date", "20150830T123600Z").body(()).unwrap().into_parts();
        parts
    }

    #[test]
    fn a_request_without_a_key_or_with_another_is_refused() {
        let now = time::from_basic("20150830T123600Z").unwrap();
        assert_eq!(check(&access(), &asked("/"), &[], None, now), Err("MissingAuthenticationToken"));
        let mut parts = asked("/");
        parts.headers.insert("authorization", "AWS4-HMAC-SHA256 Credential=OTHER/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=00".parse().unwrap());
        assert_eq!(check(&access(), &parts, &[], None, now), Err("InvalidClientTokenId"));
        parts.headers.insert("authorization", "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=00".parse().unwrap());
        parts.headers.insert("x-amz-content-sha256", sha256(b"").parse().unwrap());
        // A header that says something about the request, but isn't in what was signed.
        assert_eq!(check(&access(), &parts, &[], None, now), Err("SignatureDoesNotMatch"));
        assert_eq!(check(&access(), &parts, &[], None, now + 3600), Err("RequestTimeTooSkewed"));
    }

    #[test]
    fn percent_encoding_goes_there_and_back() {
        let text = "a b/ü+&=%~";
        assert_eq!(encode(text, false), "a%20b%2F%C3%BC%2B%26%3D%25~");
        assert_eq!(decode(&encode(text, false)).as_deref(), Some(text));
        assert_eq!(decode("%zz"), None);
        assert_eq!(decode("%+1"), None);
        assert_eq!(decode("%ff"), None);
        assert_eq!(query(Some("list-type=2&prefix=a%2Fb&uploads")).unwrap(), [("list-type", "2"), ("prefix", "a/b"), ("uploads", "")].map(|(a, b)| (a.to_owned(), b.to_owned())));
    }
}
