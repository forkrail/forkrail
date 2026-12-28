//! EventBridge Scheduler's schedules, by group: kept here as they were written, and run by `clock.rs`.

use std::sync::Arc;

use hyper::{Method, Response, StatusCode};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::http::{Answer, Ask, Refusal, denied, json_response};
use crate::sigv4::decode;
use crate::store::Store;
use crate::{clock, time};

const PAGE: usize = 100;

fn missing(what: &str) -> Refusal {
    Refusal { status: StatusCode::NOT_FOUND, ..Refusal::new("ResourceNotFoundException", format!("{what} does not exist.")) }
}

fn there(what: &str) -> Refusal {
    Refusal { status: StatusCode::CONFLICT, ..Refusal::new("ConflictException", format!("{what} already exists.")) }
}

fn arn(kind: &str, name: &str) -> String {
    format!("arn:aws:scheduler:local:000000000000:{kind}/{name}")
}

pub async fn answer(store: &Arc<Store>, ask: &Ask, body: &[u8]) -> Result<Response<Answer>, Refusal> {
    let bad = |message: &str| Refusal::new("ValidationException", message);
    let path: Vec<String> = ask.path.trim_matches('/').split('/').map(decode).collect::<Option<_>>().ok_or_else(|| bad("the address isn't text"))?;
    let method = ask.method.clone();
    let input: Value = if body.is_empty() { json!({}) } else { serde_json::from_slice(body).map_err(|_| bad("the request isn't JSON"))? };
    if !ask.part.may_schedule(&method, &ask.path, &input) {
        return Err(denied(ask.part, &format!("scheduler:{method} {}", ask.path)));
    }
    let query = |name: &str| ask.query(name).map(str::to_owned);
    let (group, prefix, after, max) = (query("groupName"), query("NamePrefix"), query("NextToken"), query("MaxResults").and_then(|m| m.parse().ok()).unwrap_or(PAGE).clamp(1, PAGE));
    let listed = query("ScheduleGroup");
    let out = store
        .run(move |tx| {
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            match (method, path.as_slice()) {
                (Method::POST, ["schedule-groups", name]) => match tx.execute("INSERT INTO schedule_groups (name) VALUES (?1) ON CONFLICT DO NOTHING", [name])? {
                    0 => Err(there(&format!("Schedule group {name}"))),
                    _ => Ok(json!({"ScheduleGroupArn": arn("schedule-group", name)})),
                },
                (Method::GET, ["schedule-groups", name]) => {
                    in_group(tx, name)?;
                    Ok(json!({"Name": name, "Arn": arn("schedule-group", name), "State": "ACTIVE"}))
                }
                (Method::DELETE, ["schedule-groups", name]) => {
                    in_group(tx, name)?;
                    tx.execute("DELETE FROM schedules WHERE grp = ?1", [name])?;
                    tx.execute("DELETE FROM schedule_groups WHERE name = ?1", [name])?;
                    Ok(json!({}))
                }
                (Method::GET, ["schedules"]) => list(tx, listed.as_deref(), &prefix.unwrap_or_default(), &after.unwrap_or_default(), max),
                (method @ (Method::POST | Method::PUT), ["schedules", name]) => {
                    let group = input["GroupName"].as_str().unwrap_or("default");
                    in_group(tx, group)?;
                    clock::check(tx, &input)?;
                    let exists = tx.prepare_cached("SELECT 1 FROM schedules WHERE grp = ?1 AND name = ?2")?.exists([group, name])?;
                    match (exists, method == Method::POST) {
                        (true, true) => return Err(there(&format!("Schedule {name}"))),
                        (false, false) => return Err(missing(&format!("Schedule {name}"))),
                        _ => {}
                    }
                    clock::place(tx, group, name, &input, time::now_ms() / 1000)?;
                    Ok(json!({"ScheduleArn": arn("schedule", &format!("{group}/{name}"))}))
                }
                (Method::DELETE, ["schedules", name]) => match tx.execute("DELETE FROM schedules WHERE grp = ?1 AND name = ?2", [group.as_deref().unwrap_or("default"), name])? {
                    0 => Err(missing(&format!("Schedule {name}"))),
                    _ => Ok(json!({})),
                },
                (Method::GET, ["schedules", name]) => {
                    let group = group.unwrap_or_else(|| "default".to_owned());
                    let spec: Option<String> = tx.query_row("SELECT spec FROM schedules WHERE grp = ?1 AND name = ?2", [&group, *name], |r| r.get(0)).optional()?;
                    let mut out: Value = serde_json::from_str(&spec.ok_or_else(|| missing(&format!("Schedule {name}")))?).unwrap_or_default();
                    out["Name"] = json!(name);
                    out["GroupName"] = json!(group);
                    out["Arn"] = json!(arn("schedule", &format!("{group}/{name}")));
                    Ok(out)
                }
                _ => Err(Refusal::new("UnknownOperationException", "a server's schedules don't do that")),
            }
        })
        .await?;
    store.schedules.notify_one();
    Ok(json_response(StatusCode::OK, &out, "application/json"))
}

fn in_group(tx: &Transaction<'_>, name: &str) -> Result<(), Refusal> {
    if name == "default" || tx.prepare_cached("SELECT 1 FROM schedule_groups WHERE name = ?1")?.exists([name])? { Ok(()) } else { Err(missing(&format!("Schedule group {name}"))) }
}

fn list(tx: &Transaction<'_>, group: Option<&str>, prefix: &str, after: &str, max: usize) -> Result<Value, Refusal> {
    if let Some(group) = group {
        in_group(tx, group)?;
    }
    let (after_group, after_name) = after.split_once('/').unwrap_or_default();
    let mut found = tx
        .prepare_cached("SELECT grp, name FROM schedules WHERE (?1 IS NULL OR grp = ?1) AND substr(name, 1, length(?2)) = ?2 AND (grp, name) > (?3, ?4) ORDER BY grp, name LIMIT ?5")?
        .query_map(params![group, prefix, after_group, after_name, max + 1], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let more = found.len() > max;
    found.truncate(max);
    let next = found.last().filter(|_| more).map(|(g, n)| format!("{g}/{n}"));
    Ok(json!({"Schedules": found.iter().map(|(g, n)| json!({"GroupName": g, "Name": n, "Arn": arn("schedule", &format!("{g}/{n}"))})).collect::<Vec<_>>(), "NextToken": next}))
}
