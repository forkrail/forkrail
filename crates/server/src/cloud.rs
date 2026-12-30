//! Connecting this server to Forkrail Cloud, and taking it back (`forkrail server connect` and
//! `disconnect`; what being connected means: `forkrail_common::connected`).
//!
//! Someone at Cloud asks for a code and gives it to this server, as root. The server makes itself two
//! keys, which never leave it: one that it proves its live link with, and one for a certificate for
//! the name that Cloud reaches it by. Cloud gets their public halves with the code, once, and answers
//! with its own public keys, that name, and the certificate. From then on the router takes visitors
//! from there, and the dashboard's API takes Cloud's own requests, each with a signature of its own.
//!
//! Nothing about the server's own domains, apps and people changes, and both ways out are open at any
//! time: here, whatever Cloud says to it, and there.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use aws_sdk_ssm::types::ParameterType;
use bytes::Bytes;
use forkrail_cli::deploy::Ctx;
use forkrail_cli::edge::update_routes;
use forkrail_cli::fetch::Http;
use forkrail_cli::state::{ROUTES_KEY, now_secs};
use forkrail_common::connected::{self, Connected, PASS};
use forkrail_common::install::CLOUD_KEY_PARAM;
use forkrail_common::routes::{Routes, normalize_host};
use hyper::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::cloud_projects;

/// Where Cloud's API is, and another in its place for a test.
const CLOUD: &str = "https://dashboard.forkrail.com";
const CLOUD_ENV: &str = "FORKRAIL_CLOUD_URL";
/// One question to it.
const ANSWERS_WITHIN: Duration = Duration::from_secs(40);
const LOOK_FOR_IPV4: Duration = Duration::from_secs(10);
/// How long Cloud may take to reach the server once it's connected: a name of its own has to be known
/// to the world first.
const REACHED_WITHIN: Duration = Duration::from_secs(120);
const LOOK_EVERY: Duration = Duration::from_secs(4);
/// The certificate's store (`FORKRAIL_TLS_CERTS`, deploy/server/settings.sh).
const CERTS: &str = "state/certs";

/// Cloud's answer to a code.
#[derive(Deserialize)]
struct Welcome {
    server: String,
    team: String,
    /// The name it reaches this server by, and the certificate for it.
    host: String,
    certificate: String,
    link: String,
    keys: Vec<String>,
    command_keys: Vec<String>,
}

pub async fn answer(ctx: &'static Ctx, request: &Value) -> Result<Value> {
    let connected = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.and_then(|routes| routes.connected);
    match (request["op"].as_str(), connected) {
        (Some("cloud_connect"), connected) => connect(ctx, request["code"].as_str().unwrap_or_default().trim(), connected).await,
        (Some("cloud_disconnect"), Some(connected)) => disconnect(ctx, &connected).await,
        (Some("cloud_disconnect" | "cloud_put" | "cloud_look" | "cloud_leave"), None) => bail!("this server isn't connected to Forkrail Cloud"),
        (Some("cloud_put" | "cloud_look" | "cloud_leave"), Some(connected)) => cloud_projects::answer(ctx, request, &connected.server).await,
        (_, connected) => Ok(json!({"connected": connected.map(|c| json!({"server": c.server, "host": c.host}))})),
    }
}

fn cloud() -> String {
    std::env::var(CLOUD_ENV).ok().filter(|url| !url.is_empty()).unwrap_or_else(|| CLOUD.to_owned())
}

/// An IPv4 address of `base` that answers, for the one question that has to come from this server's
/// own: Cloud sends visitors to the address that it's asked from. Every server has an IPv4 one that
/// the world reaches. An IPv6 one beside it may be another tomorrow, or closed in the provider's firewall.
async fn by_ipv4(base: &str) -> Option<SocketAddr> {
    let look = async {
        let url: hyper::Uri = base.parse().ok()?;
        let port = url.port_u16().unwrap_or(if url.scheme_str() == Some("http") { 80 } else { 443 });
        for at in tokio::net::lookup_host((url.host()?, port)).await.ok()?.filter(SocketAddr::is_ipv4) {
            if tokio::net::TcpStream::connect(at).await.is_ok() {
                return Some(at);
            }
        }
        None
    };
    tokio::time::timeout(LOOK_FOR_IPV4, look).await.ok().flatten()
}

