//! A project's queue messages that were given up on: the router keeps each one in the queues
//! bucket when its consumer's `maxDeliveries` ran out or its retention ended
//! (`forkrail_common::queue::GaveUp`, router `queue.rs`). The dashboard lists a topic's, with a
//! look at each, and sends them again: each goes back on the line to the consumer that gave up on
//! it, its tries reset, and leaves the bucket. Kept 7 days ([`q::GAVE_UP_DAYS`]); the bucket's own
//! expiry takes the rest.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use forkrail_common::queue::{self as q, GaveUp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::deploy::{Ctx, check_project};
use crate::state::{now_ms, s3_error};

/// Messages a listing shows: the newest.
const LIST_MAX: i32 = 50;
/// Messages one ask sends again.
const RESEND_MAX: usize = 1_000;
/// Bytes of a message a listing shows.
const PREVIEW_BYTES: usize = 2_048;
/// A body kept apart in the bucket (`queue/<project>/<id>`) goes a day after the longest retention.
const BODY_KEPT_MS: u64 = 8 * 24 * 3600 * 1000;
const DAY_MS: u64 = 24 * 3600 * 1000;

/// What the dashboard asks of a project's given-up messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QueuesOp {
    /// A topic's newest messages given up on in the last 7 days, with a look at each.
    GaveUp { project: String, topic: String },
    /// These back on the line (`refs` from `GaveUp`), each to the consumer that gave up on it.
    Resend { project: String, topic: String, refs: Vec<String> },
}

impl QueuesOp {
    pub fn name(&self) -> &'static str {
        match self {
            QueuesOp::GaveUp { .. } => "gave_up",
            QueuesOp::Resend { .. } => "resend",
        }
    }

    pub fn changes(&self) -> bool {
        matches!(self, QueuesOp::Resend { .. })
    }

    pub fn project(&self) -> &str {
        match self {
            QueuesOp::GaveUp { project, .. } | QueuesOp::Resend { project, .. } => project,
        }
    }

    pub fn topic(&self) -> &str {
        match self {
            QueuesOp::GaveUp { topic, .. } | QueuesOp::Resend { topic, .. } => topic,
        }
    }
}

pub async fn run(ctx: &Ctx, op: QueuesOp, actor: Option<&str>) -> Result<Value> {
    check_project(op.project())?;
    if !q::valid_topic(op.topic()) {
        bail!("{:?} isn't a topic name", op.topic());
    }
    match op {
        QueuesOp::GaveUp { project, topic } => list(ctx, &project, &topic).await,
        QueuesOp::Resend { project, topic, refs } => resend(ctx, &project, &topic, &refs, actor).await,
    }
}

/// A message given up on, as the dashboard shows it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    /// What `Resend` takes.
    #[serde(rename = "ref")]
    reference: String,
    id: String,
    group: String,
    attempts: u32,
    why: String,
    error: String,
    at: u64,
    expires_at: u64,
    bytes: u64,
    preview: String,
}

async fn list(ctx: &Ctx, project: &str, topic: &str) -> Result<Value> {
    let s3 = ctx.s3_in(&ctx.install.home_region);
    let bucket = ctx.install.queue_bucket();
    let prefix = q::gave_up_prefix(project, topic);
    let listed = s3.list_objects_v2().bucket(&bucket).prefix(&prefix).max_keys(LIST_MAX).send().await.map_err(|e| anyhow::anyhow!("listing messages given up on: {}", s3_error(&e)))?;
    let now = now_ms();
    let keys: Vec<String> = listed
        .contents()
        .iter()
        .filter_map(|o| o.key())
        .filter(|k| q::gave_up_of_key(k).is_some_and(|(_, at)| at + q::GAVE_UP_DAYS * DAY_MS > now))
        .map(str::to_owned)
        .collect();
    let reads = keys.iter().map(|key| {
        let s3 = s3.clone();
        let bucket = bucket.clone();
        async move {
            let record = read(&s3, &bucket, key).await.ok()?;
            let preview = match (&record.env.b, &record.env.s) {
                (Some(b), _) => STANDARD.decode(b).map(|body| text(&body)).unwrap_or_default(),
                (None, Some(body)) => s3.get_object().bucket(&bucket).key(body).range(format!("bytes=0-{}", PREVIEW_BYTES - 1)).send().await.ok()?.body.collect().await.map(|b| text(&b.into_bytes())).unwrap_or_default(),
                (None, None) => String::new(),
            };
            Some(listing(key, record, preview))
        }
    });
    let messages: Vec<Listed> = futures_util::future::join_all(reads).await.into_iter().flatten().collect();
    Ok(json!({ "messages": messages, "more": listed.is_truncated().unwrap_or(false) }))
}

