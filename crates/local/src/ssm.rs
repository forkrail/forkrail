//! SSM's parameters: settings, and every secret (`SecureString`), sealed.

use std::sync::Arc;

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::http::{Refusal, base64};
use crate::seal::Seal;
use crate::store::Store;
use crate::time;

const PAGE: usize = 10;
type Done = Result<Value, Refusal>;

pub async fn answer(store: &Arc<Store>, operation: &str, input: Value) -> Done {
    let work: fn(&Transaction<'_>, &Seal, &Value) -> Done = match operation {
        "GetParameter" => get,
        "GetParametersByPath" => by_path,
        "PutParameter" => put,
        "DeleteParameter" => delete,
        _ => return Err(Refusal::new("UnknownOperationException", format!("a server's parameters have no {operation}"))),
    };
    let seal = store.seal.clone();
    store.run(move |tx| work(tx, &seal, &input)).await
}

fn named(input: &Value) -> Result<&str, Refusal> {
    input["Name"].as_str().filter(|n| n.starts_with('/') && n.len() <= 1011).ok_or_else(|| Refusal::new("ValidationException", "a parameter's name starts with /"))
}

fn missing() -> Refusal {
    Refusal::new("ParameterNotFound", "")
}

fn place(name: &str) -> String {
    format!("ssm:{name}")
}

type Row = (String, String, Vec<u8>, i64, i64);

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

fn shown(seal: &Seal, (name, kind, value, version, modified): Row, open: bool) -> Done {
    let secret = kind == "SecureString";
    let text = if !secret {
        value
    } else if open {
        seal.open_sealed(&place(&name), &value).ok_or_else(|| Refusal::new("InvalidKeyId", format!("{name} can't be opened with this server's key")))?
    } else {
        base64(&value).into_bytes()
    };
    Ok(json!({"Name": name, "Type": kind, "Value": String::from_utf8_lossy(&text), "Version": version, "LastModifiedDate": modified as f64 / 1000.0, "ARN": format!("arn:aws:ssm:local:000000000000:parameter{name}"), "DataType": "text"}))
}

fn get(tx: &Transaction<'_>, seal: &Seal, input: &Value) -> Done {
    let found = tx.prepare_cached("SELECT name, kind, value, version, modified FROM parameters WHERE name = ?1")?.query_row([named(input)?], row).optional()?;
    Ok(json!({"Parameter": shown(seal, found.ok_or_else(missing)?, input["WithDecryption"] == true)?}))
}

fn by_path(tx: &Transaction<'_>, seal: &Seal, input: &Value) -> Done {
    let path = input["Path"].as_str().filter(|p| p.starts_with('/')).ok_or_else(|| Refusal::new("ValidationException", "a path starts with /"))?;
    let prefix = format!("{}/", path.trim_end_matches('/'));
    let max = input["MaxResults"].as_u64().map_or(PAGE, |m| (m as usize).clamp(1, PAGE));
    let after = input["NextToken"].as_str().unwrap_or(&prefix);
    let mut found = tx
        .prepare_cached("SELECT name, kind, value, version, modified FROM parameters WHERE name > ?1 AND substr(name, 1, length(?2)) = ?2 AND (?3 OR instr(substr(name, length(?2) + 1), '/') = 0) ORDER BY name LIMIT ?4")?
        .query_map(params![after, prefix, input["Recursive"] == true, max + 1], row)?
        .collect::<Result<Vec<_>, _>>()?;
    let more = found.len() > max;
    found.truncate(max);
    let next = found.last().filter(|_| more).map(|r| r.0.clone());
    let list = found.into_iter().map(|r| shown(seal, r, input["WithDecryption"] == true)).collect::<Result<Vec<_>, _>>()?;
    let mut out = json!({"Parameters": list});
    if let Some(next) = next {
        out["NextToken"] = json!(next);
    }
    Ok(out)
}

fn put(tx: &Transaction<'_>, seal: &Seal, input: &Value) -> Done {
    let name = named(input)?;
    let value = input["Value"].as_str().filter(|v| !v.is_empty()).ok_or_else(|| Refusal::new("ValidationException", "a parameter needs a value"))?;
    let there = tx.query_row("SELECT kind, version FROM parameters WHERE name = ?1", [name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()?;
    if there.is_some() && input["Overwrite"] != true {
        return Err(Refusal::new("ParameterAlreadyExists", "The parameter already exists. To overwrite this value, set the overwrite option in the request to true."));
    }
    let kind = input["Type"].as_str().or(there.as_ref().map(|t| t.0.as_str())).ok_or_else(|| Refusal::new("ValidationException", "a new parameter needs a type"))?.to_owned();
    let kept = match kind.as_str() {
        "SecureString" => seal.seal(&place(name), value.as_bytes()),
        "String" => value.as_bytes().to_vec(),
        _ => return Err(Refusal::new("UnsupportedParameterType", format!("a server's parameters have no {kind}"))),
    };
    let version = there.map_or(1, |t| t.1 + 1);
    tx.execute("INSERT OR REPLACE INTO parameters (name, kind, value, version, modified) VALUES (?1, ?2, ?3, ?4, ?5)", params![name, kind, kept, version, time::now_ms()])?;
    Ok(json!({"Version": version, "Tier": "Standard"}))
}

fn delete(tx: &Transaction<'_>, _: &Seal, input: &Value) -> Done {
    match tx.execute("DELETE FROM parameters WHERE name = ?1", [named(input)?])? {
        0 => Err(missing()),
        _ => Ok(json!({})),
    }
}
