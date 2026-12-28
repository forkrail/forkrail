//! Builds of pushes on GitHub's machines, for a project that says so (`Project::builds_on_github`):
//! the server keeps its processor for the apps.
//!
//! - The repository's own workflow (`forkrail_cli::on_github`) runs on each push and asks here for
//!   the push's build, at the dashboard's address (the router's `builds.rs`). It has no secret:
//!   GitHub signs a statement for the run, for this server alone, of whose repository, branch and
//!   commit it is, and a run gets the builds of exactly those.
//! - It then has what a build's box has, with a key for the time its build takes: the runtime API
//!   (`builds.rs`), and the store for the addresses its job brings. `runner.rs` is what runs there.
//! - What GitHub hasn't started after `PATIENCE_S` is built here, and so is a build whose machine
//!   says nothing any more: a push goes live also while GitHub is down.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use forkrail_cli::fetch::Http;
use forkrail_cli::install::download::{RELEASES, RELEASES_ENV, version};
use forkrail_cli::on_github::{PATH, PATIENCE_S};
use forkrail_cli::state::{self, Project, Via, now_ms};
use forkrail_cli::{deploy, place};
use forkrail_common::boxes::{HOST_ADDRESS, STORE_PORT};
use forkrail_common::random_hex;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, HOST, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

use crate::builds::{Answer, Body, Build, Builds, failed, said, status};

/// The numbers of builds elsewhere: past every box's.
pub const SLOTS: RangeInclusive<u16> = 10_000..=59_999;
/// The key a run got with its build.
pub const KEY_HEADER: &str = "x-forkrail-build";
/// How often a run says that it's still there, and how long it may say nothing.
pub const ALIVE_EVERY: Duration = Duration::from_secs(20);
const LOST_AFTER: Duration = Duration::from_secs(180);
/// Who signs for GitHub's runs, and another in its place (GitHub Enterprise, a test).
const ISSUER: &str = "https://token.actions.githubusercontent.com";
const ISSUER_ENV: &str = "FORKRAIL_GITHUB_OIDC_URL";
/// Its keys are asked for again at most this often.
const KEYS_EVERY: Duration = Duration::from_secs(60);
/// How far apart its clock and this server's may be.
const LEEWAY_S: u64 = 60;
/// What the workflow runs.
const SCRIPT: &str = include_str!("runner.sh");
/// The base every box runs on, and forkrail's own programs.
const BASE: &str = "/var/lib/forkrail/base";
const PROGRAMS: &str = "/usr/local/lib/forkrail";
/// The programs a build elsewhere takes with it.
const TAKES: [&str; 4] = ["forkrail-server", "forkrail-builder", "forkrail-runtime", "tools.json"];

/// What a build made here after all says first.
const NOT_STARTED: &str = "GitHub hasn't started this build within three minutes: building it on this server. Its repository needs the workflow that the project's Git settings show";
const LOST: &str = "The machine at GitHub stopped answering: building it again on this server";

/// The push a build is of, as GitHub's statement for a run names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Push {
    pub repo_id: u64,
    pub branch: String,
    pub sha: String,
}

/// The run that has a build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub slot: u16,
    pub key: String,
}

/// A run's hold on its build, while it makes it.
pub struct Hold {
    key: String,
    push: Push,
    seen: Instant,
}

/// GitHub's word for its runs.
pub struct Runs {
    issuer: String,
    keys: tokio::sync::Mutex<Keys>,
    /// How many of `SLOTS` were given.
    given: AtomicU32,
}

/// The keys it's signed with, by their names: a modulus and an exponent.
#[derive(Default)]
struct Keys {
    asked: Option<Instant>,
    keys: HashMap<String, (Vec<u8>, Vec<u8>)>,
}

