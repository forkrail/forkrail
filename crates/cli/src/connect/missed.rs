//! What GitHub told the install's app while nobody answered. GitHub sends each event once: a push
//! made while a server restarts or is off would never deploy. It keeps what became of each delivery
//! though, so a server looks through the last ones after a start and every few minutes, and has
//! GitHub send again what no answer came for, where that still says something new:
//!
//! - a push whose commit is still its branch's newest and has no deployment (an answer that came too
//!   late counts as none for GitHub, and the push was taken all the same);
//! - a deleted branch that is still gone;
//! - an opened pull request.

use std::collections::{BTreeMap, HashSet};

use forkrail_common::install::PROJECTS_PREFIX;

use super::*;
use crate::deploy::log;
use crate::state::parse_rfc3339_ms;

/// Older than this, a delivery is history.
const LAST_MS: u64 = 24 * 60 * 60 * 1000;
/// How often one is sent in all.
const MOST: usize = 4;

/// One delivery, as GitHub lists it: sent again it's another with the same `guid`.
#[derive(Debug, Clone, Deserialize)]
struct Delivery {
    id: u64,
    guid: String,
    delivered_at: String,
    /// None, or 0, when there was no answer at all.
    #[serde(default)]
    status_code: Option<u16>,
    event: String,
}

/// Those of `list` that nobody has taken, one for each event.
fn untaken(list: Vec<Delivery>, now_ms: u64) -> Vec<Delivery> {
    let mut events: BTreeMap<String, Vec<Delivery>> = BTreeMap::new();
    for delivery in list {
        events.entry(delivery.guid.clone()).or_default().push(delivery);
    }
    let recent = |d: &Delivery| parse_rfc3339_ms(&d.delivered_at).is_some_and(|at| now_ms.saturating_sub(at) < LAST_MS);
    let missed = |tries: &Vec<Delivery>| tries.len() < MOST && tries.iter().all(|d| !d.status_code.is_some_and(|code| (200..400).contains(&code)) && recent(d));
    let mut events: Vec<Delivery> = events.into_values().filter(missed).filter_map(|tries| tries.into_iter().next()).filter(|d| matches!(d.event.as_str(), "push" | "delete" | "pull_request")).collect();
    // In the order they happened.
    events.sort_by_key(|d| d.id);
    events
}

/// Have GitHub send again what was missed; how many. `seen` are the events there's nothing more to
/// do about.
pub async fn resend(ctx: &Ctx, seen: &mut HashSet<String>) -> Result<usize> {
    if github::read_app(&Secrets::new(ctx)).await?.is_none() {
        return Ok(0);
    }
    let api = Api::connect(ctx).await?;
    let list: Vec<Delivery> = api.call(Method::GET, "/app/hook/deliveries?per_page=100", &api.jwt()?, None).await.context("listing what GitHub sent")?;
    let listed: HashSet<String> = list.iter().map(|d| d.guid.clone()).collect();
    seen.retain(|guid| listed.contains(guid));
    let mut sent = 0;
    for delivery in untaken(list, now_ms()) {
        if seen.contains(&delivery.guid) {
            continue;
        }
        if !api.still_new(ctx, &delivery).await? {
            seen.insert(delivery.guid);
            continue;
        }
        let _: Value = api.call(Method::POST, &format!("/app/hook/deliveries/{}/attempts", delivery.id), &api.jwt()?, None).await.context("asking GitHub to send it again")?;
        log(&format!("a {} that nobody answered: GitHub sends it again", delivery.event.replace('_', " ")));
        sent += 1;
    }
    Ok(sent)
}

/// Where GitHub sends what happens, and where it should: the dashboard's address, which another server
/// has, or this one after it got another. None where they're the same, or without GitHub.
pub async fn elsewhere(ctx: &Ctx) -> Result<Option<(String, String)>> {
    let Some(dashboard) = ctx.store.settings().await?.dashboard else { return Ok(None) };
    if github::read_app(&Secrets::new(ctx)).await?.is_none() {
        return Ok(None);
    }
    let api = Api::connect(ctx).await?;
    let hook: Value = api.call(Method::GET, "/app/hook/config", &api.jwt()?, None).await.context("asking GitHub where it sends what happens")?;
    let (now, here) = (hook["url"].as_str().unwrap_or_default().to_owned(), format!("{}{}", dashboard.trim_end_matches('/'), github::WEBHOOK_PATH));
    Ok((now != here).then_some((now, here)))
}

