//! The projects that Forkrail Cloud puts on this server: production of a project that its team runs
//! here (`forkrail_common::connected`). Cloud says what production is to be, as often as it likes: a
//! version of the project, its env vars and settings, and which of its schedules are off. What isn't
//! so yet is made so here, by the same steps as when someone deploys to this server.
//!
//! A project that's here already, because someone made it here, is left alone unless an owner of the
//! team at Cloud said to put theirs in its place. That one then has what the project had here, its env
//! vars, database and disk, which is why it's nobody else's to say. What this server gives a project
//! itself (its database's address) stays: only the env vars that came from Cloud are ever taken away.
//!
//! Which projects are Cloud's the routing table says (`ProjectRouting::from_cloud`): the router lets
//! Cloud's visitors into those alone, and a project that's deleted here and made anew isn't one.
//!
//! Visitors reach such a project through Cloud, which has its firewall and says who may open it. So
//! its own address here opens only for who's signed in to this server's dashboard ([`shut`]), unless
//! it had visitors of its own there before.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use forkrail_cli::deploy::{self, Ctx, PreviewEnv};
use forkrail_cli::edge::update_routes;
use forkrail_cli::project::{self, Change};
use forkrail_cli::remote::{self, Built, PublishOptions, Start};
use forkrail_cli::secrets::Secrets;
use forkrail_cli::source::{Archive, BuildSource};
use forkrail_cli::state::{self, DeploymentRecord, EnvTarget, Failure, GitCommit, Project, ROUTES_KEY, Status, Target, Via};
use forkrail_cli::track::{self, LogEnd};
use forkrail_cli::{env, place, schedules};
use forkrail_common::protection::{Protection, ProtectionScope};
use forkrail_common::routes::Routes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::warn;

/// What's here from Cloud ([`Placed`]).
const KEY: &str = "state/server/cloud.json";
/// How many of a project's versions are remembered, so that going back to one needs no new build.
const VERSIONS: usize = 50;

/// One thing at a time: Cloud may ask again before it has heard.
static TURN: Mutex<()> = Mutex::const_new(());
/// The deployments whose finished build is being fetched and published by this very process.
static FETCHING: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Placed {
    #[serde(default)]
    projects: BTreeMap<String, One>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct One {
    /// Cloud's deployments of it, the newest last, and what each is here.
    #[serde(default)]
    versions: Vec<(String, String)>,
    /// The last one here whose build came from Cloud finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fetched: Option<String>,
    /// The env vars that came from Cloud.
    #[serde(default)]
    env: BTreeSet<String>,
    /// Its production went back to Cloud.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    left: bool,
    /// This server's id at Cloud when it came: connected anew, it may be another team's.
    #[serde(default)]
    server: String,
}

impl One {
    fn here(&self, version: &str) -> Option<&str> {
        self.versions.iter().rev().find(|(v, _)| v == version).map(|(_, id)| id.as_str())
    }

    fn version(&self, id: &str) -> Option<&str> {
        self.versions.iter().rev().find(|(_, i)| i == id).map(|(v, _)| v.as_str())
    }

    /// Whether the project is Cloud's to change, whose production here is `production`: one that the
    /// table says is, and one that left, for the same team, until someone deployed to it here since.
    fn clouds(&self, marked: bool, server: &str, production: Option<&str>) -> bool {
        self.server == server && (marked || self.left && production.is_none_or(|id| self.version(id).is_some()))
    }
}

/// What production of a project is to be.
#[derive(Deserialize)]
struct Put {
    project: String,
    /// Cloud's id of the deployment that's production there.
    version: String,
    /// Its source, which was sent to this server's store before (`/api/v1/uploads`).
    source: BuildSource<Archive>,
    /// Its build, finished, when Cloud has one that runs on this server's processor: this server
    /// then builds nothing, and needs no source.
    #[serde(default)]
    built: Option<Built>,
    #[serde(default)]
    git: Option<GitCommit>,
    #[serde(default)]
    deployer: Option<String>,
    /// Every env var of production's.
    env: BTreeMap<String, String>,
    #[serde(default)]
    settings: Settings,
    /// The schedules that are turned off, by key.
    #[serde(default)]
    off: Vec<String>,
    /// Take the place of a project of this name that isn't Cloud's.
    #[serde(default)]
    replace: bool,
    /// Build it anew although that failed before.
    #[serde(default)]
    again: bool,
}

/// The settings that mean the same here as there. None: the default.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Settings {
    memory_mb: Option<u32>,
    max_duration_s: Option<u64>,
    framework: Option<String>,
    build_command: Option<String>,
    install_command: Option<String>,
    output_directory: Option<String>,
}

