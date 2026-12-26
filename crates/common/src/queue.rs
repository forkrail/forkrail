//! Queues: `@vercel/queue`'s messages for apps that use it, unchanged.
//!
//! How a message goes:
//!
//! - **Consumers.** The build reads them from `vercel.json`'s `functions.<file>.experimentalTriggers`
//!   and from a Build Output function's `.vc-config.json` (`experimentalTriggers`): each trigger of
//!   type `queue/v2beta` is a [`Consumer`] in the deployment's record and routing-table entry, with
//!   the route the router posts deliveries to.
//! - **The app's calls.** The queue client calls `https://<region>.vercel-queue.com/api/v3/topic/…`.
//!   The runtime's shim sends those calls to the runtime instead, which passes each one to the
//!   router over the tunnel as the live worker ([`DIAL_PREFIX`]), so a send is always the worker's
//!   own project's, and its deployment's. The token the client sends is never read.
//! - **Delivery.** The router puts the message on the platform's line once for each consumer of the
//!   topic, and posts it to the consumer's route as Vercel does, with the `ce-*` headers
//!   `handleCallback` reads ([`delivery_headers`]), from its own loopback listener as it does a
//!   schedule's run. The app acknowledges it, extends its lease or asks for a retry with the
//!   receipt handle it was given, again through the router.
//!
//! Shared by the CLI (consumers from the build), the runtime (the API's host) and the router
//! (names, topics, headers).

use serde::{Deserialize, Serialize};

/// The first line of a connection a runtime opens to the router for one of its app's queue calls:
/// `FORKRAIL-QUEUE/1 <worker id> <token>`. After the ack, the connection carries the call as
/// HTTP/1.1, and the router answers it as the queue service would.
pub const DIAL_PREFIX: &str = "FORKRAIL-QUEUE/1";
/// The queue service's hosts, `<region>.vercel-queue.com`: the calls the shim sends to the runtime.
pub const API_HOST_SUFFIX: &str = ".vercel-queue.com";
/// The platform's line, its bucket and its table (deploy/install/queues.yaml): all named so.
pub const LINE: &str = "forkrail-queue";
/// Workflows' DynamoDB table (deploy/install/queues.yaml, the router's `workflow.rs`), in the home
/// region.
pub const WORKFLOW_TABLE: &str = "forkrail-workflows";

/// The partition of Workflows' table that lists a project's runs still going, each by its run id
/// with the deployment it runs on as its value: so the deployment is kept while a run waits on it
/// (control's retention). The router adds a run as it starts and takes it off as it ends.
pub fn waiting_runs(project: &str) -> String {
    format!("{project}/waiting")
}
/// Every call's path starts so: `/api/v3/topic/<topic>[/…]`.
pub const API_PREFIX: &str = "/api/v3/topic/";
/// The trigger type this reads (`@vercel/queue` 0.10 and later).
pub const TRIGGER_TYPE: &str = "queue/v2beta";
/// The CloudEvent type of a push delivery, binary mode.
pub const EVENT_TYPE: &str = "com.vercel.queue.v2beta";
/// Most consumers a deployment may have.
pub const MAX_CONSUMERS: usize = 100;
/// Longest topic name and consumer group name, in bytes.
pub const MAX_TOPIC: usize = 256;
pub const MAX_GROUP: usize = 256;

/// How long a message is kept when the sender doesn't say (`Vqs-Retention-Seconds`), and the
/// bounds of what it may say: a minute to 7 days, as Vercel's.
pub const DEFAULT_RETENTION_S: u64 = 24 * 3600;
pub const MIN_RETENTION_S: u64 = 60;
pub const MAX_RETENTION_S: u64 = 7 * 24 * 3600;
/// Longest delay a send may ask for (`Vqs-Delay-Seconds`): no later than its retention, 7 days at
/// most.
pub const MAX_DELAY_S: u64 = MAX_RETENTION_S;
/// A lease (visibility timeout): what a receive or a lease change may ask for, in seconds.
pub const MAX_LEASE_S: u64 = 3600;
/// A delivery's lease when nothing else says: the route has this long before the message may go
/// again, and `handleCallback` extends it while the handler runs.
pub const DELIVERY_LEASE_S: u64 = 300;
/// Retry delay when the trigger sets none (`retryAfterSeconds`), as Vercel's.
pub const DEFAULT_RETRY_AFTER_S: u32 = 60;
/// A message's body, at most (Vercel's limit).
pub const MAX_MESSAGE_BYTES: u64 = 100 * 1024 * 1024;
/// Messages in one batch send, at most.
pub const MAX_BATCH: usize = 100;
/// Messages in one receive, at most.
pub const MAX_RECEIVE: u32 = 10;
/// The unit sends and receives are counted in: every started 4 KiB of a body is one operation, as
/// Vercel counts them.
pub const OPERATION_BYTES: u64 = 4096;