/// Have GitHub send what happens to `here`.
pub async fn point(ctx: &Ctx, here: &str) -> Result<()> {
    let api = Api::connect(ctx).await?;
    let _: Value = api.call(Method::PATCH, "/app/hook/config", &api.jwt()?, Some(json!({"url": here, "content_type": "json"}))).await.context("telling GitHub where to send what happens")?;
    Ok(())
}

impl Api {
    /// Whether what `delivery` says is still to be done.
    async fn still_new(&self, ctx: &Ctx, delivery: &Delivery) -> Result<bool> {
        let whole: Value = self.call(Method::GET, &format!("/app/hook/deliveries/{}", delivery.id), &self.jwt()?, None).await.context("reading what GitHub sent")?;
        let payload = &whole["request"]["payload"];
        let (Some(repo), Some(installation)) = (payload["repository"]["id"].as_u64(), payload["installation"]["id"].as_u64()) else { return Ok(false) };
        let (branch, after) = match delivery.event.as_str() {
            "push" => match (payload["ref"].as_str().and_then(|r| r.strip_prefix("refs/heads/")), payload["after"].as_str()) {
                (Some(branch), Some(after)) => (branch, Some(after)),
                _ => return Ok(false),
            },
            "delete" if payload["ref_type"] == "branch" => (payload["ref"].as_str().unwrap_or_default(), None),
            "pull_request" => return Ok(matches!(payload["action"].as_str(), Some("opened" | "reopened"))),
            _ => return Ok(false),
        };
        let token = self.token(installation).await?;
        let now = self.commit(&token, repo, &format!("heads/{branch}")).await?;
        let Some(after) = after else { return Ok(now.is_none()) };
        if now.is_none_or(|commit| commit.sha != after) {
            return Ok(false);
        }
        // Taken by every project that's connected to it?
        for key in ctx.store.list(PROJECTS_PREFIX).await? {
            let Some(project) = ctx.store.get_value::<Project>(&key).await? else { continue };
            if project.git.as_ref().is_some_and(|link| link.repo_id == repo) && !deployed(ctx, &project, branch, after).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Whether `project` has a deployment of `branch` at commit `sha`, among its last ones.
async fn deployed(ctx: &Ctx, project: &Project, branch: &str, sha: &str) -> Result<bool> {
    for d in project.deployments.iter().take(BRANCH_LOOKBACK) {
        let record = ctx.store.get_value::<state::DeploymentRecord>(&state::deployment_key(&d.id)).await?;
        if record.and_then(|r| r.git).is_some_and(|git| git.branch == branch && git.full_sha.as_deref() == Some(sha)) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_nobody_took_is_sent_again() {
        let now = parse_rfc3339_ms("2026-12-27T17:00:00Z").unwrap();
        let one = |id: u64, guid: &str, at: &str, status_code: u16, event: &str| Delivery { id, guid: guid.into(), delivered_at: at.into(), status_code: Some(status_code), event: event.into() };
        let list = vec![
            one(9, "refused", "2026-12-27T16:59:00Z", 502, "push"),
            one(8, "later-taken", "2026-12-27T16:58:00Z", 202, "push"),
            one(7, "later-taken", "2026-12-27T16:57:00Z", 503, "push"),
            one(6, "no-answer", "2026-12-27T16:40:00Z", 0, "delete"),
            one(5, "not-ours", "2026-12-27T16:40:00Z", 500, "installation"),
            one(4, "old", "2026-12-26T16:40:00Z", 500, "push"),
            one(3, "tried", "2026-12-27T16:43:00Z", 500, "push"),
            one(2, "tried", "2026-12-27T16:42:00Z", 500, "push"),
            one(1, "tried", "2026-12-27T16:41:00Z", 500, "push"),
            one(0, "tried", "2026-12-27T16:40:00Z", 500, "push"),
        ];
        assert_eq!(untaken(list, now).iter().map(|d| d.guid.as_str()).collect::<Vec<_>>(), ["no-answer", "refused"]);
    }
}
