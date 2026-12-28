//! DynamoDB's tables. An item is kept whole, in DynamoDB's own JSON, under its keys as text; each
//! secondary index has a row per item that has the index's keys.

use std::sync::Arc;

use rusqlite::{OptionalExtension, Transaction, params, params_from_iter};
use serde_json::{Value, json};

use crate::expression::{self, Given, Item, Range};
use crate::http::Refusal;
use crate::store::Store;

/// A query or scan answers at most about this much at once, as DynamoDB does.
const PAGE_BYTES: usize = 1 << 20;
const MAX_BATCH: usize = 100;

/// What a table's keys are called.
#[derive(Clone, Debug, PartialEq)]
struct Keys {
    hash: String,
    range: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Index {
    name: String,
    keys: Keys,
    /// What it holds of an item besides keys; None is all of it.
    only: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Table {
    name: String,
    keys: Keys,
    indexes: Vec<Index>,
    ttl: Option<String>,
}

type Done = Result<Value, Refusal>;

fn invalid(message: impl Into<String>) -> Refusal {
    Refusal::new("ValidationException", message)
}

impl Keys {
    fn of(schema: &Value) -> Option<Self> {
        let named = |kind: &str| schema.as_array()?.iter().find(|k| k["KeyType"] == kind)?["AttributeName"].as_str().map(str::to_owned);
        Some(Self { hash: named("HASH")?, range: named("RANGE") })
    }

    fn schema(&self) -> Value {
        let mut out = vec![json!({"AttributeName": self.hash, "KeyType": "HASH"})];
        out.extend(self.range.iter().map(|r| json!({"AttributeName": r, "KeyType": "RANGE"})));
        Value::Array(out)
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.hash).chain(&self.range)
    }
}

impl Table {
    /// From what `CreateTable` is given, which is also how it's kept.
    fn of(spec: &Value) -> Option<Self> {
        let indexes = spec["GlobalSecondaryIndexes"].as_array().map_or(&[][..], Vec::as_slice);
        Some(Self {
            name: spec["TableName"].as_str()?.to_owned(),
            keys: Keys::of(&spec["KeySchema"])?,
            indexes: indexes
                .iter()
                .map(|i| {
                    let only = match i["Projection"]["ProjectionType"].as_str()? {
                        "ALL" => None,
                        "KEYS_ONLY" => Some(vec![]),
                        _ => Some(i["Projection"]["NonKeyAttributes"].as_array()?.iter().filter_map(|n| n.as_str().map(str::to_owned)).collect()),
                    };
                    Some(Index { name: i["IndexName"].as_str()?.to_owned(), keys: Keys::of(&i["KeySchema"])?, only })
                })
                .collect::<Option<_>>()?,
            ttl: spec["TimeToLive"].as_str().map(str::to_owned),
        })
    }

    fn load(tx: &Transaction<'_>, name: &Value) -> Result<Self, Refusal> {
        let name = name.as_str().ok_or_else(|| invalid("a table's name is needed"))?;
        // The SDKs may name a table by its ARN.
        let name = name.rsplit_once(":table/").map_or(name, |(_, n)| n);
        let spec: Option<String> = tx.prepare_cached("SELECT spec FROM tables WHERE name = ?1")?.query_row([name], |r| r.get(0)).optional()?;
        let spec = spec.ok_or_else(|| Refusal::new("ResourceNotFoundException", format!("Requested resource not found: Table: {name} not found")))?;
        serde_json::from_str(&spec).ok().and_then(|s| Self::of(&s)).ok_or_else(|| invalid("the table's description can't be read"))
    }

