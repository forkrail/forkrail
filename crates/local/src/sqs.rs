//! SQS's queues: messages kept until they're deleted, hidden from others while one reader has them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use crate::http::Refusal;
use crate::store::Store;
use crate::{sigv4, time};

const MAX_MESSAGE: usize = 1 << 20;
const MAX_DELAY_S: i64 = 900;
const MAX_HIDDEN_S: i64 = 43_200;
type Done = Result<Value, Refusal>;

pub async fn answer(store: &Arc<Store>, operation: &str, input: Value) -> Done {
    let work: fn(&Transaction<'_>, &Value) -> Done = match operation {
        "ReceiveMessage" => return receive(store, input).await,
        "SendMessage" => send,
        "DeleteMessage" => |tx, input| delete(tx, &queue(tx, input)?.0, input),
        "DeleteMessageBatch" => delete_batch,
        "ChangeMessageVisibility" => hide,
        "CreateQueue" => create,
        "GetQueueUrl" => |tx, input| Ok(json!({"QueueUrl": url(&lookup(tx, input["QueueName"].as_str())?.0)})),
        "GetQueueAttributes" => attributes,
        _ => return Err(Refusal::new("UnknownOperationException", format!("a server's queues have no {operation}"))),
    };
    let out = store.run(move |tx| work(tx, &input)).await?;
    if matches!(operation, "SendMessage" | "ChangeMessageVisibility") {
        store.messages.notify_waiters();
    }
    Ok(out)
}

fn url(name: &str) -> String {
    format!("https://sqs.local.amazonaws.com/000000000000/{name}")
}

fn invalid(message: &str) -> Refusal {
    Refusal::new("InvalidParameterValue", message)
}

/// A queue's name and settings.
fn lookup(tx: &Transaction<'_>, name: Option<&str>) -> Result<(String, Map<String, Value>), Refusal> {
    let name = name.unwrap_or_default();
    let found: Option<String> = tx.prepare_cached("SELECT attributes FROM queues WHERE name = ?1")?.query_row([name], |r| r.get(0)).optional()?;
    let found = found.ok_or_else(|| Refusal::new("QueueDoesNotExist", "The specified queue does not exist."))?;
    Ok((name.to_owned(), serde_json::from_str(&found).unwrap_or_default()))
}

fn queue(tx: &Transaction<'_>, input: &Value) -> Result<(String, Map<String, Value>), Refusal> {
    // An address, wherever the queue was when it was written down: its name is what counts.
    lookup(tx, input["QueueUrl"].as_str().and_then(|u| u.trim_end_matches('/').rsplit('/').next()))
}

fn setting(attributes: &Map<String, Value>, name: &str, or: i64) -> i64 {
    attributes.get(name).and_then(|v| v.as_str()?.parse().ok()).unwrap_or(or)
}

fn create(tx: &Transaction<'_>, input: &Value) -> Done {
    let name = input["QueueName"].as_str().filter(|n| (1..=80).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))).ok_or_else(|| invalid("that isn't a queue's name"))?;
    let attributes = input["Attributes"].as_object().cloned().unwrap_or_default();
    tx.execute("INSERT INTO queues (name, attributes) VALUES (?1, ?2) ON CONFLICT DO UPDATE SET attributes = excluded.attributes", params![name, Value::Object(attributes).to_string()])?;
    Ok(json!({"QueueUrl": url(name)}))
}

fn attributes(tx: &Transaction<'_>, input: &Value) -> Done {
    let (name, mut attributes) = queue(tx, input)?;
    let now = time::now_ms();
    let count = |sql: &str| tx.query_row(sql, params![name, now], |r| r.get::<_, i64>(0));
    for (what, sql) in [
        ("ApproximateNumberOfMessages", "SELECT count(*) FROM messages WHERE queue = ?1 AND visible <= ?2"),
        ("ApproximateNumberOfMessagesNotVisible", "SELECT count(*) FROM messages WHERE queue = ?1 AND visible > ?2 AND receives > 0"),
        ("ApproximateNumberOfMessagesDelayed", "SELECT count(*) FROM messages WHERE queue = ?1 AND visible > ?2 AND receives = 0"),
    ] {
        attributes.insert(what.to_owned(), json!(count(sql)?.to_string()));
    }
    attributes.insert("QueueArn".to_owned(), json!(format!("arn:aws:sqs:local:000000000000:{name}")));
    Ok(json!({"Attributes": attributes}))
}

