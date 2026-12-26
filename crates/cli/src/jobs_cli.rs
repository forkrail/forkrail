//! `forkrail queues …` and `forkrail workflows …`: a project's queue topics and workflow runs, as
//! the dashboard's Workflows page shows them, and its Send again, Cancel run and Run again
//! (jobs.rs). Signed in, each op goes through the dashboard's API as you (`POST jobs`); with
//! `--aws`, straight to the install.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::jobs::{self, JobsOp, RunDetail, RunList, RunStatus, StepKind, StepStatus, Topic, TopicDetail};
use crate::routing_cli::Via;

/// Rounds of Send again `--all` makes at most: a listing has the 50 newest each time.
const RESEND_ROUNDS: usize = 20;

#[derive(Subcommand)]
pub enum QueuesCommand {
    /// A project's topics (production's consumers, and any topic with messages in the last 7
    /// days): what was sent in 24 hours, delivered, retried, waiting and given up on.
    Ls { project: String },
    /// One topic: its consumers and how they retry, and the messages given up on in the last 7
    /// days, each with the ref `resend` takes.
    Inspect { project: String, topic: String },
    /// Send messages given up on again, each to the consumer that gave up on it, its tries reset:
    /// the REFs `inspect` shows, or every one with --all.
    Resend {
        project: String,
        topic: String,
        #[arg(value_name = "REF", required_unless_present = "all")]
        refs: Vec<String>,
        #[arg(long, conflicts_with = "refs")]
        all: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum StatusArg {
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

impl StatusArg {
    fn status(self) -> RunStatus {
        match self {
            StatusArg::Running => RunStatus::Running,
            StatusArg::Waiting => RunStatus::Waiting,
            StatusArg::Completed => RunStatus::Completed,
            StatusArg::Failed => RunStatus::Failed,
            StatusArg::Cancelled => RunStatus::Cancelled,
        }
    }
}

#[derive(Subcommand)]
pub enum WorkflowsCommand {
    /// A project's workflow runs of the last 30 days, newest first (200 at most).
    Ls {
        project: String,
        /// Only runs that stand so.
        #[arg(long)]
        status: Option<StatusArg>,
        /// Only runs of this workflow (its function's name).
        #[arg(long)]
        workflow: Option<String>,
    },
    /// One run, step by step: each step's tries, sleeps and hooks.
    Inspect { project: String, run: String },
    /// Cancel a run: a step already running finishes, nothing after it starts.
    Cancel { project: String, run: String },
    /// Start a new run of a run's workflow, with the same input, on the deployment it ran on.
    Rerun { project: String, run: String },
}

/// What a `--json` answer of `forkrail queues …` is: the API's own.
pub async fn queues_json(via: Via<'_>, command: QueuesCommand) -> Result<Value> {
    match command {
        QueuesCommand::Ls { project } => send(&via, JobsOp::Topics { project }).await,
        QueuesCommand::Inspect { project, topic } => send(&via, JobsOp::Topic { project, topic }).await,
        QueuesCommand::Resend { project, topic, refs, all } => resend(&via, project, topic, refs, all).await,
    }
}

/// What a `--json` answer of `forkrail workflows …` is: the API's own, a listing filtered.
pub async fn workflows_json(via: Via<'_>, command: WorkflowsCommand) -> Result<Value> {
    match command {
        WorkflowsCommand::Ls { project, status, workflow } => {
            let mut list: RunList = serde_json::from_value(send(&via, JobsOp::Runs { project }).await?).context("the runs, as the install gave them")?;
            list.runs.retain(|r| status.is_none_or(|s| r.status == s.status()) && workflow.as_ref().is_none_or(|w| &r.workflow == w));
            Ok(serde_json::to_value(list)?)
        }
        WorkflowsCommand::Inspect { project, run } => send(&via, JobsOp::Run { project, id: run }).await,
        WorkflowsCommand::Cancel { project, run } => send(&via, JobsOp::Cancel { project, id: run }).await,
        WorkflowsCommand::Rerun { project, run } => send(&via, JobsOp::Rerun { project, id: run }).await,
    }
}

pub async fn queues(via: Via<'_>, command: QueuesCommand) -> Result<()> {
    match command {
        QueuesCommand::Ls { project } => {
            let answer = send(&via, JobsOp::Topics { project: project.clone() }).await?;
            let topics: Vec<Topic> = serde_json::from_value(answer["topics"].clone()).context("the topics, as the install gave them")?;
            print_topics(&project, &topics);
        }
        QueuesCommand::Inspect { project, topic } => {
            let detail: TopicDetail = serde_json::from_value(send(&via, JobsOp::Topic { project: project.clone(), topic }).await?).context("the topic, as the install gave it")?;
            print_topic(&project, &detail, Utc::now());
        }
        QueuesCommand::Resend { project, topic, refs, all } => {
            let answer = resend(&via, project.clone(), topic.clone(), refs, all).await?;
            let sent = answer["sent"].as_u64().unwrap_or(0);
            let gone = answer["gone"].as_array().map_or(0, Vec::len);
            println!("{sent} message(s) of {project}'s {topic} sent again{}", if gone > 0 { format!("; {gone} gone already (sent again, or past what's kept)") } else { String::new() });
        }
    }
    Ok(())
}

pub async fn workflows(via: Via<'_>, command: WorkflowsCommand) -> Result<()> {
    match command {
        WorkflowsCommand::Ls { project, status, workflow } => {
            let list: RunList = serde_json::from_value(workflows_json(via, WorkflowsCommand::Ls { project: project.clone(), status, workflow }).await?).context("the runs, as the install gave them")?;
            print_runs(&project, &list, Utc::now());
        }
        WorkflowsCommand::Inspect { project, run } => {
            let detail: RunDetail = serde_json::from_value(send(&via, JobsOp::Run { project: project.clone(), id: run }).await?).context("the run, as the install gave it")?;
            print_run(&project, &detail, Utc::now());
        }
        WorkflowsCommand::Cancel { project, run } => {
            send(&via, JobsOp::Cancel { project: project.clone(), id: run.clone() }).await?;
            println!("asked {project}'s run {run} to cancel: a step already running finishes first; `forkrail workflows inspect {project} {run}` shows it");
        }
        WorkflowsCommand::Rerun { project, run } => {
            send(&via, JobsOp::Rerun { project: project.clone(), id: run.clone() }).await?;
            println!("asked for a new run of {project}'s run {run}'s workflow: `forkrail workflows ls {project}` shows it within seconds");
        }
    }
    Ok(())
}

async fn send(via: &Via<'_>, op: JobsOp) -> Result<Value> {
    match via {
        Via::Aws(ctx) => jobs::run(ctx, op, None).await,
        Via::Api(client) => {
            let body = serde_json::to_value(&op)?;
            if op.changes() { client.post("jobs", body).await } else { client.ask("jobs", body).await }
        }
    }
}

/// Send again: the refs named, or with `all` each one a listing shows, round after round.
async fn resend(via: &Via<'_>, project: String, topic: String, refs: Vec<String>, all: bool) -> Result<Value> {
    if !all {
        return send(via, JobsOp::Resend { project, topic, refs }).await;
    }
    let (mut sent, mut gone) = (0u64, Vec::<Value>::new());
    for _ in 0..RESEND_ROUNDS {
        let detail: TopicDetail = serde_json::from_value(send(via, JobsOp::Topic { project: project.clone(), topic: topic.clone() }).await?).context("the topic, as the install gave it")?;
        let refs: Vec<String> = detail.gave_up_list.into_iter().map(|m| m.reference).collect();
        if refs.is_empty() {
            break;
        }
        let answer = send(via, JobsOp::Resend { project: project.clone(), topic: topic.clone(), refs }).await?;
        let round = answer["sent"].as_u64().unwrap_or(0);
        let lost = answer["gone"].as_array().cloned().unwrap_or_default();
        if round == 0 && lost.is_empty() {
            break;
        }
        sent += round;
        gone.extend(lost);
    }
    Ok(json!({ "sent": sent, "gone": gone }))
}

/* ── printing ─────────────────────────────────────────────────────────────── */

fn at(ms: u64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms as i64).map_or_else(|| "-".into(), |t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

/// `3m ago`, `in 2h`.
fn ago(ms: u64, now: DateTime<Utc>) -> String {
    let diff = now.timestamp_millis() - ms as i64;
    let (s, future) = ((diff.abs() / 1000) as u64, diff < 0);
    let words = match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    };
    if future { format!("in {words}") } else { format!("{words} ago") }
}

fn duration(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms} ms"),
        1000..60_000 => format!("{:.1} s", ms as f64 / 1000.0),
        60_000..3_600_000 => format!("{}m {}s", ms / 60_000, ms % 60_000 / 1000),
        _ => format!("{}h {}m", ms / 3_600_000, ms % 3_600_000 / 60_000),
    }
}

fn seconds(s: u32) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", (s as f64 / 60.0).round()),
        _ => format!("{} h", (s as f64 / 3600.0).round()),
    }
}

