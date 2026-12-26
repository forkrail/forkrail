//! Where Queues keeps messages (`queue.rs`): the line every router takes deliveries from, the
//! bucket for bodies too big to travel on it, the table of idempotency keys, and Scheduler for
//! messages due later than the line can hold them back.
//!
//! On AWS (`FORKRAIL_QUEUE_URL` and the rest, see `main.rs`) the line is one SQS standard queue in
//! the home region, a fair queue: each message's group is its project, so one project's backlog doesn't
//! hold up the others' messages. In memory (`FORKRAIL_QUEUE=memory`) everything is this process's
//! own, for local runs and tests.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::sync::Notify;

use crate::BoxError;

/// The longest SQS holds a message back (`DelaySeconds`).
pub const MAX_DELAY_S: u64 = 900;

/// A message taken off the line: hidden from every other taker until its lease ends.
#[derive(Debug, Clone)]
pub struct Received {
    pub body: String,
    /// What gives it back or lets it go.
    pub receipt: String,
    /// Times it has been taken, this one included.
    pub receives: u32,
}

pub enum Line {
    Aws(Box<Aws>),
    Memory(Memory),
}

pub struct Aws {
    pub sqs: aws_sdk_sqs::Client,
    pub url: String,
    /// The queue's ARN, Scheduler's target.
    pub arn: String,
    pub s3: aws_sdk_s3::Client,
    pub bucket: String,
    pub dynamodb: aws_sdk_dynamodb::Client,
    pub table: String,
    pub scheduler: aws_sdk_scheduler::Client,
    /// Scheduler's group for queue messages, and the role it sends them to the queue as.
    pub group: String,
    pub role: String,
}

fn aws_error<E: std::error::Error + Send + Sync + 'static>(e: E) -> BoxError {
    format!("{}", aws_sdk_sqs::error::DisplayErrorContext(&e)).into()
}

impl Line {
    /// Put a message on the line, taken no sooner than `delay_s` from now (900 at most). `group`:
    /// its project, the fair queue's message group.
    pub async fn put(&self, body: &str, delay_s: u64, group: &str) -> Result<(), BoxError> {
        let delay_s = delay_s.min(MAX_DELAY_S);
        match self {
            Line::Aws(aws) => {
                aws.sqs
                    .send_message()
                    .queue_url(&aws.url)
                    .message_body(body)
                    .delay_seconds(delay_s as i32)
                    .message_group_id(group)
                    .send()
                    .await
                    .map_err(aws_error)?;
                Ok(())
            }
            Line::Memory(m) => {
                m.push(body.to_owned(), Instant::now() + Duration::from_secs(delay_s));
                Ok(())
            }
        }
    }

