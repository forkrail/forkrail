//! A production deployment's own code cache, downloaded as its environment starts.
//!
//! A deployment never changes once it's published, so the cache made while it runs can't be put in
//! it. The control function keeps it in storage instead (the CLI's codecache.rs), adding to it as
//! the deployment's requests reach more of its code, and names the place in the function's
//! environment (`PLACE_ENV`, of production deployments alone). A new environment asks for it here
//! before it starts the app, and the app doesn't wait: the download runs beside Node's own start,
//! and the shim takes the cache from `file()` at the first module it finds it there, the one the
//! deployment was shipped with until then (codecache.rs).
//!
//! The function's role can read its own project's caches and nothing else, and the app gets neither
//! its keys nor the place. The request is signed before anything else runs, in a process of its
//! own, and the keys are gone from this one by the time the app starts (rolekeys.rs). A cache is
//! compiled code, run as it's found: only the control function can write one, and the storage is
//! asked for by its owner's account too, so a bucket of that name in another account is never read.
//!
//! No cache is an ordinary answer (a deployment just gone live has none yet), and nothing here
//! fails or holds the app: an empty file tells the shim there's none to wait for.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use forkrail_common::codecache::{PLACE_ENV, Place};
use forkrail_common::{hex, install};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use ring::hmac;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::codecache::{Mode, mode};

/// The whole download: one that takes longer is no use to the start it's for.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The most a cache may be, as stored and unzipped: twice what the control function writes.
const MAX_BYTES: usize = 2 * forkrail_common::codecache::MAX_LIVE_BYTES;
/// The system's certificate authorities: Lambda's own image, then Debian's place for them.
const AUTHORITIES: [&str; 2] = ["/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/certs/ca-certificates.crt"];

/// Whether the download has ended, whatever came of it. None while there's none to make.
static ENDED: OnceLock<watch::Receiver<bool>> = OnceLock::new();

/// Start the download `asked` for, for a deployment that has a place for one.
pub fn start(asked: Option<Asked>) {
    let Some(asked) = asked else { return };
    let (tx, rx) = watch::channel(false);
    if ENDED.set(rx).is_err() {
        return;
    }
    tokio::spawn(async move {
        let started = Instant::now();
        let got = match tokio::time::timeout(TIMEOUT, get(&asked)).await {
            Ok(got) => got,
            Err(_) => Err(format!("it took over {} s", TIMEOUT.as_secs())),
        };
        let pack = match got {
            Ok(Some(pack)) => {
                info!(kb = pack.len() / 1024, ms = started.elapsed().as_millis() as u64, "code cache downloaded");
                pack
            }
            Ok(None) => {
                debug!("no code cache of this deployment's own yet");
                Vec::new()
            }
            Err(e) => {
                warn!(error = %e, "this deployment's code cache wasn't downloaded");
                Vec::new()
            }
        };
        if let Err(e) = put(&file(), &pack) {
            warn!(error = %e, "this deployment's code cache wasn't kept");
        }
        let _ = tx.send(true);
    });
}

/// Whether a download was started: the shim is then told to look for `file()`.
pub fn started() -> bool {
    ENDED.get().is_some()
}

/// Resolves once the download has ended (`TIMEOUT` at most): at once when there's none. An
/// environment about to be frozen waits here, or its connection would be cut meanwhile.
pub async fn ended() {
    if let Some(ended) = ENDED.get() {
        let _ = ended.clone().wait_for(|ended| *ended).await;
    }
}

/// Where the downloaded cache is put: a pack, or an empty file when there's none.
pub fn file() -> PathBuf {
    std::env::temp_dir().join(format!("forkrail-{}", crate::env_id())).join("live.pack")
}

/// Whole or not at all: the shim may look at any moment.
fn put(file: &Path, pack: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = file.with_extension("part");
    std::fs::write(&part, pack)?;
    std::fs::rename(&part, file)
}

/// The role's keys, as Lambda gives them to this process.
struct Keys {
    id: String,
    secret: String,
    token: String,
}

impl Keys {
    fn own() -> Option<Keys> {
        Some(Keys { id: own("AWS_ACCESS_KEY_ID")?, secret: own("AWS_SECRET_ACCESS_KEY")?, token: own("AWS_SESSION_TOKEN")? })
    }
}

