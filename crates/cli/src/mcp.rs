//! `forkrail mcp`: an MCP server (modelcontextprotocol.io) on this process's stdin and stdout, for
//! coding agents such as Claude Code, Codex and Cursor. An agent deploys the folder it works in,
//! waits for the build, reads why it failed, reads the app's logs, rolls back, and sets env vars,
//! as the person signed in on this machine (`forkrail login`, or the `login` tool) and with their
//! role: an agent can do what its person may do and no more. The answers come from agent.rs.
//!
//! The protocol: JSON-RPC 2.0, one message a line. Stdout carries only the protocol; nothing else
//! may print there.
//!
//! A deploy uploads a folder on this machine: unlike a remote server's tools, it needs nothing in
//! the agent's context but the folder's path. Each tool call runs on its own, so a long build
//! doesn't hold up the rest, and the agent can cancel one (`notifications/cancelled`).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::ValueEnum as _;
use hyper::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::agent::{self, DeployRequest, LogsQuery};
use crate::api::Client;
use crate::domains::DomainsOp;
use crate::fetch::Http;
use crate::jobs_cli::{self, QueuesCommand, StatusArg, WorkflowsCommand};
use crate::login;
use crate::routing_cli::Via;

/// The protocol's versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// How long a deploy waits for its build by default: under the minute many agents give a tool.
const DEPLOY_WAIT_S: u64 = 50;
/// The most of a docs page answered, in bytes.
const DOCS_MAX: usize = 60_000;
/// Where the docs are, as Markdown.
const DOCS: &str = "https://www.forkrail.com";

const INSTRUCTIONS: &str = "Forkrail hosts web apps: Next.js, Vite, Astro, React Router, SvelteKit, Nuxt, Express, Hono, FastAPI, Flask, static sites and more. `deploy` uploads a folder on this machine and the platform builds it; there is nothing to configure first.

- Deploy previews unless the person asks for production. A preview gets its own address and never changes what is live.
- `deploy` waits about 50 seconds. If the build is still going, call `get_deployment` with its id and `wait_seconds`.
- A failed deploy answers with the error and the build log's last lines: fix the project and deploy again. `get_build_logs` has the whole log.
- For a deployed app that misbehaves, `get_runtime_logs` shows its requests (filter with status `5xx`) and, for one request, what the app printed while it ran.
- Env vars apply to deployments made after they change: redeploy for the running app to get them. Values are never read back.
- Databases: `create_database` makes one at Neon, Supabase, Prisma Postgres, Upstash or Turso in the person's own account there, once they have linked it in the dashboard (Settings, Integrations); `connect_database` writes its env vars into a project. Never ask for a provider's key in chat.
- Not signed in: call `login`, show the person the address and code it answers, and call `login` again once they have approved it.
- A team's spend budget is the person's to change, in the dashboard. A paused project stays paused until they resume it: say so rather than working around it.
- A project's background work: `list_queue_topics` and `get_queue_topic` show its queues and the messages given up on, `list_workflow_runs` and `get_workflow_run` its workflow runs step by step. Send messages again, cancel or run again only when the person asks.
- A drain sends a project's logs (or its Web Analytics events) to an HTTPS endpoint, signed with x-vercel-signature. `add_drain` answers its signing secret once: give it to the person for their endpoint, and don't write it into files.
- `read_docs` reads the platform's documentation.";

/// `forkrail mcp`: serve until stdin closes.
pub async fn serve() -> Result<()> {
    let (out, mut outbox) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = outbox.recv().await {
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let server = Arc::new(Server { out, running: Mutex::new(HashMap::new()), pending: tokio::sync::Mutex::new(None) });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await.context("reading stdin")? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            // Batches, as 2025-03-26 has them.
            Ok(Value::Array(messages)) => messages.into_iter().for_each(|m| server.clone().receive(m)),
            Ok(message) => server.clone().receive(message),
            Err(e) => server.send(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("not JSON: {e}") } })),
        }
    }
    // The agent is gone: so is anything it was waiting for.
    for (_, task) in server.running.lock().unwrap().drain() {
        task.abort();
    }
    drop(server);
    let _ = writer.await;
    Ok(())
}

struct Server {
    out: mpsc::UnboundedSender<Value>,
    /// Tool calls under way, by request id, to cancel.
    running: Mutex<HashMap<String, AbortHandle>>,
    /// A login begun by the `login` tool, waiting for the person.
    pending: tokio::sync::Mutex<Option<login::Pending>>,
}

impl Server {
    fn send(&self, message: Value) {
        let _ = self.out.send(message);
    }

