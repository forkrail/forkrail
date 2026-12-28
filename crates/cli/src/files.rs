//! Files stores (`forkrail_common::files` has the design): made, connected to projects, looked
//! into and deleted from the dashboard, the CLI and the API, all through here, as Vercel Blob's
//! stores are through its dashboard.
//!
//! - `state/files/<id>.json` in the home bucket: the store ([`Store`]): its name, access, its
//!   tokens (their ids and labels: a token is made from its id with the key, and shown once, when
//!   it's made) and the projects it's connected to.
//! - The routing table's `files`: what the routers let in (its tokens, its access) and count its
//!   spend toward, and `storage_host`, where they serve every store, named with the first store
//!   ([`storage_host`]).
//! - Its files are in the install's bucket (`files/<id>/`), looked into, counted and deleted
//!   through the routers' Blob API with control's own token ([`CONTROL_TOKEN`]), which works on a
//!   paused store too.
//!
//! Connecting a project makes a token for it and sets `<PREFIX>_READ_WRITE_TOKEN` (Vercel's
//! `BLOB_READ_WRITE_TOKEN` by default) for Production, Preview and Development, and where the
//! project has none yet, `VERCEL_BLOB_API_URL` and `NEXT_PUBLIC_VERCEL_BLOB_API_URL`: where
//! `@vercel/blob` finds the API (its own override, read on the server and, for client uploads, in
//! the browser). Beside the token, `<PREFIX>_WEBHOOK_PUBLIC_KEY` (`BLOB_WEBHOOK_PUBLIC_KEY`) is the
//! store's own key for presigned uploads' callbacks. Like any env var they're in a deployment from
//! its next build.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use forkrail_common::boxes::{HOST_ADDRESS, ROUTER_PORT};
use forkrail_common::files::{self as wire, Access, CONTROL_TOKEN, StoreRef, TOKEN_KEY_PARAM};
use forkrail_common::ports::storage_at;
use forkrail_common::routes::Routes;
use hyper::Method;
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::deploy::{Ctx, check_project};
use crate::fetch::Http;
use crate::state::{EnvTarget, Project, ROUTES_KEY, now_ms, now_rfc3339, project_key};

/// Tokens a store may have.
const MAX_TOKENS: usize = 100;
/// How long a dashboard upload's token works.
const UPLOAD_FOR_MS: u64 = 15 * 60 * 1000;
/// Calls to empty a store being deleted, a thousand files each: a million files in one delete;
/// more and the delete is asked again.
const EMPTY_CALLS: usize = 1_000;
/// Calls to delete expired files from one store in one daily run, a thousand each.
const EXPIRE_CALLS: usize = 100;
const KEY_KEPT: Duration = Duration::from_secs(300);
const ALL_TARGETS: [EnvTarget; 3] = [EnvTarget::Production, EnvTarget::Preview, EnvTarget::Development];

fn store_key(id: &str) -> String {
    format!("state/files/{id}.json")
}

/// A store, as the home bucket keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    pub id: String,
    pub name: String,
    /// The team whose store it is, on an install several teams share; none on one team's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<u64>,
    #[serde(default)]
    pub access: Access,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub tokens: Vec<Token>,
    #[serde(default)]
    pub projects: Vec<Connection>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    /// 8 lowercase letters and digits (`wire::valid_token_id`).
    pub id: String,
    pub label: String,
    /// The token's last four characters, to tell it apart.
    pub ends: String,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub project: String,
    /// The env vars' prefix: the token is `<prefix>_READ_WRITE_TOKEN`.
    pub prefix: String,
    /// The token made for it.
    pub token: String,
    /// Whether this connection set the project's API URL env vars.
    #[serde(default)]
    pub api_url: bool,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

impl Connection {
    pub fn env(&self) -> String {
        token_env(&self.prefix)
    }
}

/// The env var a connection's token is in.
pub fn token_env(prefix: &str) -> String {
    format!("{prefix}_READ_WRITE_TOKEN")
}

impl Store {
    /// Its routing table entry, keeping whether a person paused it.
    fn table_ref(&self, paused: bool) -> StoreRef {
        StoreRef { team: self.team, access: self.access, tokens: self.tokens.iter().map(|t| t.id.clone()).collect(), paused }
    }

    /// For lists and the store's page: no token, never.
    fn summary(&self, host: Option<&str>, paused: bool) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "access": self.access.name(),
            "createdAt": self.created,
            "createdBy": self.created_by,
            "url": host.map(|h| wire::store_url(h, &self.id)),
            "apiUrl": host.map(wire::api_url),
            "paused": paused,
            "projects": self.projects.iter().map(|c| json!({"project": c.project, "env": c.env(), "at": c.at, "by": c.by})).collect::<Vec<_>>(),
            "tokens": self.tokens.iter().map(|t| json!({"id": t.id, "label": t.label, "ends": t.ends, "createdAt": t.created, "createdBy": t.created_by})).collect::<Vec<_>>(),
        })
    }
}

