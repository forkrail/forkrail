//! Files: an install's file stores, which apps use through `@vercel/blob` unchanged, as Vercel
//! Blob's stores. What control, the CLI and the routers agree on.
//!
//! **Where.** Every store is served by the routers at the install's storage host
//! ([`storage_host`], `storage.<base domain>`, which the base domain's wildcard certificate and
//! DNS record already cover): a store's files at `/<id>/<pathname>` and the Blob API at
//! [`API_PATH`]. Its files are in the install's bucket, in its home region, under
//! `files/<id>/` ([`object_key`]). A store is `public` (anyone with a URL reads a file) or
//! `private` (only with one of its tokens, or a presigned URL), as Vercel's.
//!
//! **Tokens** are made, never kept: a read-write token is
//! `vercel_blob_rw_<id>_<token id><first 32 hex digits of HMAC-SHA256(key, "rw:<id>:<token id>")>`
//! ([`rw_token`]), the key ([`TOKEN_KEY_PARAM`]) held by control and the routers alone. A token
//! works while its id is in the store's entry ([`StoreRef::tokens`]); [`CONTROL_TOKEN`] is
//! control's own and always works. Client tokens and presigned URLs are signed as `@vercel/blob`
//! signs them.
//!
//! **Spend.** The routers count each store's S3 requests and the bytes they carry as the spend of
//! [`spend_name`] (`files:<id>`), toward the install's budget, as they count a project's; what the
//! files take in S3 is in the bucket's own size, which the guard counts with forkrail's own
//! storage. A store is paused when the install's budget is reached, or when a person paused it
//! ([`StoreRef::paused`]).

use serde::{Deserialize, Serialize};

/// The label of the storage host under the install's base domain: `storage.<base>`.
pub const STORAGE_LABEL: &str = "storage";
/// The API's path on the storage host: `VERCEL_BLOB_API_URL` is `https://<storage host>/_api`.
pub const API_PATH: &str = "/_api";
/// Where files are kept in the install's bucket: `files/<id>/<pathname>`.
pub const OBJECT_PREFIX: &str = "files/";
/// The key tokens are made with (64 hex digits), an SSM SecureString in the home region.
pub const TOKEN_KEY_PARAM: &str = "/forkrail/files/token-key";
/// Control's own token id: always works, never shown.
pub const CONTROL_TOKEN: &str = "control0";
/// Stores an install may have: as Vercel's, as many as it needs (a store costs nothing until it
/// holds files), within a bound.
pub const MAX_STORES: usize = 1_000;
/// What spend is counted under for a store: never a project's name (`:` is in none).
pub const SPEND_PREFIX: &str = "files:";
/// Vercel's env var for a connected store's token (with its default prefix, `BLOB`).
pub const DEFAULT_ENV_PREFIX: &str = "BLOB";
/// The env vars a connected project gets besides its token: where @vercel/blob finds the API
/// (the second for client uploads, which read it in the browser).
pub const API_URL_ENV: [&str; 2] = ["VERCEL_BLOB_API_URL", "NEXT_PUBLIC_VERCEL_BLOB_API_URL"];
/// The env var with the public key `handleUploadPresigned` checks a store's presigned uploads'
/// callbacks with ([`webhook_public_key`]), beside the store's token: `BLOB_WEBHOOK_PUBLIC_KEY`,
/// which the SDK reads, for the default prefix; another prefix's the app passes as
/// `webhookPublicKey`, as it passes that store's token.
pub fn webhook_env(prefix: &str) -> String {
    format!("{prefix}_WEBHOOK_PUBLIC_KEY")
}
/// The Blob API's version, as @vercel/blob 3 sends it.
pub const API_VERSION: &str = "13";

