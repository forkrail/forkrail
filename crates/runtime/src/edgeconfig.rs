//! Edge Config for the app (`forkrail_common::edge_config` has the design): the stores its
//! project reads, kept in this environment's `/tmp`, where the shim's hook reads them
//! (`globalThis[Symbol.for('privateEdgeConfig')]`, which `@vercel/edge-config` and
//! `@vercel/global-config` try before the network). A read in the app is a lookup in memory.
//!
//! The router names, on each request, the stores and the version of each in force
//! (`x-forkrail-edge-config`). Before the request reaches the app, a version this environment
//! hasn't got is asked of the router (dialing the tunnel port as the invocation's worker,
//! `FORKRAIL-CONFIG/1`) and written in place of the older one: so a request never reads a version
//! older than the one in force when the router sent it. Requests at once share one fetch. One
//! that fails leaves the older copy (or none, and the SDK asks the network), and is said in the
//! log.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use forkrail_common::edge_config::{self as wire, Fetch, Reply};
use forkrail_common::{PurgeHello, send_config};
use hyper::header::HeaderValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{info, warn};

use crate::{egress, tls};

/// What the app is told: `FORKRAIL_EDGE_CONFIG_DIR`, the folder of `<id>.json` files.
pub const DIR_ENV: &str = "FORKRAIL_EDGE_CONFIG_DIR";
/// A fetch waits this long for the router at most: the request goes on without it after.
const TIMEOUT: Duration = Duration::from_secs(3);

static DIR: OnceLock<PathBuf> = OnceLock::new();
/// The version of each store on disk.
static KEPT: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
/// Held while a store's version is fetched.
static FETCHING: Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);

/// Make the folder. Called once, before the app starts; without it the app reads from the network.
pub fn start() {
    let dir = std::env::temp_dir().join(format!("forkrail-edge-config-{}", std::process::id()));
    match std::fs::create_dir_all(&dir) {
        Ok(()) => {
            let _ = DIR.set(dir);
        }
        Err(e) => warn!(dir = %dir.display(), error = %e, "edge config: no folder for the stores; the app reads them from the network"),
    }
}

/// Whether stores are kept here (the preface says so to the router).
pub fn enabled() -> bool {
    DIR.get().is_some()
}

/// The variables to give the app.
pub fn app_env() -> Vec<(&'static str, String)> {
    DIR.get().map(|dir| vec![(DIR_ENV, dir.display().to_string())]).unwrap_or_default()
}

fn kept(id: &str) -> Option<String> {
    KEPT.lock().unwrap().as_ref()?.get(id).cloned()
}

/// Bring the stores the router named up to the versions it named, before the request goes on.
pub async fn ensure(value: &HeaderValue) {
    let Some(dir) = DIR.get() else { return };
    let Ok(value) = value.to_str() else { return };
    for (id, digest) in wire::parse_header(value) {
        if kept(&id).as_deref() == Some(digest.as_str()) {
            continue;
        }
        let lock = FETCHING.lock().unwrap().get_or_insert_with(HashMap::new).entry(id.clone()).or_default().clone();
        let _held = lock.lock().await;
        // Another request may have brought it meanwhile.
        if kept(&id).as_deref() == Some(digest.as_str()) {
            continue;
        }
        let started = std::time::Instant::now();
        let got = if digest.is_empty() {
            // A store with no items yet: nothing to fetch.
            Ok((String::new(), Vec::new()))
        } else {
            match tokio::time::timeout(TIMEOUT, fetch(&id, &digest)).await {
                Ok(got) => got,
                Err(_) => Err("the router didn't answer in time".to_owned()),
            }
        };
        match got.and_then(|(digest, items)| write(dir, &id, &digest, &items).map(|()| (digest, items.len()))) {
            Ok((got, bytes)) => {
                info!(store = %id, digest = %got, bytes, ms = started.elapsed().as_millis() as u64, "edge config: new version");
                KEPT.lock().unwrap().get_or_insert_with(HashMap::new).insert(id, got);
            }
            Err(e) => warn!(store = %id, error = %e, "edge config: couldn't get the version in force; the app reads what it has, or the network"),
        }
    }
}

