//! Lambda's functions as forkrail uses them: a project's function whose versions each freeze a
//! deployment's code and settings, and calling forkrail's own functions (control, the builder).
//!
//! A version's code is unpacked once into a folder named by what's in it, which the helper gives
//! to its boxes read-only. An app's own versions aren't called through here: the router makes
//! their boxes itself, from a version's configuration.

use std::collections::{BTreeSet, HashSet};
use std::io::{Cursor, Read, Seek};
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use forkrail_common::boxes::{code_folder, layers_folder};
use hyper::{Method, Response, StatusCode};
use ring::digest;
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tracing::error;

use crate::access::Part;
use crate::http::{Answer, Ask, Refusal, base64, denied, json_response, unbase64};
use crate::sigv4::decode;
use crate::store::Store;
use crate::{s3, time};

const LATEST: &str = "$LATEST";
const PAGE: usize = 50;
const MAX_SYNC_PAYLOAD: usize = 6 << 20;
/// Folders on their way in and out: neither can be a version's (`code_folder`, `layers_folder`).
const NEW: &str = "new-";
const AWAY: &str = "old-";

/// How forkrail's own functions run here. `None` when there's no such function.
pub trait Functions: Send + Sync {
    /// Run `function` with `payload`; its answer, or the error it ended with, both JSON.
    fn invoke(&self, part: Part, function: &str, payload: Bytes) -> Option<Running>;

    /// Have what a function on `runtime` runs on, before there is one; or say why it can't be.
    fn runs_on(&self, runtime: &str) -> Ready;
}

pub type Running = Pin<Box<dyn Future<Output = Result<Vec<u8>, Value>> + Send>>;
pub type Ready = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

type Done = Result<Response<Answer>, Refusal>;

fn no(status: StatusCode, code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal { status, ..Refusal::new(code, message) }
}

fn missing(what: &str) -> Refusal {
    no(StatusCode::NOT_FOUND, "ResourceNotFoundException", format!("not found: {what}"))
}

fn invalid(message: impl Into<String>) -> Refusal {
    no(StatusCode::BAD_REQUEST, "InvalidParameterValueException", message)
}

fn ok(body: &Value) -> Response<Answer> {
    json_response(StatusCode::OK, body, "application/json")
}

fn nothing(status: StatusCode) -> Response<Answer> {
    let mut response = Response::new(Answer::empty());
    *response.status_mut() = status;
    response
}

pub async fn answer(store: &Arc<Store>, ask: &Ask, body: Bytes) -> Done {
    let path: Vec<String> = ask.path.trim_matches('/').split('/').map(decode).collect::<Option<_>>().ok_or_else(|| invalid("the address isn't text"))?;
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    if !ask.part.may_function(&ask.method, &path) {
        return Err(denied(ask.part, &format!("lambda:{} {}", ask.method, ask.path)));
    }
    let input = || serde_json::from_slice::<Value>(&body).map_err(|_| no(StatusCode::BAD_REQUEST, "InvalidRequestContentException", "the request isn't JSON"));
    let version = ask.query("Qualifier").unwrap_or(LATEST).to_owned();
    match (&ask.method, path.get(1..).unwrap_or_default()) {
        (&Method::POST, ["functions"]) => create(store, input()?).await,
        (&Method::GET, ["functions"]) => list(store, ask).await,
        (&Method::GET, ["functions", name]) => {
            let (config, tags) = config(store, name, &version).await?;
            Ok(ok(&json!({"Configuration": config, "Tags": tags, "Code": {"RepositoryType": "S3"}})))
        }
        (&Method::GET, ["functions", name, "configuration"]) => Ok(ok(&config(store, name, &version).await?.0)),
        (&Method::PUT, ["functions", name, "code"]) => update(store, name, None, Some(input()?)).await,
        (&Method::PUT, ["functions", name, "configuration"]) => update(store, name, Some(input()?), None).await,
        (&Method::POST, ["functions", name, "versions"]) => publish(store, name, input()?).await,
        (&Method::DELETE, ["functions", name]) => delete(store, name, ask.query("Qualifier").map(str::to_owned)).await,
        (&Method::POST, ["functions", name, "invocations"]) => invoke(store, ask, name, body).await,
        (&Method::GET, ["functions", name, "concurrency"]) => concurrency(store, name, None).await,
        (&Method::PUT, ["functions", name, "concurrency"]) => concurrency(store, name, Some(input()?["ReservedConcurrentExecutions"].as_i64())).await,
        (&Method::DELETE, ["functions", name, "concurrency"]) => concurrency(store, name, Some(None)).await.map(|_| nothing(StatusCode::NO_CONTENT)),
        (&Method::GET, ["layers"]) => list_layers(store).await,
        (&Method::GET, ["layers", name, "versions"]) => list_layer_versions(store, name).await,
        (&Method::POST, ["layers", name, "versions"]) => publish_layer(store, name, input()?).await,
        (&Method::DELETE, ["layers", name, "versions", number]) => delete_layer(store, name, number.parse().map_err(|_| invalid("a layer's version is a number"))?).await,
        _ => Err(no(StatusCode::BAD_REQUEST, "UnknownOperationException", "a server's functions don't do that")),
    }
}