/// Ask Cloud's API. What it refuses it says why.
async fn ask(path: &str, headers: &[(&str, &str)], body: Value) -> Result<Value> {
    ask_at(None, path, headers, body).await
}

async fn ask_at(at: Option<SocketAddr>, path: &str, headers: &[(&str, &str)], body: Value) -> Result<Value> {
    let base = cloud();
    let url = format!("{}/api/v1/servers/{path}", base.trim_end_matches('/'));
    let headers: Vec<_> = [("content-type", "application/json")].into_iter().chain(headers.iter().copied()).collect();
    let http = Http::new()?;
    let answered = tokio::time::timeout(ANSWERS_WITHIN, http.exchange_at(at, Method::POST, &url, &headers, Some(Bytes::from(body.to_string())))).await;
    let (status, text) = answered.map_err(|_| anyhow::anyhow!("Forkrail Cloud didn't answer")).and_then(|r| r).with_context(|| format!("asking {base}"))?;
    let answer: Value = serde_json::from_slice(&text).unwrap_or_default();
    match answer["error"].as_str() {
        Some(why) => bail!("{why}"),
        None if status == 200 => Ok(answer),
        None => bail!("Forkrail Cloud answered HTTP {status}"),
    }
}

async fn connect(ctx: &Ctx, code: &str, before: Option<Connected>) -> Result<Value> {
    let (server, _) = code.split_once('-').filter(|(server, secret)| server.starts_with("srv") && secret.len() >= 32).context("that isn't a whole code: copy the command from Forkrail Cloud again")?;
    if let Some(before) = before.filter(|before| before.server != server) {
        bail!("this server is connected to Forkrail Cloud already, as {}. To connect it anew, disconnect it first: forkrail server disconnect", before.server);
    }
    let (private, public) = connected::new_key();
    let key = rcgen::KeyPair::generate()?;
    // Whose it is, Cloud says.
    let asks = rcgen::CertificateParams::new(Vec::<String>::new())?.serialize_request(&key)?.pem()?;
    let machine = json!({
        "name": std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim(),
        "version": connected::release(),
        "arch": std::env::consts::ARCH,
        "processors": std::thread::available_parallelism().map_or(1, usize::from),
        "memory_mb": memory_mb(),
    });
    let welcome = ask_at(by_ipv4(&cloud()).await, "connect", &[], json!({"code": code, "key": public, "csr": asks, "machine": machine})).await?;
    let welcome: Welcome = serde_json::from_value(welcome).context("Forkrail Cloud's answer couldn't be read: this server may need a newer Forkrail")?;
    let host = checked(&welcome, server)?;

    // The keys first: the router looks for them as soon as the table says that it's connected.
    let dir = format!("{CERTS}/{host}");
    ctx.store.put_bytes(&format!("{dir}/key.pem"), key.serialize_pem().into(), "application/x-pem-file").await?;
    ctx.store.put_bytes(&format!("{dir}/cert.pem"), welcome.certificate.into_bytes(), "application/x-pem-file").await?;
    let secrets = aws_sdk_ssm::Client::new(&ctx.config);
    let put = secrets.put_parameter().name(CLOUD_KEY_PARAM).value(&private).r#type(ParameterType::SecureString).overwrite(true).send().await;
    put.map_err(|e| anyhow::anyhow!("{}", aws_sdk_ssm::error::DisplayErrorContext(&e))).context("keeping this server's key")?;
    let now = Connected { server: welcome.server, keys: welcome.keys, command_keys: welcome.command_keys, link: Some(welcome.link), host: Some(host), ..Connected::default() };
    set(ctx, Some(now.clone())).await?;
    info!(server = %now.server, team = %welcome.team, "connected to Forkrail Cloud");

    // Both ways: its live link, and Cloud reaching it.
    let started = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        let ready = ask("ready", &[], json!({"code": code})).await;
        match ready {
            Ok(answer) if answer["ready"] == true => return Ok(json!({"server": now.server, "team": welcome.team, "ready": true})),
            Ok(answer) if started.elapsed() > REACHED_WITHIN => return Ok(json!({"server": now.server, "team": welcome.team, "ready": false, "why": answer["why"]})),
            Err(e) if started.elapsed() > REACHED_WITHIN => return Ok(json!({"server": now.server, "team": welcome.team, "ready": false, "why": format!("{e:#}")})),
            _ => {}
        }
    }
}