/// One of Lambda's own variables, never the project's: those are in the sealed file (userenv.rs).
fn own(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A download, asked for: good for a few minutes, and for that object alone.
pub struct Asked {
    object: Object,
    headers: Vec<(String, String)>,
}

/// The request for this deployment's cache, signed. None when there's none to make.
///
/// # Safety
/// No other thread may run yet (rolekeys.rs `apart`).
pub unsafe fn asked() -> Option<Asked> {
    let object = wanted()?;
    let sign = || serde_json::to_vec(&signed(&object, &Keys::own()?, SystemTime::now())).ok();
    // SAFETY: as this function's.
    let signed = unsafe { crate::rolekeys::apart(sign) };
    match signed {
        // Without keys: not on Lambda.
        Ok(signed) if signed.is_empty() => None,
        Ok(signed) => serde_json::from_slice(&signed).ok().map(|headers| Asked { object, headers }),
        Err(e) => {
            warn!(error = %e, "this deployment's code cache can't be asked for");
            None
        }
    }
}

/// What to download. None when the deployment has no place for a cache, or takes no part in it.
fn wanted() -> Option<Object> {
    let place = crate::userenv::var(PLACE_ENV)?;
    if *mode() != Mode::On {
        return None;
    }
    let region = own("AWS_REGION")?;
    let home = crate::userenv::var(install::HOME_REGION_ENV).unwrap_or_else(|| region.clone());
    Some(Object::at(&Place::parse(&place)?, &home, &region))
}

#[derive(Debug, PartialEq, Eq)]
struct Object {
    host: String,
    /// As it's asked for and signed.
    path: String,
    region: String,
    account: String,
}

impl Object {
    fn at(place: &Place, home: &str, region: &str) -> Object {
        let domain = if region.starts_with("cn-") { "amazonaws.com.cn" } else { "amazonaws.com" };
        Object {
            host: format!("{}.s3.{region}.{domain}", install::code_bucket(&place.bucket, home, region)),
            path: format!("/{}", encoded(&place.key)),
            region: region.to_owned(),
            account: place.account.clone(),
        }
    }
}

/// `key` as a signed path has it: everything but letters, digits, `-._~` and `/` escaped.
fn encoded(key: &str) -> String {
    key.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Make the download, unzipped and checked. None when there's none: a function may not list, so
/// one that isn't there is refused like one that isn't its own.
async fn get(Asked { object, headers }: &Asked) -> Result<Option<Vec<u8>>, String> {
    // Reading the authorities takes a few milliseconds: while the connection is made.
    let config = tokio::task::spawn_blocking(tls);
    let tcp = tokio::net::TcpStream::connect((object.host.as_str(), 443)).await.map_err(|e| said("connecting", e))?;
    let _ = tcp.set_nodelay(true);
    let config = config.await.map_err(|e| said("the certificate authorities", e))??;
    let name = ServerName::try_from(object.host.clone()).map_err(|e| said("its host", e))?;
    let tls = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config)).connect(name, tcp).await.map_err(|e| said("connecting", e))?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await.map_err(|e| said("connecting", e))?;
    tokio::spawn(connection);
    let mut request = Request::get(&object.path);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let request = request.body(Empty::<Bytes>::new()).map_err(|e| said("asking", e))?;
    let response = sender.send_request(request).await.map_err(|e| said("asking", e))?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => return Ok(None),
        status => return Err(format!("the storage answered {status}")),
    }
    let zipped = Limited::new(response.into_body(), MAX_BYTES).collect().await.map_err(|e| said("reading it", e))?.to_bytes();
    tokio::task::spawn_blocking(move || forkrail_common::codecache::unzipped(&zipped, MAX_BYTES)).await.map_err(|e| said("reading it", e))?.map(Some)
}

fn said(what: &str, e: impl std::fmt::Display) -> String {
    format!("{what}: {e}")
}

/// TLS that trusts the system's certificate authorities.
fn tls() -> Result<ClientConfig, String> {
    let bundle = AUTHORITIES.iter().find_map(|file| std::fs::read_to_string(file).ok()).ok_or("the system has no certificate authorities")?;
    let mut roots = RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(certificates(&bundle));
    if added == 0 {
        return Err("the system's certificate authorities can't be read".to_owned());
    }
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// The certificates in a PEM bundle; one that can't be read is left out.
fn certificates(bundle: &str) -> Vec<CertificateDer<'static>> {
    use base64::Engine;
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    bundle
        .split(BEGIN)
        .skip(1)
        .filter_map(|rest| rest.split_once(END))
        .filter_map(|(body, _)| {
            let body: String = body.split_ascii_whitespace().collect();
            base64::engine::general_purpose::STANDARD.decode(body).ok().map(CertificateDer::from)
        })
        .collect()
}