pub async fn answer(ctx: &'static Ctx, request: &Value, server: &str) -> Result<Value> {
    match request["op"].as_str() {
        Some("cloud_put") => {
            let _turn = TURN.lock().await;
            put(ctx, serde_json::from_value(request.clone()).context("bad request")?, server).await
        }
        Some("cloud_look") => look(ctx).await,
        Some("cloud_leave") => {
            let _turn = TURN.lock().await;
            leave(ctx, request["project"].as_str().context("bad request: no project")?).await
        }
        _ => bail!("this server's Forkrail doesn't know that yet: upgrade it"),
    }
}

async fn placed(ctx: &Ctx) -> Result<Placed> {
    Ok(ctx.store.get_value::<Placed>(KEY).await?.unwrap_or_default())
}

async fn keep(ctx: &Ctx, project: &str, change: impl Fn(&mut One)) -> Result<()> {
    ctx.store
        .update::<Placed, _>(KEY, |current| {
            let mut placed = current.unwrap_or_default();
            change(placed.projects.entry(project.to_owned()).or_default());
            Ok(placed)
        })
        .await?;
    Ok(())
}

/// The projects that the routing table says are Cloud's.
async fn marked(ctx: &Ctx) -> Result<BTreeSet<String>> {
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    Ok(routes.projects.into_iter().filter(|(_, p)| p.from_cloud).map(|(name, _)| name).collect())
}

/// `project` is Cloud's from here on, or isn't any more.
fn mark(mut routes: Routes, project: &str, clouds: bool) -> Routes {
    if clouds {
        routes.projects.entry(project.to_owned()).or_default().from_cloud = true;
    } else if let Some(p) = routes.projects.get_mut(project) {
        p.from_cloud = false;
        if p.is_empty() {
            routes.projects.remove(project);
        }
    }
    routes
}