    fn answer(&self, id: &Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn fail(&self, id: &Value, code: i64, message: &str) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }));
    }

    fn receive(self: Arc<Self>, message: Value) {
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned().filter(|id| !id.is_null()) else {
            // A notification: nothing is answered.
            if method == "notifications/cancelled"
                && let Some(task) = params.get("requestId").and_then(|id| self.running.lock().unwrap().remove(&id.to_string()))
            {
                task.abort();
            }
            return;
        };
        if method.is_empty() {
            // An answer to something this server never asks.
            return;
        }
        match method.as_str() {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(VERSIONS[0]);
                self.answer(
                    &id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "forkrail", "title": "Forkrail", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": INSTRUCTIONS,
                    }),
                );
            }
            "ping" => self.answer(&id, json!({})),
            "tools/list" => self.answer(&id, json!({ "tools": tools() })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
                if !tools().iter().any(|t| t["name"] == name) {
                    return self.fail(&id, -32602, &format!("no tool {name:?}"));
                }
                let args = params.get("arguments").cloned().filter(|a| !a.is_null()).unwrap_or(json!({}));
                let progress = params.pointer("/_meta/progressToken").cloned();
                let key = id.to_string();
                let server = self.clone();
                // Held until the call is in the list, which it takes itself out of as it ends.
                let mut running = self.running.lock().unwrap();
                let task = tokio::spawn({
                    let (id, key) = (id.clone(), key.clone());
                    async move {
                        let step = Stepper { server: &server, token: progress, count: AtomicU64::new(0) };
                        let result = match server.call(&name, args, &step).await {
                            Ok(value) => tool_result(&value, false),
                            Err(e) => tool_result(&agent::error_value(&e), true),
                        };
                        // Cancelled meanwhile: the agent no longer wants it.
                        if server.running.lock().unwrap().remove(&key).is_some() {
                            server.answer(&id, result);
                        }
                    }
                });
                running.insert(key, task.abort_handle());
            }
            "resources/list" => self.answer(&id, json!({ "resources": [] })),
            "prompts/list" => self.answer(&id, json!({ "prompts": [] })),
            _ => self.fail(&id, -32601, &format!("no method {method}")),
        }
    }

    /// The login this machine has now: a `login` call may have just changed it.
    fn client(&self) -> Result<Client> {
        match login::resolve(|name| std::env::var(name).ok(), login::load()?)? {
            Some(saved) => Client::new(&saved),
            None => Err(crate::api::Refused { status: 401, code: Some("sign_in".into()), message: "this machine isn't signed in to Forkrail: call the login tool".into() }.into()),
        }
    }

    async fn call(&self, name: &str, args: Value, step: &Stepper<'_>) -> Result<Value> {
        let step = |text: &str| step.say(text);
        match name {
            "login" => self.login(parse(args)?).await,
            "whoami" => agent::whoami(&self.client()?).await,
            "list_projects" => agent::projects(&self.client()?).await,
            "list_deployments" => {
                let a: ProjectArgs = parse(args)?;
                agent::deployments(&self.client()?, &a.project, a.limit.unwrap_or(20)).await
            }
            "get_deployment" => {
                let a: IdArgs = parse(args)?;
                let client = self.client()?;
                match a.wait_seconds.unwrap_or(0) {
                    0 => agent::deployment(&client, &a.id).await,
                    s => agent::wait_for(&client, &a.id, Duration::from_secs(s), &step).await,
                }
            }
            "get_build_logs" => {
                let a: BuildLogArgs = parse(args)?;
                agent::build_log(&self.client()?, &a.id, a.tail.unwrap_or(200), a.errors_only).await
            }
            "deploy" => {
                let a: DeployArgs = parse(args)?;
                let client = self.client()?;
                let dir = match a.path {
                    Some(p) if !p.trim().is_empty() => PathBuf::from(p.trim()),
                    _ => std::env::current_dir()?,
                };
                let req = DeployRequest { dir, project: a.project.filter(|p| !p.is_empty()), production: a.production, no_cache: a.no_cache, ..Default::default() };
                agent::deploy(&client, req, wait(a.wait_seconds, DEPLOY_WAIT_S), &step).await
            }
            "redeploy" => {
                let a: RedeployArgs = parse(args)?;
                let client = self.client()?;
                if !a.production {
                    replaces_production(&a.id, &agent::deployment(&client, &a.id).await?)?;
                }
                agent::redeploy(&client, &a.id, a.production, false, a.no_cache, wait(a.wait_seconds, DEPLOY_WAIT_S), &step).await
            }
            "promote" => agent::promote(&self.client()?, &parse::<IdArgs>(args)?.id, false).await,
            "rollback" => {
                let a: RollbackArgs = parse(args)?;
                agent::rollback(&self.client()?, &a.project, a.to.as_deref().filter(|t| !t.is_empty())).await
            }
            "cancel_deployment" => agent::cancel(&self.client()?, &parse::<IdArgs>(args)?.id).await,
            "get_runtime_logs" => agent::runtime_logs(&self.client()?, parse::<LogsQuery>(args)?).await,
            "list_env" => agent::env_list(&self.client()?, &parse::<ProjectArgs>(args)?.project).await,
            "set_env" => {
                let a: SetEnvArgs = parse(args)?;
                let targets = agent::targets_of(&a.targets)?;
                agent::env_set(&self.client()?, &a.project, &a.vars, &targets).await
            }
            "remove_env" => {
                let a: RemoveEnvArgs = parse(args)?;
                let targets = agent::targets_of(&a.targets)?;
                agent::env_remove(&self.client()?, &a.project, &a.key, &targets).await
            }
            "list_domains" => {
                let a: MaybeProject = parse(args)?;
                agent::domains(&self.client()?, DomainsOp::List { project: a.project.filter(|p| !p.is_empty()) }).await
            }
            "get_domain" => agent::domains(&self.client()?, DomainsOp::Inspect { domain: parse::<DomainArgs>(args)?.domain }).await,
            "add_domain" => {
                let a: AddDomainArgs = parse(args)?;
                let added = agent::domains(&self.client()?, DomainsOp::Add { domain: a.domain.clone(), project: a.project, redirect: None, branch: a.branch.filter(|b| !b.is_empty()) }).await?;
                let mut out = json!({ "added": added });
                out["next"] = json!(format!("Call get_domain with {} for the DNS records the person adds at their DNS provider.", a.domain));
                Ok(out)
            }
            "get_spend" => agent::spend(&self.client()?).await,
            // The install's databases (databases.rs), through the dashboard's API.
            "list_databases" => {
                let list: Value = self.client()?.ask("databases/op", json!({ "op": "list" })).await?;
                let linked: Vec<Value> = list["links"].as_array().into_iter().flatten().map(|l| json!({ "provider": l["partner"], "account": l["account"] })).collect();
                let mut out = json!({ "databases": list["databases"], "linked": linked });
                if list["here"] == true {
                    out["next"] = json!("This install is on a server with a Postgres of its own: create_database with the provider `server` needs no account.");
                }
                Ok(out)
            }
            "create_database" => {
                let a: CreateDatabaseArgs = parse(args)?;
                let mut body = json!({ "op": "create", "kind": a.kind, "partner": a.provider, "name": a.name });
                // Left out, the install's own region.
                if let Some(region) = a.region.filter(|r| !r.is_empty()) {
                    body["region"] = json!(region);
                }
                let made: Value = self.client()?.post("databases/op", body).await?;
                let next = format!("Call connect_database with {} and the project that uses it.", made["name"].as_str().unwrap_or(&a.name));
                Ok(json!({ "created": made, "next": next }))
            }
            "connect_database" => {
                let a: ConnectDatabaseArgs = parse(args)?;
                let client = self.client()?;
                let list: Value = client.ask("databases/op", json!({ "op": "list" })).await?;
                let dbs = list["databases"].as_array().cloned().unwrap_or_default();
                let db = dbs.iter().find(|d| d["id"].as_str() == Some(&a.database)).or_else(|| dbs.iter().find(|d| d["name"].as_str() == Some(&a.database)));
                let db = db.with_context(|| format!("no database named {}: list_databases lists them", a.database))?;
                let mut body = json!({ "op": "connect", "id": db["id"], "project": a.project });
                if let Some(prefix) = a.prefix.filter(|p| !p.is_empty()) {
                    body["prefix"] = json!(prefix);
                }
                let done: Value = client.post("databases/op", body).await?;
                Ok(json!({ "project": a.project, "database": db["name"], "envs": done["envs"], "next": "Redeploy (or deploy) for the running app to get them." }))
            }
            // The install's Files stores and Edge Configs (files.rs, edge_config.rs), through the
            // dashboard's API. No token is ever answered here.
            "list_storage" => {
                let client = self.client()?;
                let files: Value = client.ask("files/op", json!({ "op": "list" })).await?;
                let configs: Value = client.ask("edge-config/op", json!({ "op": "list" })).await?;
                let projects = |s: &Value| s["projects"].as_array().into_iter().flatten().map(|c| c["project"].clone()).collect::<Vec<_>>();
                let files: Vec<Value> = files["stores"].as_array().into_iter().flatten().map(|s| json!({ "name": s["name"], "id": s["id"], "access": s["access"], "url": s["url"], "projects": projects(s) })).collect();
                let configs: Vec<Value> = configs["stores"].as_array().into_iter().flatten().map(|s| json!({ "name": s["name"], "id": s["id"], "items": s["itemCount"], "projects": projects(s) })).collect();
                Ok(json!({ "files": files, "edge_configs": configs }))
            }
            "create_files_store" => {
                let a: CreateFilesArgs = parse(args)?;
                let made: Value = self.client()?.post("files/op", json!({ "op": "create", "name": a.name, "access": if a.private { "private" } else { "public" } })).await?;
                let next = format!("Call connect_files_store with {} and the project that uses it.", made["name"].as_str().unwrap_or(&a.name));
                Ok(json!({ "created": { "name": made["name"], "id": made["id"], "access": made["access"], "url": made["url"] }, "next": next }))
            }
            "connect_files_store" => {
                let a: ConnectStoreArgs = parse(args)?;
                let client = self.client()?;
                let id = store_id(&client, "files/op", &a.store, "list_storage").await?;
                let mut body = json!({ "op": "connect", "id": id, "project": a.project });
                if let Some(prefix) = a.prefix.filter(|p| !p.is_empty()) {
                    body["prefix"] = json!(prefix);
                }
                let done: Value = client.post("files/op", body).await?;
                Ok(json!({ "project": a.project, "store": a.store, "env": done["env"], "next": "Redeploy (or deploy) for the running app to get it. @vercel/blob reads it unchanged." }))
            }
            "create_edge_config" => {
                let a: CreateEdgeConfigArgs = parse(args)?;
                let mut body = json!({ "op": "create", "name": a.name });
                if let Some(items) = a.items.filter(|i| !i.is_empty()) {
                    body["items"] = Value::Object(items);
                }
                let made: Value = self.client()?.post("edge-config/op", body).await?;
                let next = format!("Call connect_edge_config with {} and the project whose functions read it.", made["name"].as_str().unwrap_or(&a.name));
                Ok(json!({ "created": { "name": made["name"], "id": made["id"], "items": made["itemCount"] }, "next": next }))
            }
            "set_edge_config_items" => {
                let a: SetItemsArgs = parse(args)?;
                let client = self.client()?;
                let id = store_id(&client, "edge-config/op", &a.store, "list_storage").await?;
                let mut items: Vec<Value> = a.items.iter().map(|(key, value)| json!({ "operation": "upsert", "key": key, "value": value })).collect();
                items.extend(a.remove.iter().map(|key| json!({ "operation": "delete", "key": key })));
                if items.is_empty() {
                    bail!("items or remove: at least one key");
                }
                client.post::<Value>("edge-config/op", json!({ "op": "patch", "id": id, "items": items })).await?;
                Ok(json!({ "store": a.store, "set": a.items.keys().collect::<Vec<_>>(), "removed": a.remove, "next": "Functions read the change within seconds; no redeploy." }))
            }
            "connect_edge_config" => {
                let a: ConnectStoreArgs = parse(args)?;
                let client = self.client()?;
                let id = store_id(&client, "edge-config/op", &a.store, "list_storage").await?;
                let mut body = json!({ "op": "connect", "id": id, "project": a.project });
                if let Some(env) = a.prefix.filter(|p| !p.is_empty()) {
                    body["env"] = json!(env);
                }
                let done: Value = client.post("edge-config/op", body).await?;
                Ok(json!({ "project": a.project, "store": a.store, "env": done["env"], "next": "Redeploy (or deploy) for the running app to get it. @vercel/edge-config reads it unchanged." }))
            }
            "list_queue_topics" => {
                let a: ProjectArgs = parse(args)?;
                jobs_cli::queues_json(Via::Api(&self.client()?), QueuesCommand::Ls { project: a.project }).await
            }
            "get_queue_topic" => {
                let a: TopicArgs = parse(args)?;
                jobs_cli::queues_json(Via::Api(&self.client()?), QueuesCommand::Inspect { project: a.project, topic: a.topic }).await
            }
            "resend_queue_messages" => {
                let a: ResendArgs = parse(args)?;
                if a.refs.is_empty() != a.all {
                    bail!("name the messages in refs (as get_queue_topic answers them), or set all, not both");
                }
                jobs_cli::queues_json(Via::Api(&self.client()?), QueuesCommand::Resend { project: a.project, topic: a.topic, refs: a.refs, all: a.all }).await
            }
            "list_workflow_runs" => {
                let a: RunsArgs = parse(args)?;
                let status = a.status.filter(|s| !s.is_empty()).map(|s| StatusArg::from_str(&s, true).map_err(|_| anyhow::anyhow!("status: running, waiting, completed, failed or cancelled"))).transpose()?;
                jobs_cli::workflows_json(Via::Api(&self.client()?), WorkflowsCommand::Ls { project: a.project, status, workflow: a.workflow.filter(|w| !w.is_empty()) }).await
            }
            "get_workflow_run" => {
                let a: RunArgs = parse(args)?;
                jobs_cli::workflows_json(Via::Api(&self.client()?), WorkflowsCommand::Inspect { project: a.project, run: a.run }).await
            }
            "cancel_workflow_run" => {
                let a: RunArgs = parse(args)?;
                jobs_cli::workflows_json(Via::Api(&self.client()?), WorkflowsCommand::Cancel { project: a.project, run: a.run }).await
            }
            "rerun_workflow_run" => {
                let a: RunArgs = parse(args)?;
                jobs_cli::workflows_json(Via::Api(&self.client()?), WorkflowsCommand::Rerun { project: a.project, run: a.run }).await
            }
            "get_firewall" => firewall_view(&self.client()?, &parse::<ProjectArgs>(args)?.project).await,
            "set_default_rules" => {
                let a: DefaultRulesArgs = parse(args)?;
                let op = match a.rule.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
                    Some(id) => json!({ "op": "default_rule", "project": a.project, "id": id.strip_prefix(forkrail_common::default_rules::LOG_PREFIX).unwrap_or(id), "on": a.on }),
                    None => json!({ "op": "default_rules", "project": a.project, "on": a.on }),
                };
                let v: Value = self.client()?.post("firewall", op).await?;
                Ok(json!({ "project": a.project, "default_rules": v["default_rules"] }))
            }
            "list_drains" | "add_drain" | "test_drain" | "pause_drain" | "remove_drain" => {
                use crate::drains_cli::DrainsCommand as D;
                let command = match name {
                    "list_drains" => D::Ls { project: parse::<ProjectArgs>(args)?.project },
                    "add_drain" => {
                        let a: AddDrainArgs = parse(args)?;
                        D::Add {
                            project: a.project,
                            name: a.name,
                            url: a.url,
                            kind: a.kind.unwrap_or_else(|| "logs".into()),
                            sources: a.sources,
                            environments: a.environments,
                            sample: a.sample,
                            ndjson: a.ndjson,
                            no_gzip: !a.gzip.unwrap_or(true),
                            headers: a.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect(),
                            headers_stdin: false,
                            secret_stdin: false,
                        }
                    }
                    "test_drain" => {
                        let a: DrainArgs = parse(args)?;
                        D::Test { project: a.project, drain: a.drain }
                    }
                    "pause_drain" => {
                        let a: PauseDrainArgs = parse(args)?;
                        if a.paused { D::Pause { project: a.project, drain: a.drain } } else { D::Resume { project: a.project, drain: a.drain } }
                    }
                    _ => {
                        let a: DrainArgs = parse(args)?;
                        D::Rm { project: a.project, drain: a.drain }
                    }
                };
                crate::drains_cli::json(crate::routing_cli::Via::Api(&self.client()?), command).await
            }
            "read_docs" => read_docs(parse::<DocsArgs>(args)?.page.as_deref()).await,
            _ => bail!("no tool {name}"),
        }
    }

    /// The `login` tool: begin a login and answer the address and code at once (the person must
    /// see the code to check it), then, called again, wait for the person to approve it.
    async fn login(&self, a: LoginArgs) -> Result<Value> {
        let mut pending = self.pending.lock().await;
        let asked = a.dashboard.as_deref().map(login::clean_api).transpose()?;
        if pending.as_ref().is_some_and(|p| asked.as_ref().is_some_and(|a| *a != p.api) || Instant::now() > p.until) {
            *pending = None;
        }
        let Some(waiting) = pending.as_ref() else {
            // Signed in already, and not asked for another dashboard: say who.
            if let Ok(client) = self.client()
                && asked.as_ref().is_none_or(|a| a == client.base())
                && let Ok(me) = agent::whoami(&client).await
            {
                return Ok(json!({ "status": "signed_in", "who": me }));
            }
            let Some(api) = login::dashboard_for(asked)? else {
                bail!("nothing here says which dashboard to sign in to. Ask the person: the address of their own install's dashboard, or \"cloud\" if they use Forkrail Cloud. Then call login again with it as `dashboard`");
            };
            let begun = login::begin(&api).await?;
            let opened = a.open_browser.unwrap_or(true) && crate::github::open_browser(&begun.verify_url);
            let out = json!({
                "status": "waiting_for_approval",
                "dashboard": begun.api,
                "verify_url": begun.verify_url,
                "user_code": begun.user_code,
                "opened_in_browser": opened,
                "next": "Show the person verify_url and user_code. They open the address, check the page shows the same code, and approve. Then call login again: it waits for their answer.",
            });
            *pending = Some(begun);
            return Ok(out);
        };
        let until = Instant::now() + wait(a.wait_seconds, DEPLOY_WAIT_S);
        loop {
            if let Some((saved, role)) = login::poll(waiting).await? {
                *pending = None;
                return Ok(json!({ "status": "signed_in", "dashboard": saved.api, "login": saved.login, "team": saved.team, "role": role }));
            }
            if Instant::now() + waiting.every > until {
                return Ok(json!({
                    "status": "waiting_for_approval",
                    "verify_url": waiting.verify_url,
                    "user_code": waiting.user_code,
                    "next": "Not approved yet. Remind the person to open verify_url and approve, then call login again.",
                }));
            }
            tokio::time::sleep(waiting.every).await;
        }
    }
}

