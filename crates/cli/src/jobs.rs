//! A project's background work, as `forkrail queues` and `forkrail workflows` show and change it:
//! its queue topics (the consumers production's `vercel.json` sets, what was sent, delivered and
//! given up on) and its workflow runs (each run's steps, sleeps and hooks).
//!
//! Read from what the routers recorded in the analytics store: `forkrail.queue_events` and
//! `forkrail.workflow_events`, and the deliveries themselves in `forkrail.requests` (entry
//! `queue`). Messages given up on are read where they're kept (queues.rs); Cancel run and Run
//! again are asks on the line to the run's deployment (workflows.rs).
//!
//! Signed in, the same [`JobsOp`] goes to the dashboard's API (`POST jobs`), which answers it as
//! its Workflows page does (web/src/server/jobs-read.ts): a query or a shape changed here must
//! change there.
//!
//! Waiting is counted, not looked up: each copy a send made, less the copies that finished (done,
//! gave up, expired) in the 7 days a message can live. Running is the deliveries' time over the
//! last 5 minutes, as an average.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::analytics::Analytics;
use crate::deploy::{Ctx, check_project};
use crate::queues::{self, QueuesOp};
use crate::state::{self, ROUTES_KEY, now_ms};
use crate::workflows::{self, WorkflowsOp};
use forkrail_common::queue::{self as q, Consumer as RouteConsumer};
use forkrail_common::routes::Routes;

const HOUR: u64 = 3_600_000;
/// Running at once, averaged over this long.
const RUNNING_OVER_S: u64 = 300;
/// How far back runs are listed: as long as the rows are kept.
const RUN_DAYS: u32 = 30;
/// Runs a list shows, newest first.
const LIST_MAX: u32 = 200;
/// Events a run's page reads, at most: the SDK stops a run at 25,000.
const EVENTS_MAX: u32 = 25_000;
/// Events a listed run's strip is made of, at most.
const MARK_EVENTS: u32 = 300;
/// How long a run's data is kept once it ended (router workflow.rs `KEPT_S`).
const KEPT_MS: u64 = 7 * 86_400_000;

/// What `forkrail queues` and `forkrail workflows` ask, and the dashboard's API takes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum JobsOp {
    /// A project's workflow runs of the last 30 days, newest first.
    Runs { project: String },
    /// One run, step by step.
    Run { project: String, id: String },
    /// Stop a run: a step already running finishes, nothing after it starts.
    Cancel { project: String, id: String },
    /// A new run of a run's workflow, with its input, on the same deployment.
    Rerun { project: String, id: String },
    /// A project's queue topics: production's, and any that had messages in the last 7 days.
    Topics { project: String },
    /// One topic, with its messages given up on.
    Topic { project: String, topic: String },
    /// Messages given up on back on the line, each to the consumer that gave up on it.
    Resend { project: String, topic: String, refs: Vec<String> },
}

impl JobsOp {
    pub fn changes(&self) -> bool {
        matches!(self, JobsOp::Cancel { .. } | JobsOp::Rerun { .. } | JobsOp::Resend { .. })
    }

    pub fn project(&self) -> &str {
        match self {
            JobsOp::Runs { project } | JobsOp::Run { project, .. } | JobsOp::Cancel { project, .. } | JobsOp::Rerun { project, .. } | JobsOp::Topics { project } | JobsOp::Topic { project, .. } | JobsOp::Resend { project, .. } => project,
        }
    }
}

/* ── the shapes, as the dashboard has them (web/src/lib/jobs.ts) ───────────── */

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    fn of(s: &str) -> Self {
        match s {
            "completed" => RunStatus::Completed,
            "failed" => RunStatus::Failed,
            "cancelled" => RunStatus::Cancelled,
            "waiting" => RunStatus::Waiting,
            _ => RunStatus::Running,
        }
    }

    fn ended(self) -> bool {
        matches!(self, RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled)
    }

    pub fn words(self) -> &'static str {
        match self {
            RunStatus::Running => "Running",
            RunStatus::Waiting => "Waiting",
            RunStatus::Completed => "Completed",
            RunStatus::Failed => "Failed",
            RunStatus::Cancelled => "Cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Done,
    Failed,
    Running,
    Retrying,
    Waiting,
    Cancelled,
}

impl StepStatus {
    pub fn words(self) -> &'static str {
        match self {
            StepStatus::Done => "Done",
            StepStatus::Failed => "Failed",
            StepStatus::Running => "Running",
            StepStatus::Retrying => "Retrying",
            StepStatus::Waiting => "Waiting",
            StepStatus::Cancelled => "Cancelled",
        }
    }
}

/// A step runs code; a sleep waits for a time; a hook waits for something to call it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Step,
    Sleep,
    Hook,
}

