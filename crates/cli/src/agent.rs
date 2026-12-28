//! What a coding agent asks of an install, answered as data instead of printed: the MCP server
//! (`forkrail mcp`, mcp.rs) and `--json` (main.rs) both answer from here. Everything goes
//! through the install's API as the person signed in (`forkrail login`, api.rs), so an agent can
//! do what its person may do and no more: their role decides, as in the dashboard.
//!
//! Nothing here prints to stdout: in `forkrail mcp` that's the protocol's own channel.
//!
//! A deploy is started, then waited for a while (`wait`): a build that's still going when the
//! wait ends is answered as `building`, and `deployment` waits again. An agent's tools usually
//! have a minute before their call times out; a build can take longer.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::{self, Client, LogPage, Refused};
use crate::deploy::check_project;
use crate::domains::DomainsOp;
use crate::observe;
use crate::progress::{self, Progress};
use crate::remote::RemoteDeploy;
use crate::report::Line;
use crate::spend::SpendOp;
use crate::state::{EnvTarget, Status};

/// How often a build is asked about while it's waited for.
const POLL_EVERY: Duration = Duration::from_millis(1500);
/// The most a call waits for a build.
pub const MAX_WAIT_S: u64 = 900;
/// Log lines kept of a failed build, in what's answered.
const FAILED_TAIL: usize = 40;

/// Answering `--json` on the command line rather than an MCP client: what to do next is said as
/// a command then, not a tool.
static CLI: AtomicBool = AtomicBool::new(false);

/// Say what to do next as `forkrail` commands, for `--json`.
pub fn for_cli() {
    CLI.store(true, Ordering::Relaxed);
}

/// What to do next: as a tool for an MCP client, as a command on the command line.
fn hint(tool: String, command: String) -> String {
    if CLI.load(Ordering::Relaxed) { command } else { tool }
}

/// The coding agent this runs under, from the variables its harness sets, if any: Claude Code,
/// Codex, Cursor, Gemini CLI and the rest. An agent never answers a prompt, and reads JSON.
pub fn detect() -> Option<&'static str> {
    detect_in(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

fn detect_in(set: impl Fn(&str) -> bool) -> Option<&'static str> {
    // As Vercel's detect-agent reads them; `AI_AGENT` names any other that says so.
    const AGENTS: &[(&str, &str)] = &[
        ("CLAUDECODE", "claude-code"),
        ("CLAUDE_CODE", "claude-code"),
        ("CODEX_SANDBOX", "codex"),
        ("CODEX_THREAD_ID", "codex"),
        ("CODEX_CI", "codex"),
        ("CURSOR_AGENT", "cursor"),
        ("CURSOR_TRACE_ID", "cursor"),
        ("GEMINI_CLI", "gemini"),
        ("OPENCODE", "opencode"),
        ("AUGMENT_AGENT", "augment"),
        ("REPL_ID", "replit"),
        ("AI_AGENT", "other"),
    ];
    AGENTS.iter().find(|(name, _)| set(name)).map(|&(_, agent)| agent)
}

/* ── who, and what there is ──────────────────────────────────── */

/// Who the login is, where, and in which team.
pub async fn whoami(client: &Client) -> Result<Value> {
    let mut me: Value = client.get("whoami").await?;
    if let Some(me) = me.as_object_mut() {
        me.insert("dashboard".into(), json!(client.base()));
    }
    Ok(me)
}

/// The team's projects, each with its production deployment and address.
pub async fn projects(client: &Client) -> Result<Value> {
    let list: Value = client.get("projects").await?;
    Ok(json!({ "projects": list.get("projects").cloned().unwrap_or(json!([])) }))
}