    fn key(&self, item: &Value) -> Result<(String, String), Refusal> {
        keys(&self.keys, item.as_object().ok_or_else(|| invalid("an item or key is needed"))?).ok_or_else(|| invalid("One of the required keys was not given a value"))
    }
}

/// An item's keys as the text they're kept by; None when it lacks one.
fn keys(keys: &Keys, item: &Item) -> Option<(String, String)> {
    let one = |name: &str| text(item.get(name)?).filter(|t| !t.is_empty());
    Some((one(&keys.hash)?, keys.range.as_deref().map_or(Some(String::new()), one)?))
}

/// A key's value as text. Numbers written differently are the same key.
fn text(value: &Value) -> Option<String> {
    let (kind, value) = value.as_object()?.iter().next()?;
    let value = value.as_str()?;
    match kind.as_str() {
        "S" | "B" => Some(value.to_owned()),
        "N" => value.parse::<i128>().map(|n| n.to_string()).ok().or_else(|| value.parse::<f64>().ok().map(|n| n.to_string())),
        _ => None,
    }
}

fn given(input: &Value) -> Given<'_> {
    Given { names: input["ExpressionAttributeNames"].as_object(), values: input["ExpressionAttributeValues"].as_object() }
}

pub async fn answer(store: &Arc<Store>, operation: &str, input: Value) -> Done {
    let work: fn(&Transaction<'_>, &Value) -> Done = match operation {
        "GetItem" => get_item,
        "PutItem" => |tx, input| write(tx, "Put", input),
        "UpdateItem" => |tx, input| write(tx, "Update", input),
        "DeleteItem" => |tx, input| write(tx, "Delete", input),
        "Query" => query,
        "Scan" => scan,
        "BatchGetItem" => batch_get,
        "BatchWriteItem" => batch_write,
        "TransactWriteItems" => transact,
        "CreateTable" => create_table,
        "DeleteTable" => delete_table,
        "DescribeTable" => describe_table,
        "UpdateTimeToLive" => update_ttl,
        _ => return Err(Refusal::new("UnknownOperationException", format!("a server's tables have no {operation}"))),
    };
    store.run(move |tx| work(tx, &input)).await
}

fn read(tx: &Transaction<'_>, table: &Table, (h, r): &(String, String)) -> Result<Option<Item>, Refusal> {
    let doc: Option<String> = tx.prepare_cached("SELECT doc FROM items WHERE tbl = ?1 AND h = ?2 AND r = ?3")?.query_row([&table.name, h, r], |row| row.get(0)).optional()?;
    doc.map(|d| parse(&d)).transpose()
}

fn parse(doc: &str) -> Result<Item, Refusal> {
    serde_json::from_str(doc).map_err(|e| Refusal::new("InternalServerError", format!("an item can't be read: {e}")))
}