/// A store's id: a lowercase letter, then 3 to 39 lowercase letters and digits (no `_`, which
/// @vercel/blob splits tokens on; never `_api`, which starts with one).
pub fn valid_id(id: &str) -> bool {
    (4..=40).contains(&id.len()) && id.as_bytes()[0].is_ascii_lowercase() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// A token's id: 8 lowercase letters and digits.
pub fn valid_token_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// A store's name, as an Edge Config's: 1 to 64 lowercase letters, digits, `_` and `-`.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// An env var prefix for a connected store's token (`<PREFIX>_READ_WRITE_TOKEN`).
pub fn valid_env_prefix(prefix: &str) -> bool {
    (1..=64).contains(&prefix.len()) && prefix.as_bytes()[0].is_ascii_uppercase() && prefix.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

pub fn spend_name(id: &str) -> String {
    format!("{SPEND_PREFIX}{id}")
}

/// The store a spend name is of.
pub fn store_of_spend(name: &str) -> Option<&str> {
    name.strip_prefix(SPEND_PREFIX).filter(|id| valid_id(id))
}

/// The install's storage host for its base domain.
pub fn storage_host(base: &str) -> String {
    format!("{STORAGE_LABEL}.{}", base.trim_end_matches('.').to_ascii_lowercase())
}

pub fn api_url(host: &str) -> String {
    format!("https://{host}{API_PATH}")
}

/// Where a store's files are, as URLs: `https://<host>/<id>`.
pub fn store_url(host: &str, id: &str) -> String {
    format!("https://{host}/{id}")
}

/// A file's key in the bucket.
pub fn object_key(id: &str, pathname: &str) -> String {
    format!("{OBJECT_PREFIX}{id}/{pathname}")
}

/// A store's entry in the routing table: who may read its files, its tokens' ids, whether a
/// person paused it and, on an install several teams share, whose it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRef {
    /// The team whose store it is, on an install several teams share; none on one team's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<u64>,
    #[serde(default)]
    pub access: Access,
    /// The ids of the read-write tokens that work ([`rw_token`]); [`CONTROL_TOKEN`] always does.
    #[serde(default)]
    pub tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    #[default]
    Public,
    Private,
}

impl Access {
    pub fn name(self) -> &'static str {
        match self {
            Access::Public => "public",
            Access::Private => "private",
        }
    }
}