fn listing(key: &str, record: GaveUp, preview: String) -> Listed {
    let kept = record.at + q::GAVE_UP_DAYS * DAY_MS;
    // A body kept apart goes with the bucket's expiry, which may come first.
    let expires_at = if record.env.s.is_some() { kept.min(record.env.at + BODY_KEPT_MS) } else { kept };
    Listed {
        reference: key.rsplit('/').next().unwrap_or(key).to_owned(),
        id: record.env.i,
        group: record.env.g,
        attempts: record.attempts,
        why: record.why,
        error: record.error,
        at: record.at,
        expires_at,
        bytes: record.env.len,
        preview,
    }
}

/// The first bytes of a body as text, or what it is when it isn't.
fn text(body: &[u8]) -> String {
    let head = &body[..body.len().min(PREVIEW_BYTES)];
    match std::str::from_utf8(head) {
        Ok(s) => s.to_owned(),
        // Cut inside a character: what came before it.
        Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => String::from_utf8_lossy(&head[..e.valid_up_to()]).into_owned(),
        Err(_) => String::new(),
    }
}

async fn read(s3: &aws_sdk_s3::Client, bucket: &str, key: &str) -> Result<GaveUp> {
    let out = s3.get_object().bucket(bucket).key(key).send().await.map_err(|e| anyhow::anyhow!("{}", s3_error(&e)))?;
    let bytes = out.body.collect().await.context("reading a message given up on")?.into_bytes();
    serde_json::from_slice(&bytes).context("a message given up on that can't be read")
}

/// Whether `reference` names a message given up on (`gave_up_key`'s last part).
fn valid_ref(reference: &str) -> bool {
    let mut parts = reference.splitn(3, '-');
    let (Some(clock), Some(id), Some(group)) = (parts.next(), parts.next(), parts.next()) else { return false };
    clock.len() == 13
        && clock.bytes().all(|b| b.is_ascii_digit())
        && id.len() == 30
        && id.starts_with("msg_")
        && id[4..].bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && group.len() == 16
        && group.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The copy that goes back on the line: its tries reset, and its retention again from now, but no
/// longer than a body kept apart lasts. None when that's already too near.
fn again(record: &GaveUp, now: u64) -> Option<q::Envelope> {
    let mut env = record.env.clone();
    let retention = env.exp.saturating_sub(env.at).clamp(q::MIN_RETENTION_S * 1000, q::MAX_RETENTION_S * 1000);
    env.exp = now + retention;
    if env.s.is_some() {
        env.exp = env.exp.min(env.at + BODY_KEPT_MS);
    }
    if env.exp < now + q::MIN_RETENTION_S * 1000 {
        return None;
    }
    env.nb = 0;
    env.n = 0;
    env.h = 0;
    Some(env)
}

async fn resend(ctx: &Ctx, project: &str, topic: &str, refs: &[String], actor: Option<&str>) -> Result<Value> {
    if refs.is_empty() || refs.len() > RESEND_MAX {
        bail!("refs: 1 to {RESEND_MAX} messages");
    }
    if let Some(bad) = refs.iter().find(|r| !valid_ref(r)) {
        bail!("{bad:?} isn't a message given up on");
    }
    let s3 = ctx.s3_in(&ctx.install.home_region);
    let sqs = crate::schedules::sqs(ctx);
    let bucket = ctx.install.queue_bucket();
    let url = ctx.install.queue_url();
    let prefix = q::gave_up_prefix(project, topic);
    let (mut sent, mut gone) = (0usize, Vec::new());
    for reference in refs {
        let key = format!("{prefix}{reference}");
        let Ok(record) = read(&s3, &bucket, &key).await else {
            gone.push(reference.clone());
            continue;
        };
        // The key is the project's and topic's; what it holds must be too.
        if record.env.p != project || record.env.t != topic {
            bail!("a message given up on that isn't {project}'s {topic}");
        }
        // A body kept apart that the bucket's expiry took, or soon takes, can't be delivered.
        let env = match again(&record, now_ms()) {
            Some(env) => env,
            None => {
                let _ = s3.delete_object().bucket(&bucket).key(&key).send().await;
                gone.push(reference.clone());
                continue;
            }
        };
        if let Some(body) = &env.s
            && s3.head_object().bucket(&bucket).key(body).send().await.is_err()
        {
            let _ = s3.delete_object().bucket(&bucket).key(&key).send().await;
            gone.push(reference.clone());
            continue;
        }
        sqs.send_message()
            .queue_url(&url)
            .message_body(env.json())
            .message_group_id(env.group())
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("sending {} again: {}", env.i, aws_sdk_sqs::error::DisplayErrorContext(&e)))?;
        s3.delete_object().bucket(&bucket).key(&key).send().await.map_err(|e| anyhow::anyhow!("{}", s3_error(&e)))?;
        sent += 1;
    }
    if let Some(actor) = actor {
        eprintln!("{sent} message(s) of {project}'s {topic} sent again by {actor}");
    }
    Ok(json!({ "sent": sent, "gone": gone }))
}