impl Runs {
    pub fn new() -> Self {
        let issuer = std::env::var(ISSUER_ENV).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| ISSUER.to_owned());
        Self { issuer: issuer.trim_end_matches('/').to_owned(), keys: tokio::sync::Mutex::default(), given: AtomicU32::new(0) }
    }

    /// Whose run holds `token`, made for `audience`; or why it's nobody's.
    async fn of(&self, token: &str, audience: &str) -> Result<Push> {
        let mut parts = token.split('.');
        let (Some(head), Some(claims), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { bail!("it isn't a statement of GitHub's") };
        let json = |part: &str| -> Result<Value> { Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part)?)?) };
        let head = json(head).context("its head")?;
        if head["alg"] != "RS256" {
            bail!("it's signed in another way than GitHub's");
        }
        let (modulus, exponent) = self.key(head["kid"].as_str().context("it names no key")?).await?;
        let signed = &token.as_bytes()[..token.len() - signature.len() - 1];
        let signature = URL_SAFE_NO_PAD.decode(signature).context("its signature")?;
        RsaPublicKeyComponents { n: &modulus, e: &exponent }.verify(&RSA_PKCS1_2048_8192_SHA256, signed, &signature).map_err(|_| anyhow::anyhow!("GitHub didn't sign it"))?;
        push_of(&json(claims).context("its claims")?, &self.issuer, audience, now_ms() / 1000)
    }

    /// The key called `name`: asked for when it isn't known, since GitHub changes them.
    async fn key(&self, name: &str) -> Result<(Vec<u8>, Vec<u8>)> {
        let mut known = self.keys.lock().await;
        if !known.keys.contains_key(name) && known.asked.is_none_or(|at| at.elapsed() >= KEYS_EVERY) {
            known.asked = Some(Instant::now());
            let text = Http::new()?.get(&format!("{}/.well-known/jwks", self.issuer)).await.context("asking GitHub for its keys")?.context("GitHub's keys aren't where they were")?;
            known.keys = keys_in(&serde_json::from_slice(&text).context("GitHub's keys")?);
        }
        known.keys.get(name).cloned().context("GitHub has no such key")
    }
}

/// The RSA keys in a JSON Web Key Set.
fn keys_in(set: &Value) -> HashMap<String, (Vec<u8>, Vec<u8>)> {
    let part = |key: &Value, name: &str| URL_SAFE_NO_PAD.decode(key[name].as_str()?.trim_end_matches('=')).ok();
    set["keys"].as_array().into_iter().flatten().filter(|k| k["kty"] == "RSA").filter_map(|k| Some((k["kid"].as_str()?.to_owned(), (part(k, "n")?, part(k, "e")?)))).collect()
}

/// The push that a run with `claims` is of, if they are for `audience` and now (Unix seconds).
fn push_of(claims: &Value, issuer: &str, audience: &str, now: u64) -> Result<Push> {
    let text = |name: &str| claims[name].as_str().unwrap_or_default();
    if text("iss") != issuer {
        bail!("another than GitHub made it");
    }
    let named = |v: &Value| v.as_str().is_some_and(|v| v.trim_end_matches('/') == audience);
    if !named(&claims["aud"]) && !claims["aud"].as_array().is_some_and(|all| all.iter().any(named)) {
        bail!("it's for another server than {audience}");
    }
    let time = |name: &str| claims[name].as_u64();
    if time("exp").is_none_or(|t| now > t + LEEWAY_S) || time("nbf").is_some_and(|t| t > now + LEEWAY_S) {
        bail!("its time is over, or this server's clock is wrong");
    }
    // A pull request's run is of code that its repository's owners may not have seen.
    if !matches!(text("event_name"), "push" | "workflow_dispatch") {
        bail!("only a push to the repository is built");
    }
    Ok(Push {
        repo_id: text("repository_id").parse().context("it names no repository")?,
        branch: text("ref").strip_prefix("refs/heads/").context("it's of no branch")?.to_owned(),
        sha: text("sha").to_owned(),
    })
}

impl Builds {
    /// The push `job` builds, where that's for GitHub's machines to do.
    pub async fn for_github(&self, job: &Value) -> Option<Push> {
        let (id, project) = (job["id"].as_str()?, job["project"].as_str()?);
        let store = &self.0.ctx.store;
        let link = store.get_value::<Project>(&state::project_key(project)).await.ok()??;
        let link = link.git.filter(|_| link.builds_on_github)?;
        let record = deploy::record(self.0.ctx, id).await.ok()?;
        let git = record.git.filter(|_| record.via == Some(Via::Git))?;
        Some(Push { repo_id: link.repo_id, branch: git.branch, sha: git.full_sha? })
    }