/// What's asked, from the dashboard, the CLI or the API.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FilesOp {
    /// The install's stores.
    List,
    Create {
        name: String,
        #[serde(default)]
        access: Access,
    },
    /// A store, with what it holds (bytes and files).
    Get { id: String },
    Rename { id: String, name: String },
    /// A store, its files, its tokens and its projects' env vars.
    Delete { id: String },
    /// A read-write token: shown this once.
    TokenCreate {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    TokenDelete { id: String, token: String },
    /// The store, for a project: a token for it in `<prefix>_READ_WRITE_TOKEN`, and where the API is.
    Connect {
        id: String,
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
    },
    Disconnect { id: String, project: String },
    /// The files in a folder (`prefix`, ending in `/`, or none for the top), and its folders.
    Browse {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        /// Every file under `prefix`, without folders (the CLI's `ls -r`).
        #[serde(default)]
        flat: bool,
    },
    /// Files, by their URLs.
    DeleteFiles { id: String, urls: Vec<String> },
    /// A token for one upload from the dashboard, straight to the store: as `@vercel/blob`'s
    /// client uploads, it works for one pathname and a few minutes.
    UploadToken {
        id: String,
        pathname: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        #[serde(default)]
        overwrite: bool,
    },
}

impl FilesOp {
    pub fn name(&self) -> &'static str {
        match self {
            FilesOp::List => "list",
            FilesOp::Create { .. } => "create",
            FilesOp::Get { .. } => "get",
            FilesOp::Rename { .. } => "rename",
            FilesOp::Delete { .. } => "delete",
            FilesOp::TokenCreate { .. } => "token_create",
            FilesOp::TokenDelete { .. } => "token_delete",
            FilesOp::Connect { .. } => "connect",
            FilesOp::Disconnect { .. } => "disconnect",
            FilesOp::Browse { .. } => "browse",
            FilesOp::DeleteFiles { .. } => "delete_files",
            FilesOp::UploadToken { .. } => "upload_token",
        }
    }

    /// Whether it changes anything: everything does but what only looks.
    pub fn changes(&self) -> bool {
        !matches!(self, FilesOp::List | FilesOp::Get { .. } | FilesOp::Browse { .. })
    }

    /// The store it's about, if one.
    pub fn store(&self) -> Option<&str> {
        match self {
            FilesOp::List | FilesOp::Create { .. } => None,
            FilesOp::Get { id }
            | FilesOp::Rename { id, .. }
            | FilesOp::Delete { id }
            | FilesOp::TokenCreate { id, .. }
            | FilesOp::TokenDelete { id, .. }
            | FilesOp::Connect { id, .. }
            | FilesOp::Disconnect { id, .. }
            | FilesOp::Browse { id, .. }
            | FilesOp::DeleteFiles { id, .. }
            | FilesOp::UploadToken { id, .. } => Some(id),
        }
    }

    /// The project it's about, if one.
    pub fn project(&self) -> Option<&str> {
        match self {
            FilesOp::Connect { project, .. } | FilesOp::Disconnect { project, .. } => Some(project),
            _ => None,
        }
    }
}

/// The install's storage host: its name in the routing table, and where people and apps reach it
/// (its port on the server's address, on a server of one's own without a domain).
pub struct StorageHost {
    pub name: String,
    pub at: String,
}

/// The install's storage host, where the routers serve Files and Edge Config's reads from outside:
/// the routing table's, or for the first store `storage.<base domain>`, which the base domain's
/// wildcard record and certificate already cover. Refused while a project or a custom domain holds
/// that name, since the routers would answer it as storage and the project's visitors would lose it.
pub async fn storage_host(ctx: &Ctx) -> Result<StorageHost> {
    let routes = table(ctx).await?;
    if let Some(name) = routes.storage_host.clone().filter(|h| !h.is_empty()) {
        return Ok(StorageHost { at: storage_at(&routes, &name), name });
    }
    let base = ctx.store.settings().await?.base_domain;
    if base.is_empty() {
        bail!("this install has no domain yet: Files and Edge Config are served under it");
    }
    let host = wire::storage_host(&base);
    if ctx.store.exists(&project_key(wire::STORAGE_LABEL)).await? {
        bail!("the project {} has {host}, where Files and Edge Config are served: they can't be used while it has it", wire::STORAGE_LABEL);
    }
    if routes.domains.contains_key(&host) {
        bail!("{host} is a custom domain of a project, and it's where Files and Edge Config are served: remove it first");
    }
    Ok(StorageHost { at: storage_at(&routes, &host), name: host })
}