    /// Take up to `max` messages, waiting up to `wait_s` for the first, each hidden for `lease_s`.
    pub async fn take(&self, max: i32, wait_s: i32, lease_s: i32) -> Result<Vec<Received>, BoxError> {
        match self {
            Line::Aws(aws) => {
                let out = aws
                    .sqs
                    .receive_message()
                    .queue_url(&aws.url)
                    .max_number_of_messages(max.clamp(1, 10))
                    .wait_time_seconds(wait_s)
                    .visibility_timeout(lease_s)
                    .message_system_attribute_names(aws_sdk_sqs::types::MessageSystemAttributeName::ApproximateReceiveCount)
                    .send()
                    .await
                    .map_err(aws_error)?;
                Ok(out
                    .messages
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|m| {
                        let receives = m
                            .attributes()
                            .and_then(|a| a.get(&aws_sdk_sqs::types::MessageSystemAttributeName::ApproximateReceiveCount))
                            .and_then(|n| n.parse().ok())
                            .unwrap_or(1);
                        Some(Received { body: m.body?, receipt: m.receipt_handle?, receives })
                    })
                    .collect())
            }
            Line::Memory(m) => Ok(m.take(max.clamp(1, 10) as usize, Duration::from_secs(wait_s.max(0) as u64), Duration::from_secs(lease_s.max(0) as u64)).await),
        }
    }

    /// Let a message go for good.
    pub async fn done(&self, receipt: &str) -> Result<(), BoxError> {
        match self {
            Line::Aws(aws) => {
                aws.sqs.delete_message().queue_url(&aws.url).receipt_handle(receipt).send().await.map_err(aws_error)?;
                Ok(())
            }
            Line::Memory(m) => m.done(receipt),
        }
    }

    /// Hide a taken message for `secs` from now, after which it's taken again.
    pub async fn hide(&self, receipt: &str, secs: u64) -> Result<(), BoxError> {
        let secs = secs.min(12 * 3600);
        match self {
            Line::Aws(aws) => {
                aws.sqs.change_message_visibility().queue_url(&aws.url).receipt_handle(receipt).visibility_timeout(secs as i32).send().await.map_err(aws_error)?;
                Ok(())
            }
            Line::Memory(m) => m.hide(receipt, Duration::from_secs(secs)),
        }
    }

    /// Put a message on the line at `at` (Unix seconds), later than `put` can: a Scheduler
    /// schedule that runs once and deletes itself. `name` is unique to the message and its group.
    pub async fn later(&self, name: &str, at: u64, body: &str) -> Result<(), BoxError> {
        match self {
            Line::Aws(aws) => {
                use aws_sdk_scheduler::types::{ActionAfterCompletion, FlexibleTimeWindow, FlexibleTimeWindowMode, RetryPolicy, Target};
                let window = FlexibleTimeWindow::builder().mode(FlexibleTimeWindowMode::Off).build()?;
                // Scheduler retries a failed send for up to a day.
                let retry = RetryPolicy::builder().maximum_retry_attempts(185).maximum_event_age_in_seconds(86_400).build();
                let target = Target::builder().arn(&aws.arn).role_arn(&aws.role).input(body).retry_policy(retry).build()?;
                let result = aws
                    .scheduler
                    .create_schedule()
                    .group_name(&aws.group)
                    .name(name)
                    .schedule_expression(format!("at({})", at_expression(at)))
                    .schedule_expression_timezone("UTC")
                    .flexible_time_window(window)
                    .target(target)
                    .action_after_completion(ActionAfterCompletion::Delete)
                    .send()
                    .await;
                match result {
                    Ok(_) => Ok(()),
                    // The same message's schedule, made already: a repeat of this call.
                    Err(e) if e.as_service_error().is_some_and(|e| e.is_conflict_exception()) => Ok(()),
                    Err(e) => Err(format!("{}", aws_sdk_scheduler::error::DisplayErrorContext(&e)).into()),
                }
            }
            Line::Memory(m) => {
                let now = unix_s();
                m.push(body.to_owned(), Instant::now() + Duration::from_secs(at.saturating_sub(now)));
                Ok(())
            }
        }
    }

    /// Keep a body too big for the line.
    pub async fn keep(&self, key: &str, body: Bytes) -> Result<(), BoxError> {
        match self {
            Line::Aws(aws) => {
                aws.s3.put_object().bucket(&aws.bucket).key(key).body(body.into()).send().await.map_err(|e| -> BoxError { format!("{}", aws_sdk_s3::error::DisplayErrorContext(&e)).into() })?;
                Ok(())
            }
            Line::Memory(m) => {
                m.state.lock().unwrap().bodies.insert(key.to_owned(), body);
                Ok(())
            }
        }
    }

    /// A body `keep` kept.
    pub async fn fetch(&self, key: &str) -> Result<Bytes, BoxError> {
        match self {
            Line::Aws(aws) => {
                let out = aws.s3.get_object().bucket(&aws.bucket).key(key).send().await.map_err(|e| -> BoxError { format!("{}", aws_sdk_s3::error::DisplayErrorContext(&e)).into() })?;
                Ok(out.body.collect().await?.into_bytes())
            }
            Line::Memory(m) => m.state.lock().unwrap().bodies.get(key).cloned().ok_or_else(|| format!("no body {key}").into()),
        }
    }

    /// Claim idempotency key `key` for message `id` until `until` (Unix seconds): `None` when it's
    /// this message's now, else the message that has it.
    pub async fn claim(&self, key: &str, id: &str, until: u64) -> Result<Option<String>, BoxError> {
        match self {
            Line::Aws(aws) => {
                use aws_sdk_dynamodb::types::{AttributeValue, ReturnValuesOnConditionCheckFailure};
                let now = unix_s();
                let result = aws
                    .dynamodb
                    .put_item()
                    .table_name(&aws.table)
                    .item("pk", AttributeValue::S(key.to_owned()))
                    .item("id", AttributeValue::S(id.to_owned()))
                    .item("until", AttributeValue::N(until.to_string()))
                    // A key past its time is free again even before DynamoDB's TTL removes it.
                    .condition_expression("attribute_not_exists(pk) OR #until < :now")
                    .expression_attribute_names("#until", "until")
                    .expression_attribute_values(":now", AttributeValue::N(now.to_string()))
                    .return_values_on_condition_check_failure(ReturnValuesOnConditionCheckFailure::AllOld)
                    .send()
                    .await;
                match result {
                    Ok(_) => Ok(None),
                    Err(e) => match e.as_service_error() {
                        Some(aws_sdk_dynamodb::operation::put_item::PutItemError::ConditionalCheckFailedException(failed)) => {
                            Ok(Some(failed.item().and_then(|item| item.get("id")).and_then(|v| v.as_s().ok()).cloned().unwrap_or_default()))
                        }
                        _ => Err(format!("{}", aws_sdk_dynamodb::error::DisplayErrorContext(&e)).into()),
                    },
                }
            }
            Line::Memory(m) => {
                let mut state = m.state.lock().unwrap();
                let now = unix_s();
                match state.keys.get(key) {
                    Some((held, until)) if *until >= now => Ok(Some(held.clone())),
                    _ => {
                        state.keys.insert(key.to_owned(), (id.to_owned(), until));
                        Ok(None)
                    }
                }
            }
        }
    }
}