/// `forkrail-app-shop`, by itself or as an ARN.
fn short(name: &str) -> &str {
    name.rsplit_once(":function:").map_or(name, |(_, n)| n.split(':').next().unwrap_or(n))
}

fn arn(name: &str, version: &str) -> String {
    let base = format!("arn:aws:lambda:local:000000000000:function:{name}");
    if version == LATEST { base } else { format!("{base}:{version}") }
}

fn layer_arn(name: &str) -> String {
    format!("arn:aws:lambda:local:000000000000:layer:{name}")
}

/// Where a function's configuration is kept sealed: its variables are the project's secrets.
pub fn place(name: &str) -> String {
    format!("lambda:{name}")
}

fn read(tx: &Transaction<'_>, store: &Store, name: &str, version: &str) -> Result<Value, Refusal> {
    let found: Option<Vec<u8>> = tx.prepare_cached("SELECT config FROM functions WHERE name = ?1 AND version = ?2")?.query_row([name, version], |r| r.get(0)).optional()?;
    let sealed = found.ok_or_else(|| missing(&arn(name, version)))?;
    let open = store.seal.open_sealed(&place(name), &sealed).and_then(|t| serde_json::from_slice(&t).ok());
    open.ok_or_else(|| no(StatusCode::BAD_GATEWAY, "KMSAccessDeniedException", format!("{name}'s settings can't be opened with this server's key")))
}

fn write(tx: &Transaction<'_>, store: &Store, name: &str, version: &str, config: &Value) -> Result<(), Refusal> {
    let layers = layers_folder(config["Layers"].as_array().into_iter().flatten().filter_map(|l| l["Arn"].as_str()));
    tx.prepare_cached("INSERT OR REPLACE INTO functions (name, version, config, code, layers) VALUES (?1, ?2, ?3, ?4, ?5)")?.execute(params![
        name,
        version,
        store.seal.seal(&place(name), config.to_string().as_bytes()),
        code_folder(config["CodeSha256"].as_str().unwrap_or_default()),
        layers
    ])?;
    Ok(())
}

async fn config(store: &Arc<Store>, name: &str, version: &str) -> Result<(Value, Value), Refusal> {
    let (s, name, version) = (store.clone(), short(name).to_owned(), version.to_owned());
    let mut config = store.run(move |tx| read(tx, &s, &name, &version)).await?;
    let tags = config["Tags"].take();
    Ok((config, tags))
}

