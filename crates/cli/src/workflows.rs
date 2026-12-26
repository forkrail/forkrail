//! The Workflow SDK (`workflow` 4 and later) on forkrail: the queue consumer of its flow route.
//!
//! The SDK runs a workflow by queue messages on topics under `__wkf_workflow_` (or
//! `__<namespace>_wkf_workflow_` with `WORKFLOW_QUEUE_NAMESPACE`), each posted to one route of the
//! app, `/.well-known/workflow/v1/flow` (under the SDK's route prefix, and the app's base path).
//! Its builders write that route's trigger where Vercel's builders read it (`@workflow/builders`
//! and `@workflow/next` 5.x read):
//!
//! - **A Build Output** (Nitro, SvelteKit, Astro …): the route's `.vc-config.json`, which the
//!   import already reads (build_output.rs).
//! - **Next.js**: `config.json` beside the generated route, in the app's `app/` or `pages/`
//!   (`<app>/[prefix/].well-known/workflow/v1/config.json`, `workflows.experimentalTriggers`),
//!   where Vercel's Next.js builder reads it ([`next_consumers`]).
//! - **Anything else** (one server, such as Nitro's `node-server` output): nothing, so a project
//!   that uses the SDK and has no consumer for its topics gets one at the route ([`fallback`]).
//!
//! The runtime gives the SDK forkrail's backend (`WORKFLOW_TARGET_WORLD`, the runtime's
//! workflow-world.mjs), so nothing here changes the app.
//!
//! The dashboard's Cancel run and Run again ([`WorkflowsOp`]) are asks put on the line to the
//! run's deployment's flow route, on a topic of its own: the app's backend there answers them as
//! the SDK's `cancelRun()` and `recreateRunFromExisting()` would, since the run's data is the app's
//! to write, in its format.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use forkrail_common::queue::{self, Consumer};
use forkrail_common::routes::{self, Routes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::deploy::{Ctx, check_project};
use crate::state::{ROUTES_KEY, now_ms};

/// The flow route below the SDK's route prefix.
pub const FLOW_ROUTE: &str = "/.well-known/workflow/v1/flow";
/// The folder of the generated routes, below an app folder and the route prefix.
const GENERATED: &str = ".well-known/workflow/v1";
/// Where `@workflow/next` looks for the app's routes, in its order (`findAppDirectory`).
const NEXT_APP_DIRS: [&str; 4] = ["app", "src/app", "pages", "src/pages"];
/// How deep a route prefix goes below the app folder, at most (`/a/b/c` is three).
const MAX_PREFIX_DEPTH: usize = 6;
/// The topics' prefix without a namespace.
const TOPIC_PREFIX: &str = "__wkf_workflow_";
/// What `WORKFLOW_QUEUE_NAMESPACE` sets.
const NAMESPACE_ENV: &str = "WORKFLOW_QUEUE_NAMESPACE";
/// The topic of the dashboard's asks, after the flow route's prefix (workflow-world.mjs `ASKS`).
const ASKS: &str = "forkrail-dashboard";
/// How long an ask waits on the line for its deployment, at most.
const ASK_KEPT_MS: u64 = 3600 * 1000;
/// The content type of the backend's messages (workflow-world.mjs `MESSAGE_TYPE`).
const MESSAGE_TYPE: &str = "application/vnd.forkrail.workflow+json";

/// What the dashboard asks of a project's workflow run, on the deployment it ran on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkflowsOp {
    /// Stop it: a step already running finishes, nothing after it starts.
    Cancel { project: String, run: String, deployment: String },
    /// A new run of its workflow with its input, on the same deployment.
    Rerun { project: String, run: String, deployment: String },
}

impl WorkflowsOp {
    pub fn name(&self) -> &'static str {
        match self {
            WorkflowsOp::Cancel { .. } => "cancel",
            WorkflowsOp::Rerun { .. } => "rerun",
        }
    }

    pub fn project(&self) -> &str {
        match self {
            WorkflowsOp::Cancel { project, .. } | WorkflowsOp::Rerun { project, .. } => project,
        }
    }

    pub fn run(&self) -> &str {
        match self {
            WorkflowsOp::Cancel { run, .. } | WorkflowsOp::Rerun { run, .. } => run,
        }
    }

    fn deployment(&self) -> &str {
        match self {
            WorkflowsOp::Cancel { deployment, .. } | WorkflowsOp::Rerun { deployment, .. } => deployment,
        }
    }
}