/// A build's steps, as progress notifications when the agent asked for them.
struct Stepper<'a> {
    server: &'a Server,
    token: Option<Value>,
    count: AtomicU64,
}

impl Stepper<'_> {
    fn say(&self, text: &str) {
        let Some(token) = &self.token else { return };
        let n = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        self.server.send(json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": token, "progress": n, "message": text } }));
    }
}

/// A tool's answer: its JSON as text, which every agent reads.
fn tool_result(value: &Value, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(value).unwrap_or_default() }], "isError": is_error })
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("the tool's arguments")
}

/// Refuse to redeploy a production deployment unless production was asked for: its redeploy
/// is production again, and replaces what is live.
fn replaces_production(id: &str, deployment: &Value) -> Result<()> {
    if deployment["target"] == "production" {
        bail!("{id} is a production deployment, so redeploying it replaces what is live. Only if the person asks for that, set production to true");
    }
    Ok(())
}

fn wait(asked: Option<u64>, default: u64) -> Duration {
    Duration::from_secs(asked.unwrap_or(default).min(agent::MAX_WAIT_S))
}

/// A project's firewall for an agent: its custom rules and groups (the draft if there is one),
/// its default rules, attack mode and its limits on each address.
async fn firewall_view(client: &Client, project: &str) -> Result<Value> {
    let config: Value = client.ask("firewall", json!({ "op": "get", "project": project })).await?;
    let m: Value = client.ask("firewall", json!({ "op": "mitigations", "project": project })).await?;
    Ok(json!({
        "project": project,
        "live": config["live"],
        "draft": config["staging"],
        "custom_rules": config["config"],
        "default_rules": m["default_rules"],
        "attack_mode_until": m["attack_mode_until"],
        "limits": m["limits"],
        "note": "Custom rule changes are drafts until published, in the dashboard or with `forkrail firewall publish`. Default rules apply at once.",
    }))
}