/// One consumer of a deployment: a route that `queue/v2beta` messages of matching topics are
/// posted to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consumer {
    /// The route deliveries are posted to: a path with no query (`/api/queue/orders`).
    pub path: String,
    /// The consumer group (`ce-vqsconsumergroup`): the trigger's own `consumer`, else Vercel's name
    /// for the function's file ([`group_of_file`]).
    pub group: String,
    /// A topic, or a prefix ending in `*` (`orders-*`).
    pub topic: String,
    /// The file the trigger was set on, as written, for the dashboard and the logs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    /// Seconds before a failed delivery is tried again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u32>,
    /// Seconds before a message's first delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_s: Option<u32>,
    /// Deliveries before a message is given up on; none tries until the message expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deliveries: Option<u32>,
    /// Deliveries running at once, at most; none for no limit but the deployment's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
}

impl Consumer {
    /// Whether it takes messages of `topic`.
    pub fn takes(&self, topic: &str) -> bool {
        topic_matches(&self.topic, topic)
    }

    pub fn retry_after_s(&self) -> u32 {
        self.retry_after_s.unwrap_or(DEFAULT_RETRY_AFTER_S)
    }
}

/// A `queue/v2beta` trigger as `vercel.json` and `.vc-config.json` write it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trigger {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub consumer: Option<String>,
    #[serde(default)]
    pub retry_after_seconds: Option<f64>,
    #[serde(default)]
    pub initial_delay_seconds: Option<f64>,
    #[serde(default)]
    pub max_deliveries: Option<f64>,
    #[serde(default)]
    pub max_concurrency: Option<f64>,
}

/// The consumers of one function's `experimentalTriggers`, for the route at `path`, from the file
/// `file` (its key in `functions`, or its path in the Build Output). Triggers of other types are
/// skipped, and named in the second list so the build can say so.
pub fn consumers_of(triggers: &serde_json::Value, file: &str, path: &str) -> Result<(Vec<Consumer>, Vec<String>), String> {
    let Some(list) = triggers.as_array() else {
        return Err(format!("{file}: experimentalTriggers must be a list"));
    };
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for value in list {
        let trigger: Trigger = serde_json::from_value(value.clone()).map_err(|e| format!("{file}: a trigger that isn't one: {e}"))?;
        if trigger.kind != TRIGGER_TYPE {
            skipped.push(if trigger.kind.is_empty() { "(no type)".to_owned() } else { trigger.kind });
            continue;
        }
        if !valid_topic_pattern(&trigger.topic) {
            return Err(format!("{file}: topic {:?}: use 1-{MAX_TOPIC} characters with no spaces; a `*` only at the end", trigger.topic));
        }
        let group = match trigger.consumer.as_deref() {
            Some(name) if valid_group(name) => name.to_owned(),
            Some(name) => return Err(format!("{file}: consumer {name:?}: use 1-{MAX_GROUP} of A-Z, a-z, 0-9, _ and -")),
            None => group_of_file(file),
        };
        let seconds = |what: &str, v: Option<f64>, max: u32| -> Result<Option<u32>, String> {
            match v {
                None => Ok(None),
                Some(v) if v.is_finite() && v >= 0.0 && v <= f64::from(max) => Ok(Some(v.round() as u32)),
                Some(v) => Err(format!("{file}: {what} {v}: use 0-{max}")),
            }
        };
        let count = |what: &str, v: Option<f64>| -> Result<Option<u32>, String> {
            match v {
                None => Ok(None),
                Some(v) if v.is_finite() && v >= 1.0 && v <= 10_000.0 && v.fract() == 0.0 => Ok(Some(v as u32)),
                Some(v) => Err(format!("{file}: {what} {v}: use a whole number from 1 to 10000")),
            }
        };
        out.push(Consumer {
            path: path.to_owned(),
            group,
            topic: trigger.topic,
            file: file.to_owned(),
            retry_after_s: seconds("retryAfterSeconds", trigger.retry_after_seconds, MAX_LEASE_S as u32 * 12)?,
            initial_delay_s: seconds("initialDelaySeconds", trigger.initial_delay_seconds, MAX_DELAY_S as u32)?,
            max_deliveries: count("maxDeliveries", trigger.max_deliveries)?,
            max_concurrency: count("maxConcurrency", trigger.max_concurrency)?,
        });
    }
    Ok((out, skipped))
}

