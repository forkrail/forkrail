//! `forkrail-server`: what a server of one's own has in place of AWS and of the control function,
//! in one process, run as a user of its own (`forkrail-control`), which alone can read its files:
//!
//! - the store (`crates/local`): S3, DynamoDB, SSM, KMS, SQS, Scheduler and Lambda as far as
//!   forkrail uses them, for the router, the dashboard and this process itself;
//! - control (`crates/control`), called through the store as the dashboard calls its function, and
//!   by the queues and the clock that call it on AWS (`functions.rs`);
//! - the log store (`logs.rs`), and the server's own numbers in it (`metrics.rs`);
//! - the builds, one after another, each in a locked box of its own (`builds.rs`), and the tools
//!   that only some of them need (`tools.rs`); or on GitHub's machines (`github.rs`), where this
//!   program is what answers a build in this server's name (`forkrail-server on-github`, `runner.rs`).
//!
//! - the backups, and bringing one back (`backup/`, `forkrail-server restore`);
//! - the databases on the server's own Postgres (`postgres.rs`);
//! - connecting the server to Forkrail Cloud, for whoever wants that (`cloud.rs`), and the projects
//!   that Cloud puts here then (`cloud_projects.rs`).
//!
//! What has to be in the store is put there at each start (`setup.rs`), so a new version brings
//! what it needs with it.
//!
//! Its settings are in its environment (`Config`). The internet doesn't reach it: the router is
//! what listens there.

mod backup;
mod builds;
mod care;
mod cloud;
mod cloud_projects;
mod functions;
mod github;
mod logs;
mod metrics;
mod notify;
mod postgres;
mod room;
mod runner;
mod setup;
mod tools;
mod turns;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use forkrail_cli::deploy::Ctx;
use forkrail_cli::place;
use forkrail_common::boxes::{DISK_FOR_BACKUPS, HOST_ADDRESS, LOGS_PORT, SOCKET, STORE_PORT, TOOLS};
use forkrail_common::kept;
use forkrail_local::{Access, Part, Store};
use forkrail_logs::Limits;
use tokio::net::TcpListener;
use tracing::{info, warn};

/// The region this install says it's in. Nothing of AWS's is asked in it: what names a region
/// (a deployment's functions, the variable apps read) needs one that exists.
const REGION: &str = "us-east-1";
/// How long the boxes' network may take to be there at the start: the helper makes it.
const NETWORK_WAIT: Duration = Duration::from_secs(30);

struct Config {
    data: PathBuf,
    /// The store's address, which builds' boxes use too.
    listen: SocketAddr,
    /// The parts' key pairs.
    keys: Vec<(Part, String, String)>,
    /// The domain that deployments get names under, and the server's public address, where they
    /// have ports while that's a private one.
    base_domain: String,
    address: Option<IpAddr>,
    logs: logs::Settings,
    /// What the router calls itself on its rows there.
    router: String,
    builds: builds::Settings,
    /// The release's list of the tools it doesn't bring, and where they are when that's elsewhere.
    tools: PathBuf,
    tools_from: Option<String>,
}

impl Config {
    fn from_env() -> Result<Self> {
        let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let need = |name: &str| set(name).with_context(|| format!("{name} isn't set"));
        let number = |name: &str, default: u32| set(name).map_or(Ok(default), |v| v.parse().with_context(|| format!("{name} isn't a number: {v:?}")));
        let keys = [(Part::Control, "CONTROL"), (Part::Router, "ROUTER"), (Part::Dashboard, "DASHBOARD")];
        let keys = keys.into_iter().map(|(part, name)| Ok((part, need(&format!("FORKRAIL_{name}_KEY_ID"))?, need(&format!("FORKRAIL_{name}_KEY"))?)));
        let meminfo = std::fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
        let address = set("FORKRAIL_ADDRESS").map(|a| a.parse().with_context(|| format!("FORKRAIL_ADDRESS: {a:?}"))).transpose()?;
        Ok(Self {
            data: set("FORKRAIL_DATA").map_or_else(|| "/var/lib/forkrail".into(), Into::into),
            listen: match set("FORKRAIL_STORE_LISTEN") {
                Some(address) => address.parse().with_context(|| format!("FORKRAIL_STORE_LISTEN: {address:?}"))?,
                None => (HOST_ADDRESS, STORE_PORT).into(),
            },
            keys: keys.collect::<Result<_>>()?,
            base_domain: need("FORKRAIL_BASE_DOMAIN")?,
            address,
            logs: logs::Settings {
                listen: match set("FORKRAIL_LOGS_LISTEN") {
                    Some(address) => address.parse().with_context(|| format!("FORKRAIL_LOGS_LISTEN: {address:?}"))?,
                    None => (HOST_ADDRESS, LOGS_PORT).into(),
                },
                key: need("FORKRAIL_LOGS_KEY")?,
                limits: Limits { days: number("FORKRAIL_LOGS_DAYS", 30)?.clamp(1, 400).into(), bytes: u64::from(number("FORKRAIL_LOGS_GB", 5)?.max(1)) << 30 },
            },
            router: set("FORKRAIL_ROUTER_ID").unwrap_or_else(|| "server".into()),
            builds: builds::Settings {
                helper: set("FORKRAIL_HELPER").map_or_else(|| SOCKET.into(), Into::into),
                memory_mb: match number("FORKRAIL_BUILD_MEMORY_MB", 0)? {
                    0 => builds::memory_for(&meminfo),
                    mb => mb,
                },
                server: turns::Server {
                    processors: std::thread::available_parallelism().map_or(1, |n| u16::try_from(n.get()).unwrap_or(u16::MAX)),
                    memory_mb: turns::meminfo_mb(&meminfo, "MemTotal"),
                },
                time: Duration::from_secs(60 * u64::from(number("FORKRAIL_BUILD_MINUTES", 30)?.clamp(2, 40))),
                address,
            },
            tools: set("FORKRAIL_TOOLS_LIST").map_or_else(|| "/usr/local/lib/forkrail/tools.json".into(), Into::into),
            tools_from: set("FORKRAIL_TOOLS_FROM"),
        })
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).with_ansi(false).init();
    // What this process does is a server's, not AWS's (`forkrail_cli::place`).
    // SAFETY: the only thread there is.
    unsafe { std::env::set_var(place::SERVER_ENV, "1") };
    if let [command, server, claim, folder] = &std::env::args().skip(1).collect::<Vec<_>>()[..]
        && command == "on-github"
    {
        return runner::run(server, claim.as_ref(), folder.as_ref());
    }
    // As the user of a project's disk, or of Postgres, whose files these are (the helper's `pipe.rs`).
    match std::env::args().nth(1).as_deref() {
        Some("disk-out") => return backup::disk::write_out(DISK_FOR_BACKUPS.as_ref(), std::io::stdout().lock()),
        Some("postgres-certificate") => return postgres::certificate(DISK_FOR_BACKUPS.as_ref()),
        Some("disk-in") => return backup::disk::read_in(std::io::stdin().lock(), DISK_FOR_BACKUPS.as_ref()),
        _ => {}
    }
    // Deploys and copies call deep, and without room for it the whole process would end. What isn't
    // used of it costs nothing.
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build()?;
    if let [command, store, code] = &std::env::args().skip(1).collect::<Vec<_>>()[..]
        && command == "restore"
    {
        return runtime.block_on(backup::restore::run(store.as_ref(), code.as_ref()));
    }
    runtime.block_on(run(Config::from_env()?))
}