/// [`storage_host`], named in the routing table now if it isn't yet (Edge Config's tokens and
/// connections: their connection strings are at it); where it's reached.
pub async fn claimed_storage_host(ctx: &Ctx) -> Result<String> {
    let host = storage_host(ctx).await?;
    if host_of(&table(ctx).await?).is_none() {
        crate::edge::update_routes(ctx, |routes| {
            let mut routes = routes.unwrap_or_default();
            claim_host(&mut routes, Some(&host.name));
            Ok(routes)
        })
        .await?;
    }
    Ok(host.at)
}

/// Where the storage host the routing table has is reached: none until the first store names it.
fn host_of(routes: &Routes) -> Option<String> {
    routes.storage_host.as_deref().filter(|h| !h.is_empty()).map(|name| storage_at(routes, name))
}

/// The key tokens are made with, kept five minutes between invocations.
async fn token_key(ctx: &Ctx) -> Result<Vec<u8>> {
    static KEPT: Mutex<Option<(Instant, Vec<u8>)>> = Mutex::new(None);
    if let Some((at, key)) = KEPT.lock().expect("not poisoned").as_ref()
        && at.elapsed() < KEY_KEPT
    {
        return Ok(key.clone());
    }
    let answer = aws_sdk_ssm::Client::new(&ctx.config)
        .get_parameter()
        .name(TOKEN_KEY_PARAM)
        .with_decryption(true)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("reading {TOKEN_KEY_PARAM} from SSM: {}", aws_sdk_ssm::error::DisplayErrorContext(&e)))
        .context("Files needs the install's token key: `forkrail upgrade` makes it on an install from before Files")?;
    let hex = answer.parameter().and_then(|p| p.value()).unwrap_or_default();
    let key = wire::key_from_hex(hex).with_context(|| format!("{TOKEN_KEY_PARAM} isn't a key (64 hex digits)"))?;
    *KEPT.lock().expect("not poisoned") = Some((Instant::now(), key.clone()));
    Ok(key)
}

async fn read_store(ctx: &Ctx, id: &str, team: Option<u64>) -> Result<Store> {
    if !wire::valid_id(id) {
        bail!("{id:?} isn't a Files store's id");
    }
    let store: Store = ctx.store.get_value(&store_key(id)).await?.with_context(|| format!("there's no Files store {id}"))?;
    // On an install several teams share, another team's store reads as none.
    if team.is_some() && store.team != team {
        bail!("there's no Files store {id}");
    }
    Ok(store)
}

async fn table(ctx: &Ctx) -> Result<Routes> {
    Ok(ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default())
}

/// `team`'s stores (every one, without a team), by name.
async fn stores_of(ctx: &Ctx, routes: &Routes, team: Option<u64>) -> Result<Vec<Store>> {
    let mut stores = Vec::new();
    for (id, entry) in &routes.files {
        if team.is_some() && entry.team != team {
            continue;
        }
        if let Some(store) = ctx.store.get_value::<Store>(&store_key(id)).await?
            && (team.is_none() || store.team == team)
        {
            stores.push(store);
        }
    }
    stores.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(stores)
}

/// Name the store as it now is in the routing table (a person's pause kept), with the storage
/// host if the table has none yet.
async fn publish(ctx: &Ctx, store: &Store, host: Option<&str>) -> Result<bool> {
    let mut paused = false;
    crate::edge::update_routes(ctx, |routes| {
        let mut routes = routes.unwrap_or_default();
        paused = routes.files.get(&store.id).is_some_and(|f| f.paused);
        routes.files.insert(store.id.clone(), store.table_ref(paused));
        claim_host(&mut routes, host);
        Ok(routes)
    })
    .await?;
    Ok(paused)
}

/// The storage host named in the routing table, unless it names one already: the first store,
/// Files or Edge Config, does it, and it stays.
pub fn claim_host(routes: &mut Routes, host: Option<&str>) {
    if let Some(host) = host
        && routes.storage_host.as_deref().is_none_or(str::is_empty)
    {
        routes.storage_host = Some(host.to_owned());
    }
}

/// The routers' Blob API, for a store, with control's own token.
struct Api {
    http: Http,
    base: String,
    /// The storage host, where `base` doesn't say it: a server's router is asked directly.
    host: Option<String>,
    auth: String,
}

