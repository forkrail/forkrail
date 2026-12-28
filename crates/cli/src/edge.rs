//! CloudFront's stored copies of a project's answers, dropped when they must not be served any
//! more (CloudFront in front of the routers, `deploy/aws/cloudfront.sh`).
//!
//! Every answer a router sends out through CloudFront carries tags naming its project and its
//! deployment (`forkrail_common::EDGE_TAG_HEADER`), and CloudFront keeps them with a copy it
//! stores. One call drops every copy under a tag, wherever it is and whatever its URL
//! (CloudFront's invalidation by cache tag, in effect within seconds). So nothing at the edge has
//! to know which projects are paused: there is no list to keep there, to look up on every
//! request, or to outgrow. A router's own answer is the only one.
//!
//! The copies are dropped when a project is paused (CloudFront doesn't ask a router before it
//! serves a stored copy, and serves one that has run out when the router answers an error, so
//! the routers' pause alone wouldn't stop those), when it's resumed (a stored "paused" answer
//! goes) and when it's deleted. Twice each time: at once, and again after [`SETTLE`]. A router
//! reads the routing table within a second or so, and what one that hadn't read it yet answered
//! in between may have been stored after the first call.
//!
//! And whenever the routing table changes in a way that makes a stored copy wrong
//! ([`update_routes`], which every change but a pause goes through, and [`changes`]): a name
//! that now reaches another deployment (a deploy, a promotion, a rollback, a domain moved or
//! removed) drops the copies of the deployment it reached before, and a change of what a
//! project's requests are held to (its firewall, protection, skew protection, routing rules,
//! attack mode) or a purge of everything drops the project's. With CloudFront keeping the
//! routers' answers (the router's `edge_cache.rs`), that is what makes a deploy show at once.
//!
//! The first call is made as soon as the routing table says so ([`Dropping::start`]), before
//! anything else the operation has to do at AWS: on production a pause took 12 to 14 seconds to
//! get through its functions' concurrency in every region, and CloudFront served the stored copy
//! all that time, where the call itself takes effect in one or two. The second
//! ([`Dropping::finish`]) is made once that other work is done.
//!
//! Without a distribution (`Settings::edge_distribution`, or [`DISTRIBUTION_ENV`] for the control
//! function) nothing is called: there's no CloudFront in front. While its cache behaviors store
//! nothing a call drops nothing, and does no harm. CloudFront bills an invalidation by its tags:
//! the first 1,000 a month are free for the account, then $0.005 each.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use aws_sdk_cloudfront::types::{InvalidationBatch, Paths};
use forkrail_common::routes::{ProjectRouting, Routes};

use crate::deploy::Ctx;
use crate::state::ROUTES_KEY;

/// The distribution's id for the control function itself (its stack sets it,
/// `deploy/install/control.yaml`), read before the install's settings: those are a file any CLI
/// rewrites whole, and one older than this field would drop it, and with it every later purge.
pub const DISTRIBUTION_ENV: &str = "FORKRAIL_EDGE_DISTRIBUTION";

/// How long after the first call the second is made: longer than a router takes to read a
/// changed routing table, and than CloudFront takes to apply the first.
pub const SETTLE: Duration = Duration::from_secs(5);

/// CloudFront takes this many paths in one invalidation; more go in further calls.
const BATCH: usize = 1000;