/// A configuration's parts that a caller sets, over what's there.
fn set(config: &mut Value, input: &Value) {
    for field in ["Runtime", "Handler", "Role", "MemorySize", "Timeout", "Environment", "KMSKeyArn", "Architectures", "Description"] {
        if !input[field].is_null() {
            config[field] = input[field].clone();
        }
    }
    config["RevisionId"] = json!(Store::new_name());
    config["LastModified"] = json!(time::iso(time::now_ms()));
}

/// The runtimes of the functions that are here, each once.
pub async fn runtimes(store: &Arc<Store>) -> BTreeSet<String> {
    let s = store.clone();
    let read = move |tx: &Transaction<'_>| -> Result<_, Refusal> {
        let mut found = BTreeSet::new();
        for row in tx.prepare("SELECT name, version FROM functions")?.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (name, version) = row?;
            // One that can't be opened doesn't run either.
            if let Ok(config) = read(tx, &s, &name, &version) {
                found.extend(config["Runtime"].as_str().map(str::to_owned));
            }
        }
        Ok(found)
    };
    store.run(read).await.unwrap_or_default()
}

async fn runs_on(store: &Arc<Store>, input: &Value) -> Result<(), Refusal> {
    match (store.functions.get(), input["Runtime"].as_str()) {
        (Some(functions), Some(runtime)) => functions.runs_on(runtime).await.map_err(invalid),
        _ => Ok(()),
    }
}

async fn create(store: &Arc<Store>, input: Value) -> Done {
    let name = input["FunctionName"].as_str().filter(|n| n.len() <= 64 && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))).ok_or_else(|| invalid("that isn't a function's name"))?.to_owned();
    let mut config = json!({"FunctionName": name, "FunctionArn": arn(&name, LATEST), "Version": LATEST, "State": "Active", "LastUpdateStatus": "Successful", "MemorySize": 128, "Timeout": 3, "Tags": input["Tags"]});
    set(&mut config, &input);
    runs_on(store, &input).await?;
    put_code(store, &mut config, &input["Code"]).await?;
    put_layers(store, &mut config, &input["Layers"]).await?;
    let (s, out) = (store.clone(), config.clone());
    store
        .run(move |tx| {
            if tx.prepare_cached("SELECT 1 FROM functions WHERE name = ?1")?.exists([&name])? {
                return Err(no(StatusCode::CONFLICT, "ResourceConflictException", format!("Function already exist: {name}")));
            }
            write(tx, &s, &name, LATEST, &config)
        })
        .await?;
    Ok(json_response(StatusCode::CREATED, &out, "application/json"))
}

async fn update(store: &Arc<Store>, name: &str, settings: Option<Value>, code: Option<Value>) -> Done {
    let name = short(name).to_owned();
    let (s, n) = (store.clone(), name.clone());
    let mut config = store.run(move |tx| read(tx, &s, &n, LATEST)).await?;
    let was = config["RevisionId"].clone();
    if let Some(input) = &settings {
        set(&mut config, input);
        runs_on(store, input).await?;
        if !input["Layers"].is_null() {
            put_layers(store, &mut config, &input["Layers"]).await?;
        }
    }
    if let Some(input) = &code {
        set(&mut config, &json!({"Architectures": input["Architectures"]}));
        put_code(store, &mut config, input).await?;
    }
    let (s, out) = (store.clone(), config.clone());
    let old = store
        .run(move |tx| {
            // Another update came in between: neither may undo the other.
            if read(tx, &s, &name, LATEST)?["RevisionId"] != was {
                return Err(no(StatusCode::CONFLICT, "ResourceConflictException", "An update is in progress for this function"));
            }
            write(tx, &s, &name, LATEST, &config)?;
            unused(tx, &s)
        })
        .await?;
    store.remove_code(old);
    Ok(ok(&out))
}

