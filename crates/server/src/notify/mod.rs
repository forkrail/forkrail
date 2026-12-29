//! What happens on this server, told to its people: a notification in the dashboard's bell, an
//! email where they have a verified address and the server's email is set up, and a post to each
//! webhook that asks for it. On AWS a function of its own does it (deploy/notify, in JavaScript,
//! with Lambda's libraries there); this is the same in the process that's here anyway, on the same
//! items of the dashboard's table, so its pages work with either. `deploy/notify/index.mjs` says
//! what the items are.
//!
//! What differs: there's no Amazon SES here, nothing is spent, so there's no word of budgets, and
//! two kinds are a server's own: that its disk fills up, and that a backup failed.

mod mail;
mod words;

pub use words::{APP_DISK_LOW, BACKUP_FAILED, DISK_LOW};

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use forkrail_cli::deploy::Ctx;
use forkrail_cli::fetch::Http;
use forkrail_cli::state::{now_ms, rfc3339};
use forkrail_common::drains::{is_public, url_problem};
use forkrail_common::install::WEB_TABLE;
use forkrail_common::random_hex;
use forkrail_local::{Service, Store};
use http_body_util::Full;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tracing::{info, warn};

/// What the dashboard asks by name (its `notifier.ts`).
pub const FUNCTION: &str = "forkrail-notify";
const KEY: &str = "alias/forkrail-notify";
const DAY_S: u64 = 86_400;
/// Each failed delivery is tried again after these, until a day after the event.
const RETRY_AFTER_S: [u64; 8] = [60, 300, 900, 3600, 7200, 14_400, 28_800, 43_200];
/// An event's no news after this: neither tried again, nor told by a server that was off for long.
const NEWS_FOR_MS: u64 = DAY_S * 1000;
/// A delivery waits this long for an answer.
const TIMEOUT: Duration = Duration::from_secs(30);
/// One project's failed deployments are emailed to one person at most once in this time; those in
/// between are in the bell, and the next email says how many there were.
const GROUP_MS: u64 = 30 * 60 * 1000;
/// The longest that a message is hidden in its queue (SQS's own 12 hours, less a minute).
const MAX_HOLD_S: u64 = 12 * 3600 - 60;

pub struct Notify {
    ctx: &'static Ctx,
    store: Arc<Store>,
    http: LazyLock<Result<Http, String>>,
}

/// What becomes of a message of the queue.
#[derive(Debug, PartialEq, Eq)]
pub enum Then {
    Done,
    /// It isn't due before this many seconds.
    Hold(u64),
    /// Not done: it comes back.
    Again,
}

impl Notify {
    pub fn new(ctx: &'static Ctx, store: Arc<Store>) -> Arc<Self> {
        Arc::new(Self { ctx, store, http: LazyLock::new(|| Http::new().map_err(|e| format!("{e:#}"))) })
    }

    /// Do what a message of the events' queue says.
    pub async fn take(&self, body: &str) -> Then {
        // One that isn't JSON won't get better.
        let Ok(message) = serde_json::from_str::<Value>(body) else { return Then::Done };
        let done = if message["kind"] == "delivery" { self.retry(&message).await } else { self.event(&message).await };
        done.unwrap_or_else(|e| {
            warn!(error = %format!("{e:#}"), event = %message["type"], "an event couldn't be told");
            Then::Again
        })
    }

    async fn event(&self, event: &Value) -> Result<Then> {
        let (Some(id), Some(kind)) = (event["id"].as_str(), event["type"].as_str()) else { return Ok(Then::Done) };
        let old = now_ms().saturating_sub(event["createdAt"].as_u64().unwrap_or_else(now_ms)) > NEWS_FOR_MS;
        // The queue gives a message at least once.
        if old || !self.claim(id).await? {
            return Ok(Then::Done);
        }
        let told = async {
            for webhook in self.query("notify", "webhook#").await?.iter().filter(|w| wants(w, event)) {
                self.deliver_and_retry(webhook, event, 1).await?;
            }
            if words::NOTIFIED.iter().any(|(event, ..)| *event == kind) { self.people(event).await } else { Ok(()) }
        };
        if let Err(e) = told.await {
            let _ = self.table("DeleteItem", json!({"Key": item(&json!({"pk": format!("event#{id}"), "sk": "seen"}))})).await;
            return Err(e);
        }
        Ok(Then::Done)
    }