/// Put an item in the place of what was there, or nothing.
fn set(tx: &Transaction<'_>, table: &Table, (h, r): &(String, String), item: Option<&Item>) -> Result<(), Refusal> {
    tx.prepare_cached("DELETE FROM index_items WHERE tbl = ?1 AND h = ?2 AND r = ?3")?.execute([&table.name, h, r])?;
    let Some(item) = item else {
        tx.prepare_cached("DELETE FROM items WHERE tbl = ?1 AND h = ?2 AND r = ?3")?.execute([&table.name, h, r])?;
        return Ok(());
    };
    let doc = serde_json::to_string(item).expect("a map of strings");
    tx.prepare_cached("INSERT INTO items (tbl, h, r, doc) VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO UPDATE SET doc = excluded.doc")?.execute([&table.name, h, r, &doc])?;
    for index in &table.indexes {
        if let Some((ih, ir)) = keys(&index.keys, item) {
            tx.prepare_cached("INSERT INTO index_items (tbl, idx, ih, ir, h, r) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?.execute([&table.name, &index.name, &ih, &ir, h, r])?;
        }
    }
    Ok(())
}

fn projected(input: &Value, item: Item) -> Result<Item, Refusal> {
    match input["ProjectionExpression"].as_str() {
        Some(expression) => expression::project(expression, &given(input), &item).map_err(invalid),
        None => Ok(item),
    }
}

fn get_item(tx: &Transaction<'_>, input: &Value) -> Done {
    let table = Table::load(tx, &input["TableName"])?;
    Ok(match read(tx, &table, &table.key(&input["Key"])?)? {
        Some(item) => json!({"Item": projected(input, item)?}),
        None => json!({}),
    })
}

/// One write, as itself or in a batch or transaction. Its condition, if it has one, holds first.
fn write(tx: &Transaction<'_>, kind: &str, input: &Value) -> Done {
    let table = Table::load(tx, &input["TableName"])?;
    let key = table.key(&input[if kind == "Put" { "Item" } else { "Key" }])?;
    let before = read(tx, &table, &key)?;
    let empty = Item::new();
    if let Some(condition) = input["ConditionExpression"].as_str() {
        let condition = expression::condition(condition, &given(input)).map_err(|e| invalid(format!("Invalid ConditionExpression: {e}")))?;
        if !condition.holds(before.as_ref().unwrap_or(&empty)) {
            let mut refusal = Refusal::new("ConditionalCheckFailedException", "The conditional request failed");
            if input["ReturnValuesOnConditionCheckFailure"] == "ALL_OLD"
                && let Some(before) = before
            {
                refusal.more = json!({"Item": before});
            }
            return Err(refusal);
        }
    }
    let mut touched = Vec::new();
    let after = match kind {
        "ConditionCheck" => return Ok(json!({})),
        "Delete" => None,
        "Put" => input["Item"].as_object().cloned(),
        _ => {
            let mut item = before.clone().unwrap_or_else(|| input["Key"].as_object().cloned().unwrap_or_default());
            if let Some(text) = input["UpdateExpression"].as_str() {
                touched = expression::update(text, &given(input), &mut item).map_err(|e| invalid(format!("Invalid UpdateExpression: {e}")))?;
            }
            if touched.iter().any(|name| table.keys.names().any(|k| k == name)) {
                return Err(invalid("Cannot update attribute: it is part of the key"));
            }
            Some(item)
        }
    };
    set(tx, &table, &key, after.as_ref())?;
    let only = |item: Option<Item>| item.map(|i| i.into_iter().filter(|(name, _)| touched.contains(name)).collect::<Item>());
    let back = match input["ReturnValues"].as_str() {
        Some("ALL_OLD") => before,
        Some("ALL_NEW") => after,
        Some("UPDATED_OLD") => only(before),
        Some("UPDATED_NEW") => only(after),
        _ => None,
    };
    Ok(back.filter(|b| !b.is_empty()).map_or(json!({}), |b| json!({"Attributes": b})))
}

fn batch_get(tx: &Transaction<'_>, input: &Value) -> Done {
    let asked = input["RequestItems"].as_object().ok_or_else(|| invalid("RequestItems is needed"))?;
    if asked.values().filter_map(|a| a["Keys"].as_array()).map(Vec::len).sum::<usize>() > MAX_BATCH {
        return Err(invalid("Too many items requested for the BatchGetItem call"));
    }
    let mut responses = json!({});
    for (name, ask) in asked {
        let table = Table::load(tx, &json!(name))?;
        let mut found = Vec::new();
        for key in ask["Keys"].as_array().into_iter().flatten() {
            if let Some(item) = read(tx, &table, &table.key(key)?)? {
                found.push(projected(ask, item)?);
            }
        }
        responses[name] = json!(found);
    }
    Ok(json!({"Responses": responses, "UnprocessedKeys": {}}))
}

fn batch_write(tx: &Transaction<'_>, input: &Value) -> Done {
    for (name, writes) in input["RequestItems"].as_object().ok_or_else(|| invalid("RequestItems is needed"))? {
        for one in writes.as_array().into_iter().flatten() {
            if let Some(item) = one["PutRequest"]["Item"].as_object() {
                write(tx, "Put", &json!({"TableName": name, "Item": item}))?;
            } else {
                write(tx, "Delete", &json!({"TableName": name, "Key": one["DeleteRequest"]["Key"]}))?;
            }
        }
    }
    Ok(json!({"UnprocessedItems": {}}))
}

/// Every write, or none.
fn transact(tx: &Transaction<'_>, input: &Value) -> Done {
    let items = input["TransactItems"].as_array().filter(|i| i.len() <= MAX_BATCH).ok_or_else(|| invalid("a transaction has 1 to 100 writes"))?;
    let mut reasons = Vec::new();
    let mut failed = false;
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let (kind, one) = item.as_object().and_then(|i| i.iter().find(|(_, v)| !v.is_null())).ok_or_else(|| invalid("an empty write"))?;
        if !["Put", "Update", "Delete", "ConditionCheck"].contains(&kind.as_str()) {
            return Err(invalid(format!("a transaction has no {kind}")));
        }
        let table = Table::load(tx, &one["TableName"])?;
        if !seen.insert((table.name.clone(), table.key(&one[if kind == "Put" { "Item" } else { "Key" }])?)) {
            return Err(invalid("Transaction request cannot include multiple operations on one item"));
        }
        reasons.push(match write(tx, kind, one) {
            Ok(_) => json!({"Code": "None"}),
            Err(e) if e.code == "ConditionalCheckFailedException" => {
                failed = true;
                let mut reason = json!({"Code": "ConditionalCheckFailed", "Message": e.message});
                if !e.more["Item"].is_null() {
                    reason["Item"] = e.more["Item"].clone();
                }
                reason
            }
            Err(e) => return Err(e),
        });
    }
    if !failed {
        return Ok(json!({}));
    }
    let codes: Vec<&str> = reasons.iter().filter_map(|r| r["Code"].as_str()).collect();
    let mut refusal = Refusal::new("TransactionCanceledException", format!("Transaction cancelled, please refer cancellation reasons for specific reasons [{}]", codes.join(", ")));
    refusal.more = json!({"CancellationReasons": reasons});
    Err(refusal)
}