async fn publish(store: &Arc<Store>, name: &str, input: Value) -> Done {
    let (s, name) = (store.clone(), short(name).to_owned());
    let out = store
        .run(move |tx| {
            let mut config = read(tx, &s, &name, LATEST)?;
            for (asked, is) in [("CodeSha256", "CodeSha256"), ("RevisionId", "RevisionId")] {
                if !input[asked].is_null() && input[asked] != config[is] {
                    return Err(no(StatusCode::PRECONDITION_FAILED, "PreconditionFailedException", format!("{asked} isn't the function's any more")));
                }
            }
            // Numbers are never given twice, also after a version is deleted.
            tx.execute("INSERT INTO function_numbers (name, last) VALUES (?1, 1) ON CONFLICT DO UPDATE SET last = last + 1", [&name])?;
            let version: i64 = tx.query_row("SELECT last FROM function_numbers WHERE name = ?1", [&name], |r| r.get(0))?;
            let version = version.to_string();
            config["Version"] = json!(version);
            config["FunctionArn"] = json!(arn(&name, &version));
            config["RevisionId"] = json!(Store::new_name());
            if !input["Description"].is_null() {
                config["Description"] = input["Description"].clone();
            }
            write(tx, &s, &name, &version, &config)?;
            Ok(config)
        })
        .await?;
    Ok(json_response(StatusCode::CREATED, &out, "application/json"))
}

async fn delete(store: &Arc<Store>, name: &str, version: Option<String>) -> Done {
    let (s, name) = (store.clone(), short(name).to_owned());
    let gone = store
        .run(move |tx| {
            let deleted = match &version {
                Some(v) if v == LATEST => return Err(invalid("$LATEST version cannot be deleted without deleting the function.")),
                Some(v) => tx.execute("DELETE FROM functions WHERE name = ?1 AND version = ?2", [&name, v])?,
                None => tx.execute("DELETE FROM functions WHERE name = ?1", [&name])?,
            };
            if deleted == 0 {
                return Err(missing(&arn(&name, version.as_deref().unwrap_or(LATEST))));
            }
            unused(tx, &s)
        })
        .await?;
    store.remove_code(gone);
    Ok(nothing(StatusCode::NO_CONTENT))
}