/// The line the environment names: `FORKRAIL_QUEUE=memory` for this process's own, else
/// `FORKRAIL_QUEUE_URL` (the SQS queue's) with `FORKRAIL_QUEUE_BUCKET`, `FORKRAIL_QUEUE_TABLE` and
/// `FORKRAIL_QUEUE_SCHEDULER_ROLE` (the role Scheduler sends as); none when neither is set.
pub async fn from_env() -> Result<Option<Line>, BoxError> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if var("FORKRAIL_QUEUE").as_deref() == Some("memory") {
        return Ok(Some(Line::Memory(Memory::default())));
    }
    let Some(url) = var("FORKRAIL_QUEUE_URL") else { return Ok(None) };
    let arn = queue_arn(&url).ok_or("FORKRAIL_QUEUE_URL isn't an SQS queue's URL")?;
    let region = url.strip_prefix("https://sqs.").and_then(|rest| rest.split('.').next()).unwrap_or("us-east-1").to_owned();
    let bucket = var("FORKRAIL_QUEUE_BUCKET").ok_or("FORKRAIL_QUEUE_URL needs FORKRAIL_QUEUE_BUCKET")?;
    let role = var("FORKRAIL_QUEUE_SCHEDULER_ROLE").ok_or("FORKRAIL_QUEUE_URL needs FORKRAIL_QUEUE_SCHEDULER_ROLE")?;
    let table = var("FORKRAIL_QUEUE_TABLE").unwrap_or_else(|| "forkrail-queue".to_owned());
    use aws_config::{BehaviorVersion, Region};
    let config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(region))
        .timeout_config(aws_config::timeout::TimeoutConfig::builder().connect_timeout(Duration::from_secs(5)).operation_timeout(Duration::from_secs(40)).build())
        .load()
        .await;
    Ok(Some(Line::Aws(Box::new(Aws {
        sqs: aws_sdk_sqs::Client::new(&config),
        url,
        arn,
        s3: aws_sdk_s3::Client::new(&config),
        bucket,
        dynamodb: aws_sdk_dynamodb::Client::new(&config),
        table,
        scheduler: aws_sdk_scheduler::Client::new(&config),
        group: var("FORKRAIL_QUEUE_SCHEDULE_GROUP").unwrap_or_else(|| "forkrail-queue".to_owned()),
        role,
    }))))
}

/// `https://sqs.<region>.amazonaws.com/<account>/<name>` → its ARN.
fn queue_arn(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://sqs.")?;
    let (host, path) = rest.split_once('/')?;
    let region = host.split('.').next()?;
    let (account, name) = path.trim_end_matches('/').split_once('/')?;
    (!account.is_empty() && !name.is_empty() && !name.contains('/')).then(|| format!("arn:aws:sqs:{region}:{account}:{name}"))
}