    /// Have `build` wait for the run of its push; without one it's built here.
    pub fn wait_for_run(&self, build: Build) {
        let Some(push) = build.push.clone() else { return };
        let (builds, id) = (self.clone(), build.id.clone());
        self.0.elsewhere.lock().unwrap().insert(id.clone(), build);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(PATIENCE_S)).await;
                // One push can be several projects' builds, which its run makes one by one.
                if builds.0.running.lock().unwrap().values().any(|r| r.hold.as_ref().is_some_and(|h| h.push == push)) {
                    continue;
                }
                let Some(build) = builds.0.elsewhere.lock().unwrap().remove(&id) else { return };
                info!(build = build.deployment(), "GitHub hasn't started it");
                return builds.build_here(build, NOT_STARTED).await;
            }
        });
    }

    /// Build here what was to be built at GitHub; its log says `why`.
    async fn build_here(&self, mut build: Build, why: &str) {
        build.job["again"] = why.into();
        (build.push, build.claim, build.begun, build.sent_ms) = (None, None, false, now_ms());
        if let Err(e) = self.keep(&build).await {
            warn!(build = build.deployment(), error = %format!("{e:#}"), "writing down that a build is made here");
        }
        self.queue(build).await;
    }

    /// See the build that a run has to its end.
    pub async fn follow(&self, build: Build, claim: Claim) {
        let Some(push) = build.push.clone() else { return };
        let (tell, mut told) = oneshot::channel();
        let (slot, time) = (claim.slot, self.0.settings.time);
        let mut running = self.running(&build, tell).await;
        running.hold = Some(Hold { key: claim.key, push, seen: Instant::now() });
        self.0.running.lock().unwrap().insert(slot, running);
        let builds = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let answer: Option<Answer> = loop {
                tokio::select! {
                    answer = &mut told => break Some(answer.unwrap_or_else(|_| Err(failed("Runtime.ExitError", "the build ended without an answer")))),
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                let silent = builds.0.running.lock().unwrap().get(&slot).and_then(|r| r.hold.as_ref()).is_none_or(|h| h.seen.elapsed() > LOST_AFTER);
                if silent {
                    break None;
                }
                if started.elapsed() > time + crate::builds::GRACE {
                    break Some(Err(crate::builds::timed_out(time)));
                }
            };
            builds.0.running.lock().unwrap().remove(&slot);
            info!(build = build.deployment(), slot, ok = answer.as_ref().is_some_and(Result::is_ok), lost = answer.is_none(), seconds = started.elapsed().as_secs(), "build at GitHub ended");
            match answer {
                Some(answer) => builds.over(&build, if answer.is_ok() { "Success" } else { "RetriesExhausted" }, answer).await,
                None => builds.build_here(build, LOST).await,
            }
        });
    }

    /// What a run asks for, under `PATH`.
    pub async fn from_github(&self, request: Request<Incoming>) -> Response<Body> {
        let path = request.uri().path().strip_prefix(PATH).unwrap_or_default().to_owned();
        match (request.method(), path.as_str()) {
            (&Method::GET, "run.sh") => return said(StatusCode::OK, SCRIPT.to_owned()),
            (&Method::POST, "next") => return self.hand_out(&request).await,
            _ => {}
        }
        let Some((slot, rest)) = path.split_once('/').and_then(|(slot, rest)| Some((slot.parse().ok()?, rest))) else { return status(StatusCode::NOT_FOUND) };
        let key = request.headers().get(KEY_HEADER).map(HeaderValue::as_bytes).unwrap_or_default();
        {
            let mut running = self.0.running.lock().unwrap();
            match running.get_mut(&slot).and_then(|r| r.hold.as_mut()).filter(|h| same(h.key.as_bytes(), key)) {
                Some(hold) => hold.seen = Instant::now(),
                None => return said(StatusCode::GONE, "This server doesn't wait for this build any more.\n".into()),
            }
        }
        match rest.split_once('/').unwrap_or((rest, "")) {
            ("alive", "") if request.method() == Method::POST => status(StatusCode::NO_CONTENT),
            ("pack", "") if request.method() == Method::GET => pack(),
            ("api", rest) => match with_path(request, rest) {
                Ok(request) => self.answer(slot, request).await,
                Err(_) => status(StatusCode::BAD_REQUEST),
            },
            // Only what the job's own addresses reach: each is signed for one object.
            ("store", rest) if request.uri().query().is_some_and(|q| q.contains("X-Amz-Signature=")) => match with_path(request, rest) {
                Ok(request) => from_store(request).await.unwrap_or_else(|e| {
                    warn!(error = %e, "a build at GitHub couldn't reach the store");
                    status(StatusCode::BAD_GATEWAY)
                }),
                Err(_) => status(StatusCode::BAD_REQUEST),
            },
            _ => status(StatusCode::NOT_FOUND),
        }
    }

    /// The next build of the push that a run is of: what it needs to know, a line each.
    async fn hand_out(&self, request: &Request<Incoming>) -> Response<Body> {
        let header = |name| request.headers().get(name).and_then(|v: &HeaderValue| v.to_str().ok()).unwrap_or_default();
        let token = header(AUTHORIZATION).strip_prefix("Bearer ").unwrap_or_default();
        let push = match self.0.runs.of(token, &format!("https://{}", header(HOST))).await {
            Ok(push) => push,
            Err(e) => return said(StatusCode::UNAUTHORIZED, format!("This server can't take GitHub's word for this run: {e:#}.\n")),
        };
        let machine = place::processor().machine;
        if !request.uri().query().unwrap_or_default().split('&').any(|p| p.strip_prefix("arch=") == Some(machine)) {
            return said(StatusCode::CONFLICT, format!("This server's processor is {machine}: use the workflow as the project's Git settings show it, whose machine has the same.\n"));
        }
        loop {
            let next = {
                let mut waiting = self.0.elsewhere.lock().unwrap();
                let id = waiting.iter().find(|(_, b)| b.push.as_ref() == Some(&push)).map(|(id, _)| id.clone());
                id.and_then(|id| waiting.remove(&id))
            };
            let Some(mut build) = next else { return status(StatusCode::NO_CONTENT) };
            if !self.waits(&build, false).await {
                self.canceled(&build).await;
                continue;
            }
            let claim = Claim { slot: self.free_slot(), key: random_hex(32) };
            (build.begun, build.claim) = (true, Some(claim.clone()));
            if let Err(e) = self.keep(&build).await {
                error!(build = build.deployment(), error = %format!("{e:#}"), "writing down that GitHub builds it");
            }
            info!(build = build.deployment(), slot = claim.slot, "building at GitHub");
            let release = format!("{}/v{v}/forkrail-server-linux-{machine}.tar.gz", std::env::var(RELEASES_ENV).unwrap_or_else(|_| RELEASES.to_owned()).trim_end_matches('/'), v = version());
            let program = tokio::task::spawn_blocking(|| own_sha256().to_owned()).await.unwrap_or_default();
            let lines = [("slot", claim.slot.to_string()), ("key", claim.key.clone()), ("deployment", build.deployment().to_owned()), ("release", release), ("program", program)];
            self.follow(build, claim).await;
            return said(StatusCode::OK, lines.iter().map(|(name, value)| format!("{name} {value}\n")).collect());
        }
    }
}