/// How long a queue keeps a message, in seconds: the attribute, and SQS's own four days.
const KEPT: (&str, i64) = ("MessageRetentionPeriod", 345_600);

/// Put a message in a queue, to be seen after `delay` seconds. Returns its id.
pub fn enqueue(tx: &Transaction<'_>, queue: &str, body: &str, delay: i64) -> rusqlite::Result<String> {
    let id = Store::new_name();
    let now = time::now_ms();
    tx.prepare_cached("INSERT INTO messages (queue, id, body, sent, visible, receives) VALUES (?1, ?2, ?3, ?4, ?5, 0)")?.execute(params![queue, id, body, now, now + delay * 1000])?;
    Ok(id)
}

fn md5(text: &str) -> String {
    use md5::{Digest, Md5};
    sigv4::hex(&Md5::digest(text.as_bytes()))
}

fn send(tx: &Transaction<'_>, input: &Value) -> Done {
    let (name, attributes) = queue(tx, input)?;
    let body = input["MessageBody"].as_str().filter(|b| !b.is_empty()).ok_or_else(|| Refusal::new("MissingParameter", "a message needs a body"))?;
    if body.len() > MAX_MESSAGE {
        return Err(invalid("One or more parameters are invalid. Reason: Message must be shorter than 1048576 bytes."));
    }
    if !input["MessageAttributes"].as_object().is_none_or(Map::is_empty) {
        return Err(invalid("a server's messages have no attributes"));
    }
    let delay = input["DelaySeconds"].as_i64().unwrap_or_else(|| setting(&attributes, "DelaySeconds", 0));
    if !(0..=MAX_DELAY_S).contains(&delay) {
        return Err(invalid("a message can wait at most 900 seconds"));
    }
    Ok(json!({"MessageId": enqueue(tx, &name, body, delay)?, "MD5OfMessageBody": md5(body)}))
}

async fn receive(store: &Arc<Store>, input: Value) -> Done {
    let wait = Duration::from_secs(input["WaitTimeSeconds"].as_u64().unwrap_or(0).min(20));
    let until = Instant::now() + wait;
    let input = Arc::new(input);
    loop {
        // Listening before looking, so nothing that arrives in between is missed.
        let mut news = std::pin::pin!(store.messages.notified());
        news.as_mut().enable();
        let ask = input.clone();
        let (messages, next) = store.run(move |tx| take(tx, &ask)).await?;
        let left = until.saturating_duration_since(Instant::now());
        if !messages.is_empty() || left.is_zero() {
            return Ok(if messages.is_empty() { json!({}) } else { json!({"Messages": messages}) });
        }
        let due = next.map_or(left, |at| Duration::from_millis((at - time::now_ms()).max(1) as u64).min(left));
        let _ = tokio::time::timeout(due, news).await;
    }
}