/// Check a deployment's consumers together: few enough, and no two with the same group taking the
/// same topic pattern (one group would get each message twice).
pub fn check(consumers: &[Consumer]) -> Result<(), String> {
    if consumers.len() > MAX_CONSUMERS {
        return Err(format!("{} queue consumers: a deployment may have at most {MAX_CONSUMERS}", consumers.len()));
    }
    for (i, a) in consumers.iter().enumerate() {
        if let Some(b) = consumers[..i].iter().find(|b| b.group == a.group && b.topic == a.topic) {
            return Err(format!("queue consumer {:?} on topic {:?} is set twice ({} and {})", a.group, a.topic, b.file, a.file));
        }
    }
    Ok(())
}

/// Vercel's consumer group for a function's file (`app/api/queue/route.ts` →
/// `app_Sapi_Squeue_Sroute_Dts`): `_` doubled, `/` as `_S`, `.` as `_D`, letters, digits and `-`
/// kept, anything else `_` and its code in two or more hex digits.
pub fn group_of_file(file: &str) -> String {
    let mut out = String::new();
    for c in file.chars() {
        match c {
            '_' => out.push_str("__"),
            '/' => out.push_str("_S"),
            '.' => out.push_str("_D"),
            c if c.is_ascii_alphanumeric() || c == '-' => out.push(c),
            c => out.push_str(&format!("_{:02X}", c as u32)),
        }
    }
    out
}

/// The route of a framework's file, as `@vercel/queue` finds it in development: `app/`, `pages/`,
/// `server/` and `routes/` (each also under `src/`) are the root, and `route.ts`, `+server.ts` or
/// the extension come off (`src/app/api/queue/route.ts` → `/api/queue`).
pub fn path_of_file(file: &str) -> String {
    let mut path = file.trim_start_matches("./").to_owned();
    for root in ["src/app/", "src/pages/", "src/server/", "src/routes/", "app/", "pages/", "server/", "routes/"] {
        if let Some(rest) = path.strip_prefix(root) {
            path = format!("/{rest}");
            break;
        }
    }
    const EXTENSIONS: [&str; 6] = ["ts", "mts", "js", "mjs", "tsx", "jsx"];
    let mut stripped = false;
    for stem in ["/route.", "/+server."] {
        if let Some(at) = path.rfind(stem)
            && EXTENSIONS.contains(&&path[at + stem.len()..])
        {
            path.truncate(at);
            stripped = true;
            break;
        }
    }
    if !stripped
        && let Some(at) = path.rfind('.')
        && !path[at..].contains('/')
        && EXTENSIONS.contains(&&path[at + 1..])
    {
        path.truncate(at);
    }
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    path
}

/// Whether `topic` is a topic a message may be sent to.
pub fn valid_topic(topic: &str) -> bool {
    !topic.is_empty() && topic.len() <= MAX_TOPIC && topic.bytes().all(|b| b.is_ascii_graphic() && b != b'*')
}

/// Whether `pattern` is a topic or a prefix ending in `*`.
pub fn valid_topic_pattern(pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => prefix.is_empty() || valid_topic(prefix),
        None => valid_topic(pattern),
    }
}