/// The platform's docs: the index, or one page as Markdown.
async fn read_docs(page: Option<&str>) -> Result<Value> {
    let page = page.unwrap_or_default().trim().trim_start_matches('/').trim_end_matches(".md");
    let page = page.strip_prefix("docs/").unwrap_or(page);
    let url = if page.is_empty() {
        format!("{DOCS}/llms.txt")
    } else {
        let (section, slug) = match page.split_once('/') {
            Some((s @ ("frameworks" | "compare"), slug)) => (s, slug),
            Some(_) => bail!("{page:?}: a docs page's name, like `deploy` or `frameworks/nextjs`"),
            None => ("docs", page),
        };
        if slug.is_empty() || !slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            bail!("{page:?}: a docs page's name, like `deploy` or `frameworks/nextjs`");
        }
        format!("{DOCS}/{section}/{slug}.md")
    };
    let (status, body) = Http::new()?.exchange(Method::GET, &url, &[("accept", "text/markdown")], None).await.with_context(|| format!("asking {url}"))?;
    if status == 404 {
        bail!("no docs page {page:?}: read_docs without a page lists them");
    }
    if status != 200 {
        bail!("{url} answered HTTP {status}");
    }
    let mut text = String::from_utf8_lossy(&body).into_owned();
    if text.len() > DOCS_MAX {
        let mut cut = DOCS_MAX;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("\n\n[cut short]");
    }
    Ok(json!({ "url": url, "markdown": text }))
}