/// Where `put` got to: `source` (it has to be sent first), `building`, `failed` (and why) or `ready`.
async fn put(ctx: &'static Ctx, mut p: Put, server: &str) -> Result<Value> {
    deploy::check_project(&p.project)?;
    if p.project == forkrail_common::install::DASHBOARD_PROJECT {
        bail!("{} is this server's own dashboard: a project of that name can't run here", p.project);
    }
    let project = p.project.as_str();
    let current = ctx.store.get_value::<Project>(&state::project_key(project)).await?;
    let production = current.as_ref().and_then(|c| c.production.as_deref());
    let is_marked = marked(ctx).await?.contains(project);
    let one = placed(ctx).await?.projects.remove(project).filter(|one| one.clouds(is_marked, server, production));
    // One that has nothing but env vars yet is somebody's too.
    if one.is_none() && current.is_some() && !p.replace {
        return Ok(json!({"state": "taken", "error": format!("this server has a project called {project} already")}));
    }
    // One that someone made here has visitors of its own at its address: it stays open.
    if current.as_ref().is_none_or(|c| c.deployments.is_empty()) {
        update_routes(ctx, |routes| Ok(shut(routes.unwrap_or_default(), project))).await?;
    }
    let one = one.unwrap_or_default();
    let known = match one.here(&p.version) {
        Some(id) => ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(id)).await?,
        None => None,
    };
    // This server stopped while it fetched that version's finished build: once more.
    let lost = known.as_ref().filter(|r| r.status.in_progress() && one.fetched.as_ref() == Some(&r.id) && !FETCHING.lock().unwrap().contains(&r.id));
    if let Some(r) = lost {
        let why = Failure { step: None, message: "this server was restarted while it fetched the finished build".to_owned() };
        track::ended(ctx, project, &r.id, Status::Error, Some(why), LogEnd::default()).await?;
    }
    let to_build = lost.is_some() || known.as_ref().is_none_or(|r| matches!(r.status_now(), Status::Error | Status::Canceled) && p.again);
    // Its pages may be made from what this server gave it, a database say, which Cloud's build never saw.
    if to_build && p.built.is_some() && has_own(&Secrets::new(ctx).values(project, EnvTarget::Production).await?, &p.env, &one.env) {
        p.built = None;
    }
    if to_build && p.built.is_none() && remote::stored_source(ctx, project, &p.source.value().sha256).await?.is_none() {
        return Ok(json!({"state": "source"}));
    }
    if !is_marked {
        update_routes(ctx, |routes| Ok(mark(routes.unwrap_or_default(), project, true))).await?;
    }
    keep(ctx, project, |one| (one.left, one.server) = (false, server.to_owned())).await?;
    if to_build {
        env_vars(ctx, project, &p.env, &one.env).await?;
    }
    settings(ctx, project, &p.settings).await?;
    let record = match known {
        Some(record) if !to_build => record,
        _ => {
            let start = Start {
                project: project.to_owned(),
                target: Target::Production,
                upload: p.source,
                git: p.git,
                deployer: p.deployer,
                publish: PublishOptions::default(),
                via: Via::Dashboard,
                no_cache: false,
                github_deployment: None,
                previous_sha: None,
            };
            let reserved = match &p.built {
                Some(_) => Some(remote::reserve_built(ctx, &start, &p.version).await?),
                None => None,
            };
            let id = match &reserved {
                Some(reserved) => reserved.id.clone(),
                None => remote::start(ctx, start.clone()).await?.id,
            };
            let fetched = reserved.as_ref().map(|r| r.id.clone());
            keep(ctx, project, |one| {
                one.versions.retain(|(v, _)| *v != p.version);
                one.versions.push((p.version.clone(), id.clone()));
                let over = one.versions.len().saturating_sub(VERSIONS);
                one.versions.drain(..over);
                one.fetched = fetched.clone().or(one.fetched.take());
            })
            .await?;
            if let (Some(reserved), Some(built)) = (reserved, p.built) {
                // Cloud asks again in a while how it went.
                let id = id.clone();
                FETCHING.lock().unwrap().insert(id.clone());
                tokio::spawn(async move {
                    remote::publish_elsewhere(ctx, &reserved, start, &built).await;
                    FETCHING.lock().unwrap().remove(&id);
                });
            }
            return Ok(json!({"state": "building", "id": id, "fetched": fetched.is_some()}));
        }
    };
    if record.status == Status::Ready {
        let now = ctx.store.get_value::<Project>(&state::project_key(project)).await?.context("the project is gone")?;
        // Someone went back to it at Cloud, or it came after one that was newer.
        match now.production.as_deref() {
            Some(id) if id == record.id => {}
            Some(_) => drop(deploy::rollback(ctx, project, Some(&record.id)).await?),
            None => drop(deploy::promote(ctx, &record.id, PreviewEnv::Refuse, None, Via::Dashboard).await?),
        }
        off(ctx, project, &p.off).await?;
    }
    let mut standing = standing(&record);
    // Cloud then knows that its own build was what failed, and has this server make one.
    standing["fetched"] = json!(one.fetched.as_ref() == Some(&record.id));
    Ok(standing)
}

/// `project`'s own address here only for who's signed in to this server's dashboard, unless its owner
/// has said otherwise. (Cloud's visitors are Cloud's to let in: the router's `connected.rs`.)
fn shut(mut routes: Routes, project: &str) -> Routes {
    let own = routes.projects.entry(project.to_owned()).or_default();
    own.protection.get_or_insert_with(|| Protection { scope: ProtectionScope::All, ..Protection::default() });
    routes
}

fn standing(record: &DeploymentRecord) -> Value {
    let now = record.status_now();
    let state = match now {
        Status::Ready => "ready",
        Status::Error | Status::Canceled => "failed",
        _ => "building",
    };
    let error = record.error.as_ref().map(|e| e.message.clone()).or_else(|| (now != Status::Ready).then_some(now).and_then(|now| match now {
        Status::Canceled => Some("its build was canceled on the server".to_owned()),
        Status::Error => Some(state::STOPPED_REPORTING.to_owned()),
        _ => None,
    }));
    json!({"state": state, "id": record.id, "error": error})
}

