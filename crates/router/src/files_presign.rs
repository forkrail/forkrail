//! Files' presigned URLs, as `@vercel/blob` 3 makes them: `issueSignedToken` on the app's server
//! (an API call with a read-write token), then `presignUrl` (no call: the SDK signs locally) for a
//! URL that works without a token, until it expires.
//!
//! - **`POST /_api/signed-token`** `{pathname?, operations?, validUntil?, maximumSizeInBytes?,
//!   allowedContentTypes?}` gives `{delegationToken, clientSigningToken, validUntil}`. The
//!   delegation is `<base64url JSON scope>.<base64url HMAC>`, the scope naming the store, the
//!   pathname (`*` for any), the operations (`get` by default), when it ends (an hour by default,
//!   366 days at most) and the token that issued it (`tid`): delete that token and its delegations
//!   stop working. The HMAC's key is the store's own, made from the token key
//!   (`HMAC(key, "delegation:<store>")`), never kept. `clientSigningToken` is the HMAC of the
//!   delegation; the SDK signs each URL with it.
//! - **A presigned URL** carries `vercel-blob-delegation` and `vercel-blob-signature` and, for an
//!   upload, its constraints (`vercel-blob-*`, [`PRESIGN_KEYS`]). The signature is the HMAC, keyed
//!   with the client signing token, of the sorted lines `operation=`, `pathname=` and each
//!   constraint: the router makes the signing token again from the delegation and checks it. `get`
//!   and `head` go to the file's URL (a private store's file then needs no token; `get` covers
//!   `head`); `put` (and multipart's `/mpu`) and `delete` go to the API, `/_api/?pathname=`.
//! - **Upload callbacks** of presigned uploads are signed with Ed25519, as `handleUploadPresigned`
//!   checks them with `BLOB_WEBHOOK_PUBLIC_KEY` (`forkrail_common::files::webhook_public_key`),
//!   each store's own.
//!
//! `presignUrl` with a pathname builds a vercel-storage.com URL for `get`/`head`: pass the file's
//! URL instead (a `*` delegation), or swap the origin and put the store's id first. Both are
//! checked.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use forkrail_common::files::{self as wire, CONTROL_TOKEN, hmac_sha256};
use serde_json::{Map, Value, json};

use crate::files::{ClientPayload, Query, check_pathname, file_url, rule_allowed, same};

pub const DELEGATION: &str = "vercel-blob-delegation";
pub const SIGNATURE: &str = "vercel-blob-signature";
const VALID_UNTIL: &str = "vercel-blob-valid-until";
const MAXIMUM_SIZE: &str = "vercel-blob-maximum-size-in-bytes";
const ALLOWED_TYPES: &str = "vercel-blob-allowed-content-types";
const RANDOM_SUFFIX: &str = "vercel-blob-add-random-suffix";
const OVERWRITE: &str = "vercel-blob-allow-overwrite";
const MAX_AGE: &str = "vercel-blob-cache-control-max-age";
const IF_MATCH: &str = "vercel-blob-if-match";
const TTL_DAYS: &str = "vercel-blob-ttl-days";
const CALLBACK_URL: &str = "vercel-blob-callback-url";
const CALLBACK_PAYLOAD: &str = "vercel-blob-callback-token-payload";
/// The query keys a URL's signature covers (the SDK's `PRESIGN_CANONICAL_QUERY_KEYS`).
pub const PRESIGN_KEYS: [&str; 10] = [RANDOM_SUFFIX, OVERWRITE, ALLOWED_TYPES, MAX_AGE, CALLBACK_PAYLOAD, CALLBACK_URL, IF_MATCH, MAXIMUM_SIZE, TTL_DAYS, VALID_UNTIL];

pub const OPERATIONS: [&str; 4] = ["get", "head", "put", "delete"];
const HOUR_MS: u64 = 3_600_000;
/// The longest a delegation lasts.
pub const MAX_DELEGATION_MS: u64 = 366 * 24 * HOUR_MS;

/// A request a presigned URL allows: its operation and pathname and, for an upload, what it may
/// write (as a client token's payload).
#[derive(Debug, Clone, PartialEq)]
pub struct Presigned {
    pub store: String,
    pub op: &'static str,
    pub pathname: String,
    pub payload: ClientPayload,
}

fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn from_b64url(segment: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(segment.trim_end_matches('=')).ok()
}

/// A store's delegation secret: made from the token key, never kept.
fn secret_of(key: &[u8], store: &str) -> [u8; 32] {
    hmac_sha256(key, format!("delegation:{store}").as_bytes())
}

fn signing_token(secret: &[u8], delegation: &str) -> String {
    b64url(&hmac_sha256(secret, format!("client:{delegation}").as_bytes()))
}

/// `POST /signed-token`'s answer, or why not.
pub fn issue(key: &[u8], store: &str, tid: &str, body: &Value, now: u64) -> Result<Value, String> {
    let empty = Map::new();
    let b = body.as_object().unwrap_or(&empty);
    let mut pathname = "*".to_owned();
    match b.get("pathname") {
        None | Some(Value::Null) => {}
        Some(Value::String(p)) if p == "*" => {}
        Some(Value::String(p)) => pathname = check_pathname(p)?,
        Some(_) => return Err("pathname is required".into()),
    }
    let mut operations: Vec<&'static str> = vec!["get"];
    if let Some(ops) = b.get("operations").filter(|v| !v.is_null()) {
        let listed = ops.as_array().filter(|a| !a.is_empty()).map(|a| a.iter().map(|o| o.as_str().and_then(|o| OPERATIONS.iter().find(|k| **k == o).copied())).collect::<Option<Vec<_>>>());
        match listed {
            Some(Some(list)) => {
                operations = Vec::new();
                for op in list {
                    if !operations.contains(&op) {
                        operations.push(op);
                    }
                }
            }
            _ => return Err(format!("operations must be a non-empty list of {}", OPERATIONS.join(", "))),
        }
    }
    let mut valid_until = now + HOUR_MS;
    if let Some(v) = b.get("validUntil").filter(|v| !v.is_null()) {
        let Some(at) = v.as_u64().filter(|at| *at > now) else { return Err("validUntil must be a time in the future, in ms".into()) };
        if at > now + MAX_DELEGATION_MS {
            return Err("validUntil can be at most 366 days away".into());
        }
        valid_until = at;
    }
    let mut scope = json!({"storeId": store, "pathname": pathname, "operations": operations, "validUntil": valid_until, "tid": tid});
    if let Some(v) = b.get("maximumSizeInBytes").filter(|v| !v.is_null()) {
        let Some(n) = v.as_u64().filter(|n| *n >= 1) else { return Err("maximumSizeInBytes must be a positive integer".into()) };
        scope["maximumSizeInBytes"] = json!(n);
    }
    if let Some(v) = b.get("allowedContentTypes").filter(|v| !v.is_null()) {
        let types = v.as_array().map(|a| a.iter().map(|t| t.as_str().filter(|t| !t.is_empty() && t.len() < 256).map(str::to_owned)).collect::<Option<Vec<_>>>());
        match types {
            Some(Some(types)) if types.len() <= 100 => scope["allowedContentTypes"] = json!(types),
            _ => return Err("allowedContentTypes must be a list of content types".into()),
        }
    }
    let secret = secret_of(key, store);
    let segment = b64url(scope.to_string().as_bytes());
    let delegation = format!("{segment}.{}", b64url(&hmac_sha256(&secret, format!("delegation:{segment}").as_bytes())));
    Ok(json!({"delegationToken": delegation, "clientSigningToken": signing_token(&secret, &delegation), "validUntil": valid_until}))
}

/// The store a request's delegation names, unchecked: whose entry to read.
pub fn delegated_store(query: &Query) -> Option<String> {
    let delegation = query.get(DELEGATION)?;
    let (segment, _) = delegation.split_once('.')?;
    let scope: Value = serde_json::from_slice(&from_b64url(segment)?).ok()?;
    let store = scope["storeId"].as_str()?.trim_start_matches("store_").to_owned();
    wire::valid_id(&store).then_some(store)
}

/// The string a URL's signature is of, as the SDK's `canonicalString`.
pub fn canonical(operation: &str, pathname: &str, query: &Query) -> String {
    let mut lines = vec![format!("operation={operation}"), format!("pathname={pathname}")];
    for k in PRESIGN_KEYS {
        if let Some(v) = query.get(k).filter(|v| !v.is_empty()) {
            lines.push(format!("{k}={v}"));
        }
    }
    lines.sort();
    lines.join("\n")
}