/// A project's deployments, the newest first, at most `limit`.
pub async fn deployments(client: &Client, project: &str, limit: usize) -> Result<Value> {
    check_project(project)?;
    let list: Value = client.get(&format!("projects/{project}/deployments")).await?;
    let mut rows: Vec<Value> = list.get("deployments").and_then(Value::as_array).cloned().unwrap_or_default();
    // Listed oldest first, as `forkrail ls` prints them.
    rows.sort_by(|a, b| b.get("created").and_then(Value::as_str).cmp(&a.get("created").and_then(Value::as_str)));
    let total = rows.len();
    rows.truncate(limit.max(1));
    Ok(json!({
        "project": list.get("project").cloned().unwrap_or(json!(project)),
        "production": list.get("production").cloned().unwrap_or(Value::Null),
        "total": total,
        "deployments": rows,
    }))
}

/// One deployment as an agent wants it: how it stands, where it answers, and why it failed.
pub async fn deployment(client: &Client, id: &str) -> Result<Value> {
    let id = api::checked_id(id)?;
    let shown: Value = client.get(&format!("deployments/{id}")).await?;
    Ok(summary(client, &shown))
}

fn summary(client: &Client, shown: &Value) -> Value {
    let record = shown.get("record").cloned().unwrap_or(Value::Null);
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let status = shown.get("status").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| text("status"));
    let urls = match shown.get("urls").and_then(Value::as_array) {
        Some(urls) => urls.clone(),
        None => record.get("hosts").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(|h| json!(format!("https://{h}"))).collect(),
    };
    let serving = shown.get("serving").cloned().unwrap_or(json!([]));
    let (project, id) = (text("project"), text("id"));
    let mut out = json!({
        "id": id,
        "project": project,
        "target": text("target"),
        "status": status,
        "urls": urls,
        "serving": serving,
        "created": text("created"),
        "error": record.get("error").cloned().unwrap_or(Value::Null),
        "page": page(client, &project, &id),
    });
    for key in ["ended_at", "building_at", "version", "runtime", "git"] {
        if let Some(v) = record.get(key).filter(|v| !v.is_null() && v.as_str() != Some("")) {
            out[key] = v.clone();
        }
    }
    out
}

/// A deployment's page in the dashboard.
fn page(client: &Client, project: &str, id: &str) -> String {
    format!("{}/projects/{project}/deployments/{id}", client.base())
}

/* ── build logs ──────────────────────────────────────────────── */

/// Every line of a deployment's build log written so far, and how the deployment stands.
async fn whole_log(client: &Client, id: &str) -> Result<(Vec<Line>, api::Standing)> {
    let mut lines: Vec<Line> = Vec::new();
    loop {
        let after = lines.last().map_or(0, |l| l.seq);
        let page: LogPage = client.get(&format!("deployments/{id}/log?after={after}")).await?;
        let got = page.lines.len();
        lines.extend(page.lines.into_iter().filter(|l| l.seq > after));
        if !page.more || got == 0 {
            return Ok((lines, page.deployment));
        }
    }
}

/// A line as an agent reads it: plain text, no colors, and what kind of line it is.
fn line_value(line: &Line, start: u64) -> Value {
    json!({
        "at_s": (line.t.saturating_sub(start) as f64 / 100.0).round() / 10.0,
        "stream": line.stream,
        "text": crate::buildlog::plain(&line.text),
    })
}

/// Whether a build log line reads like a failure.
fn looks_failed(line: &Line) -> bool {
    if line.stream == "stderr" {
        return true;
    }
    let lower = line.text.to_ascii_lowercase();
    ["error", "failed", "fatal", "cannot find", "not found", "exception", "traceback", "exit code"].iter().any(|w| lower.contains(w))
}

/// A deployment's build log: its last `tail` lines, or with `errors_only` its lines that read like
/// a failure (stderr, `error`, `failed`, …), and how the deployment stands.
pub async fn build_log(client: &Client, id: &str, tail: usize, errors_only: bool) -> Result<Value> {
    let id = api::checked_id(id)?;
    let (lines, standing) = whole_log(client, id).await?;
    let start = lines.first().map_or(0, |l| l.t);
    let picked: Vec<&Line> = if errors_only { lines.iter().filter(|l| looks_failed(l)).collect() } else { lines.iter().collect() };
    let tail = tail.clamp(1, 2000);
    let shown = &picked[picked.len().saturating_sub(tail)..];
    Ok(json!({
        "id": id,
        "status": standing.status.as_str(),
        "error": standing.error,
        "lines_total": lines.len(),
        "lines_shown": shown.len(),
        "still_building": standing.status.in_progress(),
        "lines": shown.iter().map(|l| line_value(l, start)).collect::<Vec<_>>(),
    }))
}

