//! A project being deleted (project.rs) lets go of what was connected to it: Files stores, Edge
//! Configs and databases. Each takes the project off its list, as a disconnect from its page does,
//! and a store's token made for the project stops working at once. The env vars they set go with
//! the project's own, and the stores and databases themselves stay.
//!
//! Without this a deleted project stayed listed as connected, its Files or Edge Config token kept
//! working, and an Edge Config's next change named the deleted project in the routing table again,
//! where a new project of the same name would have read it without being connected.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};

use crate::deploy::{Ctx, log};
use crate::state::project_key;

/// The most projects one daily mend lets go of: more at once would rather be a misread than so many
/// deletes that each stopped half way, so it changes nothing and says so.
const MEND_MAX: usize = 25;

/// Every store and database connected to `project` lets go of it. Runs again as often as the
/// delete does.
pub async fn forget_project(ctx: &Ctx, project: &str) -> Result<()> {
    let files = crate::files::forget_project(ctx, project, None).await.context("disconnecting its Files stores")?;
    let configs = crate::edge_config::forget_project(ctx, project, None).await.context("disconnecting its Edge Configs")?;
    let databases = crate::databases::forget_project(ctx, project, None).await.context("disconnecting its databases")?;
    for (what, ids) in [("Files store", &files), ("Edge Config", &configs), ("database", &databases)] {
        if !ids.is_empty() {
            log(&format!("Disconnected from {} {what}{}: {}", ids.len(), if ids.len() == 1 { "" } else { "s" }, ids.join(", ")));
        }
    }
    Ok(())
}

/// Connections to projects that don't exist any more, let go of as a delete now does: control's
/// daily run, for those left by a delete from before this or by one that stopped half way.
/// Returns the projects.
pub async fn forget_gone(ctx: &Ctx) -> Result<Vec<String>> {
    let mut named = BTreeSet::new();
    named.extend(crate::files::connected(ctx).await.context("reading the Files stores")?);
    named.extend(crate::edge_config::connected(ctx).await.context("reading the Edge Configs")?);
    named.extend(crate::databases::connected(ctx).await.context("reading the databases")?);
    let mut gone = Vec::new();
    for project in named {
        if !ctx.store.exists(&project_key(&project)).await? {
            gone.push(project);
        }
    }
    if gone.len() > MEND_MAX {
        bail!("{} connected projects read as deleted, more than the {MEND_MAX} one run lets go of: none was ({})", gone.len(), gone.join(", "));
    }
    let mut forgot = Vec::new();
    for project in gone {
        // Read again just before: one made again since keeps its connections.
        if ctx.store.exists(&project_key(&project)).await? {
            continue;
        }
        forget_project(ctx, &project).await?;
        forgot.push(project);
    }
    Ok(forgot)
}
