//! A build for a server on a machine of GitHub's: `forkrail-server on-github SERVER BUILD FILES`,
//! run as root by `runner.sh`, with the lines that the server gave (`github.rs`).
//!
//! The build has here what its box on the server has (the helper's `Kind::Build`), at the same
//! places and addresses: the same files, a user of its own, and forkrail-builder, which asks
//! `HOST_ADDRESS` for its job and for the objects its job's addresses name. Here this program
//! answers there, and asks the server in its turn, with the build's key, which the build never
//! sees. A server that restarts meanwhile is asked again until it's back.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use forkrail_cli::fetch::Http;
use forkrail_cli::on_github::PATH;
use forkrail_common::boxes::{BUILD_API_PORT, BUILD_FOLDER, HOST_ADDRESS, RUNTIME_FOR_PACKAGES, STORE_PORT, TOOLS_IN_BUILD, TOOLS_PATH};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{CONTENT_LENGTH, HOST, USER_AGENT};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

use crate::builds::{API, Body, failed, memory_for, said, status, variables};
use crate::github::{ALIVE_EVERY, KEY_HEADER};
use crate::tools::Tools;

/// The build's user and group: nobody's on GitHub's machines.
const USER: u32 = 61_184;
/// How long the server may be away.
const PATIENCE: Duration = Duration::from_secs(150);
/// For one request to it, its body included.
const REQUEST: Duration = Duration::from_secs(600);
/// What the build starts with, as on Lambda.
const BUILDER: &str = "/var/runtime/bootstrap";

pub fn run(server: &str, build: &Path, files: &Path) -> Result<()> {
    let text = std::fs::read_to_string(build).with_context(|| format!("reading {}", build.display()))?;
    let line = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')).map(str::to_owned).with_context(|| format!("the server gave no {name}"));
    let address = format!("{}{PATH}{}", server.trim_end_matches('/'), line("slot")?);
    let root = files.join("root");
    // Before there are other threads, which would keep this one's old view of the files.
    prepare(files, &root)?;
    let tools = Tools::open(&files.join("tools"), &files.join("tools.json"), std::env::var("FORKRAIL_TOOLS_FROM").ok())?;
    let forward = Arc::new(Forward { address, key: line("key")?, http: Http::new()?, tools, asked: AtomicBool::new(false), over: watch::Sender::new(None), gone: Notify::new() });
    let built = tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(forward.serve(&root))?;
    match built {
        true => Ok(()),
        false => bail!("not built: its log in the dashboard says why"),
    }
}

/// Lay out the build's files in `root` from what the server's version brings in `files`.
fn prepare(files: &Path, root: &Path) -> Result<()> {
    let (scratch, tmp, tools) = (files.join("scratch"), files.join("tmp"), files.join("tools"));
    for old in [&scratch, &tmp] {
        let _ = std::fs::remove_dir_all(old);
    }
    for folder in [root, &scratch, &tmp, &tools] {
        std::fs::create_dir_all(folder).with_context(|| format!("making {}", folder.display()))?;
    }
    for own in [&scratch, &tmp] {
        std::os::unix::fs::chown(own, Some(USER), Some(USER))?;
    }
    // This program's own view of the files from here on: what's mounted is gone with it.
    // SAFETY: plain syscalls; there's one thread.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(std::io::Error::last_os_error()).context("a view of the files of its own");
    }
    mount("none", "/", None, libc::MS_REC | libc::MS_PRIVATE)?;
    let base = files.join("base");
    let within = |path: &str| root.join(path.trim_start_matches('/'));
    // Nothing of these is the build's to change.
    for (from, to) in [
        (base.join("os"), root.to_owned()),
        (base.join("build/lang"), within("/var/lang")),
        (base.join("build/opt"), within("/opt")),
        (tools, within(TOOLS_IN_BUILD)),
        (files.join("forkrail-builder"), within(BUILDER)),
        (files.join("forkrail-runtime"), within(RUNTIME_FOR_PACKAGES)),
        (std::fs::canonicalize("/etc/resolv.conf").context("/etc/resolv.conf")?, within("/etc/resolv.conf")),
        ("/etc/hosts".into(), within("/etc/hosts")),
    ] {
        mount(&from, &to, None, libc::MS_BIND)?;
        mount("none", &to, None, libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID)?;
    }
    mount(&scratch, within(BUILD_FOLDER), None, libc::MS_BIND)?;
    mount(&tmp, within("/tmp"), None, libc::MS_BIND)?;
    mount("/dev", within("/dev"), None, libc::MS_BIND | libc::MS_REC)?;
    mount("proc", within("/proc"), Some("proc"), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC)?;
    // The address that a server's boxes ask at, on this machine alone.
    let address = Command::new("ip").args(["address", "replace", &format!("{HOST_ADDRESS}/32"), "dev", "lo"]).output().context("running ip")?;
    if !address.status.success() {
        bail!("giving this machine the address {HOST_ADDRESS}: {}", String::from_utf8_lossy(&address.stderr).trim());
    }
    Ok(())
}