async fn list(store: &Arc<Store>, ask: &Ask) -> Done {
    let after = ask.query("Marker").unwrap_or_default().to_owned();
    let s = store.clone();
    let (mut configs, next) = store
        .run(move |tx| {
            let names = tx.prepare_cached("SELECT DISTINCT name FROM functions WHERE name > ?1 ORDER BY name LIMIT ?2")?.query_map(params![after, PAGE + 1], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            let configs = names.iter().take(PAGE).map(|n| read(tx, &s, n, LATEST)).collect::<Result<Vec<_>, _>>()?;
            Ok::<_, Refusal>((configs, (names.len() > PAGE).then(|| names[PAGE - 1].clone())))
        })
        .await?;
    configs.iter_mut().for_each(|c| c["Tags"] = Value::Null);
    Ok(ok(&json!({"Functions": configs, "NextMarker": next})))
}

/// How many copies may run at once: kept for the caller, who sets it to nothing to pause a
/// project. The router has its own word on both.
async fn concurrency(store: &Arc<Store>, name: &str, new: Option<Option<i64>>) -> Done {
    let (s, name) = (store.clone(), short(name).to_owned());
    let limit = store
        .run(move |tx| {
            let mut config = read(tx, &s, &name, LATEST)?;
            if let Some(new) = new {
                config["ReservedConcurrentExecutions"] = json!(new);
                write(tx, &s, &name, LATEST, &config)?;
            }
            Ok::<_, Refusal>(config["ReservedConcurrentExecutions"].clone())
        })
        .await?;
    Ok(ok(&if limit.is_null() { json!({}) } else { json!({"ReservedConcurrentExecutions": limit}) }))
}

// ---- Code

/// Whether a folder is one that was being unpacked or deleted.
pub fn on_its_way(folder: &str) -> bool {
    folder.starts_with(NEW) || folder.starts_with(AWAY)
}

/// Take away the folders that no version uses any more. What's returned is theirs to delete, under
/// other names: a folder with a version's name is always whole.
fn unused(tx: &Transaction<'_>, store: &Store) -> Result<Vec<String>, Refusal> {
    let gone = tx
        .prepare_cached("DELETE FROM code WHERE used < ?1 AND folder NOT IN (SELECT code FROM functions UNION ALL SELECT layers FROM functions WHERE layers IS NOT NULL) RETURNING folder")?
        // One just unpacked belongs to an update that hasn't been written yet.
        .query_map([time::now_ms() - 3_600_000], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(gone
        .into_iter()
        .filter_map(|folder| {
            let away = format!("{AWAY}{}", Store::new_name());
            std::fs::rename(store.code.join(folder), store.code.join(&away)).is_ok().then_some(away)
        })
        .collect())
}

/// What a stopped update left, and what wasn't an hour old when its version went.
pub async fn sweep(store: &Arc<Store>) -> Result<(), Refusal> {
    let s = store.clone();
    let gone = store.run(move |tx| unused(tx, &s)).await?;
    store.remove_code(gone);
    Ok(())
}

/// Remove a function and its versions, if it's there.
pub async fn forget(store: &Arc<Store>, name: &str) -> Result<(), Refusal> {
    match delete(store, name, None).await {
        Err(e) if e.status != StatusCode::NOT_FOUND => Err(e),
        _ => Ok(()),
    }
}

/// Unpack again the code that versions have and the disk doesn't: a store brought back from a backup
/// has only the zips. What couldn't be is said, and the others go on.
pub async fn unpack_missing(store: &Arc<Store>) -> Result<Vec<String>, Refusal> {
    let versions: Vec<(String, String, String, Option<String>)> = store
        .run(|tx| tx.prepare("SELECT name, version, code, layers FROM functions")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_, rusqlite::Error>>().map_err(Refusal::from))
        .await?;
    // As many at a time as there are processors; versions with the same code need it once.
    let at_once = std::thread::available_parallelism().map_or(1, usize::from);
    let (mut begun, mut coming, mut failed) = (HashSet::new(), JoinSet::new(), Vec::new());
    for (name, version, code, layers) in versions {
        let mut needed = |folder: String| !store.code.join(&folder).is_dir() && begun.insert(folder);
        let (code, layers) = (needed(code), layers.is_some_and(needed));
        if !code && !layers {
            continue;
        }
        if coming.len() >= at_once {
            failed.extend(coming.join_next().await.and_then(ended));
        }
        let store = store.clone();
        coming.spawn(async move { unpack_again(&store, &name, &version, code, layers).await.map_err(|e| format!("{name} {version}: {}", e.message)) });
    }
    while let Some(one) = coming.join_next().await {
        failed.extend(ended(one));
    }
    Ok(failed)
}

/// Why one of them couldn't be.
fn ended(one: Result<Result<(), String>, tokio::task::JoinError>) -> Option<String> {
    one.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())).err()
}