/// The store's version in force, from the router, as this invocation's worker.
async fn fetch(id: &str, digest: &str) -> Result<(String, Vec<u8>), String> {
    let session = egress::session().ok_or("no invocation is running")?;
    let tcp = TcpStream::connect(&session.router_addr).await.map_err(|e| format!("can't reach the router: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let mut router = tls::connect(&session.cert_sha256, tcp).await.map_err(|e| format!("can't reach the router: {e}"))?;
    send_config(&mut router, &PurgeHello { worker_id: session.worker_id, token: session.token }).await.map_err(|e| e.to_string())?;
    let mut line = serde_json::to_vec(&Fetch { id: id.to_owned(), digest: digest.to_owned() }).expect("plain fields");
    line.push(b'\n');
    router.write_all(&line).await.map_err(|e| e.to_string())?;
    router.flush().await.map_err(|e| e.to_string())?;
    read_reply(&mut router).await
}

/// The router's [`Reply`] line and the items after it.
async fn read_reply<S: tokio::io::AsyncRead + Unpin>(router: &mut S) -> Result<(String, Vec<u8>), String> {
    // One reader for the line and the items after it, which a line reader of its own would take.
    let mut router = tokio::io::BufReader::new(router);
    let mut line = Vec::with_capacity(256);
    (&mut router).take(wire::MAX_REPLY_LINE as u64).read_until(b'\n', &mut line).await.map_err(|e| format!("the router's answer: {e}"))?;
    if line.pop() != Some(b'\n') {
        return Err("the router's answer ended early, or ran too long".to_owned());
    }
    let reply: Reply = serde_json::from_slice(&line).map_err(|e| format!("the router's answer: {e}"))?;
    if !reply.ok {
        return Err(reply.error.unwrap_or_else(|| "the router refused".to_owned()));
    }
    let digest = reply.digest.filter(|d| wire::valid_digest(d)).ok_or("the router's answer named no version")?;
    let length = reply.length.unwrap_or(0);
    if length > wire::MAX_BYTES as u64 {
        return Err(format!("{length} bytes, more than a store holds"));
    }
    let mut items = vec![0; length as usize];
    router.read_exact(&mut items).await.map_err(|e| format!("the items: {e}"))?;
    Ok((digest, items))
}

/// Replace the store's file, by a rename, so the shim never reads half of one.
fn write(dir: &std::path::Path, id: &str, digest: &str, items: &[u8]) -> Result<(), String> {
    let path = dir.join(format!("{id}.json"));
    let partial = dir.join(format!(".{id}.partial"));
    std::fs::write(&partial, wire::hook_file(digest, items)).and_then(|()| std::fs::rename(&partial, &path)).map_err(|e| format!("writing {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_the_routers_answer() {
        let (mut router, mut runtime) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut out = serde_json::to_vec(&Reply { ok: true, digest: Some("ab12".into()), length: Some(10), error: None }).unwrap();
            out.push(b'\n');
            out.extend_from_slice(br#"{"flag":1}"#);
            router.write_all(&out).await.unwrap();
        });
        assert_eq!(read_reply(&mut runtime).await.unwrap(), ("ab12".to_owned(), br#"{"flag":1}"#.to_vec()));

        let (mut router, mut runtime) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            router.write_all(b"{\"ok\":false,\"error\":\"shop doesn't read ecfg_x\"}\n").await.unwrap();
        });
        assert_eq!(read_reply(&mut runtime).await.unwrap_err(), "shop doesn't read ecfg_x");
    }

    #[test]
    fn writes_what_the_shim_reads() {
        let dir = std::env::temp_dir().join(format!("forkrail-edge-config-test-{}", forkrail_common::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "ecfg_a1", "ab12", br#"{"flag":true}"#).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("ecfg_a1.json")).unwrap()).unwrap();
        assert_eq!(parsed, serde_json::json!({"digest": "ab12", "items": {"flag": true}}));
        assert!(!dir.join(".ecfg_a1.partial").exists());
        std::fs::remove_dir_all(dir).ok();
    }
}
