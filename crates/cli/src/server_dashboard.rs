//! The dashboard of a server of one's own. It comes built in the release (deploy/server/web.sh), and
//! setup.sh puts it online with `forkrail own-dashboard FILE` once forkrail runs: a deployment like
//! any other, which can be rolled back, and has its port from the first moment
//! (`forkrail_common::ports`).

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use forkrail_common::install::{DASHBOARD_PROJECT, ROUTES_KEY};
use forkrail_common::routes::{Routes, private_base};
use serde::{Deserialize, Serialize};

use crate::build::Build;
use crate::deploy::{self, Ctx, PreviewEnv};
use crate::domains;
use crate::install::{download, release::sha256_file, steps, upgrade};
use crate::package::TempDir;
use crate::project::{self, Change};
use crate::protection;
use crate::publish::{self, Destination, Files};
use crate::state::Via;

/// Which release's dashboard was last put online here.
const BROUGHT_KEY: &str = "state/server-dashboard.json";

/// What its box may take. It's in use now and then, by a few people.
const MEMORY_MB: u32 = 512;

#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
struct Brought {
    /// Of the release's file.
    sha256: String,
    deployment: String,
    version: String,
    /// The server's domain, once the dashboard was given it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
}

/// Put the release's dashboard, a built one in a .tar.gz, online, at the server's own domain too. One
/// that was brought before stays as it is, also when its owner has gone back to an older one or put
/// their own in its place.
pub async fn put(mut ctx: Ctx, tarball: &Path) -> Result<()> {
    if !crate::place::on_server() {
        bail!("this is for a server of your own: its setup runs it there");
    }
    // While `forkrail upgrade` runs setup.sh, nobody else's dashboard goes live (`upgrade::dashboard_taken`).
    ctx.upgrading = true;
    let ctx = &ctx;
    let base = ctx.store.settings().await?.base_domain;
    let host = format!("{DASHBOARD_PROJECT}.{base}");
    let online = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.is_some_and(|r| r.hosts.contains_key(&host));
    let before = ctx.store.get_value::<Brought>(BROUGHT_KEY).await?.unwrap_or_default();
    let mut now = before.clone();
    now.sha256 = sha256_file(tarball)?;
    if !online || before.sha256 != now.sha256 {
        now.deployment = publish(ctx, tarball, !online).await?;
        download::version().clone_into(&mut now.version);
    }
    now.domain = domain(ctx, &base, before.domain).await?;
    ctx.store.put_bytes(BROUGHT_KEY, serde_json::to_vec_pretty(&now)?, "application/json").await?;
    // Who may open a protected deployment signs in here, at the address it has now.
    let settings = ctx.store.settings().await?;
    protection::setup(ctx, Some(settings.dashboard.clone().unwrap_or_else(|| settings.url(&host))), false).await?;
    upgrade::record_server(ctx).await
}

async fn publish(ctx: &Ctx, tarball: &Path, first: bool) -> Result<String> {
    let started = Instant::now();
    let scratch = TempDir::new("dashboard")?;
    let dir = steps::unpack(tarball, scratch.path()).with_context(|| format!("unpacking {}", tarball.display()))?;
    steps::fresh_build(&dir, "forkrail")?;
    let build = Build::read(&dir)?;
    if build.project != DASHBOARD_PROJECT {
        bail!("{} holds {}, not the dashboard", tarball.display(), build.project);
    }
    // Its memory is the owner's to change afterwards, its role isn't.
    let change = Change { role: Some(Some("forkrail-dashboard".to_owned())), memory_mb: first.then_some(Some(MEMORY_MB)), ..Change::default() };
    project::update(ctx, DASHBOARD_PROJECT, &change, true).await?;
    let dest = Destination::read(ctx, &build.project, build.target, None).await?;
    let published = publish::publish(ctx, &dest, Files::Folder(&dir), &build, &publish::Options::default(), started).await?;
    // The release's goes live also where its project keeps new ones waiting ("Auto-assign custom domains" off).
    if !published.live {
        deploy::promote(ctx, &build.id, PreviewEnv::Refuse, None, Via::Cli).await?;
    }
    Ok(build.id)
}

/// The server's domain itself, `https://apps.example.com`, opens its dashboard, from when it gets
/// that domain. The owner can take it away again, or give it to another project.
async fn domain(ctx: &Ctx, base: &str, before: Option<String>) -> Result<Option<String>> {
    let now = (!private_base(base)).then(|| base.to_owned());
    if now == before {
        return Ok(now);
    }
    let taken = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default().domains;
    if let Some(old) = before.filter(|old| taken.get(old).is_some_and(|d| d.project == DASHBOARD_PROJECT)) {
        domains::remove(ctx, &old).await?;
    }
    if let Some(name) = now.as_deref().filter(|name| !taken.contains_key(*name)) {
        domains::add(ctx, name, DASHBOARD_PROJECT, None, None, Some("forkrail")).await?;
    }
    Ok(now)
}