impl Api {
    async fn new(ctx: &Ctx, id: &str) -> Result<Self> {
        let routes = table(ctx).await?;
        let at = host_of(&routes).context("Files has no address yet: make a store first")?;
        let key = token_key(ctx).await?;
        let (base, host) = match crate::place::on_server() {
            true => (format!("http://{HOST_ADDRESS}:{ROUTER_PORT}{}", wire::API_PATH), routes.storage_host),
            false => (wire::api_url(&at), None),
        };
        Ok(Api { http: Http::new()?, base, host, auth: format!("Bearer {}", wire::rw_token(&key, id, CONTROL_TOKEN)) })
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{}{path}", self.base);
        let mut headers = vec![("authorization", self.auth.as_str()), ("x-api-version", wire::API_VERSION), ("content-type", "application/json")];
        headers.extend(self.host.as_deref().map(|host| ("host", host)));
        let (status, text) = self.http.exchange(method, &url, &headers, body.map(|b| Bytes::from(b.to_string()))).await.context("the install's routers didn't answer")?;
        let answer: Value = serde_json::from_slice(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = answer["error"]["message"].as_str().map(str::to_owned).unwrap_or_else(|| format!("status {status}"));
            bail!("Files: {message}");
        }
        Ok(answer)
    }
}

fn check_name(name: &str) -> Result<()> {
    if !wire::valid_name(name) {
        bail!("{name:?}: a name is 1 to 64 lowercase letters, digits, _ and -");
    }
    Ok(())
}

/// A new token's id.
fn new_token_id() -> String {
    forkrail_common::random_hex(4)
}

fn token_record(id: &str, token: &str, label: &str, actor: Option<&str>) -> Token {
    Token { id: id.to_owned(), label: label.chars().take(100).collect(), ends: token[token.len() - 4..].to_owned(), created: now_rfc3339(), created_by: actor.map(str::to_owned) }
}