/// Whether `id` reads as a distribution's id (`E3EJPHN80J84ZM`): letters and digits, as
/// CloudFront makes them, and nothing an ARN or a URL could hide in.
pub fn is_distribution_id(id: &str) -> bool {
    (10..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Among tags to drop: every stored copy, whoever's (a change that reaches every project).
pub const ALL: &str = "*";

/// A tag as an invalidation names it: `#` before it marks a tag, not a path. [`ALL`] is the
/// path that matches every copy.
pub fn tag_path(tag: &str) -> String {
    match tag {
        ALL => "/*".to_owned(),
        tag => format!("#{tag}"),
    }
}

/// What every request to a project is held to, apart from which deployment answers: a change
/// of any of it makes a copy stored before it wrong (one the firewall would now refuse, one a
/// visitor must now sign in for, one without skew protection's cookie, one routed by other
/// rules).
fn held_to(p: &ProjectRouting) -> impl PartialEq + '_ {
    (&p.redirects, &p.routing, &p.protection, &p.firewall, &p.mitigations, &p.skew)
}

/// Whether `now` has a purge of everything that `was` hasn't: the routers drop every answer
/// they kept for the project (`forkrail cache purge`), and CloudFront's copies go with them. A
/// purge by tags is the routers' alone: no answer with tags is kept at CloudFront.
fn purged_everything(was: &ProjectRouting, now: &ProjectRouting) -> bool {
    now.purges.iter().any(|p| !p.src_images && p.tags.iter().any(|t| t == forkrail_common::purge::ALL) && !was.purges.contains(p))
}

/// The tags whose stored copies a change of the routing table from `before` to `after` makes
/// wrong (the module's words); [`ALL`] alone when the change reaches every project (the
/// install's own firewall, or protection's defaults and keys). A project's tag stands for its
/// deployments' too.
pub fn changes(before: &Routes, after: &Routes) -> BTreeSet<String> {
    if before.firewall != after.firewall || before.protection != after.protection {
        return [ALL.to_owned()].into();
    }
    let plain = ProjectRouting::default();
    let mut projects: BTreeSet<&str> = BTreeSet::new();
    for (name, was) in &before.projects {
        match after.projects.get(name) {
            Some(now) if held_to(was) == held_to(now) && !purged_everything(was, now) => {}
            _ => {
                projects.insert(name);
            }
        }
    }
    for (name, now) in &after.projects {
        if !before.projects.contains_key(name) && (held_to(now) != held_to(&plain) || purged_everything(&plain, now)) {
            projects.insert(name);
        }
    }
    // A domain that went, changed hands, or now redirects or follows another branch.
    for (domain, was) in &before.domains {
        let now = after.domains.get(domain);
        if now.is_none_or(|now| (&now.project, &now.redirect, &now.branch) != (&was.project, &was.redirect, &was.branch)) {
            projects.insert(&was.project);
            projects.extend(now.map(|now| now.project.as_str()));
        }
    }
    // A name that reaches another deployment now, or none: what the one it reached answered.
    let mut deployments: BTreeSet<&str> = BTreeSet::new();
    deployments.extend(before.hosts.iter().filter(|(host, was)| after.hosts.get(*host) != Some(*was)).map(|(_, was)| was.as_str()));
    deployments.extend(before.deployments.keys().filter(|id| !after.deployments.contains_key(*id)).map(String::as_str));
    let mut tags: BTreeSet<String> = projects.iter().filter(|p| !p.is_empty()).map(|p| forkrail_common::project_tag(p)).collect();
    tags.extend(deployments.into_iter().filter(|id| !before.deployments.get(*id).is_some_and(|d| projects.contains(d.project.as_str()))).map(forkrail_common::deployment_tag));
    tags
}

/// Change the routing table (`Store::update` on it), then drop what the change made wrong at
/// CloudFront ([`changes`]), twice as a pause does. Every change of the table goes through
/// here but a pause's own, which makes its two calls around the rest of its work
/// (`crate::spend::run`). The change stands whatever the calls come to: one that fails is said,
/// and what it would have dropped runs out by itself (a file's copy within minutes; an
/// answer's when the time its app gave it is up).
pub async fn update_routes<F>(ctx: &Ctx, mut change: F) -> Result<Routes>
where
    F: FnMut(Option<Routes>) -> Result<Routes>,
{
    let mut before = None;
    let after = ctx
        .store
        .update::<Routes, _>(ROUTES_KEY, |routes| {
            before = routes.clone();
            let mut routes = change(routes)?;
            forkrail_common::ports::keep(before.as_ref().unwrap_or(&Routes::default()), &mut routes, crate::retention::now());
            Ok(routes)
        })
        .await?;
    let tags = changes(&before.unwrap_or_default(), &after);
    if !tags.is_empty()
        && let Err(e) = Dropping::of(ctx, tags).await.finish(ctx).await
    {
        eprintln!("==> edge: {e:#}");
    }
    Ok(after)
}

/// The projects whose stored copies an operation that paused `paused` and resumed `resumed`
/// should drop: those, and every project it named, whether or not it changed the table (a pause
/// said twice, or one whose first call failed half way, is put right by saying it again).
pub fn changed<'a>(named: impl IntoIterator<Item = &'a str>, paused: &'a [String], resumed: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    named.into_iter().chain(paused.iter().map(String::as_str)).chain(resumed).filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

async fn distribution(env: Option<String>, ctx: &Ctx) -> Result<Option<String>> {
    let set = |s: &String| !s.trim().is_empty();
    match env.filter(set) {
        Some(id) => Ok(Some(id.trim().to_owned())),
        None => Ok(ctx.store.settings().await?.edge_distribution.filter(set)),
    }
}

/// Drop every copy CloudFront stored under `tags`, in one call (or one for each thousand). The
/// ids of the invalidations made; empty when the install has no distribution.
pub async fn drop_tags(ctx: &Ctx, tags: &BTreeSet<String>) -> Result<Vec<String>> {
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let Some(distribution) = distribution(std::env::var(DISTRIBUTION_ENV).ok(), ctx).await? else { return Ok(Vec::new()) };
    let client = aws_sdk_cloudfront::Client::new(&ctx.config);
    let paths: Vec<String> = tags.iter().map(|t| tag_path(t)).collect();
    let mut made = Vec::new();
    for batch in paths.chunks(BATCH) {
        let paths = Paths::builder().quantity(batch.len() as i32).set_items(Some(batch.to_vec())).build().context("the tags to drop")?;
        // Its own reference each time: the same one again is taken as the same request, and a
        // second call must drop what was stored since the first.
        let reference = format!("forkrail-{}", forkrail_common::quick_id());
        let batch = InvalidationBatch::builder().paths(paths).caller_reference(reference).build().context("the invalidation")?;
        let out = client
            .create_invalidation()
            .distribution_id(&distribution)
            .invalidation_batch(batch)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("dropping CloudFront's stored copies ({distribution}): {}", aws_sdk_cloudfront::error::DisplayErrorContext(&e)))?;
        made.extend(out.invalidation().map(|i| i.id().to_owned()));
    }
    Ok(made)
}