async fn run(config: Config) -> Result<()> {
    let store = Store::open(&config.data.join("store"), &config.data.join("deployments")).map_err(anyhow::Error::msg)?;
    let listener = listen(config.listen).await?;
    let (id, secret) = config.keys.iter().find(|(part, ..)| *part == Part::Control).map(|(_, id, secret)| (id.clone(), secret.clone())).expect("control's keys");
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(forkrail_local::serve(listener, store.clone(), Arc::new(Access::new(config.keys)), stopping));

    let aws = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(REGION))
        .endpoint_url(format!("http://{}", config.listen))
        .credentials_provider(aws_credential_types::Credentials::new(id, secret, None, None, "forkrail"))
        .load()
        .await;
    let ctx: &'static Ctx = Box::leak(Box::new(Ctx::connect(aws, REGION, None).await?));
    setup::ensure(ctx, &config.base_domain, config.address).await?;
    tokio::spawn(forkrail_local::keep(store.clone(), setup::expiries(ctx)));
    let (logs, answering) = logs::start(ctx, &config.data.join("logs"), config.logs).await.context("the log store")?;
    let backups = backup::Backups::start(ctx, store.clone(), config.data.join("store"), config.base_domain, config.address.map(|a| a.to_string()), config.router.clone());
    tokio::spawn(care::start(ctx, config.data.clone()));
    let data = config.data.clone();
    tokio::spawn(metrics::start(logs.clone(), REGION, config.router, config.data));

    let tools = Arc::new(tools::Tools::open(TOOLS.as_ref(), &config.tools, config.tools_from)?);
    let postgres = postgres::Postgres::start(config.builds.helper.clone(), tools.clone());
    let builds = builds::Builds::start(ctx, logs.clone(), tools.clone(), config.builds).await?;
    let notify = notify::Notify::new(ctx, store.clone());
    let rooms = room::Rooms::new(store.clone(), data, postgres.clone());
    let _ = store.functions.set(Box::new(functions::Own { ctx, builds, tools: tools.clone(), backups, postgres, notify: notify.clone(), rooms }));
    let unpacked = store.clone();
    tokio::spawn(async move {
        match forkrail_local::unpack_missing(&unpacked).await {
            Ok(missing) => missing.iter().for_each(|m| warn!(version = m, "a version's code is gone")),
            Err(e) => warn!(error = e.message, "looking for versions without their code"),
        }
    });
    tokio::spawn(async move {
        // Deployments from before an upgrade may need what the base no longer brings.
        let mut again = Duration::from_secs(30);
        while !tools.renew(&forkrail_local::runtimes(&store).await).await {
            tokio::time::sleep(again).await;
            again = (again * 2).min(Duration::from_secs(3600));
        }
    });
    functions::start(ctx, notify);
    forkrail_common::service::give_memory_back();
    info!(address = %config.listen, "ready");
    forkrail_common::service::ready();
    kept::forget_rest(|_| true);
    // It ends when it's told to: what's under way in the store is a transaction, and the log store
    // has less to read at the next start. Who comes from now on is the next one's.
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?.recv().await;
    stop.send_replace(true);
    answering.abort();
    let closed = tokio::task::spawn_blocking(move || logs.close());
    let _ = serving.await;
    closed.await?;
    std::process::exit(0);
}

/// Listen on the boxes' network, which the helper makes and may still be making. The socket outlives
/// this process (`kept`): who asks while it restarts, a visitor's file say, waits for the next.
pub async fn listen(address: SocketAddr) -> Result<TcpListener> {
    if let Some(socket) = kept::take(address) {
        socket.set_nonblocking(true)?;
        return Ok(TcpListener::from_std(socket)?);
    }
    let until = tokio::time::Instant::now() + NETWORK_WAIT;
    loop {
        match TcpListener::bind(address).await {
            Ok(listener) => {
                kept::keep(address, &listener);
                return Ok(listener);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable && tokio::time::Instant::now() < until => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => return Err(e).with_context(|| format!("listening on {address}")),
        }
    }
}