/// A presigned request to check.
pub struct Request<'a> {
    pub query: &'a Query,
    /// The store the request is to: its path's, or for the API its delegation's.
    pub store: &'a str,
    /// What it does: `get` or `head` (a file), `put` or `delete` (the API).
    pub op: &'static str,
    /// The file's pathname: the file URL's, or the API's `?pathname=`.
    pub pathname: &'a str,
    /// The storage host, and the request's own URL without its query (for `get`, `head`).
    pub host: &'a str,
    pub url: &'a str,
}

/// Why a presigned request was refused.
#[derive(Debug, PartialEq)]
pub struct Refused {
    pub why: &'static str,
    pub expired: bool,
}

fn refused(why: &'static str) -> Refused {
    Refused { why, expired: false }
}

/// Checks a presigned request against its store's live token ids (`tokens`): the delegation's
/// signature and scope, the URL's signature, and that neither has expired.
pub fn verify(r: &Request, tokens: &[String], key: &[u8], now: u64) -> Result<Presigned, Refused> {
    let q = r.query;
    let delegation = q.get(DELEGATION).unwrap_or_default();
    let signature = q.get(SIGNATURE).unwrap_or_default();
    let Some((segment, mac)) = delegation.split_once('.').filter(|(s, _)| !s.is_empty()) else { return Err(refused("invalid presigned URL")) };
    if signature.is_empty() {
        return Err(refused("invalid presigned URL"));
    }
    let secret = secret_of(key, r.store);
    if !same(mac, &b64url(&hmac_sha256(&secret, format!("delegation:{segment}").as_bytes()))) {
        return Err(refused("invalid presigned URL"));
    }
    let Some(scope) = from_b64url(segment).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return Err(refused("invalid presigned URL")) };
    let tid = scope["tid"].as_str().unwrap_or_default();
    if scope["storeId"].as_str() != Some(r.store) || (tid != CONTROL_TOKEN && !tokens.iter().any(|t| t == tid)) {
        return Err(refused("invalid presigned URL"));
    }
    let mut until = scope["validUntil"].as_u64().unwrap_or(0);
    if let Some(raw) = q.get(VALID_UNTIL) {
        match raw.parse::<u64>() {
            Ok(u) if raw.bytes().all(|b| b.is_ascii_digit()) && u <= until => until = u,
            _ => return Err(refused("invalid presigned URL")),
        }
    }
    if now > until {
        return Err(Refused { why: "presigned URL expired", expired: true });
    }
    let scoped = scope["pathname"].as_str().unwrap_or_default();
    if scoped != "*" && scoped != r.pathname {
        return Err(refused("presigned URL is for another pathname"));
    }
    // `get` covers `head`; a file's URL may be signed with its pathname or its URL.
    let allowed: Vec<&str> = scope["operations"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let ops: &[&'static str] = if r.op == "head" { &["head", "get"] } else { std::slice::from_ref(&r.op) };
    let mut names = vec![r.pathname.to_owned()];
    if matches!(r.op, "get" | "head") {
        for name in [file_url(r.host, r.store, r.pathname), r.url.to_owned()] {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    let signing = signing_token(&secret, delegation);
    let mut op = None;
    'ops: for o in ops.iter().filter(|o| allowed.contains(o)) {
        for name in &names {
            if same(signature, &b64url(&hmac_sha256(signing.as_bytes(), canonical(o, name, q).as_bytes()))) {
                op = Some(*o);
                break 'ops;
            }
        }
    }
    let Some(op) = op else { return Err(refused("invalid presigned URL")) };
    let mut payload = ClientPayload { pathname: r.pathname.to_owned(), valid_until: until, ..ClientPayload::default() };
    if r.op == "put" {
        let scope_types: Vec<String> = scope["allowedContentTypes"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let types: Option<Vec<String>> = q.get(ALLOWED_TYPES).map(|t| t.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect::<Vec<_>>()).filter(|t| !t.is_empty());
        if let Some(types) = &types
            && !scope_types.is_empty()
            && !types.iter().all(|t| rule_allowed(t, &scope_types))
        {
            return Err(refused("invalid presigned URL"));
        }
        let allowed = types.unwrap_or(scope_types);
        if !allowed.is_empty() {
            payload.allowed_content_types = Some(allowed);
        }
        let sizes: Vec<u64> = [q.get(MAXIMUM_SIZE).and_then(|v| v.parse::<u64>().ok()), scope["maximumSizeInBytes"].as_u64()].into_iter().flatten().collect();
        payload.maximum_size = sizes.into_iter().min();
        let flag = |k: &str| q.get(k).map(|v| v == "true");
        payload.add_random_suffix = flag(RANDOM_SUFFIX);
        payload.allow_overwrite = flag(OVERWRITE);
        if let Some(v) = q.get(MAX_AGE) {
            payload.max_age = Some(v.parse::<f64>().unwrap_or(f64::NAN));
        }
        if let Some(v) = q.get(TTL_DAYS) {
            payload.ttl_days = Some(Value::String(v.to_owned()));
        }
        if let Some(url) = q.get(CALLBACK_URL).filter(|u| !u.is_empty()) {
            payload.callback = Some((url.to_owned(), q.get(CALLBACK_PAYLOAD).map(str::to_owned)));
        }
    }
    if let Some(v) = q.get(IF_MATCH) {
        payload.if_match = Some(v.to_owned());
    }
    Ok(Presigned { store: r.store.to_owned(), op, pathname: r.pathname.to_owned(), payload })
}

/// `x-vercel-signature` for a presigned upload's callback to store `store`'s app: the hex Ed25519
/// signature of `body`, with that store's key.
pub fn sign_webhook(key: &[u8], store: &str, body: &[u8]) -> String {
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&wire::webhook_seed(key, store)).expect("any 32 bytes are a seed");
    forkrail_common::hex(pair.sign(body).as_ref())
}

/// Standard base64 (client tokens' parts).
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    STANDARD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    fn query(pairs: &[(&str, &str)]) -> Query {
        Query(pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect())
    }

    /// The SDK's `presignUrl`: the query it adds, signed with the client signing token.
    fn presign(issued: &Value, op: &str, pathname: &str, extra: &[(&str, &str)]) -> Query {
        let mut q = query(extra);
        let signing = issued["clientSigningToken"].as_str().unwrap();
        let signature = b64url(&hmac_sha256(signing.as_bytes(), canonical(op, pathname, &q).as_bytes()));
        q.0.push((DELEGATION.into(), issued["delegationToken"].as_str().unwrap().into()));
        q.0.push((SIGNATURE.into(), signature));
        q
    }

    fn check(q: &Query, op: &'static str, pathname: &str, tokens: &[&str], now: u64) -> Result<Presigned, Refused> {
        let tokens: Vec<String> = tokens.iter().map(|t| (*t).to_owned()).collect();
        let url = format!("https://storage.example.com/store1/{pathname}");
        verify(&Request { query: q, store: "store1", op, pathname, host: "storage.example.com", url: &url }, &tokens, KEY, now)
    }

    #[test]
    fn a_delegation_signs_urls_within_its_scope() {
        let issued = issue(KEY, "store1", "tok00001", &json!({"operations": ["get", "put"]}), 1_000).unwrap();
        assert_eq!(issued["validUntil"], 1_000 + HOUR_MS);
        assert_eq!(delegated_store(&query(&[(DELEGATION, issued["delegationToken"].as_str().unwrap())])).as_deref(), Some("store1"));
        let get = presign(&issued, "get", "a/b.txt", &[]);
        assert_eq!(check(&get, "get", "a/b.txt", &["tok00001"], 2_000).unwrap().op, "get");
        assert_eq!(check(&get, "head", "a/b.txt", &["tok00001"], 2_000).unwrap().op, "get", "get covers head");
        assert_eq!(check(&get, "get", "a/c.txt", &["tok00001"], 2_000).unwrap_err().why, "invalid presigned URL");
        assert_eq!(check(&get, "get", "a/b.txt", &["other001"], 2_000).unwrap_err().why, "invalid presigned URL", "the issuing token was deleted");
        assert!(check(&get, "get", "a/b.txt", &["tok00001"], 1_000 + HOUR_MS + 1).unwrap_err().expired);
        assert!(check(&get, "delete", "a/b.txt", &["tok00001"], 2_000).is_err(), "not one of its operations");
        // Signed with the file's URL.
        let by_url = presign(&issued, "get", "https://storage.example.com/store1/a/b.txt", &[]);
        assert!(check(&by_url, "get", "a/b.txt", &["tok00001"], 2_000).is_ok());
        // A tampered signature.
        let mut bad = get.clone();
        bad.0.last_mut().unwrap().1.insert(0, 'x');
        assert!(check(&bad, "get", "a/b.txt", &["tok00001"], 2_000).is_err());
        // A constraint added after signing.
        let mut more = get.clone();
        more.0.push((MAXIMUM_SIZE.into(), "1".into()));
        assert!(check(&more, "get", "a/b.txt", &["tok00001"], 2_000).is_err());
    }

    #[test]
    fn an_upload_url_carries_its_constraints() {
        let issued = issue(KEY, "store1", "tok00001", &json!({"operations": ["put"], "maximumSizeInBytes": 100, "allowedContentTypes": ["text/*"]}), 1_000).unwrap();
        let q = presign(&issued, "put", "up/a.txt", &[(MAXIMUM_SIZE, "8"), (ALLOWED_TYPES, "text/plain"), (TTL_DAYS, "3"), (VALID_UNTIL, "5000")]);
        let p = check(&q, "put", "up/a.txt", &["tok00001"], 2_000).unwrap();
        assert_eq!((p.payload.maximum_size, p.payload.allowed_content_types.as_deref(), p.payload.valid_until), (Some(8), Some(&["text/plain".to_owned()][..]), 5_000));
        assert!(check(&q, "put", "up/a.txt", &["tok00001"], 5_001).unwrap_err().expired);
        let wider = presign(&issued, "put", "up/a.txt", &[(ALLOWED_TYPES, "image/png")]);
        assert!(check(&wider, "put", "up/a.txt", &["tok00001"], 2_000).is_err(), "a type the delegation doesn't allow");
        let longer = presign(&issued, "put", "up/a.txt", &[(VALID_UNTIL, &(1_000 + HOUR_MS + 1).to_string())]);
        assert!(check(&longer, "put", "up/a.txt", &["tok00001"], 2_000).is_err(), "longer than the delegation");
    }

    #[test]
    fn issues_only_what_makes_sense() {
        for bad in [json!({"operations": []}), json!({"operations": ["list"]}), json!({"validUntil": 10}), json!({"validUntil": 1_000 + MAX_DELEGATION_MS + 1}), json!({"maximumSizeInBytes": 0}), json!({"pathname": "../x"}), json!({"allowedContentTypes": [""]})] {
            assert!(issue(KEY, "store1", "t", &bad, 1_000).is_err(), "{bad}");
        }
        let scoped = issue(KEY, "store1", "t", &json!({"pathname": "/a.txt"}), 1_000).unwrap();
        let segment = scoped["delegationToken"].as_str().unwrap().split('.').next().unwrap();
        let scope: Value = serde_json::from_slice(&from_b64url(segment).unwrap()).unwrap();
        assert_eq!((scope["pathname"].as_str(), scope["operations"].clone()), (Some("a.txt"), json!(["get"])));
    }

    #[test]
    fn webhooks_verify_with_the_public_key() {
        use ring::signature::{ED25519, UnparsedPublicKey};
        let signature = sign_webhook(KEY, "s0123456789abcdef", b"{}");
        let raw_of = |store: &str| {
            let pem = wire::webhook_public_key(KEY, store);
            let der = STANDARD.decode(pem.trim_start_matches("-----BEGIN PUBLIC KEY-----").trim_end_matches("-----END PUBLIC KEY-----")).unwrap();
            der[der.len() - 32..].to_vec()
        };
        let sig: Vec<u8> = (0..signature.len()).step_by(2).map(|i| u8::from_str_radix(&signature[i..i + 2], 16).unwrap()).collect();
        assert!(UnparsedPublicKey::new(&ED25519, raw_of("s0123456789abcdef")).verify(b"{}", &sig).is_ok());
        // Another store's projects don't take it: a token of one store makes no callback for another's.
        assert!(UnparsedPublicKey::new(&ED25519, raw_of("sfedcba9876543210")).verify(b"{}", &sig).is_err());
    }
}