/// How much of [`SETTLE`] is still to wait when `since` has gone by since the first call.
fn settle_left(since: Duration) -> Duration {
    SETTLE.saturating_sub(since)
}

/// The two calls that drop CloudFront's stored copies of every answer of some projects, with
/// room between them for the rest of what an operation does (see the module's words).
pub struct Dropping {
    /// Whose copies, for the line that says they went.
    names: Vec<String>,
    tags: BTreeSet<String>,
    /// What the first call came to: the invalidations it made (none without a distribution), or
    /// why it failed.
    first: Result<Vec<String>>,
    at: Instant,
}

impl Dropping {
    /// Make the first call, now. It doesn't stop the operation when it fails: what else a pause
    /// does (the functions' concurrency) is still worth doing, and [`Dropping::finish`] makes the
    /// call again and says so if that fails too.
    pub async fn start(ctx: &Ctx, projects: BTreeSet<String>) -> Dropping {
        let tags: BTreeSet<String> = projects.iter().map(|p| forkrail_common::project_tag(p)).collect();
        let first = drop_tags(ctx, &tags).await;
        Dropping { names: projects.into_iter().collect(), tags, first, at: Instant::now() }
    }

    /// As [`Dropping::start`], of every copy under `tags` (a project's, a deployment's, or
    /// [`ALL`]).
    pub async fn of(ctx: &Ctx, tags: BTreeSet<String>) -> Dropping {
        let first = drop_tags(ctx, &tags).await;
        let names = tags.iter().map(|t| if t == ALL { "every project".to_owned() } else { t.clone() }).collect();
        Dropping { names, tags, first, at: Instant::now() }
    }