/// Production's env vars as Cloud has them, over the ones that this server gave the project itself.
async fn env_vars(ctx: &Ctx, project: &str, want: &BTreeMap<String, String>, came: &BTreeSet<String>) -> Result<()> {
    let have = Secrets::new(ctx).values(project, EnvTarget::Production).await?;
    let (set, gone) = env_changes(&have, want, came);
    // The names first: what's set and not known as Cloud's would stay for good.
    keep(ctx, project, |one| one.env = came.iter().chain(want.keys()).cloned().collect()).await?;
    if !set.is_empty() {
        env::set(ctx, project, &set, &[EnvTarget::Production], None, true).await?;
    }
    for name in &gone {
        env::remove(ctx, project, name, &[EnvTarget::Production], None).await?;
    }
    keep(ctx, project, |one| one.env = want.keys().cloned().collect()).await
}

/// What to set, and what to take away: only something that `came` from Cloud before.
fn env_changes(have: &BTreeMap<String, String>, want: &BTreeMap<String, String>, came: &BTreeSet<String>) -> (BTreeMap<String, String>, Vec<String>) {
    let set = want.iter().filter(|(k, v)| !v.is_empty() && have.get(*k) != Some(*v)).map(|(k, v)| (k.clone(), v.clone())).collect();
    let gone = came.iter().filter(|k| have.contains_key(*k) && !want.contains_key(*k)).cloned().collect();
    (set, gone)
}

/// Whether the project has an env var that's neither in what Cloud wants now nor `came` from there before.
fn has_own(have: &BTreeMap<String, String>, want: &BTreeMap<String, String>, came: &BTreeSet<String>) -> bool {
    have.keys().any(|k| !want.contains_key(k) && !came.contains(k) && !deploy::SYSTEM_ENV.contains(&k.as_str()))
}

async fn settings(ctx: &Ctx, project: &str, s: &Settings) -> Result<()> {
    let change = changes(s, place::memory_mb());
    let p = ctx.store.get_value::<Project>(&state::project_key(project)).await?;
    let same = p.as_ref().is_some_and(|p| {
        (Some(p.memory_mb), Some(p.max_duration_s)) == (change.memory_mb, change.max_duration_s)
            && (&p.framework, &p.build_command, &p.install_command, &p.output_directory) == (&s.framework, &s.build_command, &s.install_command, &s.output_directory)
    });
    if same {
        return Ok(());
    }
    project::update(ctx, project, &change, true).await.map(|_| ())
}

/// A project's settings at Cloud, as far as a server has them: a running app here takes its requests
/// together, as many as come, and may have the whole server's memory at most.
fn changes(s: &Settings, server_mb: u32) -> Change {
    Change {
        memory_mb: Some(s.memory_mb.map(|mb| mb.min(server_mb))),
        max_duration_s: Some(s.max_duration_s),
        framework: Some(s.framework.clone()),
        build_command: Some(s.build_command.clone()),
        install_command: Some(s.install_command.clone()),
        output_directory: Some(s.output_directory.clone()),
        ..Change::default()
    }
}

/// Turn the schedules `off` off, and every other one on.
async fn off(ctx: &Ctx, project: &str, off: &[String]) -> Result<()> {
    let p = ctx.store.get_value::<Project>(&state::project_key(project)).await?.context("the project is gone")?;
    let (have, want): (BTreeSet<&String>, BTreeSet<&String>) = (p.schedules.inactive.iter().collect(), off.iter().collect());
    if !p.schedules.disabled && have == want {
        return Ok(());
    }
    ctx.store
        .update::<Project, _>(&state::project_key(project), |current| {
            let mut p = current.context("the project is gone")?;
            p.schedules.disabled = false;
            p.schedules.inactive = off.to_vec();
            Ok(p)
        })
        .await?;
    schedules::sync(ctx, project).await.map(|_| ())
}