/// Removes `project`'s messages given up on, every topic's: a deleted project's are no one's to
/// send again, and a new project of its name would list them. Its bodies kept apart
/// (`queue/<project>/<id>`) go with the bucket's own expiry. How many went; nothing on an install
/// without the bucket.
pub async fn forget(ctx: &Ctx, project: &str) -> Result<usize> {
    forget_in(&ctx.s3_in(&ctx.install.home_region), &ctx.install.queue_bucket(), project).await
}

async fn forget_in(s3: &aws_sdk_s3::Client, bucket: &str, project: &str) -> Result<usize> {
    use aws_sdk_s3::types::{Delete, ObjectIdentifier};
    check_project(project)?;
    let prefix = q::gave_up_root(project);
    let mut gone = 0;
    let mut from: Option<String> = None;
    loop {
        let listed = match s3.list_objects_v2().bucket(bucket).prefix(&prefix).set_continuation_token(from.take()).send().await {
            Ok(listed) => listed,
            Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_bucket()) => return Ok(gone),
            Err(e) => bail!("listing its messages given up on: {}", s3_error(&e)),
        };
        let ids = listed.contents().iter().filter_map(|o| o.key()).map(|key| ObjectIdentifier::builder().key(key).build()).collect::<Result<Vec<_>, _>>()?;
        if !ids.is_empty() {
            let count = ids.len();
            let delete = Delete::builder().set_objects(Some(ids)).quiet(true).build()?;
            let out = s3.delete_objects().bucket(bucket).delete(delete).send().await.map_err(|e| anyhow::anyhow!("removing its messages given up on: {}", s3_error(&e)))?;
            if let Some(err) = out.errors().first() {
                bail!("removing its messages given up on: {}: {}", err.key().unwrap_or("?"), err.message().unwrap_or("not removed"));
            }
            gone += count;
        }
        match listed.next_continuation_token() {
            Some(token) if listed.is_truncated() == Some(true) => from = Some(token.to_owned()),
            _ => return Ok(gone),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(at: u64, exp: u64) -> GaveUp {
        GaveUp {
            env: q::Envelope { v: 1, p: "shop".into(), d: "dpl1".into(), t: "orders".into(), g: "/api/q".into(), i: q::message_id(at), ct: String::new(), at, exp, nb: 5, n: 3, h: 2, b: Some(STANDARD.encode("{\"order\":7}")), s: None, len: 11 },
            at: at + 1000,
            attempts: 3,
            why: "gave_up".into(),
            error: "maxDeliveries reached; the last answer was 500".into(),
        }
    }

    #[test]
    fn refs_are_keys_of_gave_up() {
        let r = record(1_798_000_000_000, 1_798_086_400_000);
        let key = q::gave_up_key("shop", "orders", &r.env.i, &r.env.g, r.at);
        let reference = key.rsplit('/').next().unwrap();
        assert!(valid_ref(reference), "{reference}");
        assert!(!valid_ref("../x"));
        assert!(!valid_ref(&reference.replace("msg_", "msg/")));
        assert!(!valid_ref(&format!("{reference}/..")));
    }

    #[test]
    fn sent_again_starts_over() {
        let r = record(1_798_000_000_000, 1_798_086_400_000);
        let env = again(&r, 1_799_000_000_000).unwrap();
        assert_eq!((env.n, env.h, env.nb), (0, 0, 0));
        assert_eq!(env.exp, 1_799_000_000_000 + 86_400_000);
        assert_eq!((env.i.as_str(), env.g.as_str(), env.group().as_str()), (r.env.i.as_str(), "/api/q", "p-shop"));
        // A body kept apart lasts 8 days from the send: no longer than that.
        let mut apart = r.clone();
        apart.env.b = None;
        apart.env.s = Some("queue/shop/x".into());
        assert_eq!(again(&apart, r.env.at + 2 * DAY_MS).unwrap().exp, r.env.at + 3 * DAY_MS);
        assert_eq!(again(&apart, r.env.at + BODY_KEPT_MS), None);
        let listed = listing("queue/shop/gave-up/6f7264657273/abc", r, "{\"order\":7}".into());
        assert_eq!(listed.reference, "abc");
        assert_eq!(listed.expires_at, 1_798_000_001_000 + 7 * DAY_MS);
    }

    #[test]
    fn previews_are_text() {
        assert_eq!(text(b"hello"), "hello");
        assert_eq!(text(&[0xff, 0xfe, 0x00]), "");
        let long = "é".repeat(PREVIEW_BYTES);
        assert!(text(long.as_bytes()).len() <= PREVIEW_BYTES);
    }

    /// Against a stand-in AWS, as workflows.rs's e2e test has it:
    ///
    ///   moto_server -p 5055
    ///   AWS_ENDPOINT_URL=http://localhost:5055 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
    ///   AWS_REGION=us-east-1 cargo test -p forkrail-cli --lib queues_e2e -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs a stand-in AWS: moto_server on localhost:5055 (see its comment)"]
    async fn queues_e2e_a_deleted_projects_messages_given_up_on_go_and_nothing_else() {
        let aws = aws_config::defaults(aws_config::BehaviorVersion::latest()).load().await;
        let s3 = aws_sdk_s3::Client::from_conf(aws_sdk_s3::config::Builder::from(&aws).force_path_style(true).build());
        let bucket = "forkrail-queue-123456789012-us-east-1".to_owned();
        let forget = |project: &'static str| forget_in(&s3, &bucket, project);
        // No bucket yet: nothing to do.
        assert_eq!(forget("shop").await.unwrap(), 0);
        s3.create_bucket().bucket(&bucket).send().await.unwrap();
        let put = async |key: String| {
            s3.put_object().bucket(&bucket).key(key).body(b"{}".to_vec().into()).send().await.unwrap();
        };
        for p in ["shop", "shop-2"] {
            for (topic, n) in [("orders", 3), ("mail/out", 2)] {
                for i in 0..n {
                    put(q::gave_up_key(p, topic, &q::message_id(1_797_972_000_000 + i), "g", 1_797_972_100_000 + i)).await;
                }
            }
            put(format!("queue/{p}/msg_body")).await;
        }
        assert_eq!(forget("shop").await.unwrap(), 5);
        let mut left: Vec<String> = s3.list_objects_v2().bucket(&bucket).send().await.unwrap().contents().iter().filter_map(|o| o.key()).map(str::to_owned).collect();
        left.sort();
        // Its bodies wait for the bucket's expiry; the other project's are untouched.
        assert_eq!(left.iter().filter(|k| k.starts_with("queue/shop/")).collect::<Vec<_>>(), ["queue/shop/msg_body"]);
        assert_eq!(left.iter().filter(|k| k.starts_with("queue/shop-2/")).count(), 6);
        assert_eq!(forget("shop").await.unwrap(), 0);
    }
}