/* ── arguments ───────────────────────────────────────────────── */

#[derive(Deserialize)]
struct LoginArgs {
    #[serde(default)]
    dashboard: Option<String>,
    #[serde(default)]
    wait_seconds: Option<u64>,
    #[serde(default)]
    open_browser: Option<bool>,
}

#[derive(Deserialize)]
struct ProjectArgs {
    project: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct MaybeProject {
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize)]
struct IdArgs {
    id: String,
    #[serde(default)]
    wait_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct BuildLogArgs {
    id: String,
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    errors_only: bool,
}

#[derive(Deserialize)]
struct DeployArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    production: bool,
    #[serde(default)]
    wait_seconds: Option<u64>,
    #[serde(default)]
    no_cache: bool,
}

#[derive(Deserialize)]
struct RedeployArgs {
    id: String,
    #[serde(default)]
    production: bool,
    #[serde(default)]
    wait_seconds: Option<u64>,
    #[serde(default)]
    no_cache: bool,
}

#[derive(Deserialize)]
struct RollbackArgs {
    project: String,
    #[serde(default)]
    to: Option<String>,
}

#[derive(Deserialize)]
struct SetEnvArgs {
    project: String,
    vars: BTreeMap<String, String>,
    #[serde(default)]
    targets: Vec<String>,
}

#[derive(Deserialize)]
struct RemoveEnvArgs {
    project: String,
    key: String,
    #[serde(default)]
    targets: Vec<String>,
}

#[derive(Deserialize)]
struct DomainArgs {
    domain: String,
}

#[derive(Deserialize)]
struct CreateDatabaseArgs {
    kind: String,
    provider: String,
    name: String,
    #[serde(default)]
    region: Option<String>,
}

#[derive(Deserialize)]
struct ConnectDatabaseArgs {
    database: String,
    project: String,
    #[serde(default)]
    prefix: Option<String>,
}

#[derive(Deserialize)]
struct CreateFilesArgs {
    name: String,
    #[serde(default)]
    private: bool,
}

#[derive(Deserialize)]
struct CreateEdgeConfigArgs {
    name: String,
    #[serde(default)]
    items: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
struct SetItemsArgs {
    store: String,
    #[serde(default)]
    items: serde_json::Map<String, Value>,
    #[serde(default)]
    remove: Vec<String>,
}

#[derive(Deserialize)]
struct ConnectStoreArgs {
    store: String,
    project: String,
    /// Files: the env var prefix; Edge Config: the env var's name.
    #[serde(default, alias = "env")]
    prefix: Option<String>,
}

/// A store's id from its name or id, in the list `path` answers.
async fn store_id(client: &crate::api::Client, path: &str, store: &str, lister: &str) -> Result<String> {
    let list: Value = client.ask(path, json!({ "op": "list" })).await?;
    let stores = list["stores"].as_array().cloned().unwrap_or_default();
    let found = stores.iter().find(|s| s["id"].as_str() == Some(store)).or_else(|| stores.iter().find(|s| s["name"].as_str() == Some(store)));
    found.and_then(|s| s["id"].as_str()).map(str::to_owned).with_context(|| format!("no store named {store}: {lister} lists them"))
}

#[derive(Deserialize)]
struct AddDomainArgs {
    domain: String,
    project: String,
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Deserialize)]
struct TopicArgs {
    project: String,
    topic: String,
}