/// Whether `id` is a run id as the SDK makes them (`wrun_` and a ULID).
fn valid_run(id: &str) -> bool {
    id.strip_prefix("wrun_").is_some_and(|rest| (10..=40).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Put the ask on the line to the run's deployment. Its answer is in the project's logs; the
/// dashboard sees the run change.
pub async fn ask(ctx: &Ctx, op: WorkflowsOp, actor: Option<&str>) -> Result<Value> {
    check_project(op.project())?;
    if !valid_run(op.run()) {
        bail!("{:?} isn't a run id", op.run());
    }
    if !routes::valid_id(op.deployment()) {
        bail!("{:?} isn't a deployment id", op.deployment());
    }
    let table = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    let env = envelope(&table, &op, now_ms())?;
    crate::schedules::sqs(ctx)
        .send_message()
        .queue_url(ctx.install.queue_url())
        .message_body(env.json())
        .message_group_id(env.group())
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("asking for run {}: {}", op.run(), aws_sdk_sqs::error::DisplayErrorContext(&e)))?;
    if let Some(actor) = actor {
        eprintln!("{}'s run {} asked to {} by {actor}", op.project(), op.run(), op.name());
    }
    Ok(json!({ "asked": true }))
}

/// The ask as a message on the line: to the flow route's consumer of the run's deployment, which
/// must be the project's and still be there.
fn envelope(table: &Routes, op: &WorkflowsOp, now: u64) -> Result<queue::Envelope> {
    let Some(entry) = table.deployments.get(op.deployment()).filter(|d| d.project == op.project()) else {
        bail!("The run's deployment is gone, so the run can't be changed");
    };
    let Some((consumer, prefix)) = entry.queues.iter().find_map(|c| flow_prefix(&c.topic).map(|p| (c, p))) else {
        bail!("That deployment doesn't run workflows");
    };
    let topic = format!("{prefix}{ASKS}");
    let ask = match op {
        WorkflowsOp::Cancel { .. } => "cancel",
        WorkflowsOp::Rerun { .. } => "rerun",
    };
    // The backend's own message: `{ payload, queueName, deploymentId }` (workflow-world.mjs `queue`).
    let body = json!({ "payload": { "forkrail": ask, "runId": op.run() }, "queueName": topic, "deploymentId": op.deployment() }).to_string();
    Ok(queue::Envelope {
        v: 1,
        p: op.project().to_owned(),
        d: op.deployment().to_owned(),
        t: topic,
        g: consumer.group.clone(),
        i: queue::message_id(now),
        ct: MESSAGE_TYPE.to_owned(),
        at: now,
        exp: now + ASK_KEPT_MS,
        nb: 0,
        n: 0,
        h: 0,
        len: body.len() as u64,
        b: Some(STANDARD.encode(body)),
        s: None,
    })
}

/// The workflow topics' prefix a consumer's topic pattern stands for: `__wkf_workflow_` or
/// `__<namespace>_wkf_workflow_`, with a `*` after it.
fn flow_prefix(pattern: &str) -> Option<&str> {
    let prefix = pattern.strip_suffix('*')?;
    let namespace = prefix.strip_prefix("__")?.strip_suffix(&TOPIC_PREFIX[2..])?;
    let fine = namespace.is_empty() || namespace.strip_suffix('_').is_some_and(|n| n.starts_with(|c: char| c.is_ascii_lowercase()) && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
    fine.then_some(prefix)
}

/// A Next.js app's flow routes, from the `config.json` the SDK's plugin wrote beside each, under
/// the app's base path. None when the build wrote none.
pub fn next_consumers(project: &Path, base_path: &str) -> Result<Vec<Consumer>> {
    let mut out = Vec::new();
    for app in NEXT_APP_DIRS {
        let root = project.join(app);
        if !root.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        generated_dirs(&root, "", 0, &mut found);
        for prefix in found {
            let within = format!("{app}{prefix}/{GENERATED}");
            let file = project.join(&within).join("config.json");
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let config: Value = serde_json::from_str(&text).with_context(|| format!("{within}/config.json isn't JSON"))?;
            let Some(triggers) = config.pointer("/workflows/experimentalTriggers") else { continue };
            let route = format!("{base_path}{prefix}{FLOW_ROUTE}");
            let named = format!("{within}/flow");
            let (consumers, _) = queue::consumers_of(triggers, &named, &route).map_err(anyhow::Error::msg)?;
            out.extend(consumers);
        }
    }
    Ok(out)
}

/// Route prefixes below `dir` that hold the generated routes (`""` for none, `/dashboard`). The
/// SDK keeps a prefix to plain segments and never generates below a dot folder or `node_modules`.
fn generated_dirs(dir: &Path, prefix: &str, depth: usize, found: &mut Vec<String>) {
    if dir.join(GENERATED).is_dir() {
        found.push(prefix.to_owned());
    }
    if depth == MAX_PREFIX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && !n.starts_with('_') && n != "node_modules" && !n.contains(['(', '[', '@']))
        .collect();
    names.sort();
    for name in names {
        generated_dirs(&dir.join(&name), &format!("{prefix}/{name}"), depth + 1, found);
    }
}

/// The topics' pattern for this build's environment, as the SDK's builders write it.
pub fn topic(env: &std::collections::BTreeMap<String, String>) -> String {
    match env.get(NAMESPACE_ENV).map(|n| n.trim()).filter(|n| !n.is_empty()) {
        Some(namespace) => format!("__{namespace}_wkf_workflow_*"),
        None => format!("{TOPIC_PREFIX}*"),
    }
}

/// For a project that uses the SDK (`package`) and whose build named no consumer of its topics: one
/// at the flow route, as the SDK's builders write it (group `default`, tried again after 5 s).
pub fn fallback(package: Option<&str>, consumers: &[Consumer], topic: &str, base_path: &str) -> Option<Consumer> {
    let package = package?;
    let probe = topic.trim_end_matches('*').to_owned() + "x";
    if consumers.iter().any(|c| c.takes(&probe)) {
        return None;
    }
    Some(Consumer {
        path: format!("{base_path}{FLOW_ROUTE}"),
        group: "default".to_owned(),
        topic: topic.to_owned(),
        file: package.to_owned(),
        retry_after_s: Some(5),
        initial_delay_s: Some(0),
        max_deliveries: None,
        max_concurrency: None,
    })
}

/// The deployments of `project` that workflow runs still wait on: the runs the router lists as
/// going (`queue::waiting_runs`), in Workflows' table. Retention keeps those deployments, so a run
/// that sleeps or waits for a hook wakes where it started. None on an install without the table.
pub async fn waiting_on(ctx: &crate::deploy::Ctx, project: &str) -> Result<BTreeSet<String>> {
    use aws_sdk_dynamodb::types::AttributeValue;
    let db = aws_sdk_dynamodb::Client::new(&ctx.config);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
    let mut pages = db
        .query()
        .table_name(queue::WORKFLOW_TABLE)
        .key_condition_expression("pk = :pk")
        .filter_expression("#ttl > :now")
        .expression_attribute_names("#ttl", "ttl")
        .expression_attribute_values(":pk", AttributeValue::S(queue::waiting_runs(project)))
        .expression_attribute_values(":now", AttributeValue::N(now.to_string()))
        .projection_expression("v")
        .into_paginator()
        .send();
    let mut out = BTreeSet::new();
    while let Some(page) = pages.next().await {
        let page = match page {
            Ok(page) => page,
            Err(e) if e.as_service_error().is_some_and(|e| e.is_resource_not_found_exception()) => return Ok(BTreeSet::new()),
            Err(e) => return Err(anyhow::Error::new(aws_sdk_dynamodb::Error::from(e)).context("reading the deployments workflow runs wait on")),
        };
        for item in page.items() {
            if let Some(AttributeValue::S(id)) = item.get("v") {
                out.insert(id.clone());
            }
        }
    }
    Ok(out)
}

/// The environments a run is kept under (`queue::Scope`'s, a deployment's target).
const ENVIRONMENTS: [&str; 2] = ["production", "preview"];

/// Removes what Workflows' table keeps of `project`'s runs, ended or not: their items, their hooks
/// and tokens, their streams and their rows in the list of runs, and the list of runs that wait
/// (`queue::waiting_runs`). A run that waits would live 400 days after its last write, and one that
/// has ended a week; a deleted project keeps neither. The runs are those that wait and those in
/// each environment's list of runs. The items are the World's
/// (crates/runtime/src/workflow-world.mjs), under `<project>/<environment>/`. How many items went.
/// Nothing on an install without the table.
pub async fn forget(ctx: &Ctx, project: &str) -> Result<usize> {
    let db = aws_sdk_dynamodb::Client::new(&ctx.config);
    let waiting = queue::waiting_runs(project);
    let runs = match partition(&db, &waiting).await {
        Ok(items) => items,
        Err(e) if e.downcast_ref::<aws_sdk_dynamodb::Error>().is_some_and(|e| matches!(e, aws_sdk_dynamodb::Error::ResourceNotFoundException(_))) => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut ids: Vec<String> = runs.iter().map(|(run, _)| run.clone()).collect();
    let mut rows = Vec::new();
    for environment in ENVIRONMENTS {
        let list = format!("{project}/{environment}/runs");
        for (sk, _) in partition(&db, &list).await? {
            if let Some((_, run)) = sk.split_once('/') {
                ids.push(run.to_owned());
            }
            rows.push((list.clone(), sk));
        }
    }
    ids.sort();
    ids.dedup();
    let mut gone = 0;
    let mut done = std::collections::BTreeSet::new();
    for run in &ids {
        if !valid_run(run) {
            continue;
        }
        for environment in ENVIRONMENTS {
            let prefix = format!("{project}/{environment}/");
            let pk = format!("{prefix}run/{run}");
            let items = partition(&db, &pk).await?;
            if items.is_empty() {
                continue;
            }
            let outside = outside_items(&prefix, run, &items);
            let mut keys: Vec<(String, String)> = outside.keys;
            for stream in outside.partitions {
                keys.extend(partition(&db, &stream).await?.into_iter().map(|(sk, _)| (stream.clone(), sk)));
            }
            keys.extend(items.into_iter().map(|(sk, _)| (pk.clone(), sk)));
            gone += remove(&db, keys.clone()).await?;
            done.extend(keys);
        }
    }
    // Rows in a list of runs whose run had nothing else left.
    gone += remove(&db, rows.into_iter().filter(|row| !done.contains(row)).collect()).await?;
    gone += remove(&db, runs.into_iter().map(|(sk, _)| (waiting.clone(), sk)).collect()).await?;
    Ok(gone)
}

/// A run's items outside its own partition, from what its partition holds: its row in the list of
/// runs (by its head's start), its hooks' index and tokens, and its streams' partitions.
#[derive(Debug, Default, PartialEq)]
struct Outside {
    keys: Vec<(String, String)>,
    partitions: Vec<String>,
}

fn outside_items(prefix: &str, run: &str, items: &[(String, String)]) -> Outside {
    use sha2::Digest as _;
    let mut out = Outside::default();
    for (sk, v) in items {
        let Ok(value) = serde_json::from_str::<Value>(v) else { continue };
        let text = |name: &str| value.get(name).and_then(Value::as_str);
        if sk == "h" {
            // `createdAt` is a Date, packed as {"$dt": ISO time}: the row is `<ms, 12 digits>/<run>`.
            let started = value.get("createdAt").and_then(|d| d.get("$dt")).and_then(Value::as_str).and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok());
            if let Some(started) = started {
                out.keys.push((format!("{prefix}runs"), format!("{:012}/{run}", started.timestamp_millis())));
            }
        } else if sk.starts_with("k/") {
            if let Some(hook) = text("hookId") {
                out.keys.push((format!("{prefix}hook/{hook}"), "o".to_owned()));
            }
            if let Some(token) = text("token") {
                out.keys.push((format!("{prefix}tok/{}", forkrail_common::hex(&sha2::Sha256::digest(token.as_bytes()))), "o".to_owned()));
            }
        } else if sk.starts_with("t/")
            && let Some(name) = text("name")
        {
            out.partitions.push(format!("{prefix}str/{name}"));
        }
    }
    out
}

/// Every item of a partition of Workflows' table: its sort key and value.
async fn partition(db: &aws_sdk_dynamodb::Client, pk: &str) -> Result<Vec<(String, String)>> {
    use aws_sdk_dynamodb::types::AttributeValue;
    let mut pages = db
        .query()
        .table_name(queue::WORKFLOW_TABLE)
        .key_condition_expression("pk = :pk")
        .expression_attribute_values(":pk", AttributeValue::S(pk.to_owned()))
        .projection_expression("sk, v")
        .into_paginator()
        .send();
    let mut out = Vec::new();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| anyhow::Error::new(aws_sdk_dynamodb::Error::from(e)))?;
        for item in page.items() {
            if let Some(AttributeValue::S(sk)) = item.get("sk") {
                let v = item.get("v").and_then(|v| v.as_s().ok()).cloned().unwrap_or_default();
                out.push((sk.clone(), v));
            }
        }
    }
    Ok(out)
}