    /// Make the second call, [`SETTLE`] after the first at the earliest. Says what was done;
    /// nothing without a distribution. An error when CloudFront may still hold a copy, which is
    /// when this call fails: one that goes through drops everything stored until then, what a
    /// failed first call left too.
    pub async fn finish(self, ctx: &Ctx) -> Result<()> {
        if matches!(&self.first, Ok(made) if made.is_empty()) {
            return Ok(());
        }
        tokio::time::sleep(settle_left(self.at.elapsed())).await;
        let again = drop_tags(ctx, &self.tags).await;
        let what = match &self.first {
            Ok(_) => "CloudFront may have stored an answer from the last second before the change (run it again)",
            Err(_) => "CloudFront may go on serving what it stored (what the routers answer was changed: run it again)",
        };
        if again.context(what)?.is_empty() {
            return Ok(());
        }
        eprintln!("==> edge: CloudFront dropped what it stored for {}", self.names.join(", "));
        Ok(())
    }
}

/// Drop CloudFront's stored copies of every answer of `projects`, now and once more after
/// [`SETTLE`], with nothing else to do in between. Says what it did; nothing without a
/// distribution.
pub async fn drop_projects(ctx: &Ctx, projects: &BTreeSet<String>) -> Result<()> {
    Dropping::start(ctx, projects.clone()).await.finish(ctx).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_distribution_is_named_by_its_id_and_nothing_else() {
        assert!(is_distribution_id("E3EJPHN80J84ZM"));
        assert!(is_distribution_id("E1A2B3C4D5E6F7"));
        for no in ["", "none", "E3EJ", "e3ejphn80j84zm", "arn:aws:cloudfront::123456789012:distribution/E3EJPHN80J84ZM", "E3EJPHN80J84ZM/invalidation", "d3uyhfs8og0slf.cloudfront.net", "E3EJPHN80J84ZM "] {
            assert!(!is_distribution_id(no), "{no}");
        }
    }

    #[test]
    fn a_project_s_copies_are_named_by_the_tag_its_router_puts_on_them() {
        // What the router sends (crates/router/src/proxy.rs, `AccessLog::tag`) and what is dropped
        // are made by the same function; `#` says it's a tag, not a path.
        assert_eq!(tag_path(&forkrail_common::project_tag("shop")), "#p:shop");
        assert_eq!(tag_path(&forkrail_common::deployment_tag("ab12cd34")), "#d:ab12cd34");
        // Every project name is a tag CloudFront takes: visible ASCII, no comma, 256 at most.
        for project in ["a", "my-shop-v2", &"x".repeat(40)] {
            crate::deploy::check_project(project).unwrap();
            let tag = forkrail_common::project_tag(project);
            assert!(tag.len() <= 256 && tag.bytes().all(|b| (33..=126).contains(&b) && b != b','), "{tag}");
        }
        // A project's tag is never another's start: p:shop is not dropped with p:shop-v2.
        assert_ne!(forkrail_common::project_tag("shop"), forkrail_common::project_tag("shop-v2"));
    }

    /// The distribution's cache policy (deploy/aws/cloudfront.sh cache) keeps copies apart by
    /// exactly what the routers and the routes take it to (`forkrail_common::EDGE_KEY_HEADERS`,
    /// `EDGE_KEY_COOKIES`): a header in one list and not the other is an answer stored for the
    /// wrong visitor, or never stored.
    #[test]
    fn the_cache_policy_keys_by_what_the_routers_think_it_does() {
        let script = include_str!("../../../deploy/aws/cloudfront.sh");
        let list = |name: &str| -> Vec<&str> {
            let line = script.lines().find(|l| l.starts_with(&format!("{name}=\""))).unwrap_or_else(|| panic!("{name} is set in the script"));
            line.split('"').nth(1).unwrap().split(' ').collect()
        };
        let mut headers = vec!["x-forkrail-host"];
        headers.extend(forkrail_common::EDGE_KEY_HEADERS);
        assert_eq!(list("CACHE_KEY_HEADERS"), headers);
        assert!(headers.len() <= 10, "a cache policy takes ten headers");
        assert_eq!(list("CACHE_KEY_COOKIES"), forkrail_common::EDGE_KEY_COOKIES);
    }

    fn table(hosts: &[(&str, &str)], deployments: &[(&str, &str)]) -> Routes {
        let mut routes = Routes::default();
        for (id, project) in deployments {
            routes.deployments.insert((*id).to_owned(), serde_json::from_value(serde_json::json!({"project": project, "function": format!("forkrail-{project}"), "qualifier": "1"})).unwrap());
        }
        for (host, id) in hosts {
            routes.hosts.insert((*host).to_owned(), (*id).to_owned());
        }
        routes
    }

    fn tags(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|t| (*t).to_owned()).collect()
    }

    #[test]
    fn a_name_that_reaches_another_deployment_drops_what_the_old_one_answered() {
        let deployments = [("d1", "shop"), ("d2", "shop"), ("b1", "blog")];
        let before = table(&[("shop.example.com", "d1"), ("d1.example.com", "d1"), ("blog.example.com", "b1")], &deployments);
        // Nothing changed, or only something added (a new deployment under its own name): nothing.
        assert!(changes(&before, &before).is_empty());
        let mut added = before.clone();
        added.hosts.insert("d2.example.com".into(), "d2".into());
        assert!(changes(&before, &added).is_empty());
        // A deploy (or a rollback, the other way): the production name moves, and the copies the
        // deployment it reached made go, under that name and its own. The blog's stay.
        let mut deployed = added.clone();
        deployed.hosts.insert("shop.example.com".into(), "d2".into());
        assert_eq!(changes(&added, &deployed), tags(&["d:d1"]));
        assert_eq!(changes(&deployed, &added), tags(&["d:d2"]));
        // A name taken away, and a deployment removed.
        let mut gone = before.clone();
        gone.hosts.remove("d1.example.com");
        assert_eq!(changes(&before, &gone), tags(&["d:d1"]));
        let mut removed = before.clone();
        removed.deployments.remove("b1");
        removed.hosts.remove("blog.example.com");
        assert_eq!(changes(&before, &removed), tags(&["d:b1"]));
    }

    #[test]
    fn a_change_of_what_a_projects_requests_are_held_to_drops_the_projects_copies() {
        let before = table(&[("shop.example.com", "d1"), ("blog.example.com", "b1")], &[("d1", "shop"), ("b1", "blog")]);
        let with = |change: &dyn Fn(&mut ProjectRouting)| {
            let mut after = before.clone();
            change(after.projects.entry("shop".into()).or_default());
            after
        };
        // Its firewall, its routing rules and bulk redirects: the project's tag, and only its.
        for after in [with(&|p| p.firewall = Some("fw1".into())), with(&|p| p.routing = Some("r1".into())), with(&|p| p.redirects = Some("b1".into()))] {
            assert_eq!(changes(&before, &after), tags(&["p:shop"]));
            // And taken away again.
            assert_eq!(changes(&after, &before), tags(&["p:shop"]));
        }
        // What changes no answer: Web Analytics, kept-warm environments, a budget.
        let quiet = with(&|p| p.analytics = Some(forkrail_common::routes::WebAnalytics { enabled: true }));
        assert!(changes(&before, &quiet).is_empty());
        // The project's tag stands for its deployments': a deploy with new rules is one tag.
        let mut both = with(&|p| p.routing = Some("r2".into()));
        both.hosts.insert("shop.example.com".into(), "d9".into());
        assert_eq!(changes(&before, &both), tags(&["p:shop"]));
        // A purge of everything goes to CloudFront; one by tags, or of images, is the routers'.
        let purge = |list: &[&str], src_images: bool| forkrail_common::purge::Purge {
            op: forkrail_common::purge::PurgeOp::Invalidate,
            tags: list.iter().map(|t| (*t).to_owned()).collect(),
            src_images,
            target: None,
            deadline_s: None,
            at_ms: 1,
            by: None,
        };
        assert_eq!(changes(&before, &with(&|p| p.purges.push(purge(&["*"], false)))), tags(&["p:shop"]));
        assert!(changes(&before, &with(&|p| p.purges.push(purge(&["posts", "post-1"], false)))).is_empty());
        assert!(changes(&before, &with(&|p| p.purges.push(purge(&["*"], true)))).is_empty());
        // One already in the table isn't made again by the next change.
        let purged = with(&|p| p.purges.push(purge(&["*"], false)));
        assert!(changes(&purged, &purged).is_empty());
        // The install's own firewall is every project's: every copy goes.
        let mut install = before.clone();
        install.firewall = Some("fw-install".into());
        assert_eq!(changes(&before, &install), tags(&[ALL]));
        assert_eq!(tag_path(ALL), "/*");
    }

    #[test]
    fn a_domain_that_changes_drops_its_projects_copies() {
        let mut before = table(&[("shop.example.com", "d1")], &[("d1", "shop"), ("b1", "blog")]);
        before.domains.insert("www.shop.io".into(), forkrail_common::routes::CustomDomain::new("shop"));
        // Removed, moved to another project, or told to follow a branch.
        let mut removed = before.clone();
        removed.domains.remove("www.shop.io");
        assert_eq!(changes(&before, &removed), tags(&["p:shop"]));
        let mut moved = before.clone();
        moved.domains.insert("www.shop.io".into(), forkrail_common::routes::CustomDomain::new("blog"));
        assert_eq!(changes(&before, &moved), tags(&["p:blog", "p:shop"]));
        let mut branch = before.clone();
        branch.domains.get_mut("www.shop.io").unwrap().branch = Some("staging".into());
        assert_eq!(changes(&before, &branch), tags(&["p:shop"]));
        // A check of its DNS changes nothing a visitor sees; a new domain has no copies yet.
        let mut checked = before.clone();
        checked.domains.get_mut("www.shop.io").unwrap().checked_at = Some("2026-12-12T00:00:00Z".into());
        assert!(changes(&before, &checked).is_empty());
        let mut added = before.clone();
        added.domains.insert("shop.dev".into(), forkrail_common::routes::CustomDomain::new("shop"));
        assert!(changes(&before, &added).is_empty());
    }

    #[test]
    fn the_second_call_waits_out_what_is_left_of_the_settle_time_and_no_more() {
        // Right after the first call: the whole of it.
        assert_eq!(settle_left(Duration::ZERO), SETTLE);
        // A pause that spent two seconds on its functions waits the other three.
        assert_eq!(settle_left(Duration::from_secs(2)), Duration::from_secs(3));
        // One that spent longer than the settle time (production: 12 to 14 s) doesn't wait at all.
        assert_eq!(settle_left(SETTLE), Duration::ZERO);
        assert_eq!(settle_left(Duration::from_secs(14)), Duration::ZERO);
    }

    #[test]
    fn what_changed_is_what_was_named_paused_and_resumed_once_each() {
        let paused = vec!["shop".to_owned(), "blog".to_owned()];
        let got: Vec<String> = changed(["shop", "docs"], &paused, ["api", "shop", ""]).into_iter().collect();
        assert_eq!(got, ["api", "blog", "docs", "shop"]);
        assert!(changed([], &[], []).is_empty());
    }
}