/// Scheduler's `at(…)` time for `secs` (Unix seconds, UTC).
fn at_expression(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn unix_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// The line, bucket and table in this process's memory.
#[derive(Default)]
pub struct Memory {
    state: Mutex<MemoryState>,
    arrived: Notify,
}

#[derive(Default)]
struct MemoryState {
    messages: Vec<MemoryMessage>,
    next: u64,
    bodies: HashMap<String, Bytes>,
    keys: HashMap<String, (String, u64)>,
}

struct MemoryMessage {
    id: u64,
    body: String,
    visible_at: Instant,
    receives: u32,
}

impl Memory {
    fn push(&self, body: String, visible_at: Instant) {
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        let id = state.next;
        state.messages.push(MemoryMessage { id, body, visible_at, receives: 0 });
        drop(state);
        self.arrived.notify_waiters();
    }

    async fn take(&self, max: usize, wait: Duration, lease: Duration) -> Vec<Received> {
        let deadline = Instant::now() + wait;
        loop {
            let now = Instant::now();
            let taken: Vec<Received> = {
                let mut state = self.state.lock().unwrap();
                state
                    .messages
                    .iter_mut()
                    .filter(|m| m.visible_at <= now)
                    .take(max)
                    .map(|m| {
                        m.visible_at = now + lease;
                        m.receives += 1;
                        Received { body: m.body.clone(), receipt: format!("{}:{}", m.id, m.receives), receives: m.receives }
                    })
                    .collect()
            };
            if !taken.is_empty() || now >= deadline {
                return taken;
            }
            // A message due later, or one just put: look again then.
            let _ = tokio::time::timeout((deadline - now).min(Duration::from_millis(50)), self.arrived.notified()).await;
        }
    }

    /// The message a receipt names, if it's still the latest receive of it.
    fn find<'a>(state: &'a mut MemoryState, receipt: &str) -> Result<usize, BoxError> {
        let (id, receives) = receipt.split_once(':').ok_or("not a receipt")?;
        let (id, receives): (u64, u32) = (id.parse()?, receives.parse()?);
        state.messages.iter().position(|m| m.id == id && m.receives == receives).ok_or_else(|| "receipt expired".into())
    }

    fn done(&self, receipt: &str) -> Result<(), BoxError> {
        let mut state = self.state.lock().unwrap();
        let i = Self::find(&mut state, receipt)?;
        state.messages.remove(i);
        Ok(())
    }

    fn hide(&self, receipt: &str, secs: Duration) -> Result<(), BoxError> {
        let mut state = self.state.lock().unwrap();
        let i = Self::find(&mut state, receipt)?;
        state.messages[i].visible_at = Instant::now() + secs;
        drop(state);
        self.arrived.notify_waiters();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_arns() {
        assert_eq!(queue_arn("https://sqs.us-east-1.amazonaws.com/123456789012/forkrail-queue").as_deref(), Some("arn:aws:sqs:us-east-1:123456789012:forkrail-queue"));
        assert_eq!(queue_arn("https://example.com/q"), None);
    }

    #[test]
    fn at_expressions() {
        assert_eq!(at_expression(0), "1970-01-01T00:00:00");
        assert_eq!(at_expression(1_798_000_000), "2026-12-23T04:26:40");
    }

    #[tokio::test]
    async fn memory_line() {
        let line = Line::Memory(Memory::default());
        line.put("a", 0, "t").await.unwrap();
        line.put("b", 1, "t").await.unwrap();
        let got = line.take(10, 0, 30).await.unwrap();
        assert_eq!(got.iter().map(|r| r.body.as_str()).collect::<Vec<_>>(), ["a"]);
        // Hidden while taken; back when hidden for no time.
        assert!(line.take(10, 0, 30).await.unwrap().is_empty());
        line.hide(&got[0].receipt, 0).await.unwrap();
        let again = line.take(10, 2, 30).await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].receives, 2);
        // The first receipt is stale now.
        assert!(line.done(&got[0].receipt).await.is_err());
        line.done(&again[0].receipt).await.unwrap();
        let b = line.take(10, 3, 30).await.unwrap();
        assert_eq!(b[0].body, "b");
        assert_eq!(line.claim("k", "m1", unix_s() + 60).await.unwrap(), None);
        assert_eq!(line.claim("k", "m2", unix_s() + 60).await.unwrap(), Some("m1".to_owned()));
    }
}
