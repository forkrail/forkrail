//! A project's disk on a server of one's own: a folder, `/data` (and `FORKRAIL_DISK`, which says
//! so), whose files its production keeps across deploys, restarts and copies, for SQLite and
//! whatever else an app writes itself. Its previews share a small one of their own.
//!
//! The helper makes it (`crates/helper/src/disk.rs`) and gives it to every box of a deployment whose
//! entry in the routing table says that it has one (`Deployment::disk`).

use std::path::Path;

use anyhow::{Context, Result, bail};
use forkrail_common::boxes::{self, DISK_FOLDER, DiskUse, Job, PREVIEWS_GB};

use crate::deploy::{Ctx, warn};
use crate::state::{Project, project_key};

/// The helper listens there on the server itself. A command that reaches a server's store from
/// elsewhere has none, and leaves the making to the first box that needs it.
fn helper() -> Option<&'static Path> {
    Some(Path::new(boxes::SOCKET)).filter(|s| s.exists())
}

/// Make the project's disk, or make it larger.
pub async fn make(ctx: &Ctx, project: &str, gb: u32) -> Result<()> {
    // One that was turned off is there still.
    let there = all().await?.into_iter().find(|d| d.name == project).map(|d| d.gb);
    let has = there.or(ctx.store.get_value::<Project>(&project_key(project)).await?.and_then(|p| p.disk_gb));
    if let Some(has) = has.filter(|has| *has > gb) {
        bail!("{project}'s disk has {has} GB, and a disk only gets larger");
    }
    let Some(helper) = helper() else { return Ok(()) };
    boxes::ask(helper, &Job::MakeDisk(boxes::disk(project, true, gb))).await.map(drop).map_err(anyhow::Error::msg).context("no disk was made")
}

/// Every deployment of the project gets it, or gets none from now on: the router starts their
/// apps again with it, and requests under way finish where they are.
pub async fn follow(ctx: &Ctx, project: &str, gb: Option<u32>) -> Result<()> {
    crate::edge::update_routes(ctx, |routes| {
        let mut routes = routes.unwrap_or_default();
        for d in routes.deployments.values_mut().filter(|d| d.project == project) {
            d.disk_gb = gb;
        }
        routes.validate().map_err(anyhow::Error::msg)?;
        Ok(routes)
    })
    .await?;
    Ok(())
}

/// A deleted project's go with it.
pub async fn remove(project: &str) {
    let Some(helper) = helper() else { return };
    for production in [true, false] {
        let name = boxes::disk_name(project, production);
        if let Err(e) = boxes::ask(helper, &Job::RemoveDisk { name: name.clone() }).await {
            warn(&format!("the disk {name} is still there: {e}"));
        }
    }
}

/// Every disk of the server's, and how full; none from elsewhere.
pub async fn all() -> Result<Vec<DiskUse>> {
    Ok(all_and_room().await?.0)
}

/// `all`, and how many GB the server has for making them larger.
pub async fn all_and_room() -> Result<(Vec<DiskUse>, u64)> {
    match helper() {
        Some(helper) => boxes::ask(helper, &Job::Disks {}).await.map(|answer| (answer.disks, answer.disk_room_gb)).map_err(anyhow::Error::msg),
        None => Ok((Vec::new(), 0)),
    }
}

pub fn words(gb: Option<u32>) -> String {
    match gb {
        Some(gb) => format!("{gb} GB at {DISK_FOLDER}, whose files stay across deploys (previews share one of {} GB)", gb.min(PREVIEWS_GB)),
        None => "none (what an app writes goes with its next start)".to_owned(),
    }
}

/// `10`, `10GB`, or `off`.
pub fn parse(value: &str) -> Result<Option<u32>, String> {
    let value = value.trim().to_ascii_lowercase();
    if ["off", "none", "default"].contains(&value.as_str()) {
        return Ok(None);
    }
    let digits = ["gb", "gib", "g"].iter().find_map(|unit| value.strip_suffix(unit)).unwrap_or(&value);
    digits.trim().parse().map(Some).map_err(|_| "a number of GB, such as 10, or off".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_in_gb() {
        assert_eq!((parse("10"), parse("20GB"), parse(" 5 g "), parse("off")), (Ok(Some(10)), Ok(Some(20)), Ok(Some(5)), Ok(None)));
        for bad in ["", "ten", "10 MB", "-1", "1.5"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