/* ── deploying ───────────────────────────────────────────────── */

/// A deploy as an agent asks for it.
#[derive(Default)]
pub struct DeployRequest {
    pub dir: PathBuf,
    pub project: Option<String>,
    pub production: bool,
    pub skip_domain: bool,
    pub no_cache: bool,
    pub memory: Option<u32>,
    pub concurrent: Option<bool>,
    pub same_source: bool,
}

/// Upload the project in `req.dir`, start its build in the install's builder, and wait up to
/// `wait` for it to end. `step` hears each step of the build as it begins.
pub async fn deploy(client: &Client, req: DeployRequest, wait: Duration, step: &(dyn Fn(&str) + Sync)) -> Result<Value> {
    let args = RemoteDeploy {
        dir: req.dir,
        prod: req.production,
        project: req.project,
        memory: req.memory,
        concurrent: req.concurrent,
        same_source: req.same_source,
        skip_domain: req.skip_domain,
        no_cache: req.no_cache,
        logs: false,
    };
    let begun = api::begin_deploy(client, args, &Progress::silent()).await.map_err(explain_deploy_refusal)?;
    step("uploaded; building");
    let mut out = wait_for(client, &begun.started.id, wait, step).await?;
    if let Some(page) = begun.started.dashboard {
        out["page"] = json!(page);
    }
    Ok(out)
}

/// A name another team has is the refusal an agent meets most: say what to do about it.
fn explain_deploy_refusal(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<Refused>() {
        Some(r) if r.message.contains("name is taken") || r.message.contains("was here before") => {
            e.context("pick another project name (`project`), unique on the platform, and use it for every later deploy of this folder")
        }
        _ => e,
    }
}