    async fn retry(&self, message: &Value) -> Result<Then> {
        let due = message["due"].as_u64().unwrap_or(0).saturating_sub(now_ms()).div_ceil(1000);
        if due > 5 {
            return Ok(Then::Hold(due.min(MAX_HOLD_S)));
        }
        let (id, event) = (message["webhook"].as_str().unwrap_or_default(), &message["event"]);
        if let Some(webhook) = self.get("notify", &format!("webhook#{id}")).await?.filter(|w| wants(w, event)) {
            self.deliver_and_retry(&webhook, event, message["attempt"].as_u64().unwrap_or(1) as usize).await?;
        }
        Ok(Then::Done)
    }

    /// What the dashboard asks, and waits for.
    pub async fn answer(&self, request: &Value) -> Value {
        let done = match request["kind"].as_str().unwrap_or_default() {
            kind @ ("test_email" | "verify_email") => self.asked_email(kind == "test_email", request).await,
            "test_webhook" => self.asked_delivery(request).await,
            "ses_status" | "ses_setup" => Err(anyhow!("Amazon SES isn't a server's: use your provider's SMTP server")),
            kind => Err(anyhow!("nothing called {kind}")),
        };
        done.unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")}))
    }

    async fn asked_email(&self, test: bool, request: &Value) -> Result<Value> {
        let text = |name: &str| request[name].as_str().unwrap_or_default();
        let config = self.email_config().await?.context("the server's email is off: an owner sets it up in Settings, Email")?;
        let dashboard = self.dashboard().await;
        let mail = if test {
            let body = format!("This is a test. This server sends its email through {}, from {}.", config["smtp_host"].as_str().unwrap_or_default(), config["from_email"].as_str().unwrap_or_default());
            words::Mail { title: "Test email from forkrail", body: &body, link: Some(&dashboard), action: "Open in forkrail", settings: None }.write()
        } else {
            let hello = if text("name").is_empty() { "C".to_owned() } else { format!("Hi {}, c", text("name")) };
            let body = format!("{hello}onfirm that forkrail may send your notifications to this address. The link works for 24 hours; if you didn't ask for this, ignore this email.");
            words::Mail { title: "Confirm your email address", body: &body, link: Some(text("link")), action: "Confirm address", settings: None }.write()
        };
        Ok(json!({"ok": true, "message_id": self.send(&config, text("to"), &mail).await?}))
    }

    async fn asked_delivery(&self, request: &Value) -> Result<Value> {
        let id = request["webhook"].as_str().unwrap_or_default();
        let webhook = self.get("notify", &format!("webhook#{id}")).await?.context("no such webhook")?;
        let event = json!({
            "id": format!("evt_{}", random_hex(12)), "type": "webhook.test", "createdAt": now_ms(),
            "payload": {"webhook": {"id": id}, "message": "A test delivery from forkrail."}, "region": self.ctx.install.home_region,
        });
        Ok(self.deliver(&webhook, &event, 1).await)
    }

    // The table.

    async fn table(&self, operation: &str, mut input: Value) -> Result<Value> {
        input["TableName"] = WEB_TABLE.into();
        forkrail_local::ask(&self.store, Service::DynamoDb, operation, input).await.map_err(|(code, message)| anyhow!("{code} {message}"))
    }

    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Value>> {
        let got = self.table("GetItem", json!({"Key": item(&json!({"pk": pk, "sk": sk})), "ConsistentRead": true})).await?;
        Ok(got["Item"].is_object().then(|| plain(&json!({"M": got["Item"]}))))
    }

    async fn query(&self, pk: &str, prefix: &str) -> Result<Vec<Value>> {
        let (mut found, mut from) = (Vec::new(), Value::Null);
        loop {
            let mut ask = json!({
                "KeyConditionExpression": "#pk = :pk AND begins_with(#sk, :prefix)",
                "ExpressionAttributeNames": {"#pk": "pk", "#sk": "sk"}, "ExpressionAttributeValues": item(&json!({":pk": pk, ":prefix": prefix})),
            });
            if from.is_object() {
                ask["ExclusiveStartKey"] = from;
            }
            let mut got = self.table("Query", ask).await?;
            found.extend(got["Items"].as_array().into_iter().flatten().map(|i| plain(&json!({"M": i}))));
            from = got["LastEvaluatedKey"].take();
            if !from.is_object() {
                return Ok(found);
            }
        }
    }

    async fn put(&self, new: &Value) -> Result<()> {
        self.table("PutItem", json!({"Item": item(new)})).await.map(drop)
    }