impl Builds {
    /// A number that no run has, nor had lately.
    fn free_slot(&self) -> u16 {
        let count = SLOTS.len() as u32;
        loop {
            let slot = SLOTS.start() + (self.0.runs.given.fetch_add(1, Ordering::Relaxed) % count) as u16;
            if !self.0.running.lock().unwrap().contains_key(&slot) {
                return slot;
            }
        }
    }
}

/// `request` for `path` below the server's root.
fn with_path(mut request: Request<Incoming>, path: &str) -> Result<Request<Incoming>> {
    let query = request.uri().query().map_or_else(String::new, |q| format!("?{q}"));
    *request.uri_mut() = format!("/{path}{query}").parse()?;
    Ok(request)
}

/// The store's answer to a request signed for it: by its own name for itself, which is signed too.
async fn from_store(mut request: Request<Incoming>) -> Result<Response<Body>> {
    forkrail_common::strip_hop_by_hop(request.headers_mut());
    request.headers_mut().remove(KEY_HEADER);
    request.headers_mut().remove(AUTHORIZATION);
    request.headers_mut().insert(HOST, HeaderValue::from_str(&format!("{HOST_ADDRESS}:{STORE_PORT}"))?);
    let stream = TcpStream::connect((HOST_ADDRESS, STORE_PORT)).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut response = sender.send_request(request).await?;
    forkrail_common::strip_hop_by_hop(response.headers_mut());
    Ok(response.map(|body| body.map_err(Into::into).boxed_unsync()))
}