/// The first text after every one that starts with `prefix`.
pub fn after(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        // Past the gap in the characters there are, too.
        if let Some(next) = (last as u32 + 1..=0x10FFFF).find_map(char::from_u32) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn query(tx: &Transaction<'_>, input: &Value) -> Done {
    let table = Table::load(tx, &input["TableName"])?;
    let index = match input["IndexName"].as_str() {
        Some(name) => Some(table.indexes.iter().find(|i| i.name == name).ok_or_else(|| invalid(format!("The table does not have the specified index: {name}")))?.clone()),
        None => None,
    };
    let by = index.as_ref().map_or(&table.keys, |i| &i.keys);
    let condition = input["KeyConditionExpression"].as_str().ok_or_else(|| invalid("a query needs a KeyConditionExpression"))?;
    let (hash, range) =
        expression::condition(condition, &given(input)).and_then(|c| c.keys(&by.hash, by.range.as_deref())).map_err(|e| invalid(format!("Invalid KeyConditionExpression: {e}")))?;
    let hash = text(&hash).ok_or_else(|| invalid("that isn't a key's value"))?;
    let forward = input["ScanIndexForward"] != false;
    let (sort, mut wheres, mut values) = match &index {
        None => ("i.r", "i.tbl = ? AND i.h = ?".to_owned(), vec![table.name.clone(), hash]),
        Some(index) => ("x.ir", "x.tbl = ? AND x.idx = ? AND x.ih = ?".to_owned(), vec![table.name.clone(), index.name.clone(), hash]),
    };
    let mut and = |text: String, value: String| {
        wheres.push_str(&text);
        values.push(value);
    };
    match range {
        Range::All => {}
        Range::Compare(sign, value) => and(format!(" AND {sort} {sign} ?"), value),
        Range::Between(low, high) => {
            and(format!(" AND {sort} >= ?"), low);
            and(format!(" AND {sort} <= ?"), high);
        }
        Range::BeginsWith(prefix) => {
            if let Some(end) = after(&prefix) {
                and(format!(" AND {sort} < ?"), end);
            }
            and(format!(" AND {sort} >= ?"), prefix);
        }
    }
    let (sign, way) = if forward { (">", "ASC") } else { ("<", "DESC") };
    let order = match &index {
        None => format!("i.r {way}"),
        Some(_) => format!("x.ir {way}, x.h {way}, x.r {way}"),
    };
    if !input["ExclusiveStartKey"].is_null() {
        let (h, r) = table.key(&input["ExclusiveStartKey"])?;
        match &index {
            None => {
                wheres.push_str(&format!(" AND i.r {sign} ?"));
                values.push(r);
            }
            Some(index) => {
                let (_, ir) = input["ExclusiveStartKey"].as_object().and_then(|k| keys(&index.keys, k)).ok_or_else(|| invalid("The provided starting key is invalid"))?;
                wheres.push_str(&format!(" AND (x.ir, x.h, x.r) {sign} (?, ?, ?)"));
                values.extend([ir, h, r]);
            }
        }
    }
    let sql = match &index {
        None => format!("SELECT i.doc FROM items i WHERE {wheres} ORDER BY {order}"),
        Some(_) => format!("SELECT i.doc FROM index_items x JOIN items i ON i.tbl = x.tbl AND i.h = x.h AND i.r = x.r WHERE {wheres} ORDER BY {order}"),
    };
    page(tx, input, &table, index.as_ref(), &sql, values)
}

fn scan(tx: &Transaction<'_>, input: &Value) -> Done {
    let table = Table::load(tx, &input["TableName"])?;
    if !input["IndexName"].is_null() || !input["Segment"].is_null() {
        return Err(invalid("a scan here is of a whole table"));
    }
    let mut values = vec![table.name.clone()];
    let mut start = "";
    if !input["ExclusiveStartKey"].is_null() {
        let (h, r) = table.key(&input["ExclusiveStartKey"])?;
        start = " AND (i.h, i.r) > (?, ?)";
        values.extend([h, r]);
    }
    page(tx, input, &table, None, &format!("SELECT i.doc FROM items i WHERE i.tbl = ?{start} ORDER BY i.h, i.r"), values)
}

/// One page of a query or scan.
fn page(tx: &Transaction<'_>, input: &Value, table: &Table, index: Option<&Index>, sql: &str, values: Vec<String>) -> Done {
    let filter = input["FilterExpression"].as_str().map(|f| expression::condition(f, &given(input))).transpose().map_err(|e| invalid(format!("Invalid FilterExpression: {e}")))?;
    let limit = input["Limit"].as_u64().unwrap_or(u64::MAX);
    if limit == 0 {
        return Err(invalid("Limit must be at least 1"));
    }
    let mut statement = tx.prepare_cached(sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let (mut items, mut scanned, mut bytes, mut last) = (Vec::new(), 0, 0, None);
    let mut more = false;
    while let Some(row) = rows.next()? {
        if scanned == limit || bytes >= PAGE_BYTES {
            more = true;
            break;
        }
        let doc = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
        scanned += 1;
        bytes += doc.len();
        let mut item = parse(doc)?;
        let names: Vec<&String> = table.keys.names().chain(index.iter().flat_map(|i| i.keys.names())).collect();
        last = Some(names.iter().filter_map(|n| Some(((*n).clone(), item.get(*n)?.clone()))).collect::<Item>());
        if let Some(only) = index.and_then(|i| i.only.as_ref()) {
            item.retain(|name, _| only.contains(name) || names.contains(&name));
        }
        if filter.as_ref().is_none_or(|f| f.holds(&item)) {
            items.push(projected(input, item)?);
        }
    }
    let mut out = json!({"Count": items.len(), "ScannedCount": scanned});
    if input["Select"] != "COUNT" {
        out["Items"] = json!(items);
    }
    // DynamoDB also says so when the limit was reached at the very end: callers ask once more.
    if let Some(last) = last.filter(|_| more || scanned == limit) {
        out["LastEvaluatedKey"] = Value::Object(last);
    }
    Ok(out)
}

fn create_table(tx: &Transaction<'_>, input: &Value) -> Done {
    let table = Table::of(input).ok_or_else(|| invalid("the table's description lacks something"))?;
    if tx.execute("INSERT INTO tables (name, spec) VALUES (?1, ?2) ON CONFLICT DO NOTHING", params![table.name, input.to_string()])? == 0 {
        return Err(Refusal::new("ResourceInUseException", format!("Table already exists: {}", table.name)));
    }
    Ok(json!({"TableDescription": describe(tx, &table)?}))
}

fn delete_table(tx: &Transaction<'_>, input: &Value) -> Done {
    let table = Table::load(tx, &input["TableName"])?;
    let description = describe(tx, &table)?;
    for sql in ["DELETE FROM index_items WHERE tbl = ?1", "DELETE FROM items WHERE tbl = ?1", "DELETE FROM tables WHERE name = ?1"] {
        tx.execute(sql, [&table.name])?;
    }
    Ok(json!({"TableDescription": description}))
}

fn describe_table(tx: &Transaction<'_>, input: &Value) -> Done {
    Ok(json!({"Table": describe(tx, &Table::load(tx, &input["TableName"])?)?}))
}

fn describe(tx: &Transaction<'_>, table: &Table) -> Done {
    let (count, bytes): (i64, i64) = tx.query_row("SELECT count(*), coalesce(sum(length(doc)), 0) FROM items WHERE tbl = ?1", [&table.name], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let indexes: Vec<Value> = table.indexes.iter().map(|i| json!({"IndexName": i.name, "KeySchema": i.keys.schema(), "IndexStatus": "ACTIVE", "IndexSizeBytes": 0})).collect();
    let mut out = json!({"TableName": table.name, "TableStatus": "ACTIVE", "KeySchema": table.keys.schema(), "ItemCount": count, "TableSizeBytes": bytes});
    if !indexes.is_empty() {
        out["GlobalSecondaryIndexes"] = json!(indexes);
    }
    Ok(out)
}

fn update_ttl(tx: &Transaction<'_>, input: &Value) -> Done {
    let table = Table::load(tx, &input["TableName"])?;
    let ttl = &input["TimeToLiveSpecification"];
    let name = if ttl["Enabled"] == true { ttl["AttributeName"].clone() } else { Value::Null };
    tx.execute("UPDATE tables SET spec = json_set(spec, '$.TimeToLive', ?2) WHERE name = ?1", params![table.name, name.as_str()])?;
    Ok(json!({"TimeToLiveSpecification": ttl}))
}

/// Remove items whose time has passed, at `now` (Unix seconds). Returns how many.
pub fn expire(tx: &Transaction<'_>, now: i64) -> Result<usize, Refusal> {
    let specs = tx.prepare("SELECT spec FROM tables")?.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    let mut removed = 0;
    for table in specs.iter().filter_map(|s| Table::of(&serde_json::from_str(s).ok()?)) {
        let Some(ttl) = &table.ttl else { continue };
        let path = format!("$.\"{ttl}\".N");
        let gone = tx
            .prepare("SELECT h, r FROM items WHERE tbl = ?1 AND CAST(json_extract(doc, ?2) AS INTEGER) < ?3")?
            .query_map(params![table.name, path, now], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()?;
        for key in &gone {
            set(tx, &table, key, None)?;
        }
        removed += gone.len();
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_after_a_prefix_is_after_all_that_start_with_it() {
        assert_eq!(after("run/").as_deref(), Some("run0"));
        assert_eq!(after("a\u{D7FF}").as_deref(), Some("a\u{E000}"));
        assert_eq!(after("a\u{10FFFF}").as_deref(), Some("b"));
        assert_eq!(after("\u{10FFFF}"), None);
        assert_eq!(after(""), None);
    }

    #[test]
    fn a_number_is_one_key_however_it_is_written() {
        let key = |v: Value| text(&v);
        assert_eq!(key(json!({"N": "7"})), key(json!({"N": "007"})));
        assert_ne!(key(json!({"N": "7"})), key(json!({"N": "70"})));
        assert_eq!(key(json!({"BOOL": true})), None);
    }
}