/// Wait up to `wait` for deployment `id` to end; how it stands then. A failed one comes with its
/// build log's last lines.
pub async fn wait_for(client: &Client, id: &str, wait: Duration, step: &(dyn Fn(&str) + Sync)) -> Result<Value> {
    let id = api::checked_id(id)?;
    let until = Instant::now() + wait.min(Duration::from_secs(MAX_WAIT_S));
    let mut seen = 0u32;
    let mut last_step = String::new();
    loop {
        let page: LogPage = client.get(&format!("deployments/{id}/log?after={seen}")).await?;
        for line in &page.lines {
            seen = seen.max(line.seq);
            if line.stream == "step" && line.text != last_step {
                last_step.clone_from(&line.text);
                step(&last_step);
            }
        }
        if page.more {
            continue;
        }
        if !page.deployment.status.in_progress() || Instant::now() >= until {
            break;
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
    let mut out = deployment(client, id).await?;
    let status = out["status"].as_str().unwrap_or_default().to_owned();
    if status == Status::Error.as_str() {
        if let Ok((lines, _)) = whole_log(client, id).await {
            let start = lines.first().map_or(0, |l| l.t);
            out["log_tail"] = json!(lines[lines.len().saturating_sub(FAILED_TAIL)..].iter().map(|l| line_value(l, start)).collect::<Vec<_>>());
        }
        out["next"] = json!(hint(
            "Read the error and log_tail, fix the project, and deploy again. get_build_logs shows the whole log.".into(),
            format!("Read the error and log_tail, fix the project, and deploy again. `forkrail inspect {id} --logs --json` shows the whole log."),
        ));
    } else if status == Status::Queued.as_str() || status == Status::Building.as_str() {
        out["next"] = json!(hint(
            format!("Still building. Call get_deployment with id {id} and wait_seconds to wait for it to end."),
            format!("Still building. `forkrail inspect {id} --wait 300 --json` waits for it to end."),
        ));
    } else if status == Status::Ready.as_str() && out["target"] == "preview" {
        out["next"] = json!(hint(
            format!("A preview: production is unchanged. Only if the person asks for production, promote {id} or deploy with production."),
            format!("A preview: production is unchanged. Only if the person asks for production: `forkrail promote {id}`, or deploy with --prod."),
        ));
    } else if status == Status::Ready.as_str() && staged(&out) {
        out["next"] = json!(hint(
            format!("Ready, but not live: production is unchanged. get_build_logs says why. Only if the person wants it live, promote {id}."),
            format!("Ready, but not live: production is unchanged. `forkrail inspect {id} --logs --json` says why. Only if the person wants it live: `forkrail promote {id}`."),
        ));
    }
    Ok(out)
}

/// Whether `shown` (a `summary`) is a production deployment that didn't go live and hasn't been
/// promoted since. One that was live and isn't any more isn't one.
fn staged(shown: &Value) -> bool {
    let list = |key: &str| shown[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    let project = shown["project"].as_str().unwrap_or_default();
    shown["target"] == "production" && !progress::went_live(project, &list("urls")) && !list("serving").iter().any(|host| host.starts_with(&format!("{project}.")))
}

/// Make deployment `id` production. A preview built with env vars production doesn't have is
/// refused, saying what to do, unless `keep_preview_env`.
pub async fn promote(client: &Client, id: &str, keep_preview_env: bool) -> Result<Value> {
    let id = api::checked_id(id)?;
    client.post(&format!("deployments/{id}/promote"), json!({ "preview_env": if keep_preview_env { "keep" } else { "refuse" } })).await
}

/// Point a project's production back at its previous production deployment, or at `to`.
pub async fn rollback(client: &Client, project: &str, to: Option<&str>) -> Result<Value> {
    check_project(project)?;
    let to = to.map(api::checked_id).transpose()?;
    client.post(&format!("projects/{project}/rollback"), json!({ "to": to })).await
}

/// Make deployment `id` again, with the project's env vars and settings as they are now.
pub async fn redeploy(client: &Client, id: &str, production: bool, skip_domain: bool, no_cache: bool, wait: Duration, step: &(dyn Fn(&str) + Sync)) -> Result<Value> {
    let id = api::checked_id(id)?;
    let answer: Value = client.post(&format!("deployments/{id}/redeploy"), json!({ "production": production, "skip_domain": skip_domain, "no_cache": no_cache })).await?;
    let started: api::Started = serde_json::from_value(answer.clone()).context("reading the API's answer")?;
    if !started.building {
        return deployment(client, &started.id).await;
    }
    wait_for(client, &started.id, wait, step).await
}

/// Stop a deployment that's building.
pub async fn cancel(client: &Client, id: &str) -> Result<Value> {
    let id = api::checked_id(id)?;
    client.post(&format!("deployments/{id}/cancel"), json!({})).await
}

/* ── runtime logs ────────────────────────────────────────────── */

/// What `runtime_logs` is asked for.
#[derive(Default, Deserialize)]
pub struct LogsQuery {
    pub project: String,
    /// How far back: `30m`, `2h`, `1d`, or a UTC time; an hour by default.
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
    /// `5xx`, `4xx`, or one code.
    #[serde(default)]
    pub status: Option<String>,
    /// Paths starting with this.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    /// The app's own output (what it printed) instead of its requests.
    #[serde(default)]
    pub output: bool,
    /// With `output`: lines containing this, any case.
    #[serde(default)]
    pub search: Option<String>,
    /// With `output`: `error`, `warning`, `info`, ….
    #[serde(default)]
    pub level: Option<String>,
    /// On a server: what this always-on program printed (`daemons`), by its name.
    #[serde(default)]
    pub program: Option<String>,
    /// One request in full, with what its app printed while it ran.
    #[serde(default)]
    pub request: Option<String>,
}

/// One of `forkrail logs`' queries through the API, by name (observe.rs, the dashboard's
/// log-queries.ts): the project comes from the address, every parameter is checked there.
async fn query(client: &Client, project: &str, name: &str, params: Map<String, Value>) -> Result<Vec<Value>> {
    #[derive(Deserialize)]
    struct Answer {
        rows: Vec<Value>,
    }
    let answer: Answer = client.ask(&format!("projects/{project}/logs/query"), json!({ "query": name, "params": params })).await?;
    Ok(answer.rows)
}

fn params(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()
}

/// A row's time as `2026-12-13 04:22:44.123` UTC, in place of its microseconds.
fn timed(mut row: Value) -> Value {
    if let Some(us) = row.get("us").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))) {
        row["time"] = json!(format!("{} UTC", observe::format_us(us)));
        if let Some(o) = row.as_object_mut() {
            o.remove("us");
        }
    }
    row
}

