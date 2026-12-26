//! `forkrail files …`: the install's Files stores (files.rs), and the files in them. Signed in, each
//! op goes through the dashboard's API as you (`POST /api/v1/files/op`); with `--aws`, straight to
//! the install. A store is named by its id or its name. Uploads go straight to the store, with a
//! token for that one file.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hyper::Method;
use hyper::body::Bytes;
use serde_json::Value;

use crate::files::{self as f, FilesOp};
use crate::routing_cli::Via;

#[derive(Subcommand)]
pub enum FilesCommand {
    /// The install's stores.
    Stores,
    /// Make a store: public (anyone with a file's URL reads it) unless --private.
    Create {
        name: String,
        #[arg(long)]
        private: bool,
    },
    /// The files in a store, under PREFIX (a folder ends in /).
    Ls {
        store: String,
        prefix: Option<String>,
        /// Every file under PREFIX, not just one folder's.
        #[arg(long, short)]
        recursive: bool,
    },
    /// Upload a file: at PATHNAME, or at its own name.
    Put {
        store: String,
        file: PathBuf,
        #[arg(long)]
        pathname: Option<String>,
        /// Replace a file already at PATHNAME.
        #[arg(long)]
        overwrite: bool,
    },
    /// Delete files, by URL or pathname.
    Rm {
        store: String,
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Give PROJECT the store: sets BLOB_READ_WRITE_TOKEN (or <PREFIX>_READ_WRITE_TOKEN) and where
    /// @vercel/blob finds it, on every target. Redeploy it to use the store.
    Connect {
        store: String,
        project: String,
        #[arg(long)]
        prefix: Option<String>,
    },
    /// Take the store away from PROJECT, with its env vars and token.
    Disconnect { store: String, project: String },
    /// A read-write token, for use outside your projects: shown this once.
    Token {
        store: String,
        #[arg(long)]
        label: Option<String>,
    },
    Rename { store: String, name: String },
    /// Delete a store: all its files, its tokens, and its projects' env vars.
    Delete {
        store: String,
        #[arg(long)]
        yes: bool,
    },
}

pub async fn run(via: Via<'_>, command: FilesCommand) -> Result<()> {
    match command {
        FilesCommand::Stores => {
            let list = send(&via, FilesOp::List).await?;
            let stores = list["stores"].as_array().cloned().unwrap_or_default();
            if stores.is_empty() {
                println!("no Files stores yet: forkrail files create NAME");
                return Ok(());
            }
            println!("{:<24} {:<18} {:<8}  PROJECTS", "NAME", "ID", "ACCESS");
            for s in stores {
                let projects: Vec<&str> = s["projects"].as_array().into_iter().flatten().filter_map(|c| c["project"].as_str()).collect();
                let paused = if s["paused"].as_bool() == Some(true) { "  (paused)" } else { "" };
                println!(
                    "{:<24} {:<18} {:<8}  {}{paused}",
                    s["name"].as_str().unwrap_or(""),
                    s["id"].as_str().unwrap_or(""),
                    s["access"].as_str().unwrap_or(""),
                    if projects.is_empty() { "-".to_owned() } else { projects.join(", ") }
                );
            }
        }
        FilesCommand::Create { name, private } => {
            let access = if private { forkrail_common::files::Access::Private } else { forkrail_common::files::Access::Public };
            let made = send(&via, FilesOp::Create { name, access }).await?;
            println!("created {} ({}), {}", made["name"].as_str().unwrap_or(""), made["id"].as_str().unwrap_or(""), made["url"].as_str().unwrap_or(""));
            println!("connect it to a project: forkrail files connect {} PROJECT", made["name"].as_str().unwrap_or(""));
        }
        FilesCommand::Ls { store, prefix, recursive } => {
            let id = resolve(&via, &store).await?;
            let mut cursor = None;
            loop {
                let page = send(&via, FilesOp::Browse { id: id.clone(), prefix: prefix.clone(), cursor: cursor.take(), limit: Some(1000), flat: recursive }).await?;
                for folder in page["folders"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    println!("{:>10}  {:<20}  {folder}", "-", "");
                }
                for blob in page["blobs"].as_array().into_iter().flatten() {
                    println!("{:>10}  {:<20}  {}", size(blob["size"].as_u64().unwrap_or(0)), blob["uploadedAt"].as_str().unwrap_or("").get(..19).unwrap_or(""), blob["pathname"].as_str().unwrap_or(""));
                }
                match page["cursor"].as_str() {
                    Some(next) if page["hasMore"].as_bool() == Some(true) => cursor = Some(next.to_owned()),
                    _ => break,
                }
            }
        }
        FilesCommand::Put { store, file, pathname, overwrite } => {
            let answer = put(&via, &store, &file, pathname, overwrite).await?;
            println!("{}", answer["url"].as_str().unwrap_or(""));
        }
        FilesCommand::Rm { store, files } => {
            let done = send(&via, rm_op(&via, &store, &files).await?).await?;
            println!("{} deleted", done["deleted"].as_u64().unwrap_or(0));
        }
        FilesCommand::Connect { store, project, prefix } => {
            let id = resolve(&via, &store).await?;
            let done = send(&via, FilesOp::Connect { id, project: project.clone(), prefix }).await?;
            println!("{project} connected: {} is set on every target. Redeploy it to use the store.", done["env"].as_str().unwrap_or("BLOB_READ_WRITE_TOKEN"));
        }
        FilesCommand::Disconnect { store, project } => {
            let id = resolve(&via, &store).await?;
            send(&via, FilesOp::Disconnect { id, project: project.clone() }).await?;
            println!("{project} disconnected");
        }
        FilesCommand::Token { store, label } => {
            let id = resolve(&via, &store).await?;
            let made = send(&via, FilesOp::TokenCreate { id, label }).await?;
            println!("BLOB_READ_WRITE_TOKEN={}", made["token"].as_str().unwrap_or(""));
            println!("VERCEL_BLOB_API_URL={}", made["apiUrl"].as_str().unwrap_or(""));
            eprintln!("shown this once: set both where you use @vercel/blob");
        }
        FilesCommand::Rename { store, name } => {
            let id = resolve(&via, &store).await?;
            send(&via, FilesOp::Rename { id, name: name.clone() }).await?;
            println!("renamed to {name}");
        }
        FilesCommand::Delete { store, yes } => {
            let id = resolve(&via, &store).await?;
            if !yes {
                bail!("deleting {store} deletes all its files, its tokens and its projects' env vars: add --yes");
            }
            let done = send(&via, FilesOp::Delete { id }).await?;
            println!("{store} deleted, with {} files", done["files"].as_u64().unwrap_or(0));
        }
    }
    Ok(())
}

/// `forkrail files … --json`, through a login: the install's answer as it is, for scripts and
/// coding agents. A token is in it only for `token`, as without --json.
pub async fn json(via: Via<'_>, command: FilesCommand) -> Result<Value> {
    let op = match command {
        FilesCommand::Stores => FilesOp::List,
        FilesCommand::Create { name, private } => FilesOp::Create { name, access: if private { forkrail_common::files::Access::Private } else { forkrail_common::files::Access::Public } },
        FilesCommand::Ls { store, prefix, recursive } => {
            // Every page, as one list.
            let id = resolve(&via, &store).await?;
            let (mut blobs, mut folders, mut cursor) = (Vec::new(), Vec::new(), None);
            loop {
                let page = send(&via, FilesOp::Browse { id: id.clone(), prefix: prefix.clone(), cursor: cursor.take(), limit: Some(1000), flat: recursive }).await?;
                blobs.extend(page["blobs"].as_array().cloned().unwrap_or_default());
                folders.extend(page["folders"].as_array().cloned().unwrap_or_default());
                match page["cursor"].as_str() {
                    Some(next) if page["hasMore"].as_bool() == Some(true) => cursor = Some(next.to_owned()),
                    _ => break,
                }
            }
            return Ok(serde_json::json!({"blobs": blobs, "folders": folders}));
        }
        FilesCommand::Put { store, file, pathname, overwrite } => return put(&via, &store, &file, pathname, overwrite).await,
        FilesCommand::Rm { store, files } => rm_op(&via, &store, &files).await?,
        FilesCommand::Connect { store, project, prefix } => FilesOp::Connect { id: resolve(&via, &store).await?, project, prefix },
        FilesCommand::Disconnect { store, project } => FilesOp::Disconnect { id: resolve(&via, &store).await?, project },
        FilesCommand::Token { store, label } => FilesOp::TokenCreate { id: resolve(&via, &store).await?, label },
        FilesCommand::Rename { store, name } => FilesOp::Rename { id: resolve(&via, &store).await?, name },
        FilesCommand::Delete { store, yes } => {
            if !yes {
                bail!("deleting {store} deletes all its files, its tokens and its projects' env vars: add --yes");
            }
            FilesOp::Delete { id: resolve(&via, &store).await? }
        }
    };
    send(&via, op).await
}

/// `put`: the file uploaded straight to the store, with a token for that one file. The Blob API's
/// answer (`url`, `pathname`, …).
async fn put(via: &Via<'_>, store: &str, file: &PathBuf, pathname: Option<String>, overwrite: bool) -> Result<Value> {
    let id = resolve(via, store).await?;
    let pathname = match pathname {
        Some(p) => p,
        None => file.file_name().and_then(|n| n.to_str()).context("name the file's --pathname")?.to_owned(),
    };
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let grant = send(via, FilesOp::UploadToken { id, pathname: pathname.clone(), content_type: None, overwrite }).await?;
    let url = format!("{}/?pathname={}", grant["apiUrl"].as_str().unwrap_or(""), query(&pathname));
    let auth = format!("Bearer {}", grant["token"].as_str().unwrap_or(""));
    let headers = [("authorization", auth.as_str()), ("x-api-version", forkrail_common::files::API_VERSION), ("x-vercel-blob-access", grant["access"].as_str().unwrap_or("public"))];
    let (status, body) = crate::fetch::Http::new()?.exchange(Method::PUT, &url, &headers, Some(Bytes::from(bytes))).await?;
    let answer: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        bail!("{}", answer["error"]["message"].as_str().unwrap_or("the upload was refused"));
    }
    Ok(answer)
}