fn print_topics(project: &str, topics: &[Topic]) {
    if topics.is_empty() {
        println!("{project} has no queue topics: production sets no consumer, and nothing was sent in the last 7 days");
        return;
    }
    let width = topics.iter().map(|t| t.name.len()).max().unwrap_or(5).max(5);
    println!("{:<width$}  {:>8}  {:>9}  {:>7}  {:>7}  {:>7}  CONSUMERS", "TOPIC", "SENT 24H", "DELIVERED", "RETRIED", "WAITING", "GAVE UP");
    for t in topics {
        let consumers: Vec<&str> = t.consumers.iter().map(|c| c.group.as_str()).collect();
        println!("{:<width$}  {:>8}  {:>9}  {:>7}  {:>7}  {:>7}  {}", t.name, t.sent, t.delivered, t.retried, t.waiting, t.gave_up, if consumers.is_empty() { "none".into() } else { consumers.join(", ") });
    }
}

fn print_topic(project: &str, t: &TopicDetail, now: DateTime<Utc>) {
    let topic = &t.topic;
    println!("{project}'s {}: {} sent in 24 hours, {} delivered, {} retried, {} waiting, {} given up on in 7 days", topic.name, topic.sent, topic.delivered, topic.retried, topic.waiting, topic.gave_up);
    let peak = topic.hourly.iter().copied().max().unwrap_or(0);
    if peak > 0 {
        const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let strip: String = topic.hourly.iter().map(|&n| if n == 0 { ' ' } else { BARS[((n * 7) / peak) as usize] }).collect();
        println!("sends an hour, the last 24: [{strip}] (most {peak})");
    }
    if topic.consumers.is_empty() {
        println!("no consumer: production sets none for it in vercel.json");
    }
    for c in &topic.consumers {
        let mut how = vec![format!("retry after {}", seconds(c.retry_after_seconds))];
        if let Some(n) = c.max_deliveries {
            how.push(format!("{n} tries"));
        }
        if let Some(n) = c.max_concurrency {
            how.push(format!("{n} at once"));
        }
        if c.initial_delay_seconds > 0 {
            how.push(format!("starts after {}", seconds(c.initial_delay_seconds)));
        }
        println!("  consumer {}  {}{}", c.group, c.route, if c.file.is_empty() { String::new() } else { format!(" ({})", c.file) });
        println!("    {}; {} waiting, {} running{}", how.join(", "), c.waiting, c.in_flight, c.avg_ms.map(|ms| format!(", {} a delivery", duration(ms))).unwrap_or_default());
        if let Some(e) = &c.last_error {
            println!("    last error {}: {}", ago(e.at, now), e.message);
        }
    }
    if t.gave_up_list.is_empty() {
        println!("no messages given up on in the last 7 days");
        return;
    }
    println!("given up on ({}, newest first; `forkrail queues resend {project} {} REF…` or --all sends them again):", t.gave_up_list.len(), topic.name);
    for m in &t.gave_up_list {
        println!("  {}  {}  {} tries, {} ({} bytes), kept until {}", m.reference, ago(m.at, now), m.attempts, m.error, m.bytes, at(m.expires_at));
        let preview: String = m.preview.chars().take(120).map(|c| if c.is_control() { ' ' } else { c }).collect();
        if !preview.is_empty() {
            println!("    {preview}{}", if m.preview.chars().count() > 120 { "…" } else { "" });
        }
    }
}