/// Whether `name` is a consumer group: `[A-Za-z0-9_-]+`.
pub fn valid_group(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_GROUP && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether `pattern` (a topic, or a prefix ending in `*`) takes `topic`.
pub fn topic_matches(pattern: &str, topic: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => topic.starts_with(prefix),
        None => pattern == topic,
    }
}

/// Operations a body of `bytes` counts as: one per started 4 KiB, at least one.
pub fn operations(bytes: u64) -> u64 {
    bytes.div_ceil(OPERATION_BYTES).max(1)
}

/// Vercel's region name for an AWS region, as `ce-vqsregion` and the client's host carry it
/// (`/^[a-z]{2,5}[0-9]{1,2}$/`).
pub fn region_code(aws_region: &str) -> &'static str {
    crate::vercel_region(aws_region).unwrap_or("iad1")
}

/// What a delivery says about its message, as `ce-*` headers (CloudEvents binary mode, as
/// `handleCallback` reads them).
pub struct Delivery<'a> {
    pub topic: &'a str,
    pub group: &'a str,
    pub message_id: &'a str,
    pub receipt_handle: &'a str,
    pub delivery_count: u32,
    /// RFC 3339.
    pub created_at: &'a str,
    pub expires_at: &'a str,
    pub visibility_deadline: &'a str,
    pub region: &'a str,
}

/// A delivery's headers, in order.
pub fn delivery_headers(d: &Delivery<'_>) -> Vec<(&'static str, String)> {
    vec![
        ("ce-specversion", "1.0".to_owned()),
        ("ce-type", EVENT_TYPE.to_owned()),
        ("ce-source", format!("/topic/{}/consumer/{}", d.topic, d.group)),
        ("ce-id", d.message_id.to_owned()),
        ("ce-vqsqueuename", d.topic.to_owned()),
        ("ce-vqsconsumergroup", d.group.to_owned()),
        ("ce-vqsmessageid", d.message_id.to_owned()),
        ("ce-vqsregion", d.region.to_owned()),
        ("ce-vqsreceipthandle", d.receipt_handle.to_owned()),
        ("ce-vqsdeliverycount", d.delivery_count.to_string()),
        ("ce-vqscreatedat", d.created_at.to_owned()),
        ("ce-vqsexpiresat", d.expires_at.to_owned()),
        ("ce-vqsvisibilitydeadline", d.visibility_deadline.to_owned()),
    ]
}

/// Whether a request header is one a delivery sets: a visitor's are taken off requests to a
/// consumer's route, so only the router can deliver to it.
pub fn is_delivery_header(name: &str) -> bool {
    let name = name.as_bytes();
    name.len() > 3 && name[..3].eq_ignore_ascii_case(b"ce-")
}

/// A message id: `msg_` and 26 characters of Crockford base32, time first, so ids sort by when
/// they were made (a ULID's layout).
pub fn message_id(unix_ms: u64) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut random = [0u8; 10];
    getrandom::fill(&mut random).expect("the OS has randomness");
    let mut value: u128 = u128::from(unix_ms & 0xFFFF_FFFF_FFFF) << 80;
    for (i, b) in random.iter().enumerate() {
        value |= u128::from(*b) << (72 - 8 * i);
    }
    let mut out = String::with_capacity(30);
    out.push_str("msg_");
    for i in (0..26).rev() {
        out.push(ALPHABET[((value >> (5 * i)) & 31) as usize] as char);
    }
    out
}

/// A message on the line: one consumer's copy. The router puts and takes it; the control function
/// puts one back that its consumer gave up on ([`GaveUp`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u8,
    /// Project and deployment.
    pub p: String,
    pub d: String,
    /// Topic and consumer group.
    pub t: String,
    pub g: String,
    /// Message id.
    pub i: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ct: String,
    /// Made and expiring, Unix ms.
    pub at: u64,
    pub exp: u64,
    /// Not to be delivered before, Unix ms (a long delay).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub nb: u64,
    /// Deliveries made before this copy went on the line.
    #[serde(default, skip_serializing_if = "is_zero32")]
    pub n: u32,
    /// Times it went back on the line to wait for a slot.
    #[serde(default, skip_serializing_if = "is_zero32")]
    pub h: u32,
    /// The body: base64 here, or its key in the bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s: Option<String>,
    #[serde(default)]
    pub len: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_zero32(n: &u32) -> bool {
    *n == 0
}

