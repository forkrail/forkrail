//! Edge Config: an install's small stores of JSON values (feature flags, kill switches, A/B splits,
//! lists to check against) that its functions read in about no time, as Vercel's Edge Config (now
//! Global Config) is read with `@vercel/edge-config` and `@vercel/global-config`. What the CLI,
//! control, the routers and the runtime agree on.
//!
//! **A store** is one JSON object: at most [`MAX_ITEMS`] keys of [`valid_key`]'s shape, at most
//! [`MAX_BYTES`] as JSON. Each version is written once, under its digest, to every region's bucket
//! ([`items_key`]); the routing table names the version the routers serve
//! (`routes::Routes::edge_configs`) and the stores each project's functions read
//! (`routes::ProjectRouting::edge_configs`, at most [`MAX_PER_PROJECT`]). A change is in force on
//! every router within about a second, as any change to the table is.
//!
//! **Copies.** The bucket's copy is read only when a router meets a version it hasn't got: each
//! router keeps what it read on its disk, and in memory the stores read lately, within a budget
//! (`crates/router/src/edge_config.rs`). A function's own copy is in its environment's `/tmp`.
//!
//! **Reads in a function.** The router names a request's stores and their digests in [`HEADER`]
//! (`<id>=<digest>,...`) when the worker announced the `config` feature. A runtime whose copy is
//! older asks the router for that version before the request reaches the app (it dials the tunnel
//! port as its worker: `FORKRAIL-CONFIG/1`, then one [`Fetch`] line and a [`Reply`] line followed
//! by the items), and writes it where the shim's hook reads it
//! (`globalThis[Symbol.for('privateEdgeConfig')]`, which both SDKs try before the network). So a
//! read in a function is a lookup in memory, and never a request.
//!
//! **Reads from outside** (a build, a laptop, another host): the routers answer the install's
//! Edge Config host as Vercel's `edge-config.vercel.com` answers, at `/<id>/item/<key>`,
//! `/<id>/items` and `/<id>/digest`, for a token the store made ([`hash_token`]). A connection
//! string is `https://<host>/<id>?token=<token>`, which the SDKs take as it is.

use serde::{Deserialize, Serialize};

/// A store's items as JSON, at most: Vercel's limit on every plan (1 MB).
pub const MAX_BYTES: usize = 1 << 20;
/// Keys in a store, at most (Vercel's).
pub const MAX_ITEMS: usize = 10_000;
/// A key's length, at most (Vercel's).
pub const MAX_KEY_LEN: usize = 256;
/// Stores a project's functions read, at most (Vercel Pro's).
pub const MAX_PER_PROJECT: usize = 3;
/// What every store's id starts with: Vercel's prefix, which tools and the SDKs know.
pub const ID_PREFIX: &str = "ecfg_";
/// The longest digest: a SHA-256 in hex.
const MAX_DIGEST_LEN: usize = 64;

/// On a request the router sends a worker that announced `config`: the stores its project's
/// functions read, and the version of each that's in force (`<id>=<digest>,...`). The router takes
/// any a client sent off first; the runtime takes it off before the app sees the request.
pub const HEADER: &str = "x-forkrail-edge-config";
/// What a runtime dials the tunnel port with to fetch a store's version, as its live worker.
pub const DIAL_PREFIX: &str = "FORKRAIL-CONFIG/1";
/// A [`Fetch`] line, at most.
pub const MAX_FETCH_LINE: usize = 512;
/// A [`Reply`] line, at most (the items follow it, `length` bytes).
pub const MAX_REPLY_LINE: usize = 4096;
/// Answers' header naming the store's version, as Vercel's: on a 404 for a key it says the store
/// is there and the key isn't.
pub const DIGEST_HEADER: &str = "x-edge-config-digest";

/// A store in the routing table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRef {
    /// The version in force: its items are at [`items_key`]. Empty for a store with no items yet.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub digest: String,
    /// The items' size as JSON.
    #[serde(default)]
    pub bytes: u64,
    /// The store's read tokens, as [`hash_token`]s: who may read it from outside.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<String>,
    /// The team whose store it is, on an install several teams share; none on one team's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<u64>,
    /// When the version came into force, in ms since the epoch.
    #[serde(default)]
    pub updated: u64,
}

/// Where a store's version is kept, in every region's bucket: its items as JSON.
pub fn items_key(id: &str, digest: &str) -> String {
    format!("static/edge-config/{id}/{digest}.json")
}

/// The items of a store that has none, which every digest-less store serves.
pub const EMPTY_ITEMS: &[u8] = b"{}";