/// What a build runs on, as one tar file, for a machine that can't have this version's release:
/// one that was never published.
fn pack() -> Response<Body> {
    let (send, receive) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    tokio::task::spawn_blocking(move || {
        let write = || -> std::io::Result<()> {
            let mut tar = tar::Builder::new(std::io::BufWriter::with_capacity(256 << 10, Sender(&send)));
            tar.follow_symlinks(false);
            for name in TAKES {
                tar.append_path_with_name(Path::new(PROGRAMS).join(name), name)?;
            }
            for name in ["os", "build"] {
                pack_folder(&mut tar, &Path::new(BASE).join(name), &Path::new("base").join(name))?;
            }
            std::io::Write::flush(&mut tar.into_inner()?)
        };
        if let Err(e) = write() {
            warn!(error = %e, "packing what a build at GitHub runs on");
            let _ = send.blocking_send(Err(e));
        }
    });
    Response::new(Stream(receive).boxed_unsync())
}

/// The folder and all that's in it, but for what only root may read (`/etc/shadow`): a build is
/// some other user there too.
fn pack_folder(tar: &mut tar::Builder<impl std::io::Write>, from: &Path, name: &Path) -> std::io::Result<()> {
    tar.append_path_with_name(from, name)?;
    let entries = match std::fs::read_dir(from) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let (path, name) = (entry.path(), name.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            pack_folder(tar, &path, &name)?;
        } else {
            match tar.append_path_with_name(&path, &name) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
                done => done?,
            }
        }
    }
    Ok(())
}

/// Writes to a response's body as it's read.
struct Sender<'a>(&'a mpsc::Sender<Result<Bytes, std::io::Error>>);

impl std::io::Write for Sender<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.blocking_send(Ok(Bytes::copy_from_slice(data))).map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Stream(mpsc::Receiver<Result<Bytes, std::io::Error>>);

impl hyper::body::Body for Stream {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|next| next.map(|r| r.map(hyper::body::Frame::data).map_err(Into::into)))
    }
}

/// This program's own SHA-256, by which a run knows this version's release from another.
fn own_sha256() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| std::env::current_exe().and_then(std::fs::read).map(|text| forkrail_common::hex(ring::digest::digest(&ring::digest::SHA256, &text).as_ref())).unwrap_or_default())
}

/// Compared in the same time wherever they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |differs, (a, b)| differs | (a ^ b)) == 0
}