impl Envelope {
    /// Its message group on the line: its project's, so that one project's flood waits its turn.
    pub fn group(&self) -> String {
        format!("p-{}", self.p)
    }

    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("an envelope serializes")
    }
}

/// Days a message whose consumer gave up on it is kept, to be sent again from the dashboard.
pub const GAVE_UP_DAYS: u64 = 7;
/// Largest Unix ms a gave-up key counts down from, so that a listing comes newest first.
const KEY_CLOCK: u64 = 9_999_999_999_999;

/// A message its consumer gave up on, in the bucket at [`gave_up_key`]: its copy as it was on the
/// line, why, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GaveUp {
    pub env: Envelope,
    /// Unix ms.
    pub at: u64,
    /// Deliveries made.
    pub attempts: u32,
    /// `gave_up` (its consumer's `maxDeliveries`) or `expired` (its retention ended).
    pub why: String,
    /// What the last delivery got.
    pub error: String,
}

/// Where a project's messages that were given up on are kept, every topic's.
pub fn gave_up_root(project: &str) -> String {
    format!("queue/{project}/gave-up/")
}

/// Where a project's messages of `topic` that were given up on are kept: one object each.
pub fn gave_up_prefix(project: &str, topic: &str) -> String {
    format!("{}{}/", gave_up_root(project), crate::hex(topic.as_bytes()))
}

/// The key of message `id`'s copy for `group`, given up on at `at_ms`: newest first in a listing.
pub fn gave_up_key(project: &str, topic: &str, id: &str, group: &str, at_ms: u64) -> String {
    format!("{}{:013}-{id}-{:016x}", gave_up_prefix(project, topic), KEY_CLOCK.saturating_sub(at_ms), fnv64(group.as_bytes()))
}

/// The message id and when it was given up on, from a key [`gave_up_key`] made.
pub fn gave_up_of_key(key: &str) -> Option<(&str, u64)> {
    let name = key.rsplit('/').next()?;
    let mut parts = name.splitn(3, '-');
    let clock: u64 = parts.next()?.parse().ok()?;
    let id = parts.next()?;
    parts.next()?;
    Some((id, KEY_CLOCK.checked_sub(clock)?))
}