/// Do `op`, as `team`'s (every store's, without one), for `actor`.
pub async fn run(ctx: &Ctx, team: Option<u64>, op: FilesOp, actor: Option<&str>) -> Result<Value> {
    match op {
        FilesOp::List => {
            let routes = table(ctx).await?;
            let host = host_of(&routes);
            let stores = stores_of(ctx, &routes, team).await?;
            // Whether a store can be made: the storage host free (or named already).
            let ready = host.is_some() || storage_host(ctx).await.is_ok();
            Ok(json!({
                "ready": ready,
                "stores": stores.iter().map(|s| s.summary(host.as_deref(), routes.files.get(&s.id).is_some_and(|f| f.paused))).collect::<Vec<_>>(),
            }))
        }
        FilesOp::Create { name, access } => {
            check_name(&name)?;
            let host = storage_host(ctx).await?;
            // The routers make the key's tokens: without the key nothing a store would hand out works.
            token_key(ctx).await?;
            let routes = table(ctx).await?;
            if routes.files.len() >= wire::MAX_STORES {
                bail!("this install has {} Files stores, the most it may: delete one first", wire::MAX_STORES);
            }
            if stores_of(ctx, &routes, team).await?.iter().any(|s| s.name == name) {
                bail!("there's a Files store named {name} already");
            }
            // A letter, then 16 hex digits: never a word, never `_api`.
            let id = format!("s{}", forkrail_common::random_hex(8));
            let store = Store { id: id.clone(), name, team, access, created: now_rfc3339(), created_by: actor.map(str::to_owned), ..Store::default() };
            if !ctx.store.create(&store_key(&id), &store).await? {
                bail!("{id} is taken: try again");
            }
            publish(ctx, &store, Some(&host.name)).await?;
            Ok(store.summary(Some(&host.at), false))
        }
        FilesOp::Get { id } => {
            let store = read_store(ctx, &id, team).await?;
            let routes = table(ctx).await?;
            let paused = routes.files.get(&id).is_some_and(|f| f.paused);
            let mut out = store.summary(host_of(&routes).as_deref(), paused);
            // What it holds, counted by the routers; none when they don't answer.
            out["stats"] = match Api::new(ctx, &id).await {
                Ok(api) => api.call(Method::GET, "/_stats", None).await.unwrap_or(Value::Null),
                Err(_) => Value::Null,
            };
            Ok(out)
        }
        FilesOp::Rename { id, name } => {
            check_name(&name)?;
            read_store(ctx, &id, team).await?;
            let routes = table(ctx).await?;
            if stores_of(ctx, &routes, team).await?.iter().any(|s| s.name == name && s.id != id) {
                bail!("there's a Files store named {name} already");
            }
            let saved = ctx
                .store
                .update::<Store, _>(&store_key(&id), |current| {
                    let mut s = current.with_context(|| format!("there's no Files store {id}"))?;
                    s.name = name.clone();
                    Ok(s)
                })
                .await?;
            Ok(saved.summary(host_of(&routes).as_deref(), routes.files.get(&id).is_some_and(|f| f.paused)))
        }
        FilesOp::Delete { id } => {
            let store = read_store(ctx, &id, team).await?;
            // Its files first, while its entry still lets control's token in.
            let api = Api::new(ctx, &id).await?;
            let mut deleted = 0u64;
            let mut emptied = false;
            for _ in 0..EMPTY_CALLS {
                let answer = api.call(Method::POST, "/_empty", Some(json!({}))).await?;
                deleted += answer["deleted"].as_u64().unwrap_or(0);
                if answer["more"].as_bool() != Some(true) {
                    emptied = true;
                    break;
                }
            }
            if !emptied {
                bail!("{deleted} files deleted from {id} so far: there are more, delete it again");
            }
            for c in &store.projects {
                remove_env(ctx, &c.project, &c.env()).await?;
                remove_env(ctx, &c.project, &wire::webhook_env(&c.prefix)).await?;
                if c.api_url {
                    for env in wire::API_URL_ENV {
                        remove_env(ctx, &c.project, env).await?;
                    }
                }
            }
            crate::edge::update_routes(ctx, |routes| {
                let mut routes = routes.unwrap_or_default();
                routes.files.remove(&id);
                Ok(routes)
            })
            .await?;
            ctx.store.delete(&store_key(&id)).await?;
            Ok(json!({"id": id, "deleted": true, "files": deleted, "disconnected": store.projects.iter().map(|c| &c.project).collect::<Vec<_>>()}))
        }
        FilesOp::TokenCreate { id, label } => {
            let host = storage_host(ctx).await?;
            let key = token_key(ctx).await?;
            let token_id = new_token_id();
            let token = wire::rw_token(&key, &id, &token_id);
            let made = token_record(&token_id, &token, label.as_deref().unwrap_or("Read-write token"), actor);
            let saved = add_token(ctx, &id, team, made.clone()).await?;
            publish(ctx, &saved, Some(&host.name)).await?;
            Ok(json!({"id": made.id, "token": token, "label": made.label, "apiUrl": wire::api_url(&host.at)}))
        }
        FilesOp::TokenDelete { id, token } => {
            let store = read_store(ctx, &id, team).await?;
            if let Some(c) = store.projects.iter().find(|c| c.token == token) {
                bail!("{} uses this token: disconnect it instead", c.project);
            }
            let saved = ctx
                .store
                .update::<Store, _>(&store_key(&id), |current| {
                    let mut s = current.with_context(|| format!("there's no Files store {id}"))?;
                    let before = s.tokens.len();
                    s.tokens.retain(|t| t.id != token);
                    if s.tokens.len() == before {
                        bail!("{id} has no token {token}");
                    }
                    Ok(s)
                })
                .await?;
            publish(ctx, &saved, None).await?;
            Ok(json!({"id": id, "deleted": token}))
        }
        FilesOp::Connect { id, project, prefix } => connect(ctx, team, &id, &project, prefix.as_deref().unwrap_or(wire::DEFAULT_ENV_PREFIX), actor).await,
        FilesOp::Disconnect { id, project } => disconnect(ctx, team, &id, &project).await,
        FilesOp::Browse { id, prefix, cursor, limit, flat } => {
            read_store(ctx, &id, team).await?;
            let mut query = vec![("limit", limit.unwrap_or(100).clamp(1, 1000).to_string())];
            if let Some(prefix) = prefix.filter(|p| !p.is_empty()) {
                query.push(("prefix", prefix));
            }
            if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
                query.push(("cursor", cursor));
            }
            if !flat {
                query.push(("mode", "folded".to_owned()));
            }
            let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
            Api::new(ctx, &id).await?.call(Method::GET, &format!("/?{}", query.join("&")), None).await
        }
        FilesOp::DeleteFiles { id, urls } => {
            read_store(ctx, &id, team).await?;
            if urls.is_empty() || urls.len() > 1000 {
                bail!("delete 1 to 1,000 files at a time");
            }
            let count = urls.len();
            Api::new(ctx, &id).await?.call(Method::POST, "/delete", Some(json!({"urls": urls}))).await?;
            Ok(json!({"id": id, "deleted": count}))
        }
        FilesOp::UploadToken { id, pathname, content_type, overwrite } => {
            let store = read_store(ctx, &id, team).await?;
            let pathname = pathname.trim_start_matches('/').to_owned();
            if pathname.is_empty() || pathname.len() > 950 || pathname.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
                bail!("{pathname:?} can't be a file's pathname");
            }
            let host = host_of(&table(ctx).await?).context("Files has no address yet: make a store first")?;
            let key = token_key(ctx).await?;
            let rw = wire::rw_token(&key, &id, CONTROL_TOKEN);
            let mut payload = json!({"pathname": pathname, "validUntil": now_ms() + UPLOAD_FOR_MS, "addRandomSuffix": false, "allowOverwrite": overwrite});
            if let Some(t) = content_type.filter(|t| !t.is_empty()) {
                payload["allowedContentTypes"] = json!([t]);
            }
            Ok(json!({"token": wire::client_token(&rw, &id, &payload), "apiUrl": wire::api_url(&host), "pathname": pathname, "access": store.access.name()}))
        }
    }
}