impl StepKind {
    fn of(event: &str) -> Option<Self> {
        if event.starts_with("step_") {
            Some(StepKind::Step)
        } else if event.starts_with("wait_") {
            Some(StepKind::Sleep)
        } else if event.starts_with("hook_") {
            Some(StepKind::Hook)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepMark {
    pub kind: StepKind,
    pub status: StepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deploy {
    pub id: String,
    /// `production` or `preview`.
    pub target: String,
}

fn deploy_of(id: &str, environment: &str) -> Deploy {
    Deploy { id: id.to_owned(), target: if environment == "preview" { "preview" } else { "production" }.to_owned() }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    pub id: String,
    /// The workflow function's name.
    pub workflow: String,
    pub status: RunStatus,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    /// The step it's on now or stopped at; `sleep` or `hook` while it waits on one.
    pub at: Option<String>,
    /// When a sleeping run wakes.
    pub wake_at: Option<u64>,
    pub marks: Vec<StepMark>,
    pub deployment: Deploy,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunCounts {
    pub running: u64,
    pub waiting: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunList {
    pub counts: RunCounts,
    pub workflows: Vec<String>,
    pub runs: Vec<RunSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub at: u64,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub id: String,
    pub name: String,
    pub kind: StepKind,
    pub status: StepStatus,
    pub started_at: u64,
    pub ended_at: Option<u64>,
    pub attempts: Vec<Attempt>,
    /// Tries it may have, at most; 0 when not known (a step's own limit is in its code).
    pub max_attempts: u32,
    /// A sleep's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunError {
    pub name: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDetail {
    #[serde(flatten)]
    pub summary: RunSummary,
    pub file: String,
    pub started_by: String,
    pub input: String,
    /// Where it failed. Why is in the run's own storage and its logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RunError>,
    pub steps: Vec<Step>,
    pub events: u64,
    pub bytes: u64,
    /// When its data goes, once it's over.
    pub kept_until: Option<u64>,
    #[serde(default)]
    pub keep_days: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastError {
    pub at: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Consumer {
    /// The consumer group: the route it's set on, as `vercel.json` names it.
    pub group: String,
    pub route: String,
    pub file: String,
    pub retry_after_seconds: u32,
    pub max_deliveries: Option<u32>,
    pub max_concurrency: Option<u32>,
    pub initial_delay_seconds: u32,
    pub waiting: u64,
    pub in_flight: u64,
    pub avg_ms: Option<u64>,
    /// The last error a delivery got, and when.
    pub last_error: Option<LastError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Topic {
    pub name: String,
    pub consumers: Vec<Consumer>,
    /// The last 24 hours, a value an hour, oldest first.
    pub hourly: Vec<u64>,
    pub sent: u64,
    pub delivered: u64,
    pub retried: u64,
    pub waiting: u64,
    /// In 7 days, and not delivered since.
    pub gave_up: u64,
}

/// A message given up on (queues.rs `Listed`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GaveUp {
    /// What sending it again names.
    #[serde(rename = "ref")]
    pub reference: String,
    pub id: String,
    pub group: String,
    pub attempts: u32,
    #[serde(default)]
    pub why: String,
    pub error: String,
    pub at: u64,
    pub expires_at: u64,
    pub bytes: u64,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicDetail {
    #[serde(flatten)]
    pub topic: Topic,
    pub gave_up_list: Vec<GaveUp>,
    pub deployment: Deploy,
}

/* ── with the install's own credentials ───────────────────────────────────── */

/// Answer `op` from the install itself, as the dashboard's API answers it.
pub async fn run(ctx: &Ctx, op: JobsOp, actor: Option<&str>) -> Result<Value> {
    check_project(op.project())?;
    let project = op.project().to_owned();
    let record = ctx.store.get_value::<state::Project>(&state::project_key(&project)).await?;
    let Some(record) = record else { bail!("Not found: no project {project}") };
    match op {
        JobsOp::Topics { .. } => {
            let defs = consumers_of(ctx, record.production.as_deref()).await?;
            let now = now_ms();
            let data = match Analytics::connect(ctx).await {
                Ok(db) if queues_recorded(&db).await? => read_queues(&db, &project, None, now).await?,
                Ok(_) => Read::default(),
                Err(e) => return Err(e),
            };
            Ok(json!({ "topics": topics_of(&defs, &data, now, None) }))
        }
        JobsOp::Topic { topic, .. } => {
            if !q::valid_topic(&topic) {
                bail!("{topic:?} isn't a topic name");
            }
            let defs = consumers_of(ctx, record.production.as_deref()).await?;
            let now = now_ms();
            let db = Analytics::connect(ctx).await?;
            let data = if queues_recorded(&db).await? { read_queues(&db, &project, Some(&topic), now).await? } else { Read::default() };
            let one = topics_of(&defs, &data, now, Some(&topic)).remove(0);
            if one.consumers.is_empty() && one.sent == 0 && one.gave_up == 0 {
                bail!("Not found: {project} has no topic {topic}");
            }
            let listed = queues::run(ctx, QueuesOp::GaveUp { project: project.clone(), topic: topic.clone() }, None).await?;
            let gave_up_list: Vec<GaveUp> = serde_json::from_value(listed["messages"].clone()).unwrap_or_default();
            let detail = TopicDetail { topic: one, gave_up_list, deployment: Deploy { id: record.production.clone().unwrap_or_default(), target: "production".into() } };
            Ok(serde_json::to_value(detail)?)
        }
        JobsOp::Resend { topic, refs, .. } => queues::run(ctx, QueuesOp::Resend { project, topic, refs }, actor).await,
        JobsOp::Runs { .. } => {
            let db = Analytics::connect(ctx).await?;
            if !runs_recorded(&db).await? {
                return Ok(serde_json::to_value(run_list_of(vec![], vec![], vec![]))?);
            }
            let params = [("project", project.clone()), ("now", now_ms().to_string())];
            let rows: Vec<ListedRow> = db.query(&workflow_sql::runs(), &params).await?;
            let counts: Vec<CountRow> = db.query(&workflow_sql::counts(), &params).await?;
            let names: Vec<WorkflowRow> = db.query(&workflow_sql::workflows(), &params).await?;
            Ok(serde_json::to_value(run_list_of(rows, counts, names))?)
        }
        JobsOp::Run { id, .. } => {
            let rows = run_events(ctx, &project, &id).await?;
            let Some(run) = run_of(&id, rows) else { bail!("Not found: no run {id} in {project}") };
            Ok(serde_json::to_value(run)?)
        }
        JobsOp::Cancel { id, .. } | JobsOp::Rerun { id, .. } if !valid_run(&id) => bail!("{id:?} isn't a run id"),
        JobsOp::Cancel { id, .. } => {
            let deployment = run_deployment(ctx, &project, &id).await?;
            workflows::ask(ctx, WorkflowsOp::Cancel { project, run: id, deployment }, actor).await
        }
        JobsOp::Rerun { id, .. } => {
            let deployment = run_deployment(ctx, &project, &id).await?;
            workflows::ask(ctx, WorkflowsOp::Rerun { project, run: id, deployment }, actor).await
        }
    }
}

/// A run id as the SDK makes them: `wrun_` and a ULID.
fn valid_run(id: &str) -> bool {
    id.strip_prefix("wrun_").is_some_and(|rest| rest.len() == 26 && rest.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()))
}

/// The consumers the routing table has for a deployment (production's, from its `vercel.json`).
async fn consumers_of(ctx: &Ctx, deployment: Option<&str>) -> Result<Vec<RouteConsumer>> {
    let Some(deployment) = deployment else { return Ok(vec![]) };
    let table = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    Ok(table.deployments.get(deployment).map(|d| d.queues.clone()).unwrap_or_default())
}

#[derive(Deserialize)]
struct N {
    n: u64,
}

/// Whether the routers record queues here yet: the table and the requests' columns.
async fn queues_recorded(db: &Analytics) -> Result<bool> {
    let rows: Vec<N> = db
        .query(
            "SELECT count() AS n FROM system.columns AS c
             WHERE c.database = currentDatabase() AND ((c.table = 'queue_events' AND c.name = 'event') OR (c.table = 'requests' AND c.name IN ('queue_topic', 'queue_consumer', 'queue_delivery')))",
            &[],
        )
        .await?;
    Ok(rows.first().is_some_and(|r| r.n == 4))
}

/// Whether the routers record workflow runs here yet.
async fn runs_recorded(db: &Analytics) -> Result<bool> {
    let rows: Vec<N> = db.query("SELECT count() AS n FROM system.columns AS c WHERE c.database = currentDatabase() AND c.table = 'workflow_events' AND c.name IN ('slot', 'until')", &[]).await?;
    Ok(rows.first().is_some_and(|r| r.n == 2))
}

/* ── queues ───────────────────────────────────────────────────────────────── */

const FINISHED: &str = "('done', 'gave_up', 'expired', 'deployment_gone', 'consumer_gone', 'unreadable')";
/// Kept for Send again: given up on, past retention, or its deployment deleted.
const GAVE_UP: &str = "('gave_up', 'expired', 'deployment_gone')";

#[derive(Debug, Default, Deserialize)]
struct Counts {
    topic: String,
    sent: u64,
}

/// Copies given up on and not delivered since, and how often one finished again after Send again.
#[derive(Debug, Default, Deserialize)]
struct GaveUpCounts {
    topic: String,
    consumer: String,
    gave_up: u64,
    again: u64,
}

#[derive(Debug, Default, Deserialize)]
struct PerConsumer {
    topic: String,
    consumer: String,
    copies: u64,
    finished: u64,
}

#[derive(Debug, Default, Deserialize)]
struct Deliveries {
    topic: String,
    consumer: String,
    delivered: u64,
    retried: u64,
    avg_ms: Option<f64>,
    busy_ms: f64,
    error_at: i64,
    error_status: u16,
    error_outcome: String,
}

#[derive(Debug, Default, Deserialize)]
struct Hourly {
    topic: String,
    h: u64,
    n: u64,
}

#[derive(Debug, Default)]
struct Read {
    counts: Vec<Counts>,
    consumers: Vec<PerConsumer>,
    gave_up: Vec<GaveUpCounts>,
    deliveries: Vec<Deliveries>,
    hourly: Vec<Hourly>,
}

/// The five reads, for one topic or all: counts, each consumer's copies, those given up on,
/// deliveries, sends an hour.
fn queue_sql(one: bool) -> [String; 5] {
    let topic = if one { "AND topic = {topic:String}" } else { "" };
    let since = |days: u32| format!("time > fromUnixTimestamp64Milli({{now:Int64}}, 'UTC') - INTERVAL {days} DAY");
    let counts = format!(
        "SELECT topic, countIf(event = 'sent' AND {s1}) AS sent
       FROM forkrail.queue_events WHERE project = {{project:String}} AND {s7} {topic} AND event IN ('sent', 'gave_up', 'expired', 'deployment_gone')
       GROUP BY topic",
        s1 = since(1),
        s7 = since(7),
    );
    let consumers = format!(
        "SELECT topic, c AS consumer, countIf(event = 'sent') AS copies, countIf(event != 'sent') AS finished
       FROM forkrail.queue_events ARRAY JOIN splitByChar('\\n', consumer) AS c
       WHERE project = {{project:String}} AND {s7} {topic} AND (event = 'sent' OR event IN {FINISHED}) AND consumer != ''
       GROUP BY topic, c",
        s7 = since(7),
    );
    let gave_up = format!(
        "SELECT topic, consumer, countIf(last IN {GAVE_UP}) AS gave_up, sum(n) - count() AS again FROM (
         SELECT topic, consumer, message, count() AS n, argMax(event, time) AS last
         FROM forkrail.queue_events WHERE project = {{project:String}} AND {s7} {topic} AND event IN {FINISHED}
           AND message IN (SELECT message FROM forkrail.queue_events WHERE project = {{project:String}} AND {s7} {topic} AND event IN {GAVE_UP})
         GROUP BY topic, consumer, message)
       GROUP BY topic, consumer",
        s7 = since(7),
    );
    let deliveries = format!(
        "SELECT q.queue_topic AS topic, q.queue_consumer AS consumer,
              countIf(q.status >= 200 AND q.status < 300) AS delivered, countIf(q.queue_delivery > 1) AS retried,
              ifNotFinite(avg(q.total_ms), -1) AS avg_ms,
              sumIf(q.total_ms, q.time > fromUnixTimestamp64Milli({{now:Int64}}, 'UTC') - INTERVAL {RUNNING_OVER_S} SECOND) AS busy_ms,
              toUnixTimestamp64Milli(maxIf(q.time, q.status = 0 OR q.status >= 400)) AS error_at,
              argMaxIf(q.status, q.time, q.status = 0 OR q.status >= 400) AS error_status,
              argMaxIf(q.outcome, q.time, q.status = 0 OR q.status >= 400) AS error_outcome
       FROM forkrail.requests AS q
       WHERE q.project = {{project:String}} AND q.entry = 'queue' AND q.time > fromUnixTimestamp64Milli({{now:Int64}}, 'UTC') - INTERVAL 1 DAY {one}
       GROUP BY topic, consumer",
        one = if one { "AND q.queue_topic = {topic:String}" } else { "" },
    );
    let hourly = format!(
        "SELECT topic, toUnixTimestamp(toStartOfHour(time)) * 1000 AS h, count() AS n
       FROM forkrail.queue_events WHERE project = {{project:String}} AND event = 'sent' AND time >= fromUnixTimestamp64Milli({{hour:Int64}}, 'UTC') {topic}
       GROUP BY topic, h"
    );
    [counts, consumers, gave_up, deliveries, hourly]
}

fn first_hour(now: u64) -> u64 {
    (now / HOUR) * HOUR - 23 * HOUR
}

async fn read_queues(db: &Analytics, project: &str, only: Option<&str>, now: u64) -> Result<Read> {
    let params = [("project", project.to_owned()), ("topic", only.unwrap_or_default().to_owned()), ("now", now.to_string()), ("hour", first_hour(now).to_string())];
    let [counts, consumers, gave_up, deliveries, hourly] = queue_sql(only.is_some());
    Ok(Read {
        counts: db.query(&counts, &params).await?,
        consumers: db.query(&consumers, &params).await?,
        gave_up: db.query(&gave_up, &params).await?,
        deliveries: db.query(&deliveries, &params).await?,
        hourly: db.query(&hourly, &params).await?,
    })
}

/// Whether `pattern` (a topic, or a prefix ending in `*`) takes `topic`.
fn takes(pattern: &str, topic: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => topic.starts_with(prefix),
        None => pattern == topic,
    }
}

/// What a failed delivery got, in words.
fn error_words(status: u16, outcome: &str) -> String {
    // The router's 503 when no worker could start: the account's (or the project's) limit on
    // functions running at once. New AWS accounts start at 10.
    if outcome == "unavailable" {
        return "No function was free in time: too many were running at once (Infrastructure shows the account’s limit)".into();
    }
    if status != 0 {
        return format!("Answered {status}");
    }
    match outcome {
        "timeout" | "worker_timeout" => "Timed out".into(),
        "crashed" => "The function crashed".into(),
        "client_gone" => "The delivery was cut off".into(),
        "" => "No answer".into(),
        other => format!("No answer ({})", other.replace('_', " ")),
    }
}

fn topics_of(defs: &[RouteConsumer], data: &Read, now: u64, only: Option<&str>) -> Vec<Topic> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    match only {
        Some(one) => {
            names.insert(one.to_owned());
        }
        None => {
            names.extend(defs.iter().filter(|c| !c.topic.ends_with('*')).map(|c| c.topic.clone()));
            let seen = data.counts.iter().map(|r| &r.topic).chain(data.consumers.iter().map(|r| &r.topic)).chain(data.deliveries.iter().map(|r| &r.topic));
            names.extend(seen.filter(|t| !t.is_empty()).cloned());
        }
    }
    let first = first_hour(now);
    names
        .into_iter()
        .map(|name| {
            let counts = data.counts.iter().find(|r| r.topic == name);
            let mut hourly = vec![0u64; 24];
            for r in data.hourly.iter().filter(|r| r.topic == name) {
                let i = ((r.h as i64 - first as i64) as f64 / HOUR as f64).round() as i64;
                if (0..24).contains(&i) {
                    hourly[i as usize] += r.n;
                }
            }
            let blank = |group: &str, def: Option<&RouteConsumer>| Consumer {
                group: group.to_owned(),
                route: def.map_or_else(|| group.to_owned(), |d| d.path.clone()),
                file: def.map(|d| d.file.clone()).unwrap_or_default(),
                retry_after_seconds: def.and_then(|d| d.retry_after_s).unwrap_or(60),
                max_deliveries: def.and_then(|d| d.max_deliveries),
                max_concurrency: def.and_then(|d| d.max_concurrency),
                initial_delay_seconds: def.and_then(|d| d.initial_delay_s).unwrap_or(0),
                waiting: 0,
                in_flight: 0,
                avg_ms: None,
                last_error: None,
            };
            // Production's consumers of it, then any other that took its messages lately (an older deployment's).
            let mut groups: Vec<Consumer> = Vec::new();
            for d in defs.iter().filter(|d| takes(&d.topic, &name)) {
                match groups.iter_mut().find(|c| c.group == d.group) {
                    Some(c) => *c = blank(&d.group, Some(d)),
                    None => groups.push(blank(&d.group, Some(d))),
                }
            }
            for r in data.consumers.iter().filter(|r| r.topic == name) {
                if !groups.iter().any(|c| c.group == r.consumer) {
                    groups.push(blank(&r.consumer, None));
                }
            }
            let (mut delivered, mut retried, mut gave_up) = (0, 0, 0);
            for c in &mut groups {
                let pc = data.consumers.iter().find(|r| r.topic == name && r.consumer == c.group);
                let given = data.gave_up.iter().find(|r| r.topic == name && r.consumer == c.group);
                gave_up += given.map_or(0, |g| g.gave_up);
                // A copy sent again finishes once more: once is what its send is owed.
                c.waiting = pc.map_or(0, |pc| (pc.copies + given.map_or(0, |g| g.again)).saturating_sub(pc.finished));
                if let Some(d) = data.deliveries.iter().find(|r| r.topic == name && r.consumer == c.group) {
                    delivered += d.delivered;
                    retried += d.retried;
                    c.avg_ms = d.avg_ms.filter(|ms| *ms >= 0.0).map(|ms| ms.round() as u64);
                    c.in_flight = c.waiting.min((d.busy_ms / (RUNNING_OVER_S * 1000) as f64).round() as u64);
                    if d.error_at > 0 {
                        c.last_error = Some(LastError { at: d.error_at as u64, message: error_words(d.error_status, &d.error_outcome) });
                    }
                }
            }
            let waiting = groups.iter().map(|c| c.waiting).sum();
            Topic { name, consumers: groups, hourly, sent: counts.map_or(0, |c| c.sent), delivered, retried, waiting, gave_up }
        })
        .collect()
}

/* ── workflows ────────────────────────────────────────────────────────────── */

#[derive(Debug, Default, Deserialize)]
struct ListedRow {
    run: String,
    workflow: String,
    status: String,
    step: String,
    until: u64,
    started: u64,
    last: u64,
    deployment: String,
    environment: String,
    /// `[slot, event, correlation]`, in no order.
    #[serde(deserialize_with = "marks")]
    events: Vec<(u32, String, String)>,
}

/// The strip's tuples, as arrays or, where ClickHouse names a tuple's parts, as objects.
fn marks<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<(u32, String, String)>, D::Error> {
    let list = Vec::<Value>::deserialize(d)?;
    Ok(list
        .into_iter()
        .filter_map(|v| {
            let part = |i: usize, key: &str| v.get(i).or_else(|| v.get(key)).cloned();
            let slot = part(0, "slot")?.as_u64()? as u32;
            Some((slot, part(1, "event")?.as_str()?.to_owned(), part(2, "correlation")?.as_str()?.to_owned()))
        })
        .collect())
}

#[derive(Debug, Deserialize)]
struct CountRow {
    s: String,
    n: u64,
}

#[derive(Debug, Deserialize)]
struct WorkflowRow {
    workflow: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct EventRow {
    at: u64,
    slot: u32,
    event: String,
    step: String,
    correlation: String,
    status: String,
    workflow: String,
    deployment: String,
    environment: String,
    until: u64,
    bytes: u64,
}

/// The reads: a project's runs, their counts by status and their workflows; one run's events.
mod workflow_sql {
    use super::{EVENTS_MAX, LIST_MAX, MARK_EVENTS, RUN_DAYS};

    const ENDED: &str = "('completed', 'failed', 'cancelled')";
    const WAITS: &str = "('wait_created', 'hook_created')";

    fn since() -> String {
        format!("time > fromUnixTimestamp64Milli({{now:Int64}}, 'UTC') - INTERVAL {RUN_DAYS} DAY")
    }

    /// A run's status as the dashboard says it, from its last status and event.
    fn status() -> String {
        format!("multiIf(argMax(status, slot) IN {ENDED}, argMax(status, slot), argMax(event, slot) IN {WAITS}, 'waiting', 'running')")
    }

    pub fn runs() -> String {
        format!(
            "SELECT run, argMax(workflow, slot) AS workflow, {status} AS status, argMaxIf(step, slot, step != '') AS step,
            argMaxIf(until, slot, event = 'wait_created') AS until,
            toUnixTimestamp64Milli(min(time)) AS started, toUnixTimestamp64Milli(max(time)) AS last,
            argMax(deployment, slot) AS deployment, argMax(environment, slot) AS environment,
            groupArray({MARK_EVENTS})((slot, event, correlation)) AS events
     FROM forkrail.workflow_events WHERE project = {{project:String}} AND {since}
     GROUP BY run ORDER BY started DESC LIMIT {LIST_MAX}",
            status = status(),
            since = since(),
        )
    }

    pub fn counts() -> String {
        format!("SELECT s, count() AS n FROM (SELECT run, {status} AS s FROM forkrail.workflow_events WHERE project = {{project:String}} AND {since} GROUP BY run) GROUP BY s", status = status(), since = since())
    }

    pub fn workflows() -> String {
        format!("SELECT DISTINCT workflow FROM forkrail.workflow_events WHERE project = {{project:String}} AND {since} AND workflow != '' ORDER BY workflow LIMIT 200", since = since())
    }

    pub fn run() -> String {
        format!(
            "SELECT toUnixTimestamp64Milli(time) AS at, slot, event, step, correlation, status, workflow, deployment, environment, until, bytes
     FROM forkrail.workflow_events WHERE project = {{project:String}} AND run = {{run:String}} AND {since}
     ORDER BY slot, time LIMIT {EVENTS_MAX}",
            since = since(),
        )
    }
}

async fn run_events(ctx: &Ctx, project: &str, id: &str) -> Result<Vec<EventRow>> {
    if !valid_run(id) {
        bail!("{id:?} isn't a run id");
    }
    let db = Analytics::connect(ctx).await?;
    if !runs_recorded(&db).await? {
        bail!("Not found: no run {id} in {project}");
    }
    db.query(&workflow_sql::run(), &[("project", project.to_owned()), ("run", id.to_owned()), ("now", now_ms().to_string())]).await
}

/// The deployment a run ran on: the one its events were last written from.
async fn run_deployment(ctx: &Ctx, project: &str, id: &str) -> Result<String> {
    let rows = run_events(ctx, project, id).await?;
    match rows.iter().max_by_key(|r| r.slot).map(|r| r.deployment.clone()) {
        Some(d) if !d.is_empty() => Ok(d),
        _ => bail!("Not found: no run {id} in {project}"),
    }
}

/// `workflow//./src/flows/signup//signup` → its function's name and its file.
fn name_of(id: &str) -> (String, String) {
    let parts: Vec<&str> = id.split("//").collect();
    if parts.len() >= 3 {
        let name = parts[parts.len() - 1];
        let file = parts[1..parts.len() - 1].join("//");
        return (if name.is_empty() { id.to_owned() } else { name.to_owned() }, file.strip_prefix("./").unwrap_or(&file).to_owned());
    }
    (id.to_owned(), String::new())
}

/// Where a step, sleep or hook is, after its events so far (newest last).
fn state_of(kind: StepKind, events: &[&str], run_ended: bool) -> StepStatus {
    let has = |e: &str| events.contains(&e);
    let status = match kind {
        StepKind::Sleep if has("wait_completed") => StepStatus::Done,
        StepKind::Sleep => StepStatus::Waiting,
        StepKind::Hook if has("hook_disposed") || has("hook_received") => StepStatus::Done,
        StepKind::Hook => StepStatus::Waiting,
        StepKind::Step => match events.last().copied() {
            Some("step_completed") => StepStatus::Done,
            Some("step_failed") => StepStatus::Failed,
            Some("step_retrying") => StepStatus::Retrying,
            Some("step_started") => StepStatus::Running,
            _ => StepStatus::Waiting,
        },
    };
    // A run that ended leaves nothing going.
    if run_ended && !matches!(status, StepStatus::Done | StepStatus::Failed) { StepStatus::Cancelled } else { status }
}

/// A run's strip: one mark per step, sleep and hook, in the order it reached them.
fn marks_of(events: &[(u32, String, String)], status: RunStatus) -> Vec<StepMark> {
    let mut by: BTreeMap<&str, (StepKind, u32, Vec<(u32, &str)>)> = BTreeMap::new();
    for (slot, event, corr) in events {
        let Some(kind) = StepKind::of(event) else { continue };
        if corr.is_empty() {
            continue;
        }
        let at = by.entry(corr).or_insert((kind, *slot, vec![]));
        at.1 = at.1.min(*slot);
        at.2.push((*slot, event));
    }
    let mut marks: Vec<_> = by.into_values().collect();
    marks.sort_by_key(|m| m.1);
    marks
        .into_iter()
        .map(|(kind, _, mut events)| {
            events.sort_by_key(|e| e.0);
            let names: Vec<&str> = events.iter().map(|e| e.1).collect();
            StepMark { kind, status: state_of(kind, &names, status.ended()) }
        })
        .collect()
}

/// What the run is on now or stopped at.
fn at_of(status: RunStatus, step: &str, marks: &[StepMark]) -> Option<String> {
    if status == RunStatus::Waiting {
        match marks.last().map(|m| m.kind) {
            Some(StepKind::Sleep) => return Some("sleep".into()),
            Some(StepKind::Hook) => return Some("hook".into()),
            _ => {}
        }
    }
    if status == RunStatus::Completed || step.is_empty() {
        return None;
    }
    Some(name_of(step).0)
}

fn run_list_of(rows: Vec<ListedRow>, counts: Vec<CountRow>, workflows: Vec<WorkflowRow>) -> RunList {
    let mut by = RunCounts::default();
    for c in counts {
        *match RunStatus::of(&c.s) {
            RunStatus::Running => &mut by.running,
            RunStatus::Waiting => &mut by.waiting,
            RunStatus::Completed => &mut by.completed,
            RunStatus::Failed => &mut by.failed,
            RunStatus::Cancelled => &mut by.cancelled,
        } += c.n;
    }
    let names: BTreeSet<String> = workflows.iter().map(|w| name_of(&w.workflow).0).collect();
    RunList { counts: by, workflows: names.into_iter().collect(), runs: rows.iter().map(summary_of).collect() }
}

fn summary_of(r: &ListedRow) -> RunSummary {
    let status = RunStatus::of(&r.status);
    let marks = marks_of(&r.events, status);
    let sleeping = status == RunStatus::Waiting && marks.last().is_some_and(|m| m.kind == StepKind::Sleep);
    RunSummary {
        id: r.run.clone(),
        workflow: name_of(&r.workflow).0,
        status,
        started_at: r.started,
        ended_at: status.ended().then_some(r.last),
        at: at_of(status, &r.step, &marks),
        wake_at: (sleeping && r.until > 0).then_some(r.until),
        marks,
        deployment: deploy_of(&r.deployment, &r.environment),
    }
}

/// One run from its events, oldest first; None when it has none.
fn run_of(id: &str, mut events: Vec<EventRow>) -> Option<RunDetail> {
    if events.is_empty() {
        return None;
    }
    events.sort_by(|a, b| a.slot.cmp(&b.slot).then(a.at.cmp(&b.at)));
    let last = events.last()?.clone();
    let status = match last.status.as_str() {
        "completed" | "failed" | "cancelled" => RunStatus::of(&last.status),
        _ if last.event == "wait_created" || last.event == "hook_created" => RunStatus::Waiting,
        _ => RunStatus::Running,
    };
    let done = status.ended();
    let started_at = events[0].at;
    let ended_at = done.then_some(last.at);
    let workflow_id = events.iter().find(|e| !e.workflow.is_empty()).map(|e| e.workflow.as_str()).unwrap_or_default();
    let (name, file) = name_of(workflow_id);

    // Each step, sleep and hook, in the order the run reached them.
    let mut order: Vec<&str> = Vec::new();
    let mut of: BTreeMap<&str, Vec<&EventRow>> = BTreeMap::new();
    for e in &events {
        if StepKind::of(&e.event).is_none() || e.correlation.is_empty() {
            continue;
        }
        of.entry(&e.correlation).or_insert_with(|| {
            order.push(&e.correlation);
            vec![]
        }).push(e);
    }
    let steps: Vec<Step> = order
        .iter()
        .map(|corr| {
            let list = &of[corr];
            let kind = StepKind::of(&list[0].event).expect("kept only steps, sleeps and hooks");
            let named = list.iter().find(|e| !e.step.is_empty()).map(|e| e.step.as_str()).unwrap_or_default();
            let names: Vec<&str> = list.iter().map(|e| e.event.as_str()).collect();
            let state = state_of(kind, &names, done);
            let mut attempts = Vec::new();
            let mut open: Option<u64> = None;
            for e in list {
                if e.event == "step_started" {
                    open = Some(e.at);
                }
                if matches!(e.event.as_str(), "step_completed" | "step_failed" | "step_retrying")
                    && let Some(began) = open.take()
                {
                    let error = match e.event.as_str() {
                        "step_failed" => Some("Failed".to_owned()),
                        "step_retrying" => Some("Failed, tried again".to_owned()),
                        _ => None,
                    };
                    attempts.push(Attempt { at: began, ms: e.at.saturating_sub(began), error });
                }
            }
            if let Some(began) = open {
                attempts.push(Attempt { at: began, ms: 0, error: None });
            }
            let closing = list.iter().rev().find(|e| matches!(e.event.as_str(), "step_completed" | "step_failed" | "wait_completed" | "hook_received" | "hook_disposed"));
            let until = (kind == StepKind::Sleep).then(|| list.iter().find(|e| e.event == "wait_created" && e.until > 0).map(|e| e.until)).flatten();
            Step {
                id: (*corr).to_owned(),
                name: if kind == StepKind::Step { Some(name_of(named).0).filter(|n| !n.is_empty()).unwrap_or_else(|| "step".into()) } else { String::new() },
                kind,
                status: state,
                started_at: list[0].at,
                ended_at: match state {
                    StepStatus::Done | StepStatus::Failed => Some(closing.unwrap_or(list.last().expect("one event at least")).at),
                    StepStatus::Cancelled => ended_at,
                    _ => None,
                },
                attempts,
                max_attempts: 0,
                until,
            }
        })
        .collect();
    let marks: Vec<StepMark> = steps.iter().map(|s| StepMark { kind: s.kind, status: s.status }).collect();
    let failed_at = (status == RunStatus::Failed).then(|| steps.iter().rev().find(|s| s.status == StepStatus::Failed)).flatten();
    let last_step = steps.iter().rev().find(|s| s.kind == StepKind::Step).map(|s| s.name.as_str()).unwrap_or_default();
    let sleeping = status == RunStatus::Waiting && steps.last().is_some_and(|s| s.kind == StepKind::Sleep);
    Some(RunDetail {
        summary: RunSummary {
            id: id.to_owned(),
            workflow: name,
            status,
            started_at,
            ended_at,
            at: at_of(status, last_step, &marks),
            wake_at: if sleeping { steps.last().and_then(|s| s.until) } else { None },
            marks,
            deployment: deploy_of(&last.deployment, &last.environment),
        },
        file,
        started_by: String::new(),
        input: String::new(),
        // Why it failed is in the run's own storage and its logs: here, only where.
        error: (status == RunStatus::Failed).then(|| RunError { name: String::new(), message: String::new(), step: failed_at.map(|s| s.name.clone()) }),
        events: events.len() as u64,
        bytes: events.iter().map(|e| e.bytes).sum(),
        kept_until: ended_at.map(|at| at + KEPT_MS),
        keep_days: KEPT_MS / 86_400_000,
        steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(topic: &str, group: &str) -> RouteConsumer {
        RouteConsumer { path: format!("/api/{group}"), group: group.into(), topic: topic.into(), file: format!("api/{group}.ts"), retry_after_s: Some(30), initial_delay_s: None, max_deliveries: Some(5), max_concurrency: None }
    }

    #[test]
    fn topics_from_consumers_and_rows() {
        let now = 1_798_000_000_000;
        let data = Read {
            counts: vec![Counts { topic: "orders".into(), sent: 12 }],
            consumers: vec![PerConsumer { topic: "orders".into(), consumer: "api-orders".into(), copies: 12, finished: 9 }, PerConsumer { topic: "orders".into(), consumer: "old".into(), copies: 2, finished: 2 }],
            // Two given up on: one sent again and done, one still kept.
            gave_up: vec![GaveUpCounts { topic: "orders".into(), consumer: "api-orders".into(), gave_up: 1, again: 1 }],
            deliveries: vec![Deliveries { topic: "orders".into(), consumer: "api-orders".into(), delivered: 9, retried: 2, avg_ms: Some(41.6), busy_ms: 600_000.0, error_at: 1_797_999_000_000, error_status: 500, error_outcome: "ok".into() }],
            hourly: vec![Hourly { topic: "orders".into(), h: first_hour(now) + 23 * HOUR, n: 12 }],
        };
        let topics = topics_of(&[def("orders", "api-orders"), def("emails-*", "api-emails"), def("__wkf_workflow_*", "flow")], &data, now, None);
        assert_eq!(topics.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["orders"]);
        let t = &topics[0];
        assert_eq!((t.sent, t.delivered, t.retried, t.waiting, t.gave_up), (12, 9, 2, 4, 1));
        assert_eq!(t.hourly[23], 12);
        assert_eq!(t.consumers.iter().map(|c| c.group.as_str()).collect::<Vec<_>>(), ["api-orders", "old"]);
        let c = &t.consumers[0];
        assert_eq!((c.retry_after_seconds, c.max_deliveries, c.avg_ms, c.in_flight), (30, Some(5), Some(42), 2));
        assert_eq!(c.last_error.as_ref().unwrap().message, "Answered 500");
        assert_eq!(t.consumers[1].route, "old");
        // One topic by name: a prefix's consumer takes it.
        let one = topics_of(&[def("emails-*", "api-emails")], &Read::default(), now, Some("emails-welcome"));
        assert_eq!(one[0].consumers[0].group, "api-emails");
        assert_eq!(error_words(0, "worker_timeout"), "Timed out");
        assert_eq!(error_words(0, "no_route"), "No answer (no route)");
        assert!(error_words(503, "unavailable").starts_with("No function was free"));
    }

    fn ev(slot: u32, at: u64, event: &str, corr: &str, status: &str) -> EventRow {
        EventRow { at, slot, event: event.into(), step: if event.starts_with("step_") { "step//./src/flows/signup//sendEmail".into() } else { String::new() }, correlation: corr.into(), status: status.into(), workflow: "workflow//./src/flows/signup//welcome".into(), deployment: "dpl_1".into(), environment: "production".into(), until: if event == "wait_created" { 5_000 } else { 0 }, bytes: 10 }
    }

    #[test]
    fn runs_from_events() {
        let id = "wrun_01KDZ3Q5S0V8J7K2M4N6P8R0T2";
        assert!(valid_run(id));
        assert!(!valid_run("wrun_../x"));
        let events = vec![
            ev(1, 1000, "run_created", "", "pending"),
            ev(2, 1001, "run_started", "", "running"),
            ev(3, 1002, "step_created", "step_1", "running"),
            ev(4, 1003, "step_started", "step_1", "running"),
            ev(5, 1010, "step_retrying", "step_1", "running"),
            ev(6, 1020, "step_started", "step_1", "running"),
            ev(7, 1030, "step_completed", "step_1", "running"),
            ev(8, 1031, "wait_created", "wait_1", "running"),
        ];
        let run = run_of(id, events.clone()).unwrap();
        assert_eq!(run.summary.status, RunStatus::Waiting);
        assert_eq!(run.summary.workflow, "welcome");
        assert_eq!(run.file, "src/flows/signup");
        assert_eq!(run.summary.at.as_deref(), Some("sleep"));
        assert_eq!(run.summary.wake_at, Some(5_000));
        assert_eq!(run.steps.len(), 2);
        assert_eq!(run.steps[0].name, "sendEmail");
        assert_eq!(run.steps[0].attempts, vec![Attempt { at: 1003, ms: 7, error: Some("Failed, tried again".into()) }, Attempt { at: 1020, ms: 10, error: None }]);
        assert_eq!((run.steps[0].status, run.steps[1].status), (StepStatus::Done, StepStatus::Waiting));
        assert_eq!((run.events, run.bytes, run.kept_until), (8, 80, None));
        // Cancelled while it slept: what was waiting is cancelled.
        let mut cancelled = events.clone();
        cancelled.push(ev(9, 1100, "run_cancelled", "", "cancelled"));
        let run = run_of(id, cancelled).unwrap();
        assert_eq!(run.summary.status, RunStatus::Cancelled);
        assert_eq!(run.steps[1].status, StepStatus::Cancelled);
        assert_eq!(run.kept_until, Some(1100 + KEPT_MS));
        assert_eq!(run.keep_days, 7);
        // The list's strip, from the same events in no order.
        let row = ListedRow {
            run: id.into(),
            workflow: "workflow//./src/flows/signup//welcome".into(),
            status: "waiting".into(),
            step: "step//./src/flows/signup//sendEmail".into(),
            until: 5_000,
            started: 1000,
            last: 1031,
            deployment: "dpl_1".into(),
            environment: "preview".into(),
            events: events.iter().rev().map(|e| (e.slot, e.event.clone(), e.correlation.clone())).collect(),
        };
        let list = run_list_of(vec![row], vec![CountRow { s: "waiting".into(), n: 1 }, CountRow { s: "failed".into(), n: 2 }], vec![WorkflowRow { workflow: "workflow//./src/flows/signup//welcome".into() }]);
        let s = &list.runs[0];
        assert_eq!(s.marks, vec![StepMark { kind: StepKind::Step, status: StepStatus::Done }, StepMark { kind: StepKind::Sleep, status: StepStatus::Waiting }]);
        assert_eq!((s.wake_at, s.deployment.target.as_str()), (Some(5_000), "preview"));
        assert_eq!((list.counts.waiting, list.counts.failed), (1, 2));
        assert_eq!(list.workflows, ["welcome"]);
        // The shapes read back as the dashboard writes them.
        let value = serde_json::to_value(&run_of(id, events).unwrap()).unwrap();
        assert_eq!(value["startedAt"], 1000);
        assert_eq!(value["steps"][0]["maxAttempts"], 0);
        let back: RunDetail = serde_json::from_value(value).unwrap();
        assert_eq!(back.summary.id, id);
    }

    #[test]
    fn ops_are_the_dashboards() {
        let op: JobsOp = serde_json::from_value(json!({ "op": "resend", "project": "shop", "topic": "orders", "refs": ["a"] })).unwrap();
        assert!(op.changes());
        assert_eq!(op.project(), "shop");
        assert_eq!(serde_json::to_value(JobsOp::Runs { project: "shop".into() }).unwrap(), json!({ "op": "runs", "project": "shop" }));
        assert!(!JobsOp::Topic { project: "shop".into(), topic: "orders".into() }.changes());
        assert_eq!(name_of("plain"), ("plain".to_owned(), String::new()));
    }
}