/// A project's requests (status, time taken, path, and how many lines its app wrote, errors
/// among them), its app's output, or one request in full.
pub async fn runtime_logs(client: &Client, q: LogsQuery) -> Result<Value> {
    check_project(&q.project)?;
    let project = q.project.as_str();
    let now = observe::now_us();
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    if let Some(id) = q.request.as_deref() {
        if id.is_empty() || id.len() > 100 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            bail!("{id:?} isn't a request id");
        }
        let since = match q.since.as_deref() {
            Some(s) => observe::parse_time(s, now)?,
            None => now - 7 * 86_400_000_000,
        };
        let rows = query(client, project, "request", params(&[("since", json!(since.to_string())), ("id", json!(id))])).await?;
        let Some(row) = rows.into_iter().next() else { bail!("no request {id} in {project} since {} UTC", observe::format_us(since)) };
        let us = row.get("us").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(now);
        let total_ms = row.get("total_ms").and_then(Value::as_i64).unwrap_or(0);
        let start = us - total_ms * 1000;
        let worker = row.get("worker").and_then(Value::as_str).unwrap_or_default().to_owned();
        let lines = query(
            client,
            project,
            "request_lines",
            params(&[
                ("lo", json!((start - 1_000_000).to_string())),
                ("hi", json!((us + 900_000_000).to_string())),
                ("id", json!(id)),
                ("worker", json!(worker)),
                ("start", json!(start.to_string())),
                ("end", json!(us.to_string())),
            ]),
        )
        .await
        .unwrap_or_default();
        return Ok(json!({ "project": project, "request": timed(row), "output": lines.into_iter().map(timed).collect::<Vec<_>>() }));
    }
    let since = observe::parse_time(q.since.as_deref().unwrap_or("1h"), now)?;
    let until = q.until.as_deref().map(|u| observe::parse_time(u, now)).transpose()?.unwrap_or(now + 3_600_000_000);
    let program = q.program.as_ref().filter(|p| !p.is_empty());
    if q.output || program.is_some() {
        let mut asked = params(&[
            ("since", json!(since.to_string())),
            ("until", json!(until.to_string())),
            ("search", json!(q.search.clone().unwrap_or_default())),
            ("level", json!(q.level.clone().unwrap_or_default())),
            ("limit", json!(limit.to_string())),
        ]);
        if let Some(program) = program {
            asked.insert("program".to_owned(), json!(observe::of_program(program)));
        }
        let rows = query(client, project, if program.is_some() { "program_lines" } else { "lines" }, asked).await?;
        let mut rows: Vec<Value> = rows.into_iter().map(timed).collect();
        rows.reverse();
        return Ok(json!({ "project": project, "since": format!("{} UTC", observe::format_us(since)), "count": rows.len(), "output": rows }));
    }
    let (lo, hi) = observe::status_range(q.status.as_deref())?;
    let rows = query(
        client,
        project,
        "requests",
        params(&[
            ("since", json!(since.to_string())),
            ("until", json!(until.to_string())),
            ("lo", json!(lo.to_string())),
            ("hi", json!(hi.to_string())),
            ("path", json!(q.path.clone().unwrap_or_default())),
            ("host", json!(q.host.clone().unwrap_or_default())),
            ("limit", json!(limit.to_string())),
        ]),
    )
    .await?;
    // How many lines each request's app wrote, and how many read as errors.
    let ids: Vec<String> = rows.iter().filter_map(|r| r.get("request").and_then(Value::as_str)).map(str::to_owned).collect();
    let times: Vec<i64> = rows.iter().filter_map(|r| r.get("us").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))).collect();
    let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    if let (Some(first), Some(last)) = (times.iter().min(), times.iter().max()) {
        let found = query(
            client,
            project,
            "line_counts",
            params(&[("lo", json!((first - 310_000_000).to_string())), ("hi", json!((last + 5_000_000).to_string())), ("ids", json!(ids))]),
        )
        .await
        .unwrap_or_default();
        for c in found {
            let n = |k: &str| c.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0);
            if let Some(id) = c.get("request").and_then(Value::as_str) {
                counts.insert(id.to_owned(), (n("lines"), n("errors")));
            }
        }
    }
    let mut out: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let (lines, errors) = row.get("request").and_then(Value::as_str).and_then(|id| counts.get(id)).copied().unwrap_or((0, 0));
            let mut row = timed(row);
            row["app_lines"] = json!(lines);
            row["app_errors"] = json!(errors);
            row
        })
        .collect();
    out.reverse();
    Ok(json!({
        "project": project,
        "since": format!("{} UTC", observe::format_us(since)),
        "count": out.len(),
        "requests": out,
        "next": hint(
            "For one request in full, with what its app printed, ask again with `request` set to its id.".into(),
            format!("For one request in full, with what its app printed: `forkrail logs {project} --request ID --json`."),
        ),
    }))
}