/// A version's code, its layers, or both, from what the store has of them.
async fn unpack_again(store: &Arc<Store>, name: &str, version: &str, code: bool, layers: bool) -> Result<(), Refusal> {
    let (s, n, v) = (store.clone(), name.to_owned(), version.to_owned());
    let mut config = store.run(move |tx| read(tx, &s, &n, &v)).await?;
    if layers {
        let arns: Value = config["Layers"].as_array().into_iter().flatten().map(|l| l["Arn"].clone()).collect();
        put_layers(store, &mut config, &arns).await?;
    }
    if code {
        let sha = config["CodeSha256"].as_str().and_then(unbase64).unwrap_or_default();
        let zip = format!("/{}.zip", crate::sigv4::hex(&sha));
        let found: Option<(String, String)> =
            store.run(move |tx| Ok::<_, Refusal>(tx.query_row("SELECT bucket, key FROM objects WHERE substr(key, -length(?1)) = ?1 LIMIT 1", [zip], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)).await?;
        let (bucket, key) = found.ok_or_else(|| missing("its zip"))?;
        put_code(store, &mut config, &json!({"S3Bucket": bucket, "S3Key": key})).await?;
    }
    Ok(())
}

fn broken(e: impl std::fmt::Display) -> Refusal {
    error!(error = %e, "a function's code");
    no(StatusCode::INTERNAL_SERVER_ERROR, "ServiceException", "the store couldn't read or write a file")
}

/// The function's code from an object, or from the request.
async fn put_code(store: &Arc<Store>, config: &mut Value, code: &Value) -> Result<(), Refusal> {
    let mut zip: Box<dyn Source> = match (code["S3Bucket"].as_str(), code["S3Key"].as_str(), code["ZipFile"].as_str()) {
        (Some(bucket), Some(key), _) => match s3::object(store, bucket, key).await.map_err(broken)? {
            Some(s3::Contents::File(file)) => Box::new(file),
            Some(s3::Contents::Bytes(bytes)) => Box::new(Cursor::new(bytes)),
            None => return Err(invalid("Error occurred while GetObject. S3 Error Code: NoSuchKey. S3 Error Message: The specified key does not exist.")),
        },
        (_, _, Some(zip)) => Box::new(Cursor::new(unbase64(zip).ok_or_else(|| invalid("the code isn't base64"))?)),
        _ => return Err(invalid("a function needs its code")),
    };
    let (zip, sha, size) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let mut hash = digest::Context::new(&digest::SHA256);
        let mut buffer = vec![0; 128 << 10];
        let mut size = 0;
        loop {
            let read = zip.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            size += read;
        }
        zip.rewind()?;
        Ok((zip, base64(hash.finish().as_ref()), size))
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    .map_err(broken)?;
    unpack(store, vec![zip], code_folder(&sha)).await?;
    config["CodeSha256"] = json!(sha);
    config["CodeSize"] = json!(size);
    Ok(())
}

/// The layers' files, one layer over the other, in one folder: what a box has as `/opt`.
async fn put_layers(store: &Arc<Store>, config: &mut Value, layers: &Value) -> Result<(), Refusal> {
    let arns: Vec<String> = layers.as_array().into_iter().flatten().filter_map(|l| l.as_str().map(str::to_owned)).collect();
    config["Layers"] = arns.iter().map(|a| json!({"Arn": a})).collect();
    let Some(folder) = layers_folder(arns.iter().map(String::as_str)) else { return Ok(()) };
    let zips = store
        .run(move |tx| {
            arns.iter()
                .map(|arn| {
                    let (name, version) = arn.rsplit_once(":layer:").and_then(|(_, l)| l.rsplit_once(':')).ok_or_else(|| invalid(format!("{arn} isn't a layer's version")))?;
                    let zip: Option<Vec<u8>> = tx.prepare_cached("SELECT zip FROM layers WHERE name = ?1 AND version = ?2")?.query_row([name, version], |r| r.get(0)).optional()?;
                    Ok(Box::new(Cursor::new(zip.ok_or_else(|| invalid(format!("Layer version {arn} does not exist.")))?)) as Box<dyn Source>)
                })
                .collect::<Result<Vec<_>, Refusal>>()
        })
        .await?;
    unpack(store, zips, folder).await
}

trait Source: Read + Seek + Send {}
impl<T: Read + Seek + Send> Source for T {}

/// Unpack zips over each other into `folder`, unless it's there. An update that uses it has an
/// hour to say so.
async fn unpack(store: &Arc<Store>, zips: Vec<Box<dyn Source>>, folder: String) -> Result<(), Refusal> {
    // Under a name of its own first, and all of it on the disk before it gets its real one.
    let new = if store.code.join(&folder).is_dir() {
        None
    } else {
        let (s, name) = (store.clone(), format!("{NEW}{}", Store::new_name()));
        let task = tokio::task::spawn_blocking(move || {
            let path = s.code.join(&name);
            let unpacked = std::fs::create_dir(&path).map_err(|e| e.to_string()).and_then(|()| {
                crate::unzip::unzip(zips.into_iter().map(|zip| std::io::BufReader::with_capacity(64 << 10, zip)), &path)?;
                sync(&path).map_err(|e| e.to_string())
            });
            unpacked.map(|()| name.clone()).inspect_err(|_| s.remove_code(vec![name]))
        });
        Some(task.await.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())).map_err(|e| invalid(format!("Could not unzip uploaded file: {e}")))?)
    };
    let (s, left) = (store.clone(), new.clone());
    let placed = store
        .run(move |tx| {
            let to = s.code.join(&folder);
            // Another update may have been first with the same, or a sweep just took it away.
            if let (false, Some(new)) = (to.is_dir(), &new) {
                std::fs::rename(s.code.join(new), &to).and_then(|()| std::fs::File::open(&s.code)?.sync_all()).map_err(broken)?;
            }
            tx.execute("INSERT INTO code (folder, used) VALUES (?1, ?2) ON CONFLICT DO UPDATE SET used = excluded.used", params![folder, time::now_ms()])?;
            if to.is_dir() { Ok(()) } else { Err(no(StatusCode::CONFLICT, "ResourceConflictException", "An update is in progress for this function")) }
        })
        .await;
    store.remove_code(left.into_iter().collect());
    placed
}