/// Every project that's here from Cloud, and how its newest version stands.
async fn look(ctx: &Ctx) -> Result<Value> {
    let (mut all, marked) = (BTreeMap::new(), marked(ctx).await?);
    for (project, one) in placed(ctx).await?.projects.into_iter().filter(|(project, one)| !one.left && marked.contains(project)) {
        let Some(p) = ctx.store.get_value::<Project>(&state::project_key(&project)).await? else { continue };
        let newest = match one.versions.last() {
            Some((version, id)) => ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(id)).await?.map(|r| {
                let mut standing = standing(&r);
                standing["version"] = json!(version);
                standing
            }),
            None => None,
        };
        let production = p.production.as_deref().and_then(|id| one.version(id)).map(str::to_owned);
        all.insert(project, json!({"production": production, "newest": newest}));
    }
    Ok(json!({"projects": all, "version": forkrail_common::connected::release()}))
}

/// The server is no longer Cloud's: what's here of Cloud's projects runs there again.
pub async fn leave_all(ctx: &Ctx) {
    let _turn = TURN.lock().await;
    let projects = placed(ctx).await.map(|placed| placed.projects).unwrap_or_default();
    for project in projects.iter().filter(|(_, one)| !one.left).map(|(project, _)| project) {
        if let Err(e) = leave(ctx, project).await {
            warn!(project, error = %format!("{e:#}"), "a project from Forkrail Cloud is still marked as one");
        }
    }
}