/// Deletes `keys` from Workflows' table, 25 to a call (DynamoDB's batch), again for what it keeps
/// back. How many there were.
async fn remove(db: &aws_sdk_dynamodb::Client, mut keys: Vec<(String, String)>) -> Result<usize> {
    use aws_sdk_dynamodb::types::{AttributeValue, DeleteRequest, WriteRequest};
    keys.sort();
    keys.dedup();
    let count = keys.len();
    for chunk in keys.chunks(25) {
        let mut asked: Vec<WriteRequest> = chunk
            .iter()
            .map(|(pk, sk)| {
                let key = [("pk".to_owned(), AttributeValue::S(pk.clone())), ("sk".to_owned(), AttributeValue::S(sk.clone()))].into();
                Ok(WriteRequest::builder().delete_request(DeleteRequest::builder().set_key(Some(key)).build()?).build())
            })
            .collect::<Result<_>>()?;
        for attempt in 0..8 {
            let out = db
                .batch_write_item()
                .request_items(queue::WORKFLOW_TABLE, std::mem::take(&mut asked))
                .send()
                .await
                .map_err(|e| anyhow::Error::new(aws_sdk_dynamodb::Error::from(e)))
                .context("removing a deleted project's workflow runs")?;
            asked = out.unprocessed_items.and_then(|mut u| u.remove(queue::WORKFLOW_TABLE)).unwrap_or_default();
            if asked.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50 << attempt)).await;
        }
        if !asked.is_empty() {
            bail!("DynamoDB kept back part of removing a deleted project's workflow runs");
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::TempDir;
    use std::collections::BTreeMap;

    const NEXT_CONFIG: &str = r#"{"version": "0", "workflows": {"maxDuration": "max", "experimentalTriggers": [{"type": "queue/v2beta", "topic": "__wkf_workflow_*", "consumer": "default", "retryAfterSeconds": 5, "initialDelaySeconds": 0}]}}"#;

    #[test]
    fn a_runs_head_hooks_and_streams_name_its_items_outside_its_partition() {
        let items = vec![
            ("h".to_owned(), r#"{"runId":"wrun_01","createdAt":{"$dt":"2026-12-22T20:40:00.123Z"},"status":"running"}"#.to_owned()),
            ("e/000000000001".to_owned(), r#"{"eventType":"run_created"}"#.to_owned()),
            ("k/hook_1".to_owned(), r#"{"hookId":"hook_1","token":"order-42"}"#.to_owned()),
            ("t/out".to_owned(), r#"{"name":"out"}"#.to_owned()),
            ("w/wait_1".to_owned(), "not json".to_owned()),
        ];
        let out = outside_items("shop/production/", "wrun_01", &items);
        let key = |pk: &str, sk: &str| (pk.to_owned(), sk.to_owned());
        assert_eq!(
            out.keys,
            vec![
                key("shop/production/runs", "1797972000123/wrun_01"),
                key("shop/production/hook/hook_1", "o"),
                // sha256("order-42"), as the World names a token's item.
                key("shop/production/tok/3bf8b157c4238eefe5ae4a66eca81c6b887d4dcedb58dd674271859f4dc2edfd", "o"),
            ]
        );
        assert_eq!(out.partitions, vec!["shop/production/str/out".to_owned()]);
        assert_eq!(outside_items("shop/preview/", "wrun_02", &[]), Outside::default());
    }

    /// Against a stand-in AWS, as codecache.rs's e2e test has it:
    ///
    ///   moto_server -p 5055
    ///   AWS_ENDPOINT_URL=http://localhost:5055 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
    ///   AWS_REGION=us-east-1 cargo test -p forkrail-cli --lib workflows_e2e -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs a stand-in AWS: moto_server on localhost:5055 (see its comment)"]
    async fn workflows_e2e_a_deleted_projects_runs_go_and_nothing_else() {
        use aws_sdk_dynamodb::types::{AttributeDefinition, AttributeValue, KeySchemaElement, KeyType, ScalarAttributeType, BillingMode};
        const BUCKET: &str = "forkrail-e2e";
        let aws = aws_config::defaults(aws_config::BehaviorVersion::latest()).load().await;
        let _ = aws_sdk_s3::Client::new(&aws).create_bucket().bucket(BUCKET).send().await;
        let ctx = &Ctx::connect(aws.clone(), "us-east-1", Some(BUCKET)).await.unwrap();
        let db = aws_sdk_dynamodb::Client::new(&aws);
        // No table yet: nothing to do.
        let _ = db.delete_table().table_name(queue::WORKFLOW_TABLE).send().await;
        assert_eq!(forget(ctx, "shop").await.unwrap(), 0);
        let attr = |name: &str| AttributeDefinition::builder().attribute_name(name).attribute_type(ScalarAttributeType::S).build().unwrap();
        let key = |name: &str, kind| KeySchemaElement::builder().attribute_name(name).key_type(kind).build().unwrap();
        db.create_table()
            .table_name(queue::WORKFLOW_TABLE)
            .billing_mode(BillingMode::PayPerRequest)
            .attribute_definitions(attr("pk"))
            .attribute_definitions(attr("sk"))
            .key_schema(key("pk", KeyType::Hash))
            .key_schema(key("sk", KeyType::Range))
            .send()
            .await
            .unwrap();
        let put = async |pk: &str, sk: &str, v: &str| {
            db.put_item()
                .table_name(queue::WORKFLOW_TABLE)
                .item("pk", AttributeValue::S(pk.to_owned()))
                .item("sk", AttributeValue::S(sk.to_owned()))
                .item("v", AttributeValue::S(v.to_owned()))
                .item("ver", AttributeValue::N("1".to_owned()))
                .send()
                .await
                .unwrap();
        };
        // The World's items for two runs of shop's, as workflow-world.mjs lays them out: one still
        // waiting on a hook with a stream (production), one that has ended (preview). And another
        // project's waiting run, of the same names.
        let head = r#"{"runId":"wrun_01KD3T5Y0000000000000000AA","createdAt":{"$dt":"2026-12-22T20:40:00.123Z"},"status":"running"}"#;
        for p in ["shop", "shop-2"] {
            let run = "wrun_01KD3T5Y0000000000000000AA";
            put(&format!("{p}/waiting"), run, "dpl_1").await;
            put(&format!("{p}/production/run/{run}"), "h", head).await;
            for slot in 1..=30 {
                put(&format!("{p}/production/run/{run}"), &format!("e/{slot:012}"), r#"{"eventType":"step_completed"}"#).await;
            }
            put(&format!("{p}/production/run/{run}"), "k/hook_1", r#"{"hookId":"hook_1","token":"order-42"}"#).await;
            put(&format!("{p}/production/run/{run}"), "t/out", r#"{"name":"out"}"#).await;
            put(&format!("{p}/production/hook/hook_1"), "o", &format!(r#"{{"runId":"{run}"}}"#)).await;
            put(&format!("{p}/production/tok/3bf8b157c4238eefe5ae4a66eca81c6b887d4dcedb58dd674271859f4dc2edfd"), "o", r#"{"hookId":"hook_1"}"#).await;
            put(&format!("{p}/production/str/out"), "h", r#"{"count":2}"#).await;
            put(&format!("{p}/production/str/out"), "c/000000000000", r#"{"d":"aGk="}"#).await;
            put(&format!("{p}/production/str/out"), "c/000000000001", r#"{"d":"aGk="}"#).await;
            put(&format!("{p}/production/runs"), &format!("1797972000123/{run}"), "{}").await;
        }
        let ended = "wrun_01KD3T5Y0000000000000000BB";
        put(&format!("shop/preview/run/{ended}"), "h", r#"{"status":"completed"}"#).await;
        put(&format!("shop/preview/runs"), &format!("1797972000999/{ended}"), "{}").await;

        // 30 events + head + hook + stream mark, hook index, token, 3 stream items, the row, the
        // waiting entry: 40; and the ended run's head and row: 42.
        assert_eq!(forget(ctx, "shop").await.unwrap(), 42);
        let left = |p: &'static str| {
            let db = db.clone();
            async move {
                let mut keys = Vec::new();
                let mut pages = db.scan().table_name(queue::WORKFLOW_TABLE).into_paginator().send();
                while let Some(page) = pages.next().await {
                    for item in page.unwrap().items() {
                        let pk = item["pk"].as_s().unwrap().clone();
                        if pk.starts_with(&format!("{p}/")) {
                            keys.push(format!("{pk} {}", item["sk"].as_s().unwrap()));
                        }
                    }
                }
                keys.sort();
                keys
            }
        };
        // Nothing of shop's is left, ended or not; the other project's is untouched.
        assert!(left("shop").await.is_empty(), "{:?}", left("shop").await);
        assert_eq!(left("shop-2").await.len(), 40);
        // Again: nothing left to do.
        assert_eq!(forget(ctx, "shop").await.unwrap(), 0);
    }

    fn write(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn an_ask_goes_to_the_runs_deployments_flow_route_on_its_own_topic() {
        let table: Routes = serde_json::from_value(serde_json::json!({
            "deployments": {
                "dpl1": { "project": "shop", "function": "f", "queues": [
                    { "path": "/api/orders", "group": "api_Sorders", "topic": "orders" },
                    { "path": "/.well-known/workflow/v1/flow", "group": "default", "topic": "__wkf_workflow_*" }
                ] },
                "dpl2": { "project": "other", "function": "f", "queues": [{ "path": "/.well-known/workflow/v1/flow", "group": "default", "topic": "__wkf_workflow_*" }] },
                "dpl3": { "project": "shop", "function": "f" }
            }
        }))
        .unwrap();
        let op = |d: &str| WorkflowsOp::Cancel { project: "shop".into(), run: "wrun_01KCZ8D2XQ0000000000000000".into(), deployment: d.into() };
        let env = envelope(&table, &op("dpl1"), 1_798_000_000_000).unwrap();
        assert_eq!((env.p.as_str(), env.d.as_str(), env.t.as_str(), env.g.as_str()), ("shop", "dpl1", "__wkf_workflow_forkrail-dashboard", "default"));
        assert_eq!((env.group().as_str(), env.exp - env.at, env.n), ("p-shop", ASK_KEPT_MS, 0));
        let body: Value = serde_json::from_slice(&STANDARD.decode(env.b.unwrap()).unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({ "payload": { "forkrail": "cancel", "runId": "wrun_01KCZ8D2XQ0000000000000000" }, "queueName": "__wkf_workflow_forkrail-dashboard", "deploymentId": "dpl1" }));
        assert_eq!(env.len, serde_json::to_string(&body).unwrap().len() as u64);
        // Another project's deployment, one that's gone, one with no workflows.
        assert!(envelope(&table, &op("dpl2"), 0).is_err());
        assert!(envelope(&table, &op("dpl9"), 0).is_err());
        assert!(envelope(&table, &op("dpl3"), 0).unwrap_err().to_string().contains("doesn't run workflows"));
    }

    #[test]
    fn a_namespaced_flow_route_gets_its_asks_in_its_namespace() {
        assert_eq!(flow_prefix("__wkf_workflow_*"), Some("__wkf_workflow_"));
        assert_eq!(flow_prefix("__shop2_wkf_workflow_*"), Some("__shop2_wkf_workflow_"));
        assert_eq!(flow_prefix("__wkf_workflow_"), None);
        assert_eq!(flow_prefix("orders-*"), None);
        assert_eq!(flow_prefix("__Shop_wkf_workflow_*"), None);
        assert!(valid_run("wrun_01KCZ8D2XQ0000000000000000"));
        assert!(!valid_run("wrun_../x") && !valid_run("run_01KCZ8D2XQ") && !valid_run("wrun_"));
    }

    #[test]
    fn a_next_apps_flow_route_is_read_from_the_plugins_config() {
        let dir = TempDir::new("workflows").unwrap();
        write(dir.path(), "src/app/.well-known/workflow/v1/config.json", NEXT_CONFIG);
        write(dir.path(), "src/app/.well-known/workflow/v1/flow/route.js", "");
        let got = next_consumers(dir.path(), "").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].path.as_str(), got[0].group.as_str(), got[0].topic.as_str()), ("/.well-known/workflow/v1/flow", "default", "__wkf_workflow_*"));
        assert_eq!((got[0].retry_after_s, got[0].initial_delay_s), (Some(5), Some(0)));
        assert_eq!(got[0].file, "src/app/.well-known/workflow/v1/flow");
        // Under a route prefix and a base path.
        let prefixed = TempDir::new("workflows").unwrap();
        write(prefixed.path(), "app/dashboard/jobs/.well-known/workflow/v1/config.json", NEXT_CONFIG);
        write(prefixed.path(), "app/(marketing)/.well-known/workflow/v1/config.json", NEXT_CONFIG);
        write(prefixed.path(), "app/node_modules/x/.well-known/workflow/v1/config.json", NEXT_CONFIG);
        let got = next_consumers(prefixed.path(), "/docs").unwrap();
        let paths: Vec<&str> = got.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["/docs/dashboard/jobs/.well-known/workflow/v1/flow"]);
        // No plugin, no consumers.
        let plain = TempDir::new("workflows").unwrap();
        write(plain.path(), "app/page.tsx", "");
        assert!(next_consumers(plain.path(), "").unwrap().is_empty());
    }

    #[test]
    fn an_sdk_app_without_a_consumer_of_its_topics_gets_the_flow_route() {
        let env = BTreeMap::new();
        let topic = topic(&env);
        assert_eq!(topic, "__wkf_workflow_*");
        let made = fallback(Some("workflow"), &[], &topic, "").unwrap();
        assert_eq!((made.path.as_str(), made.group.as_str(), made.retry_after_s), ("/.well-known/workflow/v1/flow", "default", Some(5)));
        assert!(queue::check(&[made.clone()]).is_ok());
        // A build that named it already, or a project without the SDK, gets none.
        assert!(fallback(Some("workflow"), &[made], &topic, "").is_none());
        assert!(fallback(None, &[], &topic, "").is_none());
        // An app's own queue consumers don't count.
        let own = Consumer { path: "/api/q".into(), group: "g".into(), topic: "orders".into(), file: String::new(), retry_after_s: None, initial_delay_s: None, max_deliveries: None, max_concurrency: None };
        assert!(fallback(Some("workflow"), &[own], &topic, "/base").is_some_and(|c| c.path == "/base/.well-known/workflow/v1/flow"));
        // A namespace changes the topics.
        let named = BTreeMap::from([(NAMESPACE_ENV.to_owned(), "billing".to_owned())]);
        assert_eq!(super::topic(&named), "__billing_wkf_workflow_*");
    }
}