/// `rm`'s op: a pathname is the store's file at it.
async fn rm_op(via: &Via<'_>, store: &str, files: &[String]) -> Result<FilesOp> {
    let id = resolve(via, store).await?;
    let base = send(via, FilesOp::Get { id: id.clone() }).await?["url"].as_str().unwrap_or("").to_owned();
    let urls = files.iter().map(|f| if f.starts_with("https://") { f.clone() } else { format!("{base}/{}", f.trim_start_matches('/').split('/').map(query).collect::<Vec<_>>().join("/")) }).collect();
    Ok(FilesOp::DeleteFiles { id, urls })
}

/// A store's id, from its id or its name.
async fn resolve(via: &Via<'_>, store: &str) -> Result<String> {
    let list = send(via, FilesOp::List).await?;
    let stores = list["stores"].as_array().cloned().unwrap_or_default();
    let found = stores.iter().find(|s| s["id"].as_str() == Some(store)).or_else(|| stores.iter().find(|s| s["name"].as_str() == Some(store))).and_then(|s| s["id"].as_str());
    found.map(str::to_owned).with_context(|| format!("no Files store named {store}: forkrail files stores"))
}

/// A value for a URL's query or path, percent-encoded.
fn query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b if b < 1024 * 1024 * 1024 => format!("{:.1} MB", b as f64 / 1024.0 / 1024.0),
        b => format!("{:.2} GB", b as f64 / 1024.0 / 1024.0 / 1024.0),
    }
}

async fn send(via: &Via<'_>, op: FilesOp) -> Result<Value> {
    match via {
        Via::Aws(ctx) => {
            let actor = crate::git::deployer(&std::env::current_dir()?);
            f::run(ctx, None, op, actor.as_deref()).await
        }
        Via::Api(client) => {
            let changes = op.changes();
            let body = serde_json::to_value(&op)?;
            if changes { client.post("files/op", body).await } else { client.ask("files/op", body).await }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ops_go_to_the_api_as_it_reads_them() {
        assert_eq!(serde_json::to_value(FilesOp::Create { name: "a".into(), access: forkrail_common::files::Access::Private }).unwrap(), json!({"op": "create", "name": "a", "access": "private"}));
        assert_eq!(serde_json::to_value(FilesOp::Browse { id: "s1".into(), prefix: None, cursor: None, limit: Some(10), flat: false }).unwrap(), json!({"op": "browse", "id": "s1", "limit": 10, "flat": false}));
        assert_eq!(query("a b/c.png"), "a%20b%2Fc.png");
        assert_eq!(size(1536), "1.5 KB");
    }
}