/// Production of `project` is elsewhere again. What's here stays, its files too, for whoever has this
/// server to delete, but nothing of it runs on its own any more.
async fn leave(ctx: &Ctx, project: &str) -> Result<Value> {
    deploy::check_project(project)?;
    if placed(ctx).await?.projects.get(project).is_none_or(|one| one.left) {
        return Ok(json!({"left": false}));
    }
    if ctx.store.get_value::<Project>(&state::project_key(project)).await?.is_some()
        && let Err(e) = schedules::set_state(ctx, project, None, false).await
    {
        warn!(project, error = %format!("{e:#}"), "the schedules of a project that left are still on");
        return Err(e);
    }
    keep(ctx, project, |one| one.left = true).await?;
    update_routes(ctx, |routes| Ok(mark(routes.unwrap_or_default(), project, false))).await?;
    Ok(json!({"left": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_clouds_own_env_vars_are_taken_away() {
        let vars = |list: &[(&str, &str)]| list.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<BTreeMap<_, _>>();
        let have = vars(&[("DATABASE_URL", "postgres://here"), ("OLD", "1"), ("SAME", "2"), ("NEW_VALUE", "3")]);
        let want = vars(&[("SAME", "2"), ("NEW_VALUE", "4"), ("ADDED", "5"), ("EMPTY", "")]);
        let came = ["OLD", "SAME", "NEW_VALUE", "GONE_ALREADY"].map(str::to_owned).into();
        let (set, gone) = env_changes(&have, &want, &came);
        assert_eq!(set, vars(&[("NEW_VALUE", "4"), ("ADDED", "5")]));
        assert_eq!(gone, ["OLD"]);
        // DATABASE_URL is this server's own; without it, everything here is Cloud's.
        assert!(has_own(&have, &want, &came));
        assert!(!has_own(&vars(&[("OLD", "1"), ("SAME", "2"), ("ADDED", "6")]), &want, &came));
    }

    /// Whatever a project has set at Cloud, the server takes it: a refusal would keep the project from it.
    #[test]
    fn a_server_takes_every_setting_from_cloud() {
        let of = |settings: Value| changes(&serde_json::from_value(settings).unwrap(), 3814);
        let all = json!({
            "memory_mb": 10_240, "max_duration_s": 900, "concurrent": true, "max_inflight": 50,
            "framework": "nextjs", "build_command": "npm run build", "install_command": "npm ci", "output_directory": "dist",
        });
        let nothing = json!({"memory_mb": null, "max_duration_s": null, "concurrent": null, "max_inflight": null, "framework": null});
        for settings in [all.clone(), nothing, json!({}), json!({"memory_mb": 128, "fluid": false})] {
            of(settings.clone()).check_on(true, || 3814).unwrap_or_else(|e| panic!("{settings}: {e:#}"));
        }
        assert_eq!((of(all).memory_mb, of(json!({"memory_mb": 512})).memory_mb, of(json!({})).memory_mb), (Some(Some(3814)), Some(Some(512)), Some(None)));
    }

    #[test]
    fn what_cloud_sends_is_read() {
        let put: Put = serde_json::from_value(json!({
            "op": "cloud_put", "project": "shop", "version": "a1b2c3d4", "env": {"A": "1"}, "settings": {"memory_mb": 512, "fluid": null, "later": true}, "off": ["c-1"],
            "source": {"sha256": "ab", "files": 3, "bytes": 10}, "git": null, "later": 1,
        }))
        .unwrap();
        assert_eq!((put.settings.memory_mb, put.source.value().files, put.replace), (Some(512), 3, false));
        let put: Put = serde_json::from_value(json!({"project": "shop", "version": "a1b2c3d4", "env": {}, "source": {"root": "apps/web", "workspace": {"sha256": "ab", "files": 3, "bytes": 10}}})).unwrap();
        assert_eq!(put.source.root(), Some("apps/web"));
        assert!(put.built.is_none());
        let put: Put = serde_json::from_value(json!({
            "project": "shop", "version": "a1b2c3d4", "env": {}, "source": {"sha256": "ab", "files": 3, "bytes": 10}, "built": {"url": "https://a.test/b.zip", "sha256": "cd", "bytes": 7, "later": 1},
        }))
        .unwrap();
        assert_eq!(put.built.map(|b| (b.url, b.sha256, b.bytes)), Some(("https://a.test/b.zip".to_owned(), "cd".to_owned(), 7)));
    }

    #[test]
    fn a_version_is_the_last_one_built_for_it() {
        let one = One { versions: [("v1", "id1"), ("v2", "id2"), ("v1", "id3")].map(|(v, i)| (v.to_owned(), i.to_owned())).to_vec(), ..One::default() };
        assert_eq!((one.here("v1"), one.here("v3"), one.version("id2")), (Some("id3"), None, Some("v2")));
    }

    #[test]
    fn a_project_that_left_can_come_back_until_someone_deploys_to_it_here() {
        let one = One { versions: vec![("v1".into(), "id1".into())], server: "srv1".into(), ..One::default() };
        assert!([Some("id1"), Some("theirs"), None].iter().all(|id| one.clouds(true, "srv1", *id)));
        // Deleted here, and made anew by someone since: the table doesn't say that it's Cloud's.
        assert!(!one.clouds(false, "srv1", Some("theirs")) && !one.clouds(false, "srv1", None));
        let left = One { left: true, ..one };
        assert_eq!([Some("id1"), None, Some("theirs")].map(|id| left.clouds(false, "srv1", id)), [true, true, false]);
        // Connected anew, by another team.
        assert!(!left.clouds(false, "srv2", Some("id1")) && !left.clouds(true, "srv2", Some("id1")));
    }

    #[test]
    fn the_table_says_which_projects_are_clouds() {
        let routes = mark(shut(Routes::default(), "shop"), "shop", true);
        assert!(routes.projects["shop"].from_cloud && routes.projects["shop"].protection.is_some());
        let left = mark(routes, "shop", false);
        assert!(!left.projects["shop"].from_cloud && left.projects["shop"].protection.is_some(), "its address stays shut");
        assert!(mark(mark(Routes::default(), "blog", true), "blog", false).projects.is_empty());
        assert!(mark(Routes::default(), "blog", false).projects.is_empty());
    }

    #[test]
    fn nobody_gets_around_cloud_by_the_servers_own_address() {
        let routes = shut(Routes::default(), "shop");
        assert_eq!(routes.projects["shop"].protection.as_ref().map(|p| p.scope), Some(ProtectionScope::All));
        // What its owner said here stays.
        let mut open = Routes::default();
        open.projects.entry("shop".into()).or_default().protection = Some(Protection { scope: ProtectionScope::Off, ..Protection::default() });
        assert_eq!(shut(open.clone(), "shop"), open);
    }
}
