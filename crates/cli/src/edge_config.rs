//! Edge Config stores (`forkrail_common::edge_config` has the design): made, changed, connected to
//! projects and read from the dashboard, the CLI and the API, all through here, as Vercel's Edge
//! Config is through its dashboard and REST API.
//!
//! In the home bucket:
//! - `state/edge-config/<id>.json`: the store ([`Store`]): its name, team, the version in force and
//!   the versions before it (the last [`KEEP_VERSIONS`], to look at and restore), its read tokens
//!   (their hashes only: a token is shown once, when it's made) and the projects it's connected to;
//! - `static/edge-config/<id>/<digest>.json`: each version's items, in every region's bucket.
//!
//! A change writes the new version to every region, records it in the store, then names it in the
//! routing table (`edge_configs`), where every router has it within about a second. Connecting a
//! project makes a token for it and sets `EDGE_CONFIG` (or a name given) in its env vars for
//! Production, Preview and Development: the connection string the SDKs read, as Vercel sets it.
//! Like any env var it's in a deployment from its next build. Items change in the routing table
//! alone, at once, with no deploy.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use forkrail_common::edge_config::{self as wire, StoreRef};
use forkrail_common::routes::Routes;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::deploy::{Ctx, check_project};
use crate::state::{EnvTarget, Project, ROUTES_KEY, now_ms, now_rfc3339, project_key};
use crate::statics;

/// Versions a store keeps, newest first, besides the one in force.
pub const KEEP_VERSIONS: usize = 50;
/// The env var a connection sets when it isn't given another name (Vercel's).
pub const DEFAULT_ENV: &str = "EDGE_CONFIG";
/// Read tokens a store may have (Vercel's).
const MAX_TOKENS: usize = 100;
/// A digest's length in hex: the first half of a SHA-256.
const DIGEST_LEN: usize = 32;

fn store_key(id: &str) -> String {
    format!("state/edge-config/{id}.json")
}

/// A store, as the home bucket keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    pub id: String,
    /// Vercel's `slug`.
    pub name: String,
    /// The team whose store it is, on an install several teams share; none on one team's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<u64>,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// The version in force, newest first, and those before it.
    #[serde(default)]
    pub versions: Vec<Version>,
    #[serde(default)]
    pub tokens: Vec<Token>,
    #[serde(default)]
    pub projects: Vec<Connection>,
    /// Each item's description, as Vercel keeps them: shown with the items, never read by an app.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub descriptions: BTreeMap<String, String>,
    /// Changes this calendar month (UTC): what a plan's allowance is counted against.
    #[serde(default)]
    pub writes: Writes,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub digest: String,
    pub bytes: u64,
    pub items: usize,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub id: String,
    pub label: String,
    /// `forkrail_common::edge_config::hash_token` of it.
    pub hash: String,
    /// Its last four characters, to tell it apart.
    pub ends: String,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub project: String,
    /// The env var holding the connection string.
    pub env: String,
    /// The token made for it.
    pub token: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Writes {
    /// `YYYY-MM`.
    #[serde(default)]
    pub month: String,
    #[serde(default)]
    pub count: u64,
}

impl Store {
    pub fn current(&self) -> Option<&Version> {
        self.versions.first()
    }

    fn digest(&self) -> &str {
        self.current().map_or("", |v| v.digest.as_str())
    }

    /// What the routing table holds of it.
    fn table_ref(&self) -> StoreRef {
        StoreRef {
            digest: self.digest().to_owned(),
            bytes: self.current().map_or(0, |v| v.bytes),
            tokens: self.tokens.iter().map(|t| t.hash.clone()).collect(),
            team: self.team,
            updated: now_ms(),
        }
    }

    /// Writes this month, as of `month`.
    pub fn writes_in(&self, month: &str) -> u64 {
        if self.writes.month == month { self.writes.count } else { 0 }
    }

    /// For lists: no items, no token hashes.
    fn summary(&self) -> Value {
        let current = self.current();
        json!({
            "id": self.id,
            "slug": self.name,
            "name": self.name,
            "digest": self.digest(),
            "itemCount": current.map_or(0, |v| v.items),
            "sizeInBytes": current.map_or(0, |v| v.bytes),
            "createdAt": self.created,
            "updatedAt": current.map(|v| v.at.clone()).unwrap_or_else(|| self.created.clone()),
            "projects": self.projects.iter().map(|c| json!({"project": c.project, "env": c.env, "at": c.at, "by": c.by})).collect::<Vec<_>>(),
            "tokens": self.tokens.iter().map(|t| json!({"id": t.id, "label": t.label, "ends": t.ends, "createdAt": t.created, "createdBy": t.created_by})).collect::<Vec<_>>(),
        })
    }
}