/// Write everything that isn't on the disk yet, of the file system `folder` is on.
fn sync(folder: &std::path::Path) -> std::io::Result<()> {
    let dir = std::fs::File::open(folder)?;
    // SAFETY: the descriptor is open until `dir` goes, after the call.
    match unsafe { libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&dir)) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

// ---- Layers

async fn publish_layer(store: &Arc<Store>, name: &str, input: Value) -> Done {
    let zip = input["Content"]["ZipFile"].as_str().and_then(unbase64).ok_or_else(|| invalid("a layer needs its zip"))?;
    let name = name.to_owned();
    let out = store
        .run(move |tx| {
            tx.execute("INSERT INTO function_numbers (name, last) VALUES (?1, 1) ON CONFLICT DO UPDATE SET last = last + 1", [layer_arn(&name)])?;
            let version: i64 = tx.query_row("SELECT last FROM function_numbers WHERE name = ?1", [layer_arn(&name)], |r| r.get(0))?;
            let now = time::now_ms();
            tx.execute("INSERT INTO layers (name, version, zip, created) VALUES (?1, ?2, ?3, ?4)", params![name, version, zip, now])?;
            Ok::<_, Refusal>(json!({"LayerArn": layer_arn(&name), "LayerVersionArn": format!("{}:{version}", layer_arn(&name)), "Version": version, "CreatedDate": offset_date(now)}))
        })
        .await?;
    Ok(json_response(StatusCode::CREATED, &out, "application/json"))
}

/// `2026-12-27T08:00:00.000+0000`, as Lambda dates layers.
fn offset_date(ms: i64) -> String {
    time::iso(ms).replace('Z', "+0000")
}

async fn list_layers(store: &Arc<Store>) -> Done {
    let names = store.run(|tx| Ok::<_, Refusal>(tx.prepare("SELECT DISTINCT name FROM layers ORDER BY name")?.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?)).await?;
    Ok(ok(&json!({"Layers": names.iter().map(|n| json!({"LayerName": n, "LayerArn": layer_arn(n)})).collect::<Vec<_>>()})))
}