/// The headers of a GET for `object`, signed (AWS Signature Version 4).
fn signed(object: &Object, keys: &Keys, now: SystemTime) -> Vec<(&'static str, String)> {
    let time = timestamp(now);
    let date = &time[..8];
    let mut headers = vec![
        ("host", object.host.clone()),
        ("x-amz-content-sha256", hex(&Sha256::digest(b""))),
        ("x-amz-date", time.clone()),
        ("x-amz-expected-bucket-owner", object.account.clone()),
        ("x-amz-security-token", keys.token.clone()),
    ];
    let authorization = authorization(&object.path, &headers, "s3", &object.region, date, &time, keys);
    headers.push(("authorization", authorization));
    headers
}

/// The `authorization` of a GET of `path` with `headers` (by name, in order) and no body, whose
/// hash is `x-amz-content-sha256`'s.
fn authorization(path: &str, headers: &[(&'static str, String)], service: &str, region: &str, date: &str, time: &str, keys: &Keys) -> String {
    let names = headers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(";");
    let lines: String = headers.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
    let request = format!("GET\n{path}\n\n{lines}\n{names}\n{}", hex(&Sha256::digest(b"")));
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let text = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", hex(&Sha256::digest(request.as_bytes())));
    let sign = |key: &[u8], text: &str| hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), text.as_bytes());
    let mut key = sign(format!("AWS4{}", keys.secret).as_bytes(), date);
    for part in [region, service, "aws4_request"] {
        key = sign(key.as_ref(), part);
    }
    format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}", keys.id, hex(sign(key.as_ref(), &text).as_ref()))
}

/// `now` as `20261221T204500Z`.
fn timestamp(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days since 1970 to a date, in years that start in March (Howard Hinnant's `civil_from_days`).
    let z = days + 719_468;
    let (era, of_era) = (z / 146_097, z % 146_097);
    let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", rest / 3_600, rest / 60 % 60, rest % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn times_are_written_as_signing_wants_them() {
        for (secs, text) in [
            (0, "19700101T000000Z"),
            (951_782_400, "20000229T000000Z"),
            (1_440_938_160, "20150830T123600Z"),
            (1_798_761_599, "20261231T235959Z"),
            (1_798_761_600, "20270101T000000Z"),
        ] {
            assert_eq!(timestamp(at(secs)), text);
        }
    }

    /// AWS's own example (`get-vanilla` of its Signature Version 4 test suite).
    #[test]
    fn a_request_is_signed_as_aws_does() {
        let keys = Keys { id: "AKIDEXAMPLE".into(), secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(), token: String::new() };
        let headers = [("host", "example.amazonaws.com".to_owned()), ("x-amz-date", "20150830T123600Z".to_owned())];
        assert_eq!(
            authorization("/", &headers, "service", "us-east-1", "20150830", "20150830T123600Z", &keys),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn each_region_reads_its_own_bucket() {
        let place = Place::parse("123456789012/forkrail-artifacts-123456789012/code-cache/AROA5:forkrail-app-shop/shop-1a.pack.zst").unwrap();
        let home = Object::at(&place, "us-east-1", "us-east-1");
        assert_eq!(home.host, "forkrail-artifacts-123456789012.s3.us-east-1.amazonaws.com");
        assert_eq!(home.path, "/code-cache/AROA5%3Aforkrail-app-shop/shop-1a.pack.zst");
        assert_eq!(Object::at(&place, "us-east-1", "eu-west-1").host, "forkrail-artifacts-123456789012-eu-west-1.s3.eu-west-1.amazonaws.com");
        // Its owner is signed for, with the token.
        let keys = Keys { id: "id".into(), secret: "secret".into(), token: "token".into() };
        let headers = signed(&home, &keys, at(0));
        assert!(headers.contains(&("x-amz-expected-bucket-owner", "123456789012".to_owned())));
        let authorization = &headers.last().unwrap().1;
        assert!(authorization.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-expected-bucket-owner;x-amz-security-token,"), "{authorization}");
        assert!(authorization.contains("Credential=id/19700101/us-east-1/s3/aws4_request"), "{authorization}");
    }

    #[test]
    fn the_file_is_there_whole() {
        let dir = std::env::temp_dir().join(format!("forkrail-live-{}", forkrail_common::random_hex(6)));
        let file = dir.join("live.pack");
        put(&file, b"pack").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"pack");
        put(&file, b"").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_bundle_of_authorities_is_read() {
        let bundle = "# A name\n-----BEGIN CERTIFICATE-----\nAQID\nBAU=\n-----END CERTIFICATE-----\n\n# Broken\n-----BEGIN CERTIFICATE-----\n!!\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\r\nBgc=\r\n-----END CERTIFICATE-----\r\n";
        assert_eq!(certificates(bundle), [CertificateDer::from(vec![1, 2, 3, 4, 5]), CertificateDer::from(vec![6, 7])]);
        assert!(certificates("").is_empty());
    }
}