/* ── env vars, domains, spend ────────────────────────────────── */

/// A project's env var names, by environment. Values are never read back.
pub async fn env_list(client: &Client, project: &str) -> Result<Value> {
    let names = api::env_names(client, project).await?;
    Ok(json!({ "project": project, "env": names, "note": "Names only: values are never read back." }))
}

/// The environments `targets` names; all three when it names none.
pub fn targets_of(targets: &[String]) -> Result<Vec<EnvTarget>> {
    if targets.is_empty() {
        return Ok(vec![EnvTarget::Production, EnvTarget::Preview, EnvTarget::Development]);
    }
    targets
        .iter()
        .map(|t| match t.as_str() {
            "production" => Ok(EnvTarget::Production),
            "preview" => Ok(EnvTarget::Preview),
            "development" => Ok(EnvTarget::Development),
            other => bail!("{other:?}: production, preview or development"),
        })
        .collect()
}

/// Set env vars for `targets`. Deployments made after it get them: redeploy for one to.
pub async fn env_set(client: &Client, project: &str, values: &BTreeMap<String, String>, targets: &[EnvTarget]) -> Result<Value> {
    if values.is_empty() {
        bail!("no variables to set");
    }
    api::env_set(client, project, values, targets, None).await?;
    Ok(json!({
        "project": project,
        "set": values.keys().collect::<Vec<_>>(),
        "targets": targets,
        "next": "Deployments made from now on get them: redeploy (or deploy) for the running app to see them.",
    }))
}

/// Remove an env var from `targets`.
pub async fn env_remove(client: &Client, project: &str, key: &str, targets: &[EnvTarget]) -> Result<Value> {
    let removed = api::env_remove(client, project, key, targets, None).await?;
    Ok(json!({ "project": project, "key": key, "removed": removed, "targets": targets }))
}

/// A custom domain op, as `forkrail domains` sends it.
pub async fn domains(client: &Client, op: DomainsOp) -> Result<Value> {
    let body = serde_json::to_value(&op)?;
    if op.changes() { client.post("domains", body).await } else { client.ask("domains", body).await }
}

/// The team's budget, what it has spent this month, and what's paused.
pub async fn spend(client: &Client) -> Result<Value> {
    client.ask("spend", serde_json::to_value(SpendOp::Get)?).await
}

/* ── errors ──────────────────────────────────────────────────── */