async fn list_layer_versions(store: &Arc<Store>, name: &str) -> Done {
    let name = name.to_owned();
    let versions = store
        .run(move |tx| {
            let row = |r: &rusqlite::Row<'_>| {
                let version: i64 = r.get(0)?;
                Ok(json!({"LayerVersionArn": format!("{}:{version}", layer_arn(&name)), "Version": version, "CreatedDate": offset_date(r.get(1)?)}))
            };
            Ok::<_, Refusal>(tx.prepare("SELECT version, created FROM layers WHERE name = ?1 ORDER BY version DESC")?.query_map([&name], row)?.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    Ok(ok(&json!({"LayerVersions": versions})))
}

async fn delete_layer(store: &Arc<Store>, name: &str, version: i64) -> Done {
    let name = name.to_owned();
    store.run(move |tx| Ok::<_, Refusal>(tx.execute("DELETE FROM layers WHERE name = ?1 AND version = ?2", params![name, version])?)).await?;
    Ok(nothing(StatusCode::NO_CONTENT))
}

// ---- Calls

async fn invoke(store: &Arc<Store>, ask: &Ask, name: &str, body: Bytes) -> Done {
    let name = short(name);
    let running = store.functions.get().and_then(|f| f.invoke(ask.part, name, if body.is_empty() { Bytes::from_static(b"{}") } else { body })).ok_or_else(|| missing(&arn(name, LATEST)))?;
    if ask.header("x-amz-invocation-type") == Some("Event") {
        let name = name.to_owned();
        tokio::spawn(async move {
            if let Err(e) = running.await {
                error!(function = %name, error = %e, "a function ended with an error");
            }
        });
        return Ok(nothing(StatusCode::ACCEPTED));
    }
    let (body, failed) = match running.await {
        Ok(body) => (body, false),
        Err(e) => (e.to_string().into_bytes(), true),
    };
    if body.len() > MAX_SYNC_PAYLOAD {
        return Err(no(StatusCode::PAYLOAD_TOO_LARGE, "RequestTooLargeException", "Response payload size exceeded maximum allowed payload size (6291456 bytes)."));
    }
    let mut response = Response::new(Answer::of(body));
    if failed {
        response.headers_mut().insert("x-amz-function-error", hyper::header::HeaderValue::from_static("Unhandled"));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(body: &str) -> Value {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("app", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut zip, body.as_bytes()).unwrap();
        json!({"ZipFile": base64(zip.finish().unwrap().get_ref())})
    }

    #[tokio::test]
    async fn code_goes_when_no_version_uses_it() {
        let dir = std::env::temp_dir().join(format!("forkrail-code-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let code = dir.join("code");
        std::fs::create_dir_all(code.join("new-half")).unwrap();
        let store = Store::open(&dir, &code).unwrap();
        assert!(!code.join("new-half").exists(), "what a stopped server left");
        let age = || store.run(|tx| tx.execute("UPDATE code SET used = 0", []));
        let there = || std::fs::read_dir(&code).unwrap().filter(|f| !on_its_way(&f.as_ref().unwrap().file_name().to_string_lossy())).count();

        create(&store, json!({"FunctionName": "a", "Code": package("one")})).await.ok().unwrap();
        create(&store, json!({"FunctionName": "b", "Runtime": "nodejs22.x", "Code": package("one")})).await.ok().unwrap();
        publish(&store, "a", json!({})).await.ok().unwrap();
        assert_eq!(runtimes(&store).await.into_iter().collect::<Vec<_>>(), ["nodejs22.x"]);
        update(&store, "a", None, Some(package("two"))).await.ok().unwrap();
        age().await.unwrap();
        sweep(&store).await.ok().unwrap();
        assert_eq!(there(), 2);
        delete(&store, "a", Some("1".into())).await.ok().unwrap();
        assert_eq!(there(), 2, "b still has it");
        delete(&store, "b", None).await.ok().unwrap();
        assert_eq!(there(), 1);
        // One that only just came is somebody's next version.
        update(&store, "a", None, Some(package("three"))).await.ok().unwrap();
        update(&store, "a", None, Some(package("four"))).await.ok().unwrap();
        assert_eq!(there(), 2);
        age().await.unwrap();
        sweep(&store).await.ok().unwrap();
        assert_eq!(there(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