    /// An update that holds only on a condition: what was there before, or None if it doesn't.
    async fn update_if(&self, ask: Value) -> Result<Option<Value>> {
        match self.table("UpdateItem", ask).await {
            Ok(done) => Ok(Some(plain(&json!({"M": done["Attributes"]})))),
            Err(e) if e.to_string().starts_with(NOT_SO) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Mark an event as told; false if it was.
    async fn claim(&self, id: &str) -> Result<bool> {
        // A server's own say in their ids which days they're of.
        let new = json!({"pk": format!("event#{id}"), "sk": "seen", "at": now_ms(), "ttl": now_ms() / 1000 + 4 * DAY_S});
        match self.table("PutItem", json!({"Item": item(&new), "ConditionExpression": "attribute_not_exists(#pk)", "ExpressionAttributeNames": {"#pk": "pk"}})).await {
            Ok(_) => Ok(true),
            Err(e) if e.to_string().starts_with(NOT_SO) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// What the dashboard sealed for this alone.
    async fn open(&self, sealed: &str, context: Value) -> Result<String> {
        let opened = forkrail_local::ask(&self.store, Service::Kms, "Decrypt", json!({"KeyId": KEY, "CiphertextBlob": sealed, "EncryptionContext": context})).await;
        let opened = opened.map_err(|(code, message)| anyhow!("{code} {message}"))?;
        Ok(String::from_utf8(BASE64.decode(opened["Plaintext"].as_str().unwrap_or_default())?)?)
    }

    async fn dashboard(&self) -> String {
        let at = self.ctx.store.settings().await.ok().and_then(|s| s.dashboard).unwrap_or_default();
        at.trim().trim_end_matches('/').to_owned()
    }

    // Webhooks.

    /// Deliver to one webhook, and have the queue bring it back if it failed.
    async fn deliver_and_retry(&self, webhook: &Value, event: &Value, attempt: usize) -> Result<()> {
        if self.deliver(webhook, event, attempt).await["ok"] == true {
            return Ok(());
        }
        let now = now_ms();
        let Some(due) = next_try(attempt, event["createdAt"].as_u64().unwrap_or(now), now) else {
            info!(event = %event["id"], webhook = %webhook["id"], attempt, "a webhook didn't take it: given up");
            return Ok(());
        };
        let later = json!({"kind": "delivery", "webhook": webhook["id"], "attempt": attempt + 1, "due": due, "event": event});
        // At most 15 minutes: `retry` holds it for the rest.
        let sent = forkrail_local::ask(&self.store, Service::Sqs, "SendMessage", json!({"QueueUrl": self.ctx.install.events_queue_url(), "MessageBody": later.to_string(), "DelaySeconds": ((due - now) / 1000).min(900)}));
        sent.await.map(drop).map_err(|(code, message)| anyhow!("{code} {message}"))
    }

    /// Deliver `event` once, and write down how that went.
    async fn deliver(&self, webhook: &Value, event: &Value, attempt: usize) -> Value {
        let id = webhook["id"].as_str().unwrap_or_default();
        let body = event.to_string();
        let began = Instant::now();
        let posted = async {
            let secret = self.open(webhook["secret"].as_str().unwrap_or_default(), json!({"forkrail": "webhook-secret", "webhook": id})).await.context("the webhook's secret couldn't be read")?;
            let headers = [("x-forkrail-signature", sign(&body, &secret)), ("x-forkrail-event", event["type"].as_str().unwrap_or_default().to_owned()), ("x-forkrail-delivery", format!("{}.{attempt}", event["id"].as_str().unwrap_or_default()))];
            tokio::time::timeout(TIMEOUT, self.post(webhook["url"].as_str().unwrap_or_default(), body.clone(), &headers)).await.map_err(|_| anyhow!("no answer within {} s", TIMEOUT.as_secs()))?
        };
        let (status, error) = match posted.await {
            Ok(status @ 200..=299) => (Some(status), None),
            Ok(status) => (Some(status), Some(format!("answered HTTP {status}"))),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let (at, ms, ok) = (now_ms(), began.elapsed().as_millis() as u64, error.is_none());
        let last = without_nulls(json!({"at": at, "type": event["type"], "status": status, "ok": ok, "ms": ms, "error": error}));
        let mut line = last.clone();
        for (name, value) in [("pk", json!(format!("webhook#{id}"))), ("sk", json!(stamp(at))), ("event_id", event["id"].clone()), ("attempt", json!(attempt)), ("ttl", json!(at / 1000 + 30 * DAY_S))] {
            line[name] = value;
        }
        let shown = self.update_if(json!({
            "Key": item(&json!({"pk": "notify", "sk": format!("webhook#{id}")})), "UpdateExpression": "SET #last = :last", "ConditionExpression": "attribute_exists(#pk)",
            "ExpressionAttributeNames": {"#last": "last", "#pk": "pk"}, "ExpressionAttributeValues": item(&json!({":last": last})),
        }));
        for e in [self.put(&line).await.err(), shown.await.err()].into_iter().flatten() {
            warn!(error = %format!("{e:#}"), "a webhook's delivery couldn't be written down");
        }
        without_nulls(json!({"ok": ok, "status": status, "ms": ms, "error": error}))
    }

    /// Post `body` to `url`: over HTTPS, to an address that was checked to be public and no other.
    async fn post(&self, url: &str, body: String, headers: &[(&str, String)]) -> Result<u16> {
        if let Some(problem) = url_problem(url) {
            bail!("{problem}");
        }
        let uri: hyper::Uri = url.parse().context("not a URL")?;
        let host = uri.host().context("not a URL")?.trim_matches(['[', ']']).to_owned();
        let found: Vec<_> = tokio::net::lookup_host((host.as_str(), uri.port_u16().unwrap_or(443))).await.with_context(|| format!("{host} doesn't resolve"))?.collect();
        let Some(address) = found.first().filter(|_| found.iter().all(|a| is_public(a.ip()))) else { bail!("{host} resolves to an address webhooks may not reach") };
        let tcp = tokio::net::TcpStream::connect(address).await.with_context(|| format!("connecting to {host}"))?;
        let tls = self.http.as_ref().map_err(|e| anyhow!("{e}"))?.secure(&host, tcp).await?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
        // Ends with the sender: the status is the answer, a body that trickles in isn't waited for.
        let connection = tokio::spawn(connection);
        let path = uri.path_and_query().map_or("/", |p| p.as_str());
        let mut request = hyper::Request::post(path).header("host", uri.authority().context("not a URL")?.as_str()).header("content-type", "application/json").header("user-agent", "forkrail-webhooks/1.0");
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let answered = sender.send_request(request.body(Full::new(Bytes::from(body)))?).await;
        connection.abort();
        Ok(answered?.status().as_u16())
    }

    // People.

    /// Tell those whom `event` concerns.
    async fn people(&self, event: &Value) -> Result<()> {
        let dashboard = self.dashboard().await;
        let Some(what) = words::of(event, &dashboard) else { return Ok(()) };
        let mut members = Vec::new();
        for row in self.query("team", "member#").await? {
            let Some(id) = row["id"].as_u64() else { continue };
            let login = self.get(&format!("user#{id}"), "user").await?.and_then(|u| u["login"].as_str().map(str::to_lowercase));
            members.push((id, row["role"] == "owner", login));
        }
        let mut config = None;
        for id in recipients(event, what.owners, &members) {
            let prefs = self.get(&format!("user#{id}"), "notify").await?.unwrap_or_default();
            let at = now_ms();
            if allows(&prefs, what.kind, "web") {
                self.put(&without_nulls(json!({
                    "pk": format!("notif#{id}"), "sk": stamp(at), "type": what.kind, "title": what.title, "body": what.body, "link": what.link, "project": what.project,
                    "event_id": event["id"], "at": at, "ttl": at / 1000 + 365 * DAY_S,
                })))
                .await?;
            }
            let Some(to) = prefs["email"].as_str().filter(|_| prefs["email_verified_at"].is_u64() && allows(&prefs, what.kind, "email")) else { continue };
            if config.is_none() {
                config = Some(self.email_config().await?);
            }
            let Some(Some(config)) = &config else { continue };
            let grouped = match (what.kind, &what.project) {
                ("deployment_failed", Some(project)) => self.failures(id, project).await?,
                _ => Some(0),
            };
            let Some(missed) = grouped else { continue };
            let (title, body) = what.with_missed(missed);
            let settings = format!("{dashboard}/account/notifications");
            let mail = words::Mail { title: &title, body: &body, link: what.link.as_deref(), action: "Open in forkrail", settings: Some(&settings).filter(|_| !dashboard.is_empty()).map(|s| s.as_str()) }.write();
            if let Err(e) = self.send(config, to, &mail).await {
                warn!(event = %event["id"], person = id, error = %format!("{e:#}"), "an email wasn't sent");
            }
        }
        Ok(())
    }

    /// Whether this failure of `project` is emailed to `person`, with how many failed since the last
    /// one that was; None if one was sent a moment ago, and this one is counted for the next.
    async fn failures(&self, person: u64, project: &str) -> Result<Option<u64>> {
        let (now, key) = (now_ms(), item(&json!({"pk": "notif#mail", "sk": format!("fail#{person}#{project}")})));
        let ttl = now / 1000 + 3 * DAY_S;
        let first = self.update_if(json!({
            "Key": key, "UpdateExpression": "SET #at = :now, #missed = :zero, #ttl = :ttl", "ConditionExpression": "attribute_not_exists(#at) OR #at < :since", "ReturnValues": "ALL_OLD",
            "ExpressionAttributeNames": {"#at": "at", "#missed": "missed", "#ttl": "ttl"}, "ExpressionAttributeValues": item(&json!({":now": now, ":zero": 0, ":ttl": ttl, ":since": now - GROUP_MS})),
        }));
        if let Some(before) = first.await? {
            return Ok(Some(before["missed"].as_u64().unwrap_or(0)));
        }
        self.table("UpdateItem", json!({
            "Key": key, "UpdateExpression": "ADD #missed :one SET #ttl = :ttl", "ExpressionAttributeNames": {"#missed": "missed", "#ttl": "ttl"}, "ExpressionAttributeValues": item(&json!({":one": 1, ":ttl": ttl})),
        }))
        .await?;
        Ok(None)
    }

    /// How the server sends email, if it does.
    async fn email_config(&self) -> Result<Option<Value>> {
        Ok(self.get("notify", "email").await?.filter(|c| c["mode"] == "smtp" && c["from_email"].is_string()))
    }

    async fn send(&self, config: &Value, to: &str, mail: &words::Written) -> Result<String> {
        let password = match config["smtp_password"].as_str() {
            Some(sealed) => Some(self.open(sealed, json!({"forkrail": "smtp-password"})).await.context("the password couldn't be read")?),
            None => None,
        };
        let text = |name: &str| config[name].as_str().unwrap_or_default();
        let port = config["smtp_port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(587);
        let server = mail::Server {
            host: text("smtp_host"),
            port,
            // The port says it where the settings don't.
            tls: text("smtp_security") == "tls" || text("smtp_security").is_empty() && port == 465,
            login: Some(text("smtp_user")).filter(|u| !u.is_empty()).map(|user| (user, password.as_deref().unwrap_or_default())),
        };
        let http = self.http.as_ref().map_err(|e| anyhow!("{e}"))?;
        mail::send(http, &server, &mail::From { address: text("from_email"), name: text("from_name") }, to, mail).await
    }
}

/// What the store says of a condition that doesn't hold.
const NOT_SO: &str = "ConditionalCheckFailedException";

/// A table's item (DynamoDB's JSON, with each value's type) from plain JSON.
fn item(plain: &Value) -> Value {
    fn typed(value: &Value) -> Value {
        match value {
            Value::Null => json!({"NULL": true}),
            Value::Bool(b) => json!({"BOOL": b}),
            Value::Number(n) => json!({"N": n.to_string()}),
            Value::String(s) => json!({"S": s}),
            Value::Array(list) => json!({"L": list.iter().map(typed).collect::<Vec<_>>()}),
            Value::Object(_) => json!({"M": item(value)}),
        }
    }
    Value::Object(plain.as_object().into_iter().flatten().map(|(name, value)| (name.clone(), typed(value))).collect())
}

/// Back from a typed value.
fn plain(typed: &Value) -> Value {
    let Some((kind, value)) = typed.as_object().and_then(|v| v.iter().next()) else { return Value::Null };
    match kind.as_str() {
        "S" | "BOOL" | "SS" => value.clone(),
        "N" => value.as_str().and_then(|n| serde_json::from_str(n).ok()).unwrap_or_default(),
        "L" => value.as_array().into_iter().flatten().map(plain).collect(),
        "M" => Value::Object(value.as_object().into_iter().flatten().map(|(name, value)| (name.clone(), plain(value))).collect()),
        _ => Value::Null,
    }
}

fn without_nulls(mut of: Value) -> Value {
    if let Some(of) = of.as_object_mut() {
        of.retain(|_, v| !v.is_null());
    }
    of
}

/// An item's place in time, as the dashboard reads it: `2026-12-27T09:00:00.123Z#1a2b3c4d`.
fn stamp(ms: u64) -> String {
    format!("{}.{:03}Z#{}", rfc3339(ms / 1000).trim_end_matches('Z'), ms % 1000, random_hex(4))
}

fn sign(body: &str, secret: &str) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret.as_bytes());
    ring::hmac::sign(&key, body.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `webhook` asks for `event`.
fn wants(webhook: &Value, event: &Value) -> bool {
    let has = |list: &Value, name: &str| list.as_array().is_some_and(|l| l.iter().any(|v| v == name));
    if webhook["disabled"] == true || !has(&webhook["events"], event["type"].as_str().unwrap_or_default()) {
        return false;
    }
    match words::project(event) {
        Some(project) if webhook["projects"].is_array() => has(&webhook["projects"], project),
        _ => true,
    }
}

/// When a delivery that failed on `attempt` (from 1) is due again, if it is.
fn next_try(attempt: usize, created_ms: u64, now: u64) -> Option<u64> {
    let due = now + RETRY_AFTER_S.get(attempt.checked_sub(1)?)? * 1000;
    (due.saturating_sub(created_ms) <= NEWS_FOR_MS).then_some(due)
}

/// Who's told: the owners, or whoever made a deployment if that's a member (`(id, owner, login)`).
fn recipients(event: &Value, owners: bool, members: &[(u64, bool, Option<String>)]) -> Vec<u64> {
    let maker = event["payload"]["deployment"]["deployer"].as_str().unwrap_or_default().to_lowercase();
    if !owners
        && !maker.is_empty()
        && let Some((id, ..)) = members.iter().find(|(.., login)| login.as_ref() == Some(&maker))
    {
        return vec![*id];
    }
    members.iter().filter(|(_, owner, _)| *owner).map(|(id, ..)| *id).collect()
}

/// Every kind comes both ways until it's turned off.
fn allows(prefs: &Value, kind: &str, channel: &str) -> bool {
    !prefs["off"][kind].as_array().is_some_and(|off| off.iter().any(|c| c == channel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_go_there_and_back() {
        let all = json!({"pk": "a", "at": 1_798_300_000_123_u64, "ok": true, "off": {"deployment_failed": ["email"]}, "none": null, "list": [1, {"x": "y"}]});
        assert_eq!(item(&all)["at"], json!({"N": "1798300000123"}));
        assert_eq!(plain(&json!({"M": item(&all)})), all);
    }

    #[test]
    fn a_webhook_gets_what_it_asks_for() {
        let event = json!({"type": "deployment.error", "payload": {"project": {"name": "shop"}}});
        let hook = |events: Value, projects: Value| json!({"events": events, "projects": projects});
        assert!(wants(&hook(json!(["deployment.error"]), json!("all")), &event));
        assert!(wants(&hook(json!(["deployment.error"]), json!(["shop"])), &event));
        assert!(!wants(&hook(json!(["deployment.error"]), json!(["blog"])), &event));
        assert!(!wants(&hook(json!(["deployment.created"]), json!("all")), &event));
        assert!(wants(&hook(json!(["server.disk.low"]), json!(["blog"])), &json!({"type": "server.disk.low", "payload": {}})), "what's no project's is for all");
        // What deploy/notify signs it with.
        assert_eq!(sign("{\"a\":1}", "secret"), "f8446672f033e4b2beafc5ca3a71eafcd2cafb6e");
    }

    #[test]
    fn a_failed_delivery_is_tried_for_a_day() {
        let day = NEWS_FOR_MS;
        assert_eq!(next_try(1, 0, 1000), Some(61_000));
        assert_eq!(next_try(8, 0, day / 2), Some(day));
        assert_eq!(next_try(8, 0, day / 2 + 1), None);
        assert_eq!(next_try(9, 0, 0), None);
    }

    #[test]
    fn whoever_made_it_is_told_or_the_owners() {
        let members = [(1, true, Some("ada".to_owned())), (2, false, Some("ben".to_owned())), (3, true, None)];
        let by = |who: &str| json!({"payload": {"deployment": {"deployer": who}}});
        assert_eq!(recipients(&by("Ben"), false, &members), [2]);
        assert_eq!(recipients(&by("github"), false, &members), [1, 3]);
        assert_eq!(recipients(&by(""), false, &members), [1, 3]);
        assert_eq!(recipients(&by("ben"), true, &members), [1, 3]);
        assert!(allows(&json!({}), "deployment_failed", "web") && !allows(&json!({"off": {"deployment_failed": ["web"]}}), "deployment_failed", "web"));
    }
}