/// A query value, percent-encoded.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn add_token(ctx: &Ctx, id: &str, team: Option<u64>, token: Token) -> Result<Store> {
    read_store(ctx, id, team).await?;
    ctx.store
        .update::<Store, _>(&store_key(id), |current| {
            let mut s = current.with_context(|| format!("there's no Files store {id}"))?;
            if s.tokens.len() >= MAX_TOKENS {
                bail!("{id} has {MAX_TOKENS} tokens, the most it may: delete one first");
            }
            s.tokens.push(token.clone());
            Ok(s)
        })
        .await
}

async fn connect(ctx: &Ctx, team: Option<u64>, id: &str, project: &str, prefix: &str, actor: Option<&str>) -> Result<Value> {
    check_project(project)?;
    if !wire::valid_env_prefix(prefix) {
        bail!("{prefix:?}: a prefix is uppercase letters, digits and _, starting with a letter (BLOB, AVATARS)");
    }
    let env = token_env(prefix);
    crate::deploy::check_user_env_key(&env)?;
    let store = read_store(ctx, id, team).await?;
    if store.projects.iter().any(|c| c.project == project) {
        bail!("{project} is connected to {} already", store.name);
    }
    if store.tokens.len() >= MAX_TOKENS {
        bail!("{} has {MAX_TOKENS} tokens, the most it may: delete one first", store.name);
    }
    let host = storage_host(ctx).await?;
    let key = token_key(ctx).await?;
    let record: Project = ctx.store.get_value(&project_key(project)).await?.with_context(|| format!("no project {project}"))?;
    let has = |name: &str| ALL_TARGETS.iter().any(|&t| record.env_names.get(t).contains(name));
    let webhook_env = wire::webhook_env(prefix);
    if let Some(taken) = [&env, &webhook_env].into_iter().find(|e| has(e)) {
        bail!("{project} has an env var {taken} already: connect with another prefix, or remove it first");
    }
    let token_id = new_token_id();
    let token = wire::rw_token(&key, id, &token_id);
    let made = token_record(&token_id, &token, &format!("Project {project}"), actor);
    let mut values = BTreeMap::from([(env.clone(), token), (webhook_env, wire::webhook_public_key(&key, id))]);
    // Where @vercel/blob finds the API, unless the project says already (another store of its, or
    // its own setting).
    let api_url = !wire::API_URL_ENV.iter().any(|e| has(e));
    if api_url {
        for e in wire::API_URL_ENV {
            values.insert(e.to_owned(), wire::api_url(&host.at));
        }
    }
    crate::env::set(ctx, project, &values, &ALL_TARGETS, None, false).await?;
    let connection = Connection { project: project.to_owned(), prefix: prefix.to_owned(), token: token_id, api_url, at: now_rfc3339(), by: actor.map(str::to_owned) };
    let saved = ctx
        .store
        .update::<Store, _>(&store_key(id), |current| {
            let mut s = current.with_context(|| format!("there's no Files store {id}"))?;
            s.tokens.push(made.clone());
            s.projects.retain(|c| c.project != connection.project);
            s.projects.push(connection.clone());
            Ok(s)
        })
        .await?;
    publish(ctx, &saved, Some(&host.name)).await?;
    Ok(json!({"id": id, "project": project, "env": env, "apiUrlSet": api_url, "connected": true, "redeploy": true}))
}

