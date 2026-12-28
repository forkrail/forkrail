//! `forkrail-builder`: the install's builder, a Lambda function run from a container image with
//! Node 24, Python 3.13 and forkrail on Lambda's own Amazon Linux 2023 (deploy/aws/builder.sh,
//! deploy/install/builder.yaml). Each invocation builds one deployment (forkrail_cli::builder):
//! the control function or the CLI sends it, asynchronously, and Lambda reports how it ended to the
//! builds topic, which the control function publishes from (forkrail_cli::remote).
//!
//! Its role has no rights over the install: everything it reads and writes is through the URLs the
//! job brings, presigned for this build alone. It writes no CloudWatch logs; its lines go to the
//! deployment's build log.
//!
//! `forkrail-builder --job FILE` runs one job from a file and prints the outcome, for tests away
//! from Lambda (with FORKRAIL_BUILDER_ROOT set to a folder of its own).
//!
//! `forkrail-builder tool NAME`, in a server's build box, has the server fetch a tool that it
//! hasn't got yet (`fetch`).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;

use forkrail_cli::builder::{Builder, ROOT_ENV};
use forkrail_cli::remote::{FIRST_FETCH, Job};
use forkrail_cli::state::now_ms;
use forkrail_common::boxes::{BUILD_API_PORT, HOST_ADDRESS, TOOLS_PATH};
use forkrail_common::own_cert;
use lambda_runtime::{Error, LambdaEvent, service_fn};

/// A job from a file gets Lambda's 15 minutes.
const LOCAL_DEADLINE_MS: u64 = 15 * 60 * 1000;

fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [command, name] = args.as_slice()
        && command == "tool"
    {
        if let Err(why) = fetch(name) {
            eprintln!("{why}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // The project's code runs as this process's user: none of its /proc files (`environ` keeps
    // Lambda's keys for the role whatever is unset below; `mem`) may be read by it. A build's
    // processes, started by exec, are dumpable again.
    #[cfg(target_os = "linux")]
    // SAFETY: a plain syscall on this process.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        eprintln!("couldn't make the builder undumpable: {}", std::io::Error::last_os_error());
    }
    // Lambda starts this process with umask 002, so the folders a build makes would be writable
    // by the group, and some tools refuse such folders for their caches (@swc/core 1.16, which the
    // `workflow` package brings in, refuses XDG_CACHE_HOME and TMPDIR). 022 is what a build gets
    // on a developer's machine and in other CI.
    #[cfg(unix)]
    // SAFETY: a plain syscall on this process, before any thread starts.
    unsafe {
        libc::umask(0o022);
    }
    let root = std::env::var_os(ROOT_ENV).map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    // Where the project's tools keep their files (npm's cache, pip's, forkrail's own): all in the
    // scratch folder, the only one Lambda lets anything write to.
    // On a server that vouches for itself, a build takes its word too (`own_cert.rs`): Next.js, say,
    // reads an app's files and settings while it makes the pages.
    let trust = match std::env::var(own_cert::ENV) {
        // Not in `root`, which each build finds empty.
        Ok(cert) => own_cert::trust(&cert, &std::env::temp_dir())?,
        Err(_) => Vec::new(),
    };
    // SAFETY: set before the runtime starts, while this is the only thread.
    unsafe {
        std::env::remove_var(own_cert::ENV);
        for (name, value) in trust {
            std::env::set_var(name, value);
        }
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("XDG_CACHE_HOME", root.join("cache"));
        std::env::set_var("TMPDIR", root.join("tmp"));
        std::env::set_var("npm_config_update_notifier", "false");
        std::env::set_var("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0");
        // The role's keys: the builder reads and writes through presigned URLs and has no use for
        // them, and every process it starts would inherit them (Lambda reports the end itself).
        for key in ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN", "AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_CONTAINER_AUTHORIZATION_TOKEN"] {
            std::env::remove_var(key);
        }
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve(root))
}

/// Have the server fetch the tool `name` (`crates/server/src/tools.rs`), saying so in the build's
/// log. The scripts that stand for the tools run this (deploy/server/base.py), so it's any build's
/// to ask: the server knows which there are.
fn fetch(name: &str) -> Result<(), String> {
    let ask = |method: &str| -> std::io::Result<(u16, String)> {
        let mut server = TcpStream::connect((HOST_ADDRESS, BUILD_API_PORT))?;
        // It closes the connection after its answer, as HTTP/1.0 says.
        write!(server, "{method} {TOOLS_PATH}{name} HTTP/1.0\r\nContent-Length: 0\r\n\r\n")?;
        let mut answer = String::new();
        server.read_to_string(&mut answer)?;
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((status, body.to_owned()))
    };
    let failed = |e: std::io::Error| format!("{name} couldn't be fetched: {e}");
    if let (200, what) = ask("GET").map_err(failed)? {
        eprintln!("Fetching {what}{FIRST_FETCH}");
    }
    match ask("POST").map_err(failed)? {
        (204, _) => Ok(()),
        (_, why) if !why.is_empty() => Err(why),
        (status, _) => Err(format!("{name} couldn't be fetched: the server answered {status}")),
    }
}

async fn serve(root: PathBuf) -> Result<(), Error> {
    let bootstrap = std::env::var_os("FORKRAIL_BOOTSTRAP").map_or_else(|| PathBuf::from("/opt/forkrail/forkrail-runtime"), PathBuf::from);
    let python = std::env::var("FORKRAIL_PYTHON").unwrap_or_else(|_| "python3.13".to_owned());
    let builder: &'static Builder = Box::leak(Box::new(Builder::new(root, bootstrap, python)?));

    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, path] = args.as_slice()
        && flag == "--job"
    {
        let job: Job = serde_json::from_slice(&std::fs::read(path)?)?;
        let outcome = builder.run(job, now_ms() + LOCAL_DEADLINE_MS).await;
        println!("{}", serde_json::to_string_pretty(&outcome)?);
        return Ok(());
    }
    lambda_runtime::run(service_fn(move |event: LambdaEvent<Job>| async move {
        let deadline = event.context.deadline;
        Ok::<_, Error>(builder.run(event.payload, deadline).await)
    }))
    .await
}