fn mount(from: impl AsRef<OsStr>, to: impl AsRef<OsStr>, kind: Option<&str>, flags: libc::c_ulong) -> Result<()> {
    let text = |s: &OsStr| CString::new(s.as_bytes()).context("a path with a NUL");
    let (from, to) = (text(from.as_ref())?, text(to.as_ref())?);
    let kind = kind.map(|k| CString::new(k).expect("no NUL"));
    // SAFETY: the strings live through the call, and no data goes with it.
    let done = unsafe { libc::mount(from.as_ptr(), to.as_ptr(), kind.as_ref().map_or(std::ptr::null(), |k| k.as_ptr()), flags, std::ptr::null()) };
    if done != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("mounting {} at {}", from.to_string_lossy(), to.to_string_lossy()));
    }
    Ok(())
}

/// The build's program, to be started in `root` as the build's user.
fn builder(root: &Path, memory_mb: u32) -> Result<tokio::process::Command> {
    let root = CString::new(root.as_os_str().as_bytes())?;
    let mut command = Command::new(BUILDER);
    command.env_clear().envs(variables(memory_mb)).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let folder = CString::new(BUILD_FOLDER)?;
    let enter = move || {
        // SAFETY: plain syscalls between fork and exec, on strings made before.
        let done = unsafe {
            libc::chroot(root.as_ptr()) == 0
                && libc::chdir(folder.as_ptr()) == 0
                && libc::setgroups(0, std::ptr::null()) == 0
                && libc::setgid(USER) == 0
                && libc::setuid(USER) == 0
                && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
                && libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == 0
        };
        if done { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    };
    // SAFETY: `enter` makes syscalls alone.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, enter) };
    Ok(command.into())
}

/// End whatever the build's user still runs.
fn end_all() {
    let mut command = Command::new("true");
    let kill = || {
        // SAFETY: plain syscalls; as that user it reaches nothing of another's.
        unsafe {
            if libc::setuid(USER) == 0 {
                libc::kill(-1, libc::SIGKILL);
            }
        }
        Ok(())
    };
    // SAFETY: `kill` makes syscalls alone.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, kill) };
    let _ = command.status();
}

struct Forward {
    /// Where the server answers for this build.
    address: String,
    key: String,
    http: Http,
    tools: Tools,
    /// The build has asked for its job.
    asked: AtomicBool,
    /// How it went, once the server has heard.
    over: watch::Sender<Option<bool>>,
    /// The server doesn't wait for it any more.
    gone: Notify,
}

impl Forward {
    /// Answer the build in `root` until the server has its answer. Whether it was built.
    async fn serve(self: Arc<Self>, root: &Path) -> Result<bool> {
        for port in [BUILD_API_PORT, STORE_PORT] {
            let listener = TcpListener::bind((HOST_ADDRESS, port)).await.with_context(|| format!("listening on {HOST_ADDRESS}:{port}"))?;
            tokio::spawn(self.clone().listen(listener, port));
        }
        let forward = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ALIVE_EVERY).await;
                let _ = forward.ask(Method::POST, "/alive", Bytes::new(), &[]).await;
            }
        });
        // All of the machine's but what this program and the system need.
        let memory_mb = (2 * memory_for(&std::fs::read_to_string("/proc/meminfo")?)).saturating_sub(1024).max(1024);
        let mut child = builder(root, memory_mb)?.spawn().context("starting the build")?;
        let mut over = self.over.subscribe();
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let answered = async |over: &mut watch::Receiver<Option<bool>>| over.wait_for(Option::is_some).await.is_ok_and(|built| *built == Some(true));
        let built = tokio::select! {
            built = answered(&mut over) => built,
            ended = child.wait() => match tokio::time::timeout(Duration::from_secs(2), answered(&mut over)).await {
                // It answered, and ended before that was heard.
                Ok(built) => built,
                Err(_) => {
                    let how = ended.map_or_else(|e| e.to_string(), |s| s.to_string());
                    self.tell("Runtime.ExitError", &format!("the build's process ended on GitHub's machine ({how}): it may have run out of memory")).await;
                    false
                }
            },
            () = self.gone.notified() => {
                eprintln!("The server ended this build.");
                false
            }
            // GitHub ends a run that was canceled there with these.
            _ = tokio::signal::ctrl_c() => self.canceled().await,
            _ = term.recv() => self.canceled().await,
        };
        end_all();
        Ok(built)
    }

    async fn canceled(&self) -> bool {
        // GitHub waits ten seconds at most.
        let _ = tokio::time::timeout(Duration::from_secs(5), self.tell("Forkrail.Canceled", "its run was canceled at GitHub")).await;
        false
    }

    /// Tell the server that the build ended without an answer.
    async fn tell(&self, kind: &str, message: &str) {
        let _ = self.ask(Method::POST, &format!("/api{API}init/error"), failed(kind, message).to_string().into(), &[]).await;
    }

    async fn listen(self: Arc<Self>, listener: TcpListener, port: u16) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let forward = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let forward = forward.clone();
                    async move { Ok::<_, std::convert::Infallible>(forward.answer(port, request).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
            });
        }
    }

    async fn answer(&self, port: u16, request: Request<Incoming>) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        if port == BUILD_API_PORT {
            if let Some(name) = path.strip_prefix(TOOLS_PATH) {
                return self.tool(&parts.method, name).await;
            }
            // It has one build: after that nothing comes.
            if parts.method == Method::GET && path == format!("{API}invocation/next") && self.asked.swap(true, Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
        }
        let Ok(body) = body.collect().await else { return status(StatusCode::BAD_REQUEST) };
        let body = body.to_bytes();
        // What says something about this connection, not about what's asked.
        let headers: Vec<(&str, &str)> = parts.headers.iter().filter(|(name, _)| ![HOST, USER_AGENT, CONTENT_LENGTH].contains(name)).filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?))).collect();
        let place = if port == STORE_PORT { "store" } else { "api" };
        let ending = port == BUILD_API_PORT && path.starts_with(API) && parts.method == Method::POST;
        let built = path.ends_with("/response") && serde_json::from_slice::<Value>(&body).is_ok_and(|outcome| outcome["ending"] != "failed");
        match self.ask(parts.method.clone(), &format!("/{place}{path}"), body, &headers).await {
            Ok(response) => {
                if ending && response.status().is_success() {
                    let _ = self.over.send_replace(Some(built));
                }
                let mut response = response.map(|body| body.map_err(Into::into).boxed_unsync());
                forkrail_common::strip_hop_by_hop(response.headers_mut());
                response
            }
            Err(e) => said(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        }
    }

    /// Ask the server, again while it doesn't answer: it may be restarting.
    async fn ask(&self, method: Method, path: &str, body: Bytes, headers: &[(&str, &str)]) -> Result<Response<Incoming>> {
        let url = format!("{}{path}", self.address);
        let headers: Vec<(&str, &str)> = headers.iter().copied().chain([(KEY_HEADER, self.key.as_str())]).collect();
        let since = Instant::now();
        loop {
            let sent = (method != Method::GET && method != Method::HEAD).then(|| body.clone());
            let answer = match tokio::time::timeout(REQUEST, self.http.once(method.clone(), &url, sent, &headers)).await {
                Ok(answer) => answer,
                Err(_) => bail!("the server didn't answer in {} s", REQUEST.as_secs()),
            };
            let away = match &answer {
                Ok(response) if response.status() == StatusCode::GONE => {
                    self.gone.notify_one();
                    false
                }
                Ok(response) => matches!(response.status().as_u16(), 502..=504),
                Err(_) => true,
            };
            if !away || since.elapsed() > PATIENCE {
                return answer;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// What `Builds::tool` answers a box, from this machine.
    async fn tool(&self, method: &Method, name: &str) -> Response<Body> {
        match *method {
            Method::GET => match self.tools.missing(name) {
                Some((shows, mb)) => said(StatusCode::OK, format!("{shows} ({mb} MB)")),
                None => status(StatusCode::NO_CONTENT),
            },
            Method::POST => match self.tools.need(name).await {
                Ok(()) => status(StatusCode::NO_CONTENT),
                Err(why) => said(StatusCode::SERVICE_UNAVAILABLE, why),
            },
            _ => status(StatusCode::METHOD_NOT_ALLOWED),
        }
    }
}