/// A store's id: [`ID_PREFIX`] and 1 to 40 lowercase letters and digits.
pub fn valid_id(id: &str) -> bool {
    id.strip_prefix(ID_PREFIX).is_some_and(|rest| (1..=40).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// An item's key: 1 to 256 letters, digits, `_` and `-` (Vercel's `^[\w-]+$`).
pub fn valid_key(key: &str) -> bool {
    (1..=MAX_KEY_LEN).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A version's digest: lowercase hex.
pub fn valid_digest(digest: &str) -> bool {
    (1..=MAX_DIGEST_LEN).contains(&digest.len()) && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A store's name (Vercel's `slug`): 1 to 64 lowercase letters, digits, `_` and `-`.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// What the table keeps of a read token: its SHA-256, in hex, so the table never holds one. (Built
/// with `domains`, which the CLI and the router have, and which brings SHA-256.)
#[cfg(feature = "domains")]
pub fn hash_token(token: &str) -> String {
    use sha2::{Digest, Sha256};
    crate::hex(&Sha256::digest(token.as_bytes()))
}

/// [`HEADER`]'s value for these stores.
pub fn header_value<'a>(stores: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    stores.into_iter().map(|(id, digest)| format!("{id}={digest}")).collect::<Vec<_>>().join(",")
}

/// The stores [`HEADER`] names, leaving out any that isn't a store and a digest (and past
/// [`MAX_PER_PROJECT`]).
pub fn parse_header(value: &str) -> Vec<(String, String)> {
    value
        .split(',')
        .filter_map(|pair| {
            let (id, digest) = pair.trim().split_once('=')?;
            (valid_id(id) && (digest.is_empty() || valid_digest(digest))).then(|| (id.to_owned(), digest.to_owned()))
        })
        .take(MAX_PER_PROJECT)
        .collect()
}

/// A runtime's ask, after its dial: one store's version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetch {
    pub id: String,
    pub digest: String,
}

/// The router's answer to a [`Fetch`]: `length` bytes of items follow the line when `ok`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    /// The version sent: the one in force, which may be newer than the one asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What the runtime keeps for the shim, a store's version as the SDKs take it from the hook:
/// `{"digest":"<digest>","items":<items>}`, made without parsing the items again.
pub fn hook_file(digest: &str, items: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.len() + digest.len() + 24);
    out.extend_from_slice(b"{\"digest\":\"");
    out.extend_from_slice(digest.as_bytes());
    out.extend_from_slice(b"\",\"items\":");
    out.extend_from_slice(if items.is_empty() { EMPTY_ITEMS } else { items });
    out.push(b'}');
    out
}

/// The items checked as a store's: a JSON object of valid keys, within the limits. Returns how
/// many there are.
pub fn check_items(items: &serde_json::Map<String, serde_json::Value>, bytes: usize) -> Result<usize, String> {
    if let Some(key) = items.keys().find(|k| !valid_key(k)) {
        return Err(format!("{key:?} can't be a key: use 1 to {MAX_KEY_LEN} letters, digits, _ and -"));
    }
    if items.len() > MAX_ITEMS {
        return Err(format!("{} items: a store holds at most {MAX_ITEMS}", items.len()));
    }
    if bytes > MAX_BYTES {
        return Err(format!("{} as JSON: a store holds at most 1 MB", size(bytes as u64)));
    }
    Ok(items.len())
}

/// A size in bytes, for people: `512 B`, `12.4 KB`, `1.0 MB`.
pub fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1 << 20 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{:.1} MB", b as f64 / f64::from(1 << 20)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_keys_and_digests() {
        assert!(valid_id("ecfg_abc123"));
        assert!(!valid_id("ecfg_") && !valid_id("ecfg_ABC") && !valid_id("abc") && !valid_id("ecfg_a/b"));
        assert!(valid_key("flag") && valid_key("new-checkout_2") && valid_key(&"k".repeat(256)));
        assert!(!valid_key("") && !valid_key("a.b") && !valid_key("a b") && !valid_key(&"k".repeat(257)));
        assert!(valid_digest("0af3") && !valid_digest("0AF3") && !valid_digest("") && !valid_digest(&"a".repeat(65)));
        assert!(valid_name("flags") && !valid_name("Flags") && !valid_name(""));
    }

    #[test]
    fn the_header_round_trips_and_drops_what_isnt_a_store() {
        let value = header_value([("ecfg_a1", "00ff"), ("ecfg_b2", "")]);
        assert_eq!(value, "ecfg_a1=00ff,ecfg_b2=");
        assert_eq!(parse_header(&value), vec![("ecfg_a1".to_owned(), "00ff".to_owned()), ("ecfg_b2".to_owned(), String::new())]);
        assert_eq!(parse_header("ecfg_a1=00ff, x=1,ecfg_c3=ZZ,ecfg_d4"), vec![("ecfg_a1".to_owned(), "00ff".to_owned())]);
        assert_eq!(parse_header("ecfg_a=1,ecfg_b=2,ecfg_c=3,ecfg_d=4").len(), MAX_PER_PROJECT);
    }

    #[test]
    fn the_hook_file_is_what_the_sdks_take() {
        let file = hook_file("ab", br#"{"flag":true}"#);
        let parsed: serde_json::Value = serde_json::from_slice(&file).unwrap();
        assert_eq!(parsed, serde_json::json!({"digest": "ab", "items": {"flag": true}}));
        let empty: serde_json::Value = serde_json::from_slice(&hook_file("", b"")).unwrap();
        assert_eq!(empty, serde_json::json!({"digest": "", "items": {}}));
    }

    #[test]
    fn items_are_checked_against_the_limits() {
        let ok: serde_json::Map<_, _> = serde_json::from_str(r#"{"a":1,"b-2":{"x":[1,2]}}"#).unwrap();
        assert_eq!(check_items(&ok, 30), Ok(2));
        let bad: serde_json::Map<_, _> = serde_json::from_str(r#"{"a.b":1}"#).unwrap();
        assert!(check_items(&bad, 10).unwrap_err().contains("can't be a key"));
        assert!(check_items(&ok, MAX_BYTES + 1).unwrap_err().contains("at most 1 MB"));
    }
}