/// FNV-1a: a short, stable name for a consumer group in a key.
fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn groups_as_vercel_names_them() {
        assert_eq!(group_of_file("app/api/queue/route.ts"), "app_Sapi_Squeue_Sroute_Dts");
        assert_eq!(group_of_file("api/my_worker.ts"), "api_Smy__worker_Dts");
        assert_eq!(group_of_file("app/[id]/route.ts"), "app_S_5Bid_5D_Sroute_Dts");
        assert!(valid_group(&group_of_file("app/(group)/x y/route.ts")));
    }

    #[test]
    fn paths_as_the_client_finds_them() {
        assert_eq!(path_of_file("app/api/queue/route.ts"), "/api/queue");
        assert_eq!(path_of_file("src/app/api/queue/route.ts"), "/api/queue");
        assert_eq!(path_of_file("pages/api/worker.ts"), "/api/worker");
        assert_eq!(path_of_file("api/worker.ts"), "/api/worker");
        assert_eq!(path_of_file("src/routes/jobs/+server.ts"), "/jobs");
        assert_eq!(path_of_file("server/api/hook.mjs"), "/api/hook");
        assert_eq!(path_of_file("api/v1.2/thing.js"), "/api/v1.2/thing");
        assert_eq!(path_of_file("api/route.py"), "/api/route.py");
    }

    #[test]
    fn topics() {
        assert!(topic_matches("orders", "orders"));
        assert!(!topic_matches("orders", "orders-eu"));
        assert!(topic_matches("orders-*", "orders-eu"));
        assert!(topic_matches("__wkf_workflow_*", "__wkf_workflow_signup"));
        assert!(topic_matches("*", "anything"));
        assert!(valid_topic_pattern("orders-*") && valid_topic_pattern("*") && !valid_topic_pattern("a*b") && !valid_topic_pattern("a b"));
        assert!(!valid_topic("") && !valid_topic(&"x".repeat(MAX_TOPIC + 1)));
    }

    #[test]
    fn consumers_from_triggers() {
        let triggers = json!([
            {"type": "queue/v2beta", "topic": "orders", "retryAfterSeconds": 30, "maxDeliveries": 5, "maxConcurrency": 2},
            {"type": "queue/v1beta", "topic": "old"},
            {"type": "queue/v2beta", "topic": "__wkf_workflow_*", "consumer": "default", "initialDelaySeconds": 0},
        ]);
        let (consumers, skipped) = consumers_of(&triggers, "app/api/orders/route.ts", "/api/orders").unwrap();
        assert_eq!(skipped, vec!["queue/v1beta".to_owned()]);
        assert_eq!(consumers.len(), 2);
        assert_eq!(consumers[0].group, "app_Sapi_Sorders_Sroute_Dts");
        assert_eq!((consumers[0].retry_after_s, consumers[0].max_deliveries, consumers[0].max_concurrency), (Some(30), Some(5), Some(2)));
        assert_eq!(consumers[1].group, "default");
        assert_eq!(consumers[1].retry_after_s(), DEFAULT_RETRY_AFTER_S);
        assert!(check(&consumers).is_ok());
        let twice = [consumers[0].clone(), consumers[0].clone()];
        assert!(check(&twice).is_err());
        assert!(consumers_of(&json!([{"type": "queue/v2beta", "topic": "a b"}]), "f", "/f").is_err());
        assert!(consumers_of(&json!([{"type": "queue/v2beta", "topic": "a", "maxConcurrency": 0}]), "f", "/f").is_err());
        assert!(consumers_of(&json!([{"type": "queue/v2beta", "topic": "a", "consumer": "no spaces"}]), "f", "/f").is_err());
        assert!(consumers_of(&json!({"type": "queue/v2beta"}), "f", "/f").is_err());
    }

    #[test]
    fn ids_sort_by_time() {
        let a = message_id(1_700_000_000_000);
        let b = message_id(1_700_000_000_001);
        assert_eq!(a.len(), 30);
        assert!(a < b, "{a} {b}");
        assert_ne!(message_id(5), message_id(5));
    }

    #[test]
    fn headers_and_units() {
        assert!(is_delivery_header("CE-Type") && is_delivery_header("ce-vqsreceipthandle") && !is_delivery_header("ce") && !is_delivery_header("cache-control"));
        assert_eq!((operations(0), operations(4096), operations(4097)), (1, 1, 2));
        let d = Delivery { topic: "t", group: "g", message_id: "m", receipt_handle: "r", delivery_count: 2, created_at: "c", expires_at: "e", visibility_deadline: "v", region: "iad1" };
        let headers = delivery_headers(&d);
        assert!(headers.iter().any(|(k, v)| *k == "ce-type" && v == EVENT_TYPE));
        assert!(headers.iter().any(|(k, v)| *k == "ce-vqsdeliverycount" && v == "2"));
    }

    #[test]
    fn gave_up_keys() {
        let id = message_id(1_798_000_000_000);
        let key = gave_up_key("shop", "orders/eu", &id, "/api/queue/orders", 1_798_000_123_456);
        assert!(key.starts_with("queue/shop/gave-up/6f72646572732f6575/"), "{key}");
        assert_eq!(gave_up_of_key(&key), Some((id.as_str(), 1_798_000_123_456)));
        // Newer sorts first; another group of the same message is another key.
        assert!(gave_up_key("shop", "orders/eu", &id, "/a", 1_798_000_200_000) < key);
        assert_ne!(gave_up_key("shop", "t", &id, "/a", 1), gave_up_key("shop", "t", &id, "/b", 1));
        assert_eq!(gave_up_of_key("queue/shop/gave-up/74/x"), None);
    }
}