/// What's asked, from the dashboard, the CLI or the API.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EdgeConfigOp {
    /// The team's stores.
    List,
    /// A new store, with these items or none.
    Create {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        items: Option<Map<String, Value>>,
    },
    /// A store, with its items.
    Get { id: String },
    /// A store's items alone (`forkrail edge-config pull`).
    Items { id: String },
    /// Vercel's `PATCH /v1/edge-config/<id>/items`: `create`, `update`, `upsert` and `delete`,
    /// all at once or none.
    Patch { id: String, items: Vec<ItemChange> },
    /// The whole set of items, in place of what's there (the dashboard's editor; Vercel's `PUT`).
    Replace {
        id: String,
        items: Map<String, Value>,
        /// The version the change was made on: refused if another came since.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    Rename { id: String, name: String },
    Delete { id: String },
    /// A read token: shown this once, with the store's connection string.
    TokenCreate {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    TokenDelete { id: String, token: String },
    /// The store, for a project's functions: a token for it, the env var set to the connection
    /// string, and the routers naming the store's versions on its requests.
    Connect {
        id: String,
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<String>,
    },
    Disconnect { id: String, project: String },
    /// The versions kept: when, who, how big.
    Versions { id: String },
    /// An older version's items (for a look before restoring it).
    Version { id: String, digest: String },
    /// An older version in force again, as a new change.
    Restore { id: String, digest: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemChange {
    pub operation: Operation,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Create,
    Update,
    Upsert,
    Delete,
}

impl EdgeConfigOp {
    pub fn name(&self) -> &'static str {
        match self {
            EdgeConfigOp::List => "list",
            EdgeConfigOp::Create { .. } => "create",
            EdgeConfigOp::Get { .. } => "get",
            EdgeConfigOp::Items { .. } => "items",
            EdgeConfigOp::Patch { .. } => "patch",
            EdgeConfigOp::Replace { .. } => "replace",
            EdgeConfigOp::Rename { .. } => "rename",
            EdgeConfigOp::Delete { .. } => "delete",
            EdgeConfigOp::TokenCreate { .. } => "token_create",
            EdgeConfigOp::TokenDelete { .. } => "token_delete",
            EdgeConfigOp::Connect { .. } => "connect",
            EdgeConfigOp::Disconnect { .. } => "disconnect",
            EdgeConfigOp::Versions { .. } => "versions",
            EdgeConfigOp::Version { .. } => "version",
            EdgeConfigOp::Restore { .. } => "restore",
        }
    }

    /// Whether it changes anything: everything does but what only looks.
    pub fn changes(&self) -> bool {
        !matches!(self, EdgeConfigOp::List | EdgeConfigOp::Get { .. } | EdgeConfigOp::Items { .. } | EdgeConfigOp::Versions { .. } | EdgeConfigOp::Version { .. })
    }

    /// The store it's about, if one.
    pub fn store(&self) -> Option<&str> {
        match self {
            EdgeConfigOp::List | EdgeConfigOp::Create { .. } => None,
            EdgeConfigOp::Get { id }
            | EdgeConfigOp::Items { id }
            | EdgeConfigOp::Patch { id, .. }
            | EdgeConfigOp::Replace { id, .. }
            | EdgeConfigOp::Rename { id, .. }
            | EdgeConfigOp::Delete { id }
            | EdgeConfigOp::TokenCreate { id, .. }
            | EdgeConfigOp::TokenDelete { id, .. }
            | EdgeConfigOp::Connect { id, .. }
            | EdgeConfigOp::Disconnect { id, .. }
            | EdgeConfigOp::Versions { id }
            | EdgeConfigOp::Version { id, .. }
            | EdgeConfigOp::Restore { id, .. } => Some(id),
        }
    }

    /// The project it's about, if one: a team may only connect its own.
    pub fn project(&self) -> Option<&str> {
        match self {
            EdgeConfigOp::Connect { project, .. } | EdgeConfigOp::Disconnect { project, .. } => Some(project),
            _ => None,
        }
    }
}

/// The calendar month now (UTC), `YYYY-MM`.
pub fn month_now() -> String {
    now_rfc3339()[..7].to_owned()
}

/// A version's digest: the first half of its items' SHA-256.
pub fn digest_of(items: &[u8]) -> String {
    forkrail_common::hex(&Sha256::digest(items))[..DIGEST_LEN].to_owned()
}

/// The items as a store keeps them: compact JSON, keys in order.
fn encode(items: &Map<String, Value>) -> Result<Vec<u8>> {
    let sorted: BTreeMap<&String, &Value> = items.iter().collect();
    let bytes = serde_json::to_vec(&sorted)?;
    wire::check_items(items, bytes.len()).map_err(anyhow::Error::msg)?;
    Ok(bytes)
}

/// Apply Vercel's item operations, all or none.
pub fn apply(items: &mut Map<String, Value>, descriptions: &mut BTreeMap<String, String>, changes: &[ItemChange]) -> Result<String> {
    if changes.is_empty() {
        bail!("no items to change");
    }
    let mut notes = Vec::new();
    for change in changes {
        let key = &change.key;
        if !wire::valid_key(key) {
            bail!("{key:?} can't be a key: use 1 to {} letters, digits, _ and -", wire::MAX_KEY_LEN);
        }
        let value = || change.value.clone().with_context(|| format!("{key}: {:?} needs a value", change.operation));
        match change.operation {
            Operation::Create => {
                if items.contains_key(key) {
                    bail!("{key} is there already: update or upsert it");
                }
                items.insert(key.clone(), value()?);
                notes.push(format!("+{key}"));
            }
            Operation::Update => {
                if !items.contains_key(key) {
                    bail!("there's no {key} to update: create or upsert it");
                }
                items.insert(key.clone(), value()?);
                notes.push(format!("~{key}"));
            }
            Operation::Upsert => {
                items.insert(key.clone(), value()?);
                notes.push(format!("~{key}"));
            }
            Operation::Delete => {
                if items.remove(key).is_some() {
                    notes.push(format!("-{key}"));
                }
                descriptions.remove(key);
                continue;
            }
        }
        match change.description.as_deref().map(str::trim) {
            Some("") => {
                descriptions.remove(key);
            }
            Some(d) => {
                descriptions.insert(key.clone(), d.chars().take(512).collect());
            }
            None => {}
        }
    }
    Ok(notes.join(" "))
}

/// The connection string for a token: what the SDKs take as `EDGE_CONFIG`.
pub fn connection_string(host: &str, id: &str, token: &str) -> String {
    let scheme = if host.ends_with(".test") || host.starts_with("localhost") || host.starts_with("127.0.0.1") { "http" } else { "https" };
    format!("{scheme}://{host}/{id}?token={token}")
}

/// A new read token, shaped as Vercel's (a UUID).
fn new_token() -> String {
    let h = forkrail_common::random_hex(16);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// The install's Edge Config host, where outside readers and the SDKs reach the stores: its
/// storage host, which Files serves too (files.rs), named in the routing table with the first.
async fn host(ctx: &Ctx) -> Result<String> {
    crate::files::claimed_storage_host(ctx).await
}

async fn read_store(ctx: &Ctx, id: &str, team: Option<u64>) -> Result<Store> {
    if !wire::valid_id(id) {
        bail!("{id:?} isn't an Edge Config id (ecfg_...)");
    }
    let store: Store = ctx.store.get_value(&store_key(id)).await?.with_context(|| format!("there's no Edge Config {id}"))?;
    // On an install several teams share, another team's store reads as none.
    if team.is_some() && store.team != team {
        bail!("there's no Edge Config {id}");
    }
    Ok(store)
}

/// The items of `digest`, from the home bucket.
async fn read_items(ctx: &Ctx, id: &str, digest: &str) -> Result<Map<String, Value>> {
    if digest.is_empty() {
        return Ok(Map::new());
    }
    let bytes = ctx.store.get_bytes(&wire::items_key(id, digest)).await?.with_context(|| format!("{id}'s version {digest} is missing"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("{id}'s version {digest}"))
}

/// The ids of `team`'s stores (every store, without a team), from the routing table.
async fn ids_of(ctx: &Ctx, team: Option<u64>) -> Result<Vec<String>> {
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    Ok(routes.edge_configs.iter().filter(|(_, s)| team.is_none() || s.team == team).map(|(id, _)| id.clone()).collect())
}

/// How many times `team`'s stores were changed this month (UTC), all of them together.
pub async fn team_writes(ctx: &Ctx, team: Option<u64>) -> Result<u64> {
    let month = month_now();
    Ok(stores_of(ctx, team).await?.iter().map(|s| s.writes_in(&month)).sum())
}

async fn stores_of(ctx: &Ctx, team: Option<u64>) -> Result<Vec<Store>> {
    let mut stores = Vec::new();
    for id in ids_of(ctx, team).await? {
        if let Some(store) = ctx.store.get_value::<Store>(&store_key(&id)).await? {
            stores.push(store);
        }
    }
    stores.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(stores)
}

/// Write a version's items to every region's bucket.
async fn put_version(ctx: &Ctx, id: &str, digest: &str, bytes: Vec<u8>) -> Result<()> {
    let key = wire::items_key(id, digest);
    ctx.store.put_bytes(&key, bytes, "application/json").await?;
    let settings = ctx.store.settings().await?;
    let home = ctx.install.home_region.clone();
    for region in settings.regions.iter().filter(|r| **r != home) {
        statics::upload_object(ctx, region, None, &key, "application/json").await.with_context(|| format!("copying to {region}"))?;
    }
    Ok(())
}

/// Delete a version's items from every region's bucket.
async fn delete_version(ctx: &Ctx, id: &str, digest: &str) -> Result<()> {
    let key = wire::items_key(id, digest);
    ctx.store.delete(&key).await?;
    let settings = ctx.store.settings().await?;
    for region in settings.regions.iter().filter(|r| **r != ctx.install.home_region) {
        let bucket = ctx.install.code_bucket(region);
        ctx.s3_in(region)
            .delete_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("deleting s3://{bucket}/{key}: {}", crate::state::s3_error(&e)))?;
    }
    Ok(())
}

/// Name the store as it now is in the routing table, and its connections in its projects'.
async fn publish(ctx: &Ctx, store: &Store) -> Result<()> {
    let id = store.id.clone();
    let entry = store.table_ref();
    let projects: BTreeSet<String> = store.projects.iter().map(|c| c.project.clone()).collect();
    crate::edge::update_routes(ctx, |routes| {
        let mut routes = routes.unwrap_or_default();
        routes.edge_configs.insert(id.clone(), entry.clone());
        for (name, routing) in routes.projects.iter_mut() {
            let named = routing.edge_configs.contains(&id);
            if projects.contains(name) && !named {
                routing.edge_configs.push(id.clone());
            } else if !projects.contains(name) && named {
                routing.edge_configs.retain(|i| *i != id);
            }
        }
        for name in &projects {
            if !routes.projects.contains_key(name) {
                routes.projects.entry(name.clone()).or_default().edge_configs.push(id.clone());
            }
        }
        routes.projects.retain(|_, r| !r.is_empty());
        Ok(routes)
    })
    .await?;
    Ok(())
}

/// "1 item", "2 items".
pub fn counted(n: usize) -> String {
    format!("{n} {}", if n == 1 { "item" } else { "items" })
}

/// Make `items` the store's version in force: written everywhere, recorded, then named in the
/// table. Refused if the store's version isn't `base` any more (someone else changed it).
async fn change(ctx: &Ctx, store: &Store, items: &Map<String, Value>, descriptions: BTreeMap<String, String>, actor: Option<&str>, note: String) -> Result<Store> {
    let bytes = encode(items)?;
    let digest = digest_of(&bytes);
    let base = store.digest().to_owned();
    let id = store.id.clone();
    if digest == base && descriptions == store.descriptions {
        return Ok(store.clone());
    }
    let size = bytes.len() as u64;
    put_version(ctx, &id, &digest, bytes).await?;
    let version = Version { digest: digest.clone(), bytes: size, items: items.len(), at: now_rfc3339(), by: actor.map(str::to_owned), note: Some(note).filter(|n| !n.is_empty()) };
    let month = month_now();
    let mut dropped = Vec::new();
    let saved = ctx
        .store
        .update::<Store, _>(&store_key(&id), |current| {
            let mut s = current.with_context(|| format!("{id} was deleted meanwhile"))?;
            if s.digest() != base {
                bail!("{id} changed while this change was made: try again");
            }
            if s.digest() != digest {
                s.versions.insert(0, version.clone());
                dropped = s.versions.split_off((KEEP_VERSIONS + 1).min(s.versions.len()));
            }
            s.descriptions = descriptions.clone();
            s.writes = Writes { count: s.writes_in(&month) + 1, month: month.clone() };
            Ok(s)
        })
        .await?;
    publish(ctx, &saved).await?;
    // Versions no longer kept: their items, unless the same items are a version still kept.
    for v in dropped.iter().filter(|v| !saved.versions.iter().any(|k| k.digest == v.digest)) {
        if let Err(e) = delete_version(ctx, &id, &v.digest).await {
            eprintln!("edge config {id}: version {} left: {e:#}", v.digest);
        }
    }
    Ok(saved)
}

/// Do `op`, as `team`'s (every store's, without one), for `actor`.
pub async fn run(ctx: &Ctx, team: Option<u64>, op: EdgeConfigOp, actor: Option<&str>) -> Result<Value> {
    match op {
        EdgeConfigOp::List => Ok(json!({"stores": stores_of(ctx, team).await?.iter().map(Store::summary).collect::<Vec<_>>()})),
        EdgeConfigOp::Create { name, items } => {
            if !wire::valid_name(&name) {
                bail!("{name:?}: a name is 1 to 64 lowercase letters, digits, _ and -");
            }
            if stores_of(ctx, team).await?.iter().any(|s| s.name == name) {
                bail!("there's an Edge Config named {name} already");
            }
            // Its address, for reads from outside: the first store names it.
            host(ctx).await?;
            let id = format!("{}{}", wire::ID_PREFIX, forkrail_common::random_hex(13));
            let store = Store { id: id.clone(), name, team, created: now_rfc3339(), created_by: actor.map(str::to_owned), ..Store::default() };
            if !ctx.store.create(&store_key(&id), &store).await? {
                bail!("{id} is taken: try again");
            }
            let store = match items {
                Some(items) if !items.is_empty() => change(ctx, &store, &items, BTreeMap::new(), actor, counted(items.len())).await?,
                _ => {
                    publish(ctx, &store).await?;
                    store
                }
            };
            Ok(store.summary())
        }
        EdgeConfigOp::Get { id } => {
            let store = read_store(ctx, &id, team).await?;
            let items = read_items(ctx, &id, store.digest()).await?;
            let mut out = store.summary();
            out["items"] = Value::Object(items);
            out["descriptions"] = json!(store.descriptions);
            out["writesThisMonth"] = json!(store.writes_in(&month_now()));
            Ok(out)
        }
        EdgeConfigOp::Items { id } => {
            let store = read_store(ctx, &id, team).await?;
            Ok(Value::Object(read_items(ctx, &id, store.digest()).await?))
        }
        EdgeConfigOp::Patch { id, items: changes } => {
            let store = read_store(ctx, &id, team).await?;
            let mut items = read_items(ctx, &id, store.digest()).await?;
            let mut descriptions = store.descriptions.clone();
            let note = apply(&mut items, &mut descriptions, &changes)?;
            let saved = change(ctx, &store, &items, descriptions, actor, note).await?;
            Ok(json!({"status": "ok", "digest": saved.digest(), "itemCount": items.len()}))
        }
        EdgeConfigOp::Replace { id, items, base } => {
            let store = read_store(ctx, &id, team).await?;
            if let Some(base) = base
                && base != store.digest()
            {
                bail!("{id} changed since you opened it: reload to see the change, then make yours again");
            }
            let mut descriptions = store.descriptions.clone();
            descriptions.retain(|k, _| items.contains_key(k));
            let saved = change(ctx, &store, &items, descriptions, actor, format!("set {}", counted(items.len()))).await?;
            Ok(json!({"status": "ok", "digest": saved.digest(), "itemCount": items.len()}))
        }
        EdgeConfigOp::Rename { id, name } => {
            if !wire::valid_name(&name) {
                bail!("{name:?}: a name is 1 to 64 lowercase letters, digits, _ and -");
            }
            read_store(ctx, &id, team).await?;
            if stores_of(ctx, team).await?.iter().any(|s| s.name == name && s.id != id) {
                bail!("there's an Edge Config named {name} already");
            }
            let saved = ctx
                .store
                .update::<Store, _>(&store_key(&id), |current| {
                    let mut s = current.with_context(|| format!("there's no Edge Config {id}"))?;
                    s.name = name.clone();
                    Ok(s)
                })
                .await?;
            Ok(saved.summary())
        }
        EdgeConfigOp::Delete { id } => {
            let store = read_store(ctx, &id, team).await?;
            for c in &store.projects {
                remove_env(ctx, &c.project, &c.env).await?;
            }
            crate::edge::update_routes(ctx, |routes| {
                let mut routes = routes.unwrap_or_default();
                routes.edge_configs.remove(&id);
                for routing in routes.projects.values_mut() {
                    routing.edge_configs.retain(|i| *i != id);
                }
                routes.projects.retain(|_, r| !r.is_empty());
                Ok(routes)
            })
            .await?;
            // Its items go with it, everywhere they were kept.
            for v in &store.versions {
                delete_version(ctx, &id, &v.digest).await?;
            }
            ctx.store.delete(&store_key(&id)).await?;
            Ok(json!({"id": id, "deleted": true, "disconnected": store.projects.iter().map(|c| &c.project).collect::<Vec<_>>()}))
        }
        EdgeConfigOp::TokenCreate { id, label } => {
            let host = host(ctx).await?;
            let token = new_token();
            let made = token_record(&token, label.as_deref().unwrap_or("Read token"), actor);
            let saved = add_token(ctx, &id, team, made.clone()).await?;
            publish(ctx, &saved).await?;
            Ok(json!({"id": made.id, "token": token, "label": made.label, "connectionString": connection_string(&host, &id, &token)}))
        }
        EdgeConfigOp::TokenDelete { id, token } => {
            let store = read_store(ctx, &id, team).await?;
            if let Some(c) = store.projects.iter().find(|c| c.token == token) {
                bail!("{} reads {id} with this token: disconnect it instead", c.project);
            }
            let saved = ctx
                .store
                .update::<Store, _>(&store_key(&id), |current| {
                    let mut s = current.with_context(|| format!("there's no Edge Config {id}"))?;
                    let before = s.tokens.len();
                    s.tokens.retain(|t| t.id != token);
                    if s.tokens.len() == before {
                        bail!("{id} has no token {token}");
                    }
                    Ok(s)
                })
                .await?;
            publish(ctx, &saved).await?;
            Ok(json!({"id": id, "deleted": token}))
        }
        EdgeConfigOp::Connect { id, project, env } => connect(ctx, team, &id, &project, env.as_deref().unwrap_or(DEFAULT_ENV), actor).await,
        EdgeConfigOp::Disconnect { id, project } => {
            let store = read_store(ctx, &id, team).await?;
            let Some(connection) = store.projects.iter().find(|c| c.project == project).cloned() else { bail!("{project} isn't connected to {id}") };
            remove_env(ctx, &project, &connection.env).await?;
            let saved = ctx
                .store
                .update::<Store, _>(&store_key(&id), |current| {
                    let mut s = current.with_context(|| format!("there's no Edge Config {id}"))?;
                    s.projects.retain(|c| c.project != project);
                    s.tokens.retain(|t| t.id != connection.token);
                    Ok(s)
                })
                .await?;
            publish(ctx, &saved).await?;
            Ok(json!({"id": id, "project": project, "env": connection.env, "connected": false}))
        }
        EdgeConfigOp::Versions { id } => {
            let store = read_store(ctx, &id, team).await?;
            Ok(json!({"id": id, "versions": store.versions.iter().enumerate().map(|(i, v)| json!({"digest": v.digest, "bytes": v.bytes, "items": v.items, "at": v.at, "by": v.by, "note": v.note, "live": i == 0})).collect::<Vec<_>>()}))
        }
        EdgeConfigOp::Version { id, digest } => {
            let store = read_store(ctx, &id, team).await?;
            if !store.versions.iter().any(|v| v.digest == digest) {
                bail!("{id} has no version {digest}");
            }
            Ok(Value::Object(read_items(ctx, &id, &digest).await?))
        }
        EdgeConfigOp::Restore { id, digest } => {
            let store = read_store(ctx, &id, team).await?;
            if !store.versions.iter().any(|v| v.digest == digest) {
                bail!("{id} has no version {digest}");
            }
            let items = read_items(ctx, &id, &digest).await?;
            let mut descriptions = store.descriptions.clone();
            descriptions.retain(|k, _| items.contains_key(k));
            let saved = change(ctx, &store, &items, descriptions, actor, format!("restored {digest}")).await?;
            Ok(json!({"status": "ok", "digest": saved.digest(), "itemCount": items.len()}))
        }
    }
}

fn token_record(token: &str, label: &str, actor: Option<&str>) -> Token {
    Token {
        id: format!("tok_{}", forkrail_common::random_hex(6)),
        label: label.chars().take(100).collect(),
        hash: wire::hash_token(token),
        ends: token[token.len() - 4..].to_owned(),
        created: now_rfc3339(),
        created_by: actor.map(str::to_owned),
    }
}

async fn add_token(ctx: &Ctx, id: &str, team: Option<u64>, token: Token) -> Result<Store> {
    read_store(ctx, id, team).await?;
    ctx.store
        .update::<Store, _>(&store_key(id), |current| {
            let mut s = current.with_context(|| format!("there's no Edge Config {id}"))?;
            if s.tokens.len() >= MAX_TOKENS {
                bail!("{id} has {MAX_TOKENS} tokens, the most it may: delete one first");
            }
            s.tokens.push(token.clone());
            Ok(s)
        })
        .await
}

const ALL_TARGETS: [EnvTarget; 3] = [EnvTarget::Production, EnvTarget::Preview, EnvTarget::Development];

async fn connect(ctx: &Ctx, team: Option<u64>, id: &str, project: &str, env: &str, actor: Option<&str>) -> Result<Value> {
    check_project(project)?;
    crate::deploy::check_user_env_key(env)?;
    let store = read_store(ctx, id, team).await?;
    if store.projects.iter().any(|c| c.project == project) {
        bail!("{project} is connected to {id} already");
    }
    let record: Project = ctx.store.get_value(&project_key(project)).await?.with_context(|| format!("no project {project}"))?;
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    let reads = routes.projects.get(project).map_or(0, |r| r.edge_configs.len());
    if reads >= wire::MAX_PER_PROJECT {
        bail!("{project} reads {reads} Edge Configs, the most a project may: disconnect one first");
    }
    if ALL_TARGETS.iter().any(|&t| record.env_names.get(t).contains(env)) {
        bail!("{project} has an env var {env} already: connect with another name (EDGE_CONFIG_2, say), or remove it first");
    }
    let host = host(ctx).await?;
    let token = new_token();
    let made = token_record(&token, &format!("Project {project}"), actor);
    let values = BTreeMap::from([(env.to_owned(), connection_string(&host, id, &token))]);
    crate::env::set(ctx, project, &values, &ALL_TARGETS, None, false).await?;
    let connection = Connection { project: project.to_owned(), env: env.to_owned(), token: made.id.clone(), at: now_rfc3339(), by: actor.map(str::to_owned) };
    let saved = ctx
        .store
        .update::<Store, _>(&store_key(id), |current| {
            let mut s = current.with_context(|| format!("there's no Edge Config {id}"))?;
            s.tokens.push(made.clone());
            s.projects.retain(|c| c.project != connection.project);
            s.projects.push(connection.clone());
            Ok(s)
        })
        .await?;
    publish(ctx, &saved).await?;
    Ok(json!({"id": id, "project": project, "env": env, "connected": true, "redeploy": true}))
}

/// A project being deleted (connections.rs): each of `team`'s stores (every store, without one)
/// connected to it lets go of it as a disconnect does: the token made for it stops at once, and the store's next change no
/// longer names the project in the routing table. Its env var goes with the project's own. Returns
/// the stores' ids.
pub async fn forget_project(ctx: &Ctx, project: &str, team: Option<u64>) -> Result<Vec<String>> {
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    let mut forgot = Vec::new();
    for (id, entry) in &routes.edge_configs {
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
                let mut s = current.with_context(|| format!("there's no Edge Config {id}"))?;
                forget(&mut s, project);
                Ok(s)
            })
            .await?;
        publish(ctx, &saved).await?;
        forgot.push(id.clone());
    }
    Ok(forgot)
}

/// The projects a store is connected to (control: deleting it changes each one's env var).
pub async fn projects_of(ctx: &Ctx, id: &str) -> Result<Vec<String>> {
    Ok(read_store(ctx, id, None).await?.projects.into_iter().map(|c| c.project).collect())
}

/// Every project a store is connected to, every team's (connections.rs, the daily mend).
pub async fn connected(ctx: &Ctx) -> Result<BTreeSet<String>> {
    let mut named = BTreeSet::new();
    for id in ids_of(ctx, None).await? {
        if let Some(store) = ctx.store.get_value::<Store>(&store_key(&id)).await? {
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

/// Take the connection's env var off every target; one already gone is fine.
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

    fn change(operation: Operation, key: &str, value: Option<Value>) -> ItemChange {
        ItemChange { operation, key: key.into(), value, description: None }
    }

    #[test]
    fn vercels_item_operations() {
        let mut items = Map::new();
        let mut descriptions = BTreeMap::new();
        apply(&mut items, &mut descriptions, &[change(Operation::Create, "flag", Some(json!(true))), change(Operation::Upsert, "list", Some(json!([1])))]).unwrap();
        assert_eq!(Value::Object(items.clone()), json!({"flag": true, "list": [1]}));
        assert!(apply(&mut items, &mut descriptions, &[change(Operation::Create, "flag", Some(json!(false)))]).unwrap_err().to_string().contains("there already"));
        assert!(apply(&mut items, &mut descriptions, &[change(Operation::Update, "nope", Some(json!(1)))]).unwrap_err().to_string().contains("no nope"));
        assert!(apply(&mut items, &mut descriptions, &[change(Operation::Upsert, "a.b", Some(json!(1)))]).unwrap_err().to_string().contains("can't be a key"));
        assert!(apply(&mut items, &mut descriptions, &[change(Operation::Update, "flag", None)]).is_err());
        let mut with = change(Operation::Update, "flag", Some(json!(false)));
        with.description = Some("The new checkout".into());
        apply(&mut items, &mut descriptions, &[with, change(Operation::Delete, "list", None), change(Operation::Delete, "gone", None)]).unwrap();
        assert_eq!(Value::Object(items), json!({"flag": false}));
        assert_eq!(descriptions["flag"], "The new checkout");
    }

    #[test]
    fn versions_are_their_digest_and_within_the_limits() {
        let items: Map<String, Value> = serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap();
        let bytes = encode(&items).unwrap();
        assert_eq!(bytes, br#"{"a":1,"b":2}"#);
        assert_eq!(digest_of(&bytes).len(), 32);
        let big: Map<String, Value> = [("k".to_owned(), json!("x".repeat(wire::MAX_BYTES)))].into_iter().collect();
        assert!(encode(&big).unwrap_err().to_string().contains("1 MB"));
    }

    #[test]
    fn connection_strings_are_the_sdks() {
        assert_eq!(connection_string("config.forkrail.com", "ecfg_ab", "t-1"), "https://config.forkrail.com/ecfg_ab?token=t-1");
        assert_eq!(connection_string("config.forkrail.test", "ecfg_ab", "t"), "http://config.forkrail.test/ecfg_ab?token=t");
        let token = new_token();
        assert_eq!(token.len(), 36);
        assert_eq!(token.matches('-').count(), 4);
    }

    #[test]
    fn a_deleted_project_is_forgotten_with_its_token_alone() {
        let token = |id: &str| Token { id: id.into(), hash: format!("hash-{id}"), ..Token::default() };
        let connection = |project: &str, token: &str| Connection { project: project.into(), env: DEFAULT_ENV.into(), token: token.into(), ..Connection::default() };
        let mut store = Store {
            id: "ecfg_a".into(),
            team: Some(7),
            tokens: vec![token("tok_1"), token("tok_2"), token("tok_3")],
            projects: vec![connection("shop", "tok_1"), connection("blog", "tok_2")],
            ..Store::default()
        };
        forget(&mut store, "shop");
        assert_eq!(store.projects, vec![connection("blog", "tok_2")]);
        assert_eq!(store.table_ref().tokens, ["hash-tok_2", "hash-tok_3"], "the deleted project's token reads nothing any more");
        let before = store.clone();
        forget(&mut store, "docs");
        assert_eq!(store, before);
    }

    #[test]
    fn ops_read_as_the_api_sends_them() {
        let op: EdgeConfigOp = serde_json::from_value(json!({"op": "patch", "id": "ecfg_a", "items": [{"operation": "upsert", "key": "k", "value": {"x": 1}}]})).unwrap();
        assert_eq!((op.name(), op.store(), op.changes()), ("patch", Some("ecfg_a"), true));
        let op: EdgeConfigOp = serde_json::from_value(json!({"op": "connect", "id": "ecfg_a", "project": "shop"})).unwrap();
        assert_eq!(op.project(), Some("shop"));
        let op: EdgeConfigOp = serde_json::from_value(json!({"op": "list"})).unwrap();
        assert!(!op.changes());
    }
}
