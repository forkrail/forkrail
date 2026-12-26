//! `forkrail edge-config …`: the install's Edge Config stores (edge_config.rs). Signed in, each op
//! goes through the dashboard's API as you (`POST /api/v1/edge-config/op`); with `--aws`, straight
//! to the install. A store is named by its id (`ecfg_…`) or its name.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Map, Value};

use crate::edge_config::{self as ec, EdgeConfigOp, ItemChange, Operation};
use crate::routing_cli::Via;

#[derive(Subcommand)]
pub enum EdgeConfigCommand {
    /// The install's stores.
    Ls,
    /// Make a store, empty or with the items in a JSON file.
    Create {
        name: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// A store's items, as JSON: printed, or written to FILE.
    Pull { store: String, file: Option<PathBuf> },
    /// Make a JSON file's items the store's (`-` reads them from stdin).
    Push { store: String, file: PathBuf },
    /// Set an item: VALUE is read as JSON, or taken as a string when it isn't JSON.
    Set { store: String, key: String, value: String },
    /// Remove items.
    Unset {
        store: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Give PROJECT's functions the store: sets EDGE_CONFIG (or --env) on every target. Redeploy
    /// it to read the store.
    Connect {
        store: String,
        project: String,
        #[arg(long)]
        env: Option<String>,
    },
    /// Take the store away from PROJECT, with its env var and token.
    Disconnect { store: String, project: String },
    /// A read token for outside your functions: prints the connection string, shown this once.
    Token {
        store: String,
        #[arg(long)]
        label: Option<String>,
    },
    /// The versions kept, newest first.
    Versions { store: String },
    /// Make an older version the store's again, as a new change.
    Restore { store: String, version: String },
    /// Delete a store: its items, versions and tokens, and its connections' env vars.
    Delete {
        store: String,
        #[arg(long)]
        yes: bool,
    },
}

pub async fn run(via: Via<'_>, command: EdgeConfigCommand) -> Result<()> {
    match command {
        EdgeConfigCommand::Ls => {
            let list = send(&via, EdgeConfigOp::List).await?;
            let stores = list.get("stores").and_then(Value::as_array).cloned().unwrap_or_default();
            if stores.is_empty() {
                println!("no Edge Config stores yet: forkrail edge-config create NAME");
                return Ok(());
            }
            println!("{:<24} {:<32} {:>6} {:>10}  PROJECTS", "NAME", "ID", "ITEMS", "SIZE");
            for s in stores {
                let projects: Vec<&str> = s["projects"].as_array().into_iter().flatten().filter_map(|c| c["project"].as_str()).collect();
                println!(
                    "{:<24} {:<32} {:>6} {:>10}  {}",
                    s["name"].as_str().unwrap_or(""),
                    s["id"].as_str().unwrap_or(""),
                    s["itemCount"].as_u64().unwrap_or(0),
                    size(s["sizeInBytes"].as_u64().unwrap_or(0)),
                    if projects.is_empty() { "-".to_owned() } else { projects.join(", ") }
                );
            }
        }
        EdgeConfigCommand::Create { name, file } => {
            let items = match file {
                Some(file) => Some(read_items(&file)?),
                None => None,
            };
            let made = send(&via, EdgeConfigOp::Create { name, items }).await?;
            println!("created {} ({})", made["name"].as_str().unwrap_or(""), made["id"].as_str().unwrap_or(""));
            println!("connect it to a project: forkrail edge-config connect {} PROJECT", made["name"].as_str().unwrap_or(""));
        }
        EdgeConfigCommand::Pull { store, file } => {
            let id = resolve(&via, &store).await?;
            let items = send(&via, EdgeConfigOp::Items { id }).await?;
            let text = serde_json::to_string_pretty(&items)? + "\n";
            match file {
                Some(file) => {
                    std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
                    println!("{} written to {}", ec::counted(items.as_object().map_or(0, Map::len)), file.display());
                }
                None => print!("{text}"),
            }
        }
        EdgeConfigCommand::Push { store, file } => {
            let id = resolve(&via, &store).await?;
            let items = read_items(&file)?;
            let count = items.len();
            send(&via, EdgeConfigOp::Replace { id, items, base: None }).await?;
            println!("{} pushed: functions read {} within seconds", ec::counted(count), if count == 1 { "it" } else { "them" });
        }
        EdgeConfigCommand::Set { store, key, value } => {
            let id = resolve(&via, &store).await?;
            // As JSON when it is (true, 10, {"a":1}, "quoted"); a bare word is a string.
            let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
            send(&via, EdgeConfigOp::Patch { id, items: vec![ItemChange { operation: Operation::Upsert, key: key.clone(), value: Some(value), description: None }] }).await?;
            println!("{key} set");
        }
        EdgeConfigCommand::Unset { store, keys } => {
            let id = resolve(&via, &store).await?;
            let items = keys.iter().map(|k| ItemChange { operation: Operation::Delete, key: k.clone(), value: None, description: None }).collect();
            send(&via, EdgeConfigOp::Patch { id, items }).await?;
            println!("{} removed", keys.join(", "));
        }
        EdgeConfigCommand::Connect { store, project, env } => {
            let id = resolve(&via, &store).await?;
            let done = send(&via, EdgeConfigOp::Connect { id, project: project.clone(), env }).await?;
            println!("{project} connected: {} is set on every target. Redeploy it to read the store.", done["env"].as_str().unwrap_or(ec::DEFAULT_ENV));
        }
        EdgeConfigCommand::Disconnect { store, project } => {
            let id = resolve(&via, &store).await?;
            send(&via, EdgeConfigOp::Disconnect { id, project: project.clone() }).await?;
            println!("{project} disconnected");
        }
        EdgeConfigCommand::Token { store, label } => {
            let id = resolve(&via, &store).await?;
            let made = send(&via, EdgeConfigOp::TokenCreate { id, label }).await?;
            println!("{}", made["connectionString"].as_str().unwrap_or(""));
            eprintln!("shown this once: set it as EDGE_CONFIG where you read the store");
        }
        EdgeConfigCommand::Versions { store } => {
            let id = resolve(&via, &store).await?;
            let list = send(&via, EdgeConfigOp::Versions { id }).await?;
            println!("{:<34} {:<21} {:>6} {:>10}  BY", "VERSION", "AT", "ITEMS", "SIZE");
            for v in list["versions"].as_array().into_iter().flatten() {
                let live = if v["live"].as_bool() == Some(true) { " *" } else { "" };
                println!(
                    "{:<34} {:<21} {:>6} {:>10}  {}",
                    format!("{}{live}", v["digest"].as_str().unwrap_or("")),
                    v["at"].as_str().unwrap_or("").get(..19).unwrap_or(""),
                    v["items"].as_u64().unwrap_or(0),
                    size(v["bytes"].as_u64().unwrap_or(0)),
                    v["by"].as_str().unwrap_or("-")
                );
            }
        }
        EdgeConfigCommand::Restore { store, version } => {
            let id = resolve(&via, &store).await?;
            send(&via, EdgeConfigOp::Restore { id, digest: version.clone() }).await?;
            println!("{version} restored: functions read it within seconds");
        }
        EdgeConfigCommand::Delete { store, yes } => {
            let id = resolve(&via, &store).await?;
            if !yes {
                bail!("deleting {store} takes its items, versions and tokens, and its projects' env var: add --yes");
            }
            let done = send(&via, EdgeConfigOp::Delete { id }).await?;
            let left: Vec<&str> = done["disconnected"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            println!("{store} deleted{}", if left.is_empty() { String::new() } else { format!(": {} disconnected", left.join(", ")) });
        }
    }
    Ok(())
}

/// `forkrail edge-config … --json`, through a login: the install's answer as it is, for scripts
/// and coding agents. A token is in it only for `token`, as without --json.
pub async fn json(via: Via<'_>, command: EdgeConfigCommand) -> Result<Value> {
    let op = match command {
        EdgeConfigCommand::Ls => EdgeConfigOp::List,
        EdgeConfigCommand::Create { name, file } => EdgeConfigOp::Create { name, items: file.as_ref().map(read_items).transpose()? },
        EdgeConfigCommand::Pull { store, file } => {
            let items = send(&via, EdgeConfigOp::Items { id: resolve(&via, &store).await? }).await?;
            if let Some(file) = file {
                std::fs::write(&file, serde_json::to_string_pretty(&items)? + "\n").with_context(|| format!("writing {}", file.display()))?;
            }
            return Ok(items);
        }
        EdgeConfigCommand::Push { store, file } => EdgeConfigOp::Replace { id: resolve(&via, &store).await?, items: read_items(&file)?, base: None },
        EdgeConfigCommand::Set { store, key, value } => {
            let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
            EdgeConfigOp::Patch { id: resolve(&via, &store).await?, items: vec![ItemChange { operation: Operation::Upsert, key, value: Some(value), description: None }] }
        }
        EdgeConfigCommand::Unset { store, keys } => EdgeConfigOp::Patch { id: resolve(&via, &store).await?, items: keys.into_iter().map(|key| ItemChange { operation: Operation::Delete, key, value: None, description: None }).collect() },
        EdgeConfigCommand::Connect { store, project, env } => EdgeConfigOp::Connect { id: resolve(&via, &store).await?, project, env },
        EdgeConfigCommand::Disconnect { store, project } => EdgeConfigOp::Disconnect { id: resolve(&via, &store).await?, project },
        EdgeConfigCommand::Token { store, label } => EdgeConfigOp::TokenCreate { id: resolve(&via, &store).await?, label },
        EdgeConfigCommand::Versions { store } => EdgeConfigOp::Versions { id: resolve(&via, &store).await? },
        EdgeConfigCommand::Restore { store, version } => EdgeConfigOp::Restore { id: resolve(&via, &store).await?, digest: version },
        EdgeConfigCommand::Delete { store, yes } => {
            if !yes {
                bail!("deleting {store} takes its items, versions and tokens, and its projects' env var: add --yes");
            }
            EdgeConfigOp::Delete { id: resolve(&via, &store).await? }
        }
    };
    send(&via, op).await
}

/// A store's id, from its id or its name.
async fn resolve(via: &Via<'_>, store: &str) -> Result<String> {
    if forkrail_common::edge_config::valid_id(store) {
        return Ok(store.to_owned());
    }
    let list = send(via, EdgeConfigOp::List).await?;
    let found = list["stores"].as_array().into_iter().flatten().find(|s| s["name"].as_str() == Some(store)).and_then(|s| s["id"].as_str());
    found.map(str::to_owned).with_context(|| format!("no Edge Config store named {store}: forkrail edge-config ls"))
}

fn read_items(file: &PathBuf) -> Result<Map<String, Value>> {
    let text = if file.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading stdin")?
    } else {
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?
    };
    match serde_json::from_str::<Value>(&text).with_context(|| format!("{}: not JSON", file.display()))? {
        Value::Object(items) => Ok(items),
        _ => bail!("{}: the items are a JSON object of keys and values", file.display()),
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{:.2} MB", b as f64 / 1024.0 / 1024.0),
    }
}

async fn send(via: &Via<'_>, op: EdgeConfigOp) -> Result<Value> {
    match via {
        Via::Aws(ctx) => {
            let actor = crate::git::deployer(&std::env::current_dir()?);
            ec::run(ctx, None, op, actor.as_deref()).await
        }
        Via::Api(client) => {
            let changes = op.changes();
            let body = serde_json::to_value(&op)?;
            if changes { client.post("edge-config/op", body).await } else { client.ask("edge-config/op", body).await }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ops_go_to_the_api_as_it_reads_them() {
        let op = EdgeConfigOp::Patch { id: "ecfg_ab".into(), items: vec![ItemChange { operation: Operation::Upsert, key: "k".into(), value: Some(json!(1)), description: None }] };
        assert_eq!(serde_json::to_value(&op).unwrap(), json!({"op": "patch", "id": "ecfg_ab", "items": [{"operation": "upsert", "key": "k", "value": 1}]}));
        assert_eq!(serde_json::to_value(EdgeConfigOp::List).unwrap(), json!({"op": "list"}));
        assert_eq!(serde_json::to_value(EdgeConfigOp::Connect { id: "ecfg_ab".into(), project: "shop".into(), env: None }).unwrap(), json!({"op": "connect", "id": "ecfg_ab", "project": "shop"}));
        assert_eq!(size(1536), "1.5 KB");
    }
}