#[derive(Deserialize)]
struct ResendArgs {
    project: String,
    topic: String,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
struct RunsArgs {
    project: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    workflow: Option<String>,
}

#[derive(Deserialize)]
struct RunArgs {
    project: String,
    run: String,
}

#[derive(Deserialize)]
struct DefaultRulesArgs {
    project: String,
    on: bool,
    #[serde(default)]
    rule: Option<String>,
}

#[derive(Deserialize)]
struct AddDrainArgs {
    project: String,
    name: String,
    url: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    environments: Vec<String>,
    #[serde(default)]
    sample: Option<u8>,
    #[serde(default)]
    ndjson: bool,
    #[serde(default)]
    gzip: Option<bool>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct DrainArgs {
    project: String,
    drain: String,
}

#[derive(Deserialize)]
struct PauseDrainArgs {
    project: String,
    drain: String,
    paused: bool,
}

#[derive(Deserialize)]
struct DocsArgs {
    #[serde(default)]
    page: Option<String>,
}

/* ── the tools ───────────────────────────────────────────────── */

/// The tools, as `tools/list` answers them.
fn tools() -> Vec<Value> {
    let read = json!({ "readOnlyHint": true, "openWorldHint": false });
    let adds = json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false });
    let changes = json!({ "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false });
    let id = json!({ "type": "string", "description": "A deployment's id, as deploy and list_deployments answer it." });
    let project = json!({ "type": "string", "description": "The project's name." });
    let topic = json!({ "type": "string", "description": "The topic's name, as list_queue_topics answers it." });
    let run = json!({ "type": "string", "description": "The run's id (wrun_…), as list_workflow_runs answers it." });
    let targets = json!({
        "type": "array",
        "items": { "type": "string", "enum": ["production", "preview", "development"] },
        "description": "Which environments. All three when left out.",
    });
    let wait_s = |default: u64| json!({ "type": "integer", "minimum": 0, "maximum": agent::MAX_WAIT_S, "description": format!("How long to wait for the build to end, in seconds. Default {default}.") });
    let tool = |name: &str, title: &str, description: &str, properties: Value, required: &[&str], annotations: &Value| {
        let mut annotations = annotations.clone();
        annotations["title"] = json!(title);
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
            "annotations": annotations,
        })
    };
    vec![
        tool(
            "login",
            "Sign in",
            "Sign this machine in to Forkrail, at the dashboard named, else the one signed in to last. The first call answers an address and a code at once: show both to the person, who approves in their browser. Call again to wait for the approval. Signed in already, it says who.",
            json!({
                "dashboard": { "type": "string", "description": "The address of the install's dashboard, https://dashboard.example.com, or \"cloud\" for Forkrail Cloud. Left out: the one signed in to last. Ask the person if there's none; don't guess." },
                "wait_seconds": { "type": "integer", "minimum": 0, "maximum": agent::MAX_WAIT_S, "description": "How long a second call waits for the approval. Default 50." },
                "open_browser": { "type": "boolean", "description": "Open the address in this machine's browser. Default true." },
            }),
            &[],
            &json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true }),
        ),
        tool("whoami", "Who is signed in", "Who this machine is signed in as, in which team and dashboard, and their role.", json!({}), &[], &read),
        tool("list_projects", "List projects", "The team's projects, each with its production deployment and address.", json!({}), &[], &read),
        tool(
            "list_deployments",
            "List deployments",
            "A project's deployments, newest first: id, preview or production, status, address, when.",
            json!({ "project": project, "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "At most this many. Default 20." } }),
            &["project"],
            &read,
        ),
        tool(
            "get_deployment",
            "Get a deployment",
            "How a deployment stands (queued, building, ready, error, canceled), its addresses, and its error if it failed. With wait_seconds, waits that long for a build to end first; a failed one comes with its build log's last lines.",
            json!({ "id": id, "wait_seconds": wait_s(0) }),
            &["id"],
            &read,
        ),
        tool(
            "get_build_logs",
            "Get build logs",
            "A deployment's build log as plain lines: the last `tail` lines, or with errors_only the lines that read like a failure.",
            json!({
                "id": id,
                "tail": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "How many of the last lines. Default 200." },
                "errors_only": { "type": "boolean", "description": "Only stderr and lines that read like errors." },
            }),
            &["id"],
            &read,
        ),
        tool(
            "deploy",
            "Deploy a folder",
            "Upload a folder on this machine and build it on Forkrail: a preview with its own address, or production with `production`. Its framework is found by itself (vercel.json is read too). Waits up to wait_seconds for the build; if it's still building then, call get_deployment with its id. A failed build answers its error and log's last lines.",
            json!({
                "path": { "type": "string", "description": "The project's folder, absolute (best) or relative to the folder the agent runs in. Default: that folder." },
                "project": { "type": "string", "description": "The project's name: 1-40 of a-z, 0-9 and -. Default: the folder's name. Use the same one for every deploy of this folder (AGENTS.md may name it). Names are unique on the platform: if one is taken, pick another and keep using it." },
                "production": { "type": "boolean", "description": "Deploy to production, replacing what is live. Only when the person asks. Default false: a preview." },
                "wait_seconds": wait_s(DEPLOY_WAIT_S),
                "no_cache": { "type": "boolean", "description": "Build without the build cache." },
            }),
            &[],
            &adds,
        ),
        tool(
            "redeploy",
            "Redeploy",
            "Build a deployment's source again with the project's env vars and settings as they are now: after changing env vars, say. A preview's is a preview again. A production deployment's replaces what is live, so it needs `production`.",
            json!({
                "id": id,
                "production": { "type": "boolean", "description": "As production, replacing what is live. Only when the person asks." },
                "wait_seconds": wait_s(DEPLOY_WAIT_S),
                "no_cache": { "type": "boolean", "description": "Build without the build cache." },
            }),
            &["id"],
            &adds,
        ),
        tool("promote", "Promote to production", "Make a ready deployment the project's production. Only when the person asks.", json!({ "id": id }), &["id"], &changes),
        tool(
            "rollback",
            "Roll back production",
            "Point a project's production back at its previous production deployment, or at deployment `to`. Instant: nothing is built.",
            json!({ "project": project, "to": { "type": "string", "description": "A deployment id that was production before. Default: the previous one." } }),
            &["project"],
            &changes,
        ),
        tool("cancel_deployment", "Cancel a build", "Stop a deployment that is queued or building.", json!({ "id": id }), &["id"], &changes),
        tool(
            "get_runtime_logs",
            "Get runtime logs",
            "A deployed project's requests (time, status, path, duration, and how many lines its app printed, errors among them), its app's own output with `output`, or one request in full with `request`.",
            json!({
                "project": project,
                "since": { "type": "string", "description": "How far back: 30m, 2h, 1d, or a UTC time. Default 1h." },
                "until": { "type": "string", "description": "Up to: 10m, or a UTC time. Default now." },
                "status": { "type": "string", "description": "Requests answered with 5xx, 4xx, or one code like 502." },
                "path": { "type": "string", "description": "Requests whose path starts with this." },
                "host": { "type": "string", "description": "Requests to this host." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "At most this many. Default 50." },
                "output": { "type": "boolean", "description": "The app's output (what it printed) instead of its requests." },
                "search": { "type": "string", "description": "With output: lines containing this, any case." },
                "level": { "type": "string", "description": "With output: error, warning or info." },
                "program": { "type": "string", "description": "Where Forkrail runs on a server: what this always-on program (`daemons` in vercel.json) printed, by its name." },
                "request": { "type": "string", "description": "One request's id: it in full, with what the app printed while it ran." },
            }),
            &["project"],
            &read,
        ),
        tool("list_env", "List env vars", "A project's env var names, by environment. Values are never read back.", json!({ "project": project }), &["project"], &read),
        tool(
            "set_env",
            "Set env vars",
            "Set a project's env vars, replacing any of the same names. Deployments made afterwards get them: redeploy for the running app to see them.",
            json!({
                "project": project,
                "vars": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Names and values, like {\"DATABASE_URL\": \"...\"}." },
                "targets": targets,
            }),
            &["project", "vars"],
            &changes,
        ),
        tool(
            "remove_env",
            "Remove an env var",
            "Remove one of a project's env vars.",
            json!({ "project": project, "key": { "type": "string", "description": "The variable's name." }, "targets": targets }),
            &["project", "key"],
            &changes,
        ),
        tool(
            "list_domains",
            "List domains",
            "The team's custom domains, or one project's, with how each stands (DNS, certificate).",
            json!({ "project": { "type": "string", "description": "Only this project's." } }),
            &[],
            &read,
        ),
        tool("get_domain", "Get a domain", "How a custom domain stands and the DNS records it needs.", json!({ "domain": { "type": "string" } }), &["domain"], &read),
        tool(
            "add_domain",
            "Add a domain",
            "Give a project a custom domain: it serves production, or a git branch's newest preview with `branch`. The person then adds the DNS records get_domain shows.",
            json!({ "domain": { "type": "string", "description": "Like www.example.com." }, "project": project, "branch": { "type": "string", "description": "Serve this branch's newest preview instead of production." } }),
            &["domain", "project"],
            &adds,
        ),
        tool(
            "list_databases",
            "List databases",
            "The install's Postgres, Redis and SQLite databases (provider, region, the projects each is connected to), and the provider accounts linked. Connection strings are never shown here.",
            json!({}),
            &[],
            &read,
        ),
        tool(
            "create_database",
            "Create a database",
            "Make a Postgres (at neon, supabase or prisma), Redis (at upstash) or SQLite (at turso) database in the person's own account at that provider, which bills it. The account must be linked first, by the person in the dashboard (Settings, Integrations): if it isn't, say so; never ask for a key. On an install that's on a server of one's own (list_databases says so), the provider `server` makes a Postgres on that server, with no account to link: pick it there unless the person names another. Then call connect_database.",
            json!({
                "kind": { "type": "string", "enum": ["postgres", "redis", "sqlite"] },
                "provider": { "type": "string", "enum": ["neon", "supabase", "prisma", "upstash", "turso", "server"], "description": "neon, supabase or prisma for postgres (server for an install on a server of one's own), upstash for redis, turso for sqlite." },
                "name": { "type": "string", "description": "1-64 of a-z, 0-9, _ and -." },
                "region": { "type": "string", "description": "The region the app's functions run in (us-east-1, fra1, ...): it's made at the provider's nearest. Left out, the install's own region." },
            }),
            &["kind", "provider", "name"],
            &adds,
        ),
        tool(
            "connect_database",
            "Connect a database",
            "Write a database's connection into a project's env vars, on every environment: the names Vercel's integrations write (DATABASE_URL, POSTGRES_URL, KV_REST_API_URL, ...). Redeploy for the running app to get them. With prefix, each name gets PREFIX_ (after NEXT_PUBLIC_), for a second database.",
            json!({
                "database": { "type": "string", "description": "The database's name or id, as list_databases answers it." },
                "project": project,
                "prefix": { "type": "string", "description": "Uppercase letters, digits and _." },
            }),
            &["database", "project"],
            &adds,
        ),
        tool(
            "list_storage",
            "List storage",
            "The install's Files stores (files for apps, used with @vercel/blob) and Edge Configs (small JSON read by functions in about a millisecond, used with @vercel/edge-config), with the projects each is connected to. Tokens are never shown here.",
            json!({}),
            &[],
            &read,
        ),
        tool(
            "create_files_store",
            "Create a Files store",
            "Make a Files store: public (anyone with a file's URL reads it) unless private. Then call connect_files_store.",
            json!({ "name": { "type": "string", "description": "1-64 of a-z, 0-9, _ and -." }, "private": { "type": "boolean", "description": "Files read only with the store's token or a presigned URL." } }),
            &["name"],
            &adds,
        ),
        tool(
            "connect_files_store",
            "Connect a Files store",
            "Give a project a Files store: sets BLOB_READ_WRITE_TOKEN and where @vercel/blob finds the store, on every environment. Redeploy for the running app to get them. With prefix, the token is PREFIX_READ_WRITE_TOKEN, for a second store.",
            json!({ "store": { "type": "string", "description": "The store's name or id, as list_storage answers it." }, "project": project, "prefix": { "type": "string", "description": "Uppercase letters, digits and _." } }),
            &["store", "project"],
            &adds,
        ),
        tool(
            "create_edge_config",
            "Create an Edge Config",
            "Make an Edge Config, empty or with items (a JSON object of keys and values). Then call connect_edge_config.",
            json!({ "name": { "type": "string", "description": "1-64 of a-z, 0-9, _ and -." }, "items": { "type": "object", "description": "Keys (letters, digits, _ and -) and any JSON values." } }),
            &["name"],
            &adds,
        ),
        tool(
            "set_edge_config_items",
            "Set Edge Config items",
            "Set and remove items of an Edge Config. Functions read the change within seconds, with no redeploy.",
            json!({ "store": { "type": "string", "description": "The Edge Config's name or id, as list_storage answers it." }, "items": { "type": "object", "description": "Keys to set, with their JSON values." }, "remove": { "type": "array", "items": { "type": "string" }, "description": "Keys to remove." } }),
            &["store"],
            &json!({ "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false }),
        ),
        tool(
            "connect_edge_config",
            "Connect an Edge Config",
            "Give a project's functions an Edge Config: sets EDGE_CONFIG on every environment (or env, for a second one). Redeploy for the running app to get it.",
            json!({ "store": { "type": "string", "description": "The Edge Config's name or id, as list_storage answers it." }, "project": project, "env": { "type": "string", "description": "The env var's name, like EDGE_CONFIG_FLAGS." } }),
            &["store", "project"],
            &adds,
        ),
        tool(
            "get_firewall",
            "Get a project's firewall",
            "A project's firewall: its custom rules and their groups (the draft if there is one, else what's live), its default rules (paths no app should serve, like /.env and /.git, denied after its own rules) and which are on, attack mode, and its limits on each address.",
            json!({ "project": project }),
            &["project"],
            &read,
        ),
        tool(
            "set_default_rules",
            "Turn default firewall rules on or off",
            "Turn a project's default firewall rules on or off, or one of them with `rule` (an id from get_firewall). Applies at once on every router. Only when the person asks: a default rule off lets scanners read what it guarded.",
            json!({
                "project": project,
                "on": { "type": "boolean", "description": "On (true) or off (false)." },
                "rule": { "type": "string", "description": "One rule's id, like env_files. Left out: the default rules as a whole." },
            }),
            &["project", "on"],
            &changes,
        ),
        tool("get_spend", "Get spend", "The team's spend budget, what it has spent this month, and which projects are paused. Budgets are the person's to change, in the dashboard.", json!({}), &[], &read),
        tool(
            "list_drains",
            "List drains",
            "A project's drains: where its logs or Web Analytics events are sent, and how deliveries went over the last day. Secrets and header values are never read back.",
            json!({ "project": project }),
            &["project"],
            &read,
        ),
        tool(
            "add_drain",
            "Add a drain",
            "Send a project's logs, or with type `analytics` its page views and events, to an HTTPS endpoint within seconds, in Vercel's formats. Answers the drain's signing secret, only this once, and how a first test record went.",
            json!({
                "project": project,
                "name": { "type": "string", "description": "What the person calls it, like Axiom." },
                "url": { "type": "string", "description": "The endpoint: an HTTPS address." },
                "type": { "type": "string", "enum": ["logs", "analytics"], "description": "Default logs." },
                "sources": { "type": "array", "items": { "type": "string", "enum": ["lambda", "static", "external", "firewall", "redirect", "build"] }, "description": "A log drain's sources. Every one when left out." },
                "environments": { "type": "array", "items": { "type": "string", "enum": ["production", "preview"] }, "description": "Both when left out." },
                "sample": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Percent of requests or visitors kept. Default 100." },
                "ndjson": { "type": "boolean", "description": "One record a line instead of a JSON array." },
                "gzip": { "type": "boolean", "description": "Gzip each payload. Default true." },
                "headers": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Headers sent with every payload, like {\"Authorization\": \"Bearer ...\"}." },
            }),
            &["project", "name", "url"],
            &adds,
        ),
        tool(
            "test_drain",
            "Test a drain",
            "Send one test record to a drain now and answer how the endpoint took it.",
            json!({ "project": project, "drain": { "type": "string", "description": "The drain's id or name." } }),
            &["project", "drain"],
            &json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }),
        ),
        tool(
            "pause_drain",
            "Pause or resume a drain",
            "Stop sending to a drain, or start again.",
            json!({ "project": project, "drain": { "type": "string", "description": "The drain's id or name." }, "paused": { "type": "boolean" } }),
            &["project", "drain", "paused"],
            &changes,
        ),
        tool(
            "remove_drain",
            "Remove a drain",
            "Delete a drain: nothing more is sent to it.",
            json!({ "project": project, "drain": { "type": "string", "description": "The drain's id or name." } }),
            &["project", "drain"],
            &changes,
        ),
        tool(
            "list_queue_topics",
            "List queue topics",
            "A project's queue topics (@vercel/queue): production's consumers and any topic with messages in the last 7 days, each with what was sent in 24 hours, delivered, retried, waiting and given up on.",
            json!({ "project": project }),
            &["project"],
            &read,
        ),
        tool(
            "get_queue_topic",
            "Get a queue topic",
            "One topic: its consumers (route, retries, waiting, the last delivery error) and the messages given up on in the last 7 days, each with a look at its body and the ref resend_queue_messages takes.",
            json!({ "project": project, "topic": topic }),
            &["project", "topic"],
            &read,
        ),
        tool(
            "resend_queue_messages",
            "Send messages again",
            "Send messages given up on again, each to the consumer that gave up on it, its tries reset: those in refs, or every one with all. Fix why the consumer failed first (get_runtime_logs), or they fail again.",
            json!({
                "project": project,
                "topic": topic,
                "refs": { "type": "array", "items": { "type": "string" }, "maxItems": 1000, "description": "The messages' refs, as get_queue_topic answers them." },
                "all": { "type": "boolean", "description": "Every message given up on in the topic instead." },
            }),
            &["project", "topic"],
            &adds,
        ),
        tool(
            "list_workflow_runs",
            "List workflow runs",
            "A project's workflow runs (the workflow package) of the last 30 days, newest first: status, the step it's on, when it started and ended, one mark per step. Counts by status and the workflows seen come with it.",
            json!({
                "project": project,
                "status": { "type": "string", "enum": ["running", "waiting", "completed", "failed", "cancelled"], "description": "Only runs that stand so." },
                "workflow": { "type": "string", "description": "Only runs of this workflow (its function's name)." },
            }),
            &["project"],
            &read,
        ),
        tool("get_workflow_run", "Get a workflow run", "One run step by step: each step's tries and how long they took, sleeps and hooks, where it failed. Why it failed is in get_runtime_logs.", json!({ "project": project, "run": run }), &["project", "run"], &read),
        tool("cancel_workflow_run", "Cancel a workflow run", "Stop a run: a step already running finishes, nothing after it starts. Only when the person asks.", json!({ "project": project, "run": run }), &["project", "run"], &changes),
        tool("rerun_workflow_run", "Run a workflow again", "Start a new run of a run's workflow with the same input, on the deployment it ran on. Only when the person asks.", json!({ "project": project, "run": run }), &["project", "run"], &adds),
        tool(
            "read_docs",
            "Read the docs",
            "Forkrail's documentation as Markdown: the index of every page, or one page by name (deploy, environment-variables, domains, frameworks/nextjs, …).",
            json!({ "page": { "type": "string", "description": "A page's name from the index. Left out: the index." } }),
            &[],
            &json!({ "readOnlyHint": true, "openWorldHint": true }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_production_deployment_is_redeployed_only_when_asked() {
        assert!(replaces_production("0a1b2c3d", &json!({ "target": "preview" })).is_ok());
        let refused = replaces_production("0a1b2c3d", &json!({ "target": "production" })).unwrap_err().to_string();
        assert!(refused.contains("replaces what is live"), "{refused}");
    }

    #[test]
    fn every_tool_is_described() {
        let tools = tools();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "a name twice");
        for t in &tools {
            assert!(t["description"].as_str().is_some_and(|d| d.len() > 20), "{}", t["name"]);
            assert_eq!(t["inputSchema"]["type"], "object");
            for required in t["inputSchema"]["required"].as_array().unwrap() {
                assert!(t["inputSchema"]["properties"].get(required.as_str().unwrap()).is_some(), "{} requires what it doesn't have", t["name"]);
            }
        }
    }

    #[test]
    fn arguments_are_read() {
        let a: DeployArgs = parse(json!({ "path": "/tmp/app", "production": true })).unwrap();
        assert_eq!((a.path.as_deref(), a.production, a.no_cache), (Some("/tmp/app"), true, false));
        let a: SetEnvArgs = parse(json!({ "project": "web", "vars": { "A": "1" } })).unwrap();
        assert_eq!(a.vars["A"], "1");
        assert!(parse::<IdArgs>(json!({})).is_err());
        let d: DefaultRulesArgs = parse(json!({ "project": "web", "on": false, "rule": "env_files" })).unwrap();
        assert_eq!((d.on, d.rule.as_deref()), (false, Some("env_files")));
        assert!(parse::<DefaultRulesArgs>(json!({ "project": "web" })).is_err(), "on or off is said");
        let a: AddDrainArgs = parse(json!({ "project": "web", "name": "Axiom", "url": "https://x.example/in", "headers": { "Authorization": "Bearer k" } })).unwrap();
        assert_eq!((a.kind, a.gzip, a.headers["Authorization"].as_str()), (None, None, "Bearer k"));
        assert!(parse::<PauseDrainArgs>(json!({ "project": "web", "drain": "Axiom" })).is_err(), "paused is said");
        let q: LogsQuery = parse(json!({ "project": "web", "status": "5xx", "output": false })).unwrap();
        assert_eq!(q.status.as_deref(), Some("5xx"));
    }

    #[test]
    fn waits_are_capped() {
        assert_eq!(wait(None, 50), Duration::from_secs(50));
        assert_eq!(wait(Some(100_000), 50), Duration::from_secs(agent::MAX_WAIT_S));
    }
}