/// Up to as many messages as asked for, hidden from now on; and when the next will be seen.
fn take(tx: &Transaction<'_>, input: &Value) -> Result<(Vec<Value>, Option<i64>), Refusal> {
    let (name, attributes) = queue(tx, input)?;
    let now = time::now_ms();
    let max = input["MaxNumberOfMessages"].as_u64().unwrap_or(1).clamp(1, 10);
    let hidden = input["VisibilityTimeout"].as_i64().unwrap_or_else(|| setting(&attributes, "VisibilityTimeout", 30)).clamp(0, MAX_HIDDEN_S);
    let kept = setting(&attributes, KEPT.0, KEPT.1);
    let redrive: Value = attributes.get("RedrivePolicy").and_then(|p| serde_json::from_str(p.as_str()?).ok()).unwrap_or_default();
    let tries = redrive["maxReceiveCount"].as_i64().or_else(|| redrive["maxReceiveCount"].as_str()?.parse().ok());
    let dead = redrive["deadLetterTargetArn"].as_str().and_then(|a| a.rsplit(':').next());
    tx.prepare_cached("DELETE FROM messages WHERE queue = ?1 AND sent < ?2")?.execute(params![name, now - kept * 1000])?;
    // One nobody managed to deal with goes where someone can look at it.
    if let (Some(tries), Some(dead)) = (tries, dead) {
        tx.prepare_cached("UPDATE messages SET queue = ?3, receives = 0 WHERE queue = ?1 AND visible <= ?2 AND receives >= ?4")?.execute(params![name, now, dead, tries])?;
    }
    let found = tx
        .prepare_cached("SELECT rowid, id, body, sent, receives FROM messages WHERE queue = ?1 AND visible <= ?2 ORDER BY visible LIMIT ?3")?
        .query_map(params![name, now, max], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (row, id, body, sent, receives) in found {
        // Each time it's read it has a new handle: only who read it last may delete it.
        let handle = Store::new_name();
        tx.prepare_cached("UPDATE messages SET visible = ?2, receives = receives + 1, handle = ?3 WHERE rowid = ?1")?.execute(params![row, now + hidden * 1000, handle])?;
        out.push(json!({
            "MessageId": id,
            "ReceiptHandle": handle,
            "MD5OfBody": md5(&body),
            "Body": body,
            "Attributes": {"SentTimestamp": sent.to_string(), "ApproximateReceiveCount": (receives + 1).to_string()},
        }));
    }
    let next = if out.is_empty() { tx.prepare_cached("SELECT min(visible) FROM messages WHERE queue = ?1")?.query_row([&name], |r| r.get(0))? } else { None };
    Ok((out, next))
}

/// Remove messages kept longer than their queue keeps them, also from queues nobody reads.
pub fn expire(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    let queues = tx.prepare("SELECT name, attributes FROM queues")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<(String, String)>, _>>()?;
    for (name, attributes) in queues {
        let kept = setting(&serde_json::from_str(&attributes).unwrap_or_default(), KEPT.0, KEPT.1);
        tx.execute("DELETE FROM messages WHERE queue = ?1 AND sent < ?2", params![name, now - kept * 1000])?;
    }
    Ok(())
}

fn delete(tx: &Transaction<'_>, queue: &str, input: &Value) -> Done {
    let handle = input["ReceiptHandle"].as_str().ok_or_else(|| Refusal::new("ReceiptHandleIsInvalid", "a receipt handle is needed"))?;
    tx.prepare_cached("DELETE FROM messages WHERE queue = ?1 AND handle = ?2")?.execute([queue, handle])?;
    Ok(json!({}))
}

fn delete_batch(tx: &Transaction<'_>, input: &Value) -> Done {
    let (name, _) = queue(tx, input)?;
    let mut done = Vec::new();
    for entry in input["Entries"].as_array().into_iter().flatten() {
        delete(tx, &name, entry)?;
        done.push(json!({"Id": entry["Id"]}));
    }
    Ok(json!({"Successful": done, "Failed": []}))
}

fn hide(tx: &Transaction<'_>, input: &Value) -> Done {
    let (name, _) = queue(tx, input)?;
    let secs = input["VisibilityTimeout"].as_i64().filter(|s| (0..=MAX_HIDDEN_S).contains(s)).ok_or_else(|| invalid("a message can be hidden for at most 43200 seconds"))?;
    let handle = input["ReceiptHandle"].as_str().unwrap_or_default();
    let now = time::now_ms();
    match tx.prepare_cached("UPDATE messages SET visible = ?3 WHERE queue = ?1 AND handle = ?2 AND visible > ?4")?.execute(params![name, handle, now + secs * 1000, now])? {
        0 => Err(Refusal::new("MessageNotInflight", "The message referred to isn't in flight.")),
        _ => Ok(json!({})),
    }
}