/// An error as an agent reads it: what went wrong, a stable reason, and what the person must do
/// when it's theirs (`user_action_required`).
pub fn error_value(e: &anyhow::Error) -> Value {
    let message = format!("{e:#}");
    let (status, reason) = match e.downcast_ref::<Refused>() {
        Some(r) => (Some(r.status), r.code.clone().unwrap_or_else(|| reason_of_status(r.status).to_owned())),
        None => (None, "error".to_owned()),
    };
    let user_action = matches!(reason.as_str(), "sign_in" | "role") || status == Some(401);
    let mut out = json!({ "status": "error", "reason": reason, "message": message, "user_action_required": user_action });
    if let Some(status) = status {
        out["http_status"] = json!(status);
    }
    if status == Some(401) {
        out["next"] = json!("The person signs this machine in: `forkrail login` (or the login tool), then try again.");
    }
    out
}

fn reason_of_status(status: u16) -> &'static str {
    match status {
        401 => "sign_in",
        403 => "role",
        404 => "not_found",
        409 => "conflict",
        413 => "too_large",
        422 => "refused",
        429 => "busy",
        500..=599 => "unavailable",
        _ => "refused",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_known_by_their_variables() {
        let only = |name: &'static str| move |n: &str| n == name;
        assert_eq!(detect_in(only("CLAUDECODE")), Some("claude-code"));
        assert_eq!(detect_in(only("CODEX_SANDBOX")), Some("codex"));
        assert_eq!(detect_in(only("CURSOR_AGENT")), Some("cursor"));
        assert_eq!(detect_in(only("AI_AGENT")), Some("other"));
        assert_eq!(detect_in(|_| false), None);
    }

    #[test]
    fn targets_default_to_all_three() {
        assert_eq!(targets_of(&[]).unwrap().len(), 3);
        assert_eq!(targets_of(&["preview".into()]).unwrap(), vec![EnvTarget::Preview]);
        assert!(targets_of(&["staging".into()]).is_err());
    }

    #[test]
    fn failures_are_picked_out() {
        let line = |stream: &str, text: &str| Line { seq: 1, t: 0, stream: stream.into(), text: text.into() };
        assert!(looks_failed(&line("stdout", "Error: Cannot find module 'x'")));
        assert!(looks_failed(&line("stderr", "anything")));
        assert!(!looks_failed(&line("stdout", "compiled in 2.1s")));
    }

    #[test]
    fn refusals_say_whose_move_it_is() {
        let e: anyhow::Error = Refused { status: 401, code: Some("sign_in".into()), message: "not signed in".into() }.into();
        let v = error_value(&e);
        assert_eq!(v["reason"], "sign_in");
        assert_eq!(v["user_action_required"], true);
        let e: anyhow::Error = Refused { status: 404, code: None, message: "no project x".into() }.into();
        assert_eq!(error_value(&e)["reason"], "not_found");
        assert_eq!(error_value(&anyhow::anyhow!("boom"))["user_action_required"], false);
    }

    #[test]
    fn a_production_deployment_that_didnt_go_live_is_told_apart() {
        let shown = |target: &str, urls: &[&str], serving: &[&str]| json!({ "project": "shop", "target": target, "urls": urls, "serving": serving });
        let (own, live) = ("shop-ab12cd34.example.com", "shop.example.com");
        assert!(staged(&shown("production", &["https://shop-ab12cd34.example.com"], &[own])));
        assert!(!staged(&shown("production", &["https://shop-ab12cd34.example.com"], &[own, live])), "promoted since");
        assert!(!staged(&shown("production", &["https://shop-ab12cd34.example.com", "https://shop.example.com"], &[own])), "rolled back from");
        assert!(!staged(&shown("preview", &["https://shop-ab12cd34.example.com"], &[own])));
    }

    #[test]
    fn times_replace_microseconds() {
        let row = timed(json!({ "us": 1_765_600_000_000_000i64, "status": 200 }));
        assert!(row.get("us").is_none());
        assert!(row["time"].as_str().unwrap().ends_with(" UTC"));
    }
}