/// A body that's all there.
pub fn whole(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HERE: &str = "https://203.0.113.7:4747";
    const NOW: u64 = 1_798_390_000;

    fn claims() -> Value {
        json!({"iss": ISSUER, "aud": HERE, "exp": NOW + 300, "nbf": NOW - 5, "event_name": "push", "repository_id": "74", "ref": "refs/heads/feature/a", "sha": "0a1b"})
    }

    #[test]
    fn a_run_is_its_repositorys_branchs_and_commits_alone() {
        assert_eq!(push_of(&claims(), ISSUER, HERE, NOW).unwrap(), Push { repo_id: 74, branch: "feature/a".into(), sha: "0a1b".into() });
        for (name, value, why) in [
            ("iss", json!("https://evil.example"), "another than GitHub"),
            ("aud", json!("https://198.51.100.1:4747"), "another server"),
            ("aud", json!(["https://github.com/ada"]), "another server"),
            ("exp", json!(NOW - 61), "time is over"),
            ("exp", Value::Null, "time is over"),
            ("nbf", json!(NOW + 61), "time is over"),
            ("event_name", json!("pull_request"), "only a push"),
            ("event_name", json!("pull_request_target"), "only a push"),
            ("ref", json!("refs/tags/v1"), "of no branch"),
            ("ref", json!("refs/pull/3/merge"), "of no branch"),
            ("repository_id", json!("ada/shop"), "no repository"),
        ] {
            let mut other = claims();
            other[name] = value;
            let said = push_of(&other, ISSUER, HERE, NOW).unwrap_err().to_string();
            assert!(said.contains(why), "{name}: {said}");
        }
    }

    #[test]
    fn a_folder_is_packed_with_its_links_and_empty_folders() {
        let dir = std::env::temp_dir().join(format!("forkrail-pack-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("usr/lib")).unwrap();
        std::fs::create_dir_all(dir.join("proc")).unwrap();
        std::fs::write(dir.join("usr/lib/libc.so"), "elf").unwrap();
        std::os::unix::fs::symlink("usr/lib", dir.join("lib")).unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        tar.follow_symlinks(false);
        pack_folder(&mut tar, &dir, Path::new("base/os")).unwrap();
        let packed = tar.into_inner().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut names: Vec<String> = tar::Archive::new(&packed[..])
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let link = e.link_name().unwrap().map(|to| format!(" -> {}", to.display()));
                format!("{}{}", e.path().unwrap().display(), link.unwrap_or_default()).replace("/ ->", " ->").trim_end_matches('/').to_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["base/os", "base/os/lib -> usr/lib", "base/os/proc", "base/os/usr", "base/os/usr/lib", "base/os/usr/lib/libc.so"]);
    }

    #[tokio::test]
    async fn only_what_githubs_key_signed_counts() {
        // An RSA key made for this test alone; none on a machine without openssl.
        let Ok(made) = std::process::Command::new("openssl").args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-outform", "DER"]).stderr(std::process::Stdio::null()).output() else { return };
        // Either form, as this openssl writes it.
        let pair = ring::signature::RsaKeyPair::from_pkcs8(&made.stdout).or_else(|_| ring::signature::RsaKeyPair::from_der(&made.stdout)).unwrap();
        let public = pair.public();
        let parts = RsaPublicKeyComponents::<Vec<u8>>::from(public);
        let set = json!({"keys": [{"kty": "RSA", "kid": "one", "alg": "RS256", "n": URL_SAFE_NO_PAD.encode(&parts.n), "e": URL_SAFE_NO_PAD.encode(&parts.e)}, {"kty": "EC", "kid": "two"}]});
        let runs = Runs { issuer: ISSUER.into(), keys: tokio::sync::Mutex::new(Keys { asked: Some(Instant::now()), keys: keys_in(&set) }), given: AtomicU32::new(0) };
        let token = |head: Value, claims: &Value| {
            let text = format!("{}.{}", URL_SAFE_NO_PAD.encode(head.to_string()), URL_SAFE_NO_PAD.encode(claims.to_string()));
            let mut signature = vec![0; public.modulus_len()];
            pair.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), text.as_bytes(), &mut signature).unwrap();
            format!("{text}.{}", URL_SAFE_NO_PAD.encode(signature))
        };
        let now = now_ms() / 1000;
        let mut mine = claims();
        (mine["exp"], mine["nbf"]) = (json!(now + 300), json!(now));
        let good = token(json!({"alg": "RS256", "kid": "one"}), &mine);
        assert_eq!(runs.of(&good, HERE).await.unwrap().repo_id, 74);
        // Another's claims under this signature.
        mine["repository_id"] = "75".into();
        let (head, rest) = good.split_once('.').unwrap();
        let forged = format!("{head}.{}.{}", URL_SAFE_NO_PAD.encode(mine.to_string()), rest.split_once('.').unwrap().1);
        assert!(runs.of(&forged, HERE).await.unwrap_err().to_string().contains("didn't sign"));
        for (head, why) in [(json!({"alg": "none", "kid": "one"}), "another way"), (json!({"alg": "HS256", "kid": "one"}), "another way"), (json!({"alg": "RS256", "kid": "three"}), "no such key"), (json!({"alg": "RS256"}), "no key")] {
            assert!(runs.of(&token(head, &mine), HERE).await.unwrap_err().to_string().contains(why), "{why}");
        }
        for nothing in ["", "a.b", "a.b.c.d", "..", "e30.e30."] {
            assert!(runs.of(nothing, HERE).await.is_err());
        }
    }

    #[test]
    fn keys_are_compared_whole() {
        assert!(same(b"ab", b"ab") && !same(b"ab", b"ac") && !same(b"ab", b"a") && !same(b"ab", b""));
    }

    /// The numbers of builds elsewhere are no box's.
    #[test]
    fn a_run_is_no_box() {
        assert!(*SLOTS.start() > forkrail_common::boxes::MAX_SLOT);
    }
}