fn step_mark(kind: StepKind, status: StepStatus) -> char {
    match (kind, status) {
        (_, StepStatus::Done) => '●',
        (_, StepStatus::Failed) => '✕',
        (_, StepStatus::Cancelled) => '-',
        (StepKind::Sleep, _) => 'z',
        (StepKind::Hook, _) => 'h',
        (_, StepStatus::Retrying) => '!',
        (_, StepStatus::Running) => '◐',
        (_, StepStatus::Waiting) => '○',
    }
}

fn print_runs(project: &str, list: &RunList, now: DateTime<Utc>) {
    let c = &list.counts;
    println!("{project}: runs of the last 30 days: {} running, {} waiting, {} completed, {} failed, {} cancelled", c.running, c.waiting, c.completed, c.failed, c.cancelled);
    if list.runs.is_empty() {
        println!("no runs{}", if list.workflows.is_empty() { "" } else { " that match" });
        return;
    }
    let width = list.runs.iter().map(|r| r.workflow.len()).max().unwrap_or(8).max(8);
    println!("{:<31}  {:<width$}  {:<9}  {:<10}  {:<9}  STEPS", "RUN", "WORKFLOW", "STATUS", "STARTED", "TOOK");
    for r in &list.runs {
        let took = match r.ended_at {
            Some(end) => duration(end.saturating_sub(r.started_at)),
            None => "-".into(),
        };
        let marks: String = r.marks.iter().map(|m| step_mark(m.kind, m.status)).collect();
        let on = match (r.status, &r.at, r.wake_at) {
            (RunStatus::Waiting, _, Some(wake)) => format!("  wakes {}", ago(wake, now)),
            (RunStatus::Completed, _, _) | (_, None, _) => String::new(),
            (_, Some(step), _) => format!("  at {step}"),
        };
        println!("{:<31}  {:<width$}  {:<9}  {:<10}  {:<9}  {marks}{on}", r.id, r.workflow, r.status.words(), ago(r.started_at, now), took);
    }
}