async fn disconnect(ctx: &Ctx, team: Option<u64>, id: &str, project: &str) -> Result<Value> {
    let store = read_store(ctx, id, team).await?;
    let Some(connection) = store.projects.iter().find(|c| c.project == project).cloned() else { bail!("{project} isn't connected to {}", store.name) };
    remove_env(ctx, project, &connection.env()).await?;
    remove_env(ctx, project, &wire::webhook_env(&connection.prefix)).await?;
    let saved = ctx
        .store
        .update::<Store, _>(&store_key(id), |current| {
            let mut s = current.with_context(|| format!("there's no Files store {id}"))?;
            s.projects.retain(|c| c.project != project);
            s.tokens.retain(|t| t.id != connection.token);
            Ok(s)
        })
        .await?;
    publish(ctx, &saved, None).await?;
    // The API URL it set: another of the project's stores' now (the same address: one host serves
    // every store), or none.
    if connection.api_url {
        let routes = table(ctx).await?;
        let next = stores_of(ctx, &routes, store.team).await?.into_iter().find(|s| s.id != id && s.projects.iter().any(|c| c.project == project));
        match next {
            Some(other) => {
                ctx.store
                    .update::<Store, _>(&store_key(&other.id), |current| {
                        let mut s = current.with_context(|| format!("there's no Files store {}", other.id))?;
                        for c in s.projects.iter_mut().filter(|c| c.project == project) {
                            c.api_url = true;
                        }
                        Ok(s)
                    })
                    .await?;
            }
            None => {
                for e in wire::API_URL_ENV {
                    remove_env(ctx, project, e).await?;
                }
            }
        }
    }
    Ok(json!({"id": id, "project": project, "env": connection.env(), "connected": false}))
}

/// A project being deleted (connections.rs): each of `team`'s stores (every store, without one)
/// connected to it lets go of it as a disconnect does, the token made for it stopping at once.
/// Its env vars go with the project's own. Returns the stores' ids.
pub async fn forget_project(ctx: &Ctx, project: &str, team: Option<u64>) -> Result<Vec<String>> {
    let routes = table(ctx).await?;
    let mut forgot = Vec::new();
    for (id, entry) in &routes.files {
        if team.is_some() && entry.team != team {
            continue;
        }
        let Some(store) = ctx.store.get_value::<Store>(&store_key(id)).await? else { continue };
        if !store.projects.iter().any(|c| c.project == project) {
            continue;
        }
        let saved = ctx
            .store
            .update::<Store, _>(&store_key(id), |current| {
                let mut s = current.with_context(|| format!("there's no Files store {id}"))?;
                forget(&mut s, project);
                Ok(s)
            })
            .await?;
        publish(ctx, &saved, None).await?;
        forgot.push(id.clone());
    }
    Ok(forgot)
}

/// The projects a store is connected to (control: deleting it changes each one's env vars).
pub async fn projects_of(ctx: &Ctx, id: &str) -> Result<Vec<String>> {
    Ok(read_store(ctx, id, None).await?.projects.into_iter().map(|c| c.project).collect())
}

/// Every project a store is connected to (connections.rs, the daily mend).
pub async fn connected(ctx: &Ctx) -> Result<BTreeSet<String>> {
    let routes = table(ctx).await?;
    let mut named = BTreeSet::new();
    for id in routes.files.keys() {
        if let Some(store) = ctx.store.get_value::<Store>(&store_key(id)).await? {
            named.extend(store.projects.into_iter().map(|c| c.project));
        }
    }
    Ok(named)
}

/// `project`'s connection taken off `store`, with the token made for it.
fn forget(store: &mut Store, project: &str) {
    let tokens: Vec<String> = store.projects.iter().filter(|c| c.project == project).map(|c| c.token.clone()).collect();
    store.projects.retain(|c| c.project != project);
    store.tokens.retain(|t| !tokens.contains(&t.id));
}

/// Files whose time is up (`ttlDays`, `setTtl`), deleted from every store: the daily run's
/// (control, with the retention sweep). They read as gone from the moment they expire; this
/// frees what they take. Each store at most [`EXPIRE_CALLS`] thousand a day; the rest the next.
/// Returns the files deleted, by store, and the stores the routers didn't answer for.
pub async fn sweep_expired(ctx: &Ctx) -> Result<(BTreeMap<String, u64>, Vec<String>)> {
    let routes = table(ctx).await?;
    let mut deleted = BTreeMap::new();
    let mut failed = Vec::new();
    if host_of(&routes).is_none() {
        return Ok((deleted, failed));
    }
    for id in routes.files.keys() {
        let api = match Api::new(ctx, id).await {
            Ok(api) => api,
            Err(e) => {
                crate::deploy::warn(&format!("Files store {id}'s expired files: {e:#}"));
                failed.push(id.clone());
                continue;
            }
        };
        let mut count = 0u64;
        for _ in 0..EXPIRE_CALLS {
            match api.call(Method::POST, "/_expire", Some(json!({}))).await {
                Ok(answer) => {
                    count += answer["deleted"].as_u64().unwrap_or(0);
                    if answer["more"].as_bool() != Some(true) {
                        break;
                    }
                }
                Err(e) => {
                    crate::deploy::warn(&format!("Files store {id}'s expired files: {e:#}"));
                    failed.push(id.clone());
                    break;
                }
            }
        }
        if count > 0 {
            deleted.insert(id.clone(), count);
        }
    }
    Ok((deleted, failed))
}