/// HMAC-SHA256 (RFC 2104), with SHA-256 from `sha2`.
#[cfg(feature = "domains")]
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The key's bytes from its hex (64 hex digits, as [`TOKEN_KEY_PARAM`] keeps it).
pub fn key_from_hex(hex: &str) -> Option<Vec<u8>> {
    let hex = hex.trim();
    (hex.len() >= 32 && hex.len().is_multiple_of(2) && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex digits")).collect())
}

/// Store `id`'s read-write token with id `token`.
#[cfg(feature = "domains")]
pub fn rw_token(key: &[u8], id: &str, token: &str) -> String {
    let mac = crate::hex(&hmac_sha256(key, format!("rw:{id}:{token}").as_bytes()));
    format!("vercel_blob_rw_{id}_{token}{}", &mac[..32])
}

/// `BLOB_WEBHOOK_PUBLIC_KEY`: the Ed25519 public key the routers sign store `id`'s presigned
/// uploads' callbacks with, its private key's seed HMAC-SHA256(key, "webhook:ed25519:<id>")
/// ([`webhook_seed`]), as PEM on one line, which @vercel/blob reads. Each store's own: a token of
/// one store can't make a callback another store's projects take.
#[cfg(feature = "domains")]
pub fn webhook_public_key(key: &[u8], id: &str) -> String {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let pair = Ed25519KeyPair::from_seed_unchecked(&webhook_seed(key, id)).expect("any 32 bytes are a seed");
    let mut spki = vec![0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    spki.extend_from_slice(pair.public_key().as_ref());
    format!("-----BEGIN PUBLIC KEY-----{}-----END PUBLIC KEY-----", base64(&spki))
}

/// The seed of the key store `id`'s presigned uploads' callbacks are signed with.
#[cfg(feature = "domains")]
pub fn webhook_seed(key: &[u8], id: &str) -> [u8; 32] {
    hmac_sha256(key, format!("webhook:ed25519:{id}").as_bytes())
}

/// A client token (`vercel_blob_client_...`) for `payload` (its JSON: `pathname`, `validUntil` in ms
/// and the constraints `generateClientTokenFromReadWriteToken` takes), signed with `rw`.
#[cfg(feature = "domains")]
pub fn client_token(rw: &str, id: &str, payload: &serde_json::Value) -> String {
    let encoded = base64(payload.to_string().as_bytes());
    let signature = crate::hex(&hmac_sha256(rw.as_bytes(), encoded.as_bytes()));
    format!("vercel_blob_client_{id}_{}", base64(format!("{signature}.{encoded}").as_bytes()))
}

/// Standard base64, with padding.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_names_and_prefixes() {
        assert!(valid_id("abcd") && valid_id("a1b2c3d4e5f6g7h8"));
        for bad in ["", "abc", "1abc", "Abcd", "ab_cd", "ab-cd", "_api", &"a".repeat(41)] {
            assert!(!valid_id(bad), "{bad}");
        }
        assert!(valid_token_id("tok00001") && !valid_token_id("tok0001") && !valid_token_id("TOK00001"));
        assert!(valid_env_prefix("BLOB") && valid_env_prefix("AVATARS_2") && !valid_env_prefix("blob") && !valid_env_prefix("_X"));
        assert_eq!(store_of_spend("files:abcd1234"), Some("abcd1234"));
        assert_eq!(store_of_spend("files:AB"), None);
        assert_eq!(store_of_spend("shop"), None);
        assert_eq!(storage_host("Example.com."), "storage.example.com");
        assert_eq!(api_url("storage.example.com"), "https://storage.example.com/_api");
        assert_eq!(object_key("abcd1234", "a/b.txt"), "files/abcd1234/a/b.txt");
    }

    #[test]
    fn base64_is_the_standard_one() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[cfg(feature = "domains")]
    #[test]
    fn hmac_and_tokens_are_vercels() {
        // RFC 4231 test case 2.
        assert_eq!(crate::hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        let key = key_from_hex("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff").unwrap();
        let token = rw_token(&key, "teststore0001", "tok00001");
        assert_eq!(token, "vercel_blob_rw_teststore0001_tok00001800bc90e58ed4dece6d5a36d6ab9d0d6");
        // @vercel/blob takes the store from the 4th `_` part.
        assert_eq!(token.split('_').nth(3), Some("teststore0001"));
        assert!(webhook_public_key(&key, "teststore0001").starts_with("-----BEGIN PUBLIC KEY-----MCowBQYDK2VwAyEA"));
        assert_ne!(webhook_public_key(&key, "teststore0001"), webhook_public_key(&key, "teststore0002"), "each store its own");
        assert_eq!(webhook_env("BLOB"), "BLOB_WEBHOOK_PUBLIC_KEY");
        let client = client_token(&token, "teststore0001", &serde_json::json!({"pathname": "a.txt", "validUntil": 1}));
        assert_eq!(
            client,
            "vercel_blob_client_teststore0001_NzhkZmFkOWZiNzY4M2UyNTRkODg2OWJhNTQ3ZWZmYjE5Nzc1YjJmYTQ5NmJlMzRiZGMzMGM0ZDNhNTYwNzhjNS5leUp3WVhSb2JtRnRaU0k2SW1FdWRIaDBJaXdpZG1Gc2FXUlZiblJwYkNJNk1YMD0="
        );
    }

    #[test]
    fn entries_read_with_or_without_a_team() {
        let entry = StoreRef { team: None, access: Access::Private, tokens: vec!["tok00001".into()], paused: false };
        assert_eq!(serde_json::to_string(&entry).unwrap(), r#"{"access":"private","tokens":["tok00001"]}"#);
        let shared: StoreRef = serde_json::from_str(r#"{"team":7,"paused":true}"#).unwrap();
        assert_eq!((shared.team, shared.access, shared.tokens.len(), shared.paused), (Some(7), Access::Public, 0, true));
    }
}