/// What Cloud says is only taken if it can be right: the name has to be one that nothing here has.
fn checked(welcome: &Welcome, server: &str) -> Result<String> {
    // A host's letters alone: it's a folder's name in the store too.
    let named = |host: &String| host.contains(server) && !host.contains("..") && host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    let host = Some(normalize_host(&welcome.host)).filter(named).context("Forkrail Cloud gave this server a name that isn't one")?;
    let keys = [&welcome.keys, &welcome.command_keys];
    if welcome.server != server || !welcome.link.starts_with("wss://") || keys.iter().any(|keys| keys.is_empty() || keys.iter().any(|key| key.len() != 64)) {
        bail!("Forkrail Cloud's answer isn't for this server");
    }
    Ok(host)
}

async fn set(ctx: &Ctx, connected: Option<Connected>) -> Result<()> {
    update_routes(ctx, |routes| Ok(Routes { connected: connected.clone(), ..routes.unwrap_or_default() })).await?;
    Ok(())
}

async fn disconnect(ctx: &Ctx, connected: &Connected) -> Result<Value> {
    let secrets = aws_sdk_ssm::Client::new(&ctx.config);
    // Cloud hears it first, while there's a key to say it with. It's over here either way.
    let told = async {
        let kept = secrets.get_parameter().name(CLOUD_KEY_PARAM).with_decryption(true).send().await.ok().and_then(|p| p.parameter?.value).context("this server's key is gone")?;
        let key = connected::read_key(&kept).context("this server's key can't be read")?;
        let proof = connected::link_proof(&key, &connected.server, now_secs() + 300);
        ask("disconnect", &[(PASS, &proof)], json!({"server": connected.server})).await
    };
    let told = told.await.inspect_err(|e| warn!(server = %connected.server, error = %format!("{e:#}"), "Forkrail Cloud wasn't told that this server left")).is_ok();
    set(ctx, None).await?;
    cloud_projects::leave_all(ctx).await;
    if let Err(e) = secrets.delete_parameter().name(CLOUD_KEY_PARAM).send().await {
        warn!(error = %aws_sdk_ssm::error::DisplayErrorContext(&e), "the key for Forkrail Cloud is still kept");
    }
    if let Some(host) = &connected.host {
        for file in ["key.pem", "cert.pem"] {
            ctx.store.delete(&format!("{CERTS}/{host}/{file}")).await?;
        }
    }
    info!(server = %connected.server, told, "disconnected from Forkrail Cloud");
    Ok(json!({"disconnected": connected.server, "told": told}))
}

fn memory_mb() -> u64 {
    let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    info.lines().find_map(|line| line.strip_prefix("MemTotal:")?.trim().strip_suffix(" kB")?.parse::<u64>().ok()).unwrap_or_default() / 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clouds_answer_has_to_be_for_this_server() {
        let welcome = |server: &str, host: &str, link: &str, keys: usize| Welcome {
            server: server.into(),
            team: "Ada's team".into(),
            host: host.into(),
            certificate: String::new(),
            link: link.into(),
            keys: vec!["ab".repeat(32); keys],
            command_keys: vec!["cd".repeat(32)],
        };
        let (id, host, link) = ("srv0123456789abcdef", "s-srv0123456789abcdef.cloud.example", "wss://link-srv0123456789abcdef.cloud.example/");
        assert_eq!(checked(&welcome(id, host, link, 1), id).unwrap(), host);
        for wrong in [welcome("srvffffffffffffffff", host, link, 1), welcome(id, "shop.example.com", link, 1), welcome(id, &format!("../{host}"), link, 1), welcome(id, &format!("{host}/x"), link, 1), welcome(id, host, "ws://somewhere/", 1), welcome(id, host, link, 0)] {
            assert!(checked(&wrong, id).is_err());
        }
    }
}