/// Take an env var off every target; one already gone is fine.
async fn remove_env(ctx: &Ctx, project: &str, env: &str) -> Result<()> {
    match crate::env::remove(ctx, project, env, &ALL_TARGETS, None).await {
        Ok(_) => Ok(()),
        Err(e) if format!("{e:#}").contains("no project") => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_read_as_the_api_sends_them() {
        let op: FilesOp = serde_json::from_value(json!({"op": "create", "name": "avatars", "access": "private"})).unwrap();
        assert!(matches!(&op, FilesOp::Create { access: Access::Private, .. }));
        assert_eq!((op.name(), op.store(), op.changes()), ("create", None, true));
        let op: FilesOp = serde_json::from_value(json!({"op": "create", "name": "avatars"})).unwrap();
        assert!(matches!(&op, FilesOp::Create { access: Access::Public, .. }), "public unless asked");
        let op: FilesOp = serde_json::from_value(json!({"op": "connect", "id": "s0123456789abcdef", "project": "shop"})).unwrap();
        assert_eq!((op.project(), op.store()), (Some("shop"), Some("s0123456789abcdef")));
        let op: FilesOp = serde_json::from_value(json!({"op": "browse", "id": "s0123456789abcdef", "prefix": "a/"})).unwrap();
        assert!(!op.changes());
        assert!(serde_json::from_value::<FilesOp>(json!({"op": "create", "name": "x", "access": "secret"})).is_err());
    }

    #[test]
    fn a_store_is_listed_without_its_tokens() {
        let store = Store {
            id: "s0123456789abcdef".into(),
            name: "avatars".into(),
            access: Access::Public,
            tokens: vec![Token { id: "ab12cd34".into(), label: "Project shop".into(), ends: "9f0e".into(), ..Token::default() }],
            projects: vec![Connection { project: "shop".into(), prefix: "BLOB".into(), token: "ab12cd34".into(), api_url: true, ..Connection::default() }],
            ..Store::default()
        };
        let out = store.summary(Some("storage.example.com"), false);
        assert_eq!(out["url"], "https://storage.example.com/s0123456789abcdef");
        assert_eq!(out["apiUrl"], "https://storage.example.com/_api");
        assert_eq!(out["projects"][0]["env"], "BLOB_READ_WRITE_TOKEN");
        assert_eq!(out["tokens"][0]["ends"], "9f0e");
        assert!(!out.to_string().contains("vercel_blob_rw_"), "no token, never");
        let entry = store.table_ref(true);
        assert_eq!((entry.team, entry.tokens.as_slice(), entry.paused), (None, ["ab12cd34".to_owned()].as_slice(), true));
        assert_eq!(store.summary(None, false)["url"], Value::Null);
    }

    #[test]
    fn a_deleted_project_is_forgotten_with_its_token_alone() {
        let connection = |project: &str, token: &str| Connection { project: project.into(), prefix: "BLOB".into(), token: token.into(), api_url: true, ..Connection::default() };
        let token = |id: &str| Token { id: id.into(), label: format!("token {id}"), ..Token::default() };
        let mut store = Store {
            id: "s0123456789abcdef".into(),
            tokens: vec![token("aaaa1111"), token("bbbb2222"), token("cccc3333")],
            projects: vec![connection("shop", "aaaa1111"), connection("blog", "bbbb2222")],
            ..Store::default()
        };
        forget(&mut store, "shop");
        assert_eq!(store.projects, vec![connection("blog", "bbbb2222")]);
        // The other project's token and one made by hand keep working.
        assert_eq!(store.tokens.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["bbbb2222", "cccc3333"]);
        assert_eq!(store.table_ref(false).tokens, ["bbbb2222", "cccc3333"]);
        // A project it isn't connected to changes nothing.
        let before = store.clone();
        forget(&mut store, "docs");
        assert_eq!(store, before);
    }

    #[test]
    fn the_first_store_names_the_storage_host_and_it_stays() {
        let mut routes = Routes::default();
        claim_host(&mut routes, None);
        assert_eq!(routes.storage_host, None);
        claim_host(&mut routes, Some("storage.example.com"));
        assert_eq!(routes.storage_host.as_deref(), Some("storage.example.com"));
        claim_host(&mut routes, Some("storage.other.com"));
        assert_eq!(routes.storage_host.as_deref(), Some("storage.example.com"), "a later base domain doesn't move stores' URLs");
    }

    #[test]
    fn new_ids_are_store_and_token_ids() {
        let id = format!("s{}", forkrail_common::random_hex(8));
        assert!(wire::valid_id(&id), "{id}");
        assert!(wire::valid_token_id(&new_token_id()));
        assert_eq!(encode("a b/ü"), "a%20b%2F%C3%BC");
    }
}