fn print_run(project: &str, r: &RunDetail, now: DateTime<Utc>) {
    let s = &r.summary;
    println!("run {} of {}{}: {}", s.id, s.workflow, if r.file.is_empty() { String::new() } else { format!(" ({})", r.file) }, s.status.words());
    println!("  deployment {} ({})", s.deployment.id, s.deployment.target);
    println!("  started    {} ({})", at(s.started_at), ago(s.started_at, now));
    if let Some(end) = s.ended_at {
        println!("  ended      {} (took {})", at(end), duration(end.saturating_sub(s.started_at)));
    }
    if let Some(wake) = s.wake_at {
        println!("  wakes      {} ({})", at(wake), ago(wake, now));
    }
    if let Some(e) = &r.error {
        println!("  failed{}; why is in its logs (`forkrail logs {project} --app`)", e.step.as_deref().map(|st| format!(" at step {st}")).unwrap_or_default());
    }
    println!("  {} events, {} bytes stored{}", r.events, r.bytes, r.kept_until.map(|k| format!("; its data is kept until {}", at(k))).unwrap_or_else(|| format!("; its data is kept {} days once it ends", r.keep_days)));
    for (i, step) in r.steps.iter().enumerate() {
        let what = match step.kind {
            StepKind::Step => format!("step {}", step.name),
            StepKind::Sleep => match step.until {
                Some(until) => format!("sleep until {}", at(until)),
                None => "sleep".into(),
            },
            StepKind::Hook => "hook".into(),
        };
        let took = match step.ended_at {
            Some(end) => format!(", {}", duration(end.saturating_sub(step.started_at))),
            None => String::new(),
        };
        let tries = if step.attempts.len() > 1 { format!(", {} tries", step.attempts.len()) } else { String::new() };
        println!("  {:>3}. {} {what}: {}{took}{tries}", i + 1, step_mark(step.kind, step.status), step.status.words());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_for_times() {
        let now = DateTime::<Utc>::from_timestamp_millis(1_798_000_000_000).unwrap();
        assert_eq!(ago(1_798_000_000_000 - 90_000, now), "1m ago");
        assert_eq!(ago(1_798_000_000_000 + 7_200_000, now), "in 2h");
        assert_eq!(duration(950), "950 ms");
        assert_eq!(duration(61_000), "1m 1s");
        assert_eq!(seconds(90), "2 min");
        assert_eq!(at(0), "1970-01-01 00:00:00 UTC");
    }
}
