//! Forkrail's own functions, as this process runs them, and what calls control on AWS without
//! being asked: the queues it reads and the clock.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use aws_sdk_sqs::types::Message;
use bytes::Bytes;
use forkrail_cli::deploy::Ctx;
use forkrail_cli::install::upgrade::Run;
use forkrail_cli::state::now_secs;
use forkrail_common::boxes::{self, DiskUse, Fills, Job, valid_by, valid_version};
use forkrail_common::codecache;
use forkrail_common::install::{BUILDER_FUNCTION, CONTROL_FUNCTION, SERVER_FUNCTION, SPEND_QUEUE, UPGRADE_KEY, UPGRADER_FUNCTION};
use forkrail_common::random_hex;
use forkrail_control::handle;
use forkrail_local::{Functions, Part, Ready, Running};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tracing::{error, warn};

use crate::backup::Backups;
use crate::builds::Builds;
use crate::notify::{self, Notify, Then};
use crate::postgres::Postgres;
use crate::room::Rooms;
use crate::tools::Tools;

/// When the daily run is due, in seconds after midnight UTC: 04:17, as on AWS (retention.yaml).
const DAILY_AT: u64 = 4 * 3600 + 17 * 60;
const DAY: u64 = 24 * 3600;
const DAILY_KEY: &str = "state/server/daily.json";
/// How often the clock is looked at for it.
const DAILY_LOOK: Duration = Duration::from_secs(300);
/// How often GitHub is asked whether something it sent found nobody here.
const MISSED_LOOK: Duration = Duration::from_secs(600);
/// How long a queue that couldn't be read is left alone.
const RETRY: Duration = Duration::from_secs(5);

pub struct Own {
    pub ctx: &'static Ctx,
    pub builds: Builds,
    pub tools: Arc<Tools>,
    pub backups: Arc<Backups>,
    pub postgres: Arc<Postgres>,
    pub notify: Arc<Notify>,
    pub rooms: Arc<Rooms>,
}

/// The projects' disks for the dashboard, each with whether it fills up and what to make of it then.
fn said_of(disks: &[DiskUse], room_gb: u64) -> Value {
    let one = |disk: &DiskUse| {
        let fills = disk.fills().map(|fills| if fills == Fills::Full { "full" } else { "nearly" });
        let larger = disk.larger(room_gb).filter(|_| disk.project().1);
        json!({"name": disk.name, "gb": disk.gb, "used_mb": disk.used_mb, "left_mb": disk.left_mb(), "fills": fills, "larger": larger})
    };
    json!({"disks": disks.iter().map(one).collect::<Vec<_>>(), "room_gb": room_gb})
}

impl Functions for Own {
    fn invoke(&self, part: Part, function: &str, payload: Bytes) -> Option<Running> {
        let ctx = self.ctx;
        match function {
            // The router has no right to it, as on AWS.
            CONTROL_FUNCTION if matches!(part, Part::Control | Part::Dashboard) => Some(Box::pin(async move {
                let request = serde_json::from_slice(&payload).map_err(|e| json!({"errorType": "Runtime.UserCodeSyntaxError", "errorMessage": format!("the request isn't JSON: {e}")}))?;
                let answer = control(ctx, request, random_hex(16)).await;
                answer.map(|a| a.to_string().into_bytes()).map_err(|e| json!({"errorType": "Runtime.ExitError", "errorMessage": e.to_string()}))
            })),
            SERVER_FUNCTION if matches!(part, Part::Control | Part::Dashboard) => {
                let (backups, postgres, rooms, builds) = (self.backups.clone(), self.postgres.clone(), self.rooms.clone(), self.builds.clone());
                Some(Box::pin(async move {
                    let request: Value = serde_json::from_slice(&payload).unwrap_or_default();
                    let answer = match request["op"].as_str() {
                        Some("disks") => forkrail_cli::disks::all_and_room().await.map(|(disks, room_gb)| said_of(&disks, room_gb)),
                        Some("doctor") => doctor().await,
                        Some("room") => rooms.answer().await,
                        // Control's alone: it has seen who may make a database, or delete one.
                        Some(op) if op.starts_with("postgres_") && part == Part::Control => postgres.answer(&request).await,
                        Some("builds" | "builds_at_once") => builds.say(&request).await,
                        // Connecting is root's, through control; what Cloud asks for comes by the dashboard, which knows it.
                        Some("cloud_status" | "cloud_put" | "cloud_look" | "cloud_leave") => crate::cloud::answer(ctx, &request).await,
                        Some("cloud_connect" | "cloud_disconnect") if part == Part::Control => crate::cloud::answer(ctx, &request).await,
                        _ => backups.answer(&request).await,
                    };
                    // What it says is for whoever asked, as control's answers are.
                    let answer = answer.unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
                    Ok(answer.to_string().into_bytes())
                }))
            }
            BUILDER_FUNCTION if part == Part::Control => {
                let builds = self.builds.clone();
                Some(Box::pin(async move { builds.add(payload).await.map(|()| b"null".to_vec()).map_err(|e| json!({"errorType": "Forkrail.Build", "errorMessage": e})) }))
            }
            notify::FUNCTION if matches!(part, Part::Control | Part::Dashboard) => {
                let notify = self.notify.clone();
                Some(Box::pin(async move { Ok(notify.answer(&serde_json::from_slice(&payload).unwrap_or_default()).await.to_string().into_bytes()) }))
            }
            // Control has seen that an owner asked.
            UPGRADER_FUNCTION if part == Part::Control => {
                let builds = self.builds.clone();
                Some(Box::pin(async move {
                    let started = async {
                        let job = upgrade(ctx, serde_json::from_slice(&payload)?).await?;
                        builds.helper(&job).await.map_err(anyhow::Error::msg)
                    };
                    started.await.map(|_| b"null".to_vec()).map_err(|e| json!({"errorType": "Forkrail.Upgrade", "errorMessage": format!("{e:#}")}))
                }))
            }
            _ => None,
        }
    }

    fn runs_on(&self, runtime: &str) -> Ready {
        let (tools, runtime) = (self.tools.clone(), runtime.to_owned());
        Box::pin(async move { tools.need_runtime(&runtime).await })
    }
}

/// What `forkrail server doctor` finds, which only root can look for.
async fn doctor() -> anyhow::Result<Value> {
    let answer = boxes::ask_within(Path::new(boxes::SOCKET), &Job::Doctor {}, Duration::from_secs(100)).await.map_err(anyhow::Error::msg)?;
    serde_json::from_str(&answer.report.context("it said nothing")?).context("what it found")
}

/// What the helper is asked for when the dashboard asks for another release.
async fn upgrade(ctx: &Ctx, asked: Value) -> anyhow::Result<Job> {
    let text = |name: &str| asked[name].as_str().map(str::to_owned);
    // An address or a name as a command may have it.
    let by: String = text("by").unwrap_or_default().chars().filter(|c| valid_by(&format!("a{c}"))).take(64).collect();
    let by = if valid_by(&by) { by } else { "an owner".to_owned() };
    let (back, to) = match asked["op"].as_str() {
        Some("start") => (false, Some(text("to").context("which version?")?)),
        Some("back") => (true, None),
        // One that stopped on the way starts again, for where it was going.
        Some("continue") => {
            let last: Run = ctx.store.get_value(UPGRADE_KEY).await?.context("there's no upgrade to go on with")?;
            anyhow::ensure!(Some(&last.id) == text("run").as_ref(), "another upgrade has run since");
            (last.op == "back", Some(last.to))
        }
        _ => anyhow::bail!("not something an upgrade does"),
    };
    anyhow::ensure!(to.as_deref().is_none_or(valid_version), "not a version");
    Ok(Job::Upgrade { back, to, by })
}

/// Read control's queues and keep its daily run, for as long as the process runs.
pub fn start(ctx: &'static Ctx, notify: Arc<Notify>) {
    tokio::spawn(tell(ctx, notify));
    // As many at once as its event sources give it.
    tokio::spawn(read(ctx, SPEND_QUEUE, 10));
    tokio::spawn(read(ctx, codecache::QUEUE, 1));
    tokio::spawn(daily(ctx));
    tokio::spawn(missed(ctx));
}

/// Have GitHub send again what it sent while this server was off or busy (`connect::missed`).
async fn missed(ctx: &'static Ctx) {
    let mut seen = std::collections::HashSet::new();
    // Once the dashboard, which takes it, can answer.
    tokio::time::sleep(Duration::from_secs(45)).await;
    loop {
        if let Err(e) = forkrail_cli::connect::missed::resend(ctx, &mut seen).await {
            warn!(error = %format!("{e:#}"), "looking for what GitHub sent that nobody took");
        }
        tokio::time::sleep(MISSED_LOOK).await;
    }
}

/// What's next in the queue at `url`, at most `at_once` messages; none for a while with nothing.
async fn next(sqs: &aws_sdk_sqs::Client, url: &str, at_once: i32) -> Vec<Message> {
    match sqs.receive_message().queue_url(url).max_number_of_messages(at_once).wait_time_seconds(20).send().await {
        Ok(got) => got.messages.unwrap_or_default(),
        Err(e) => {
            warn!(url, error = %aws_sdk_sqs::error::DisplayErrorContext(&e), "reading a queue");
            tokio::time::sleep(RETRY).await;
            Vec::new()
        }
    }
}

/// Tell people and webhooks what happens, from the events' queue.
async fn tell(ctx: &'static Ctx, notify: Arc<Notify>) {
    let sqs = aws_sdk_sqs::Client::new(&ctx.config);
    let url = ctx.install.events_queue_url();
    loop {
        // Together, so that a webhook that doesn't answer holds up its own alone.
        let mut taken = tokio::task::JoinSet::new();
        for message in next(&sqs, &url, 10).await {
            let (sqs, url, notify) = (sqs.clone(), url.clone(), notify.clone());
            taken.spawn(async move {
                let then = notify.take(message.body().unwrap_or_default()).await;
                let handle = message.receipt_handle.unwrap_or_default();
                let done = match then {
                    Then::Done => sqs.delete_message().queue_url(url).receipt_handle(handle).send().await.map(drop).map_err(|e| aws_sdk_sqs::error::DisplayErrorContext(e).to_string()),
                    Then::Hold(secs) => sqs.change_message_visibility().queue_url(url).receipt_handle(handle).visibility_timeout(secs as i32).send().await.map(drop).map_err(|e| aws_sdk_sqs::error::DisplayErrorContext(e).to_string()),
                    Then::Again => Ok(()),
                };
                if let Err(e) = done {
                    warn!(error = %e, "an event's message couldn't be put away");
                }
            });
        }
        while taken.join_next().await.is_some() {}
    }
}

/// Give control what arrives in `queue`, as Lambda does: what it doesn't name as failed is done.
async fn read(ctx: &'static Ctx, queue: &'static str, at_once: i32) {
    let sqs = aws_sdk_sqs::Client::new(&ctx.config);
    let install = &ctx.install;
    let url = format!("{}/{queue}", install.queue_url().rsplit_once('/').expect("a queue's address has a name").0);
    let arn = format!("arn:aws:sqs:{}:{}:{queue}", install.home_region, install.account);
    loop {
        let messages = next(&sqs, &url, at_once).await;
        if messages.is_empty() {
            continue;
        }
        let records: Vec<Value> = messages.iter().map(|m| json!({"messageId": m.message_id(), "body": m.body(), "eventSource": "aws:sqs", "eventSourceARN": arn})).collect();
        let answer = match control(ctx, json!({"Records": records}), random_hex(16)).await {
            Ok(answer) => answer,
            // It comes back once it's no longer hidden.
            Err(e) => {
                error!(queue, error = %e, "control stopped over a message");
                continue;
            }
        };
        let failed: Vec<&str> = answer["batchItemFailures"].as_array().into_iter().flatten().filter_map(|f| f["itemIdentifier"].as_str()).collect();
        for message in messages.iter().filter(|m| !m.message_id().is_some_and(|id| failed.contains(&id))) {
            if let Err(e) = sqs.delete_message().queue_url(&url).set_receipt_handle(message.receipt_handle.clone()).send().await {
                warn!(queue, error = %aws_sdk_sqs::error::DisplayErrorContext(&e), "taking a message out of its queue");
            }
        }
    }
}

/// Have control answer `payload`, on a thread of its own: some of its work keeps the processor
/// (packing a deployment), and on AWS each request has a machine. It's finished also when whoever
/// asked has gone.
pub fn control(ctx: &'static Ctx, payload: Value, request: String) -> JoinHandle<Value> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(handle(ctx, payload, &request)))
}

/// The last day the daily run was made, in days since 1970.
#[derive(Serialize, Deserialize)]
struct Daily {
    day: u64,
}

/// The day whose run is the newest that should have been made by `now`.
fn due(now: u64) -> u64 {
    (now + DAY - DAILY_AT) / DAY - 1
}

/// Every project's retention, and the stores' own tidying up, once a day: at its time, or as soon
/// as the server is on again.
async fn daily(ctx: &'static Ctx) {
    loop {
        tokio::time::sleep(DAILY_LOOK).await;
        let day = due(now_secs());
        match ctx.store.get_value::<Daily>(DAILY_KEY).await {
            Ok(Some(done)) if done.day >= day => continue,
            // A new server has nothing to tidy up: its first run is the next.
            Ok(None) => {}
            Ok(Some(_)) => {
                if let Err(e) = control(ctx, json!({"action": "retention", "op": "sweep", "actor": "schedule"}), random_hex(16)).await {
                    error!(error = %e, "the daily run stopped");
                }
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "reading when the daily run was last made");
                continue;
            }
        }
        if let Err(e) = forkrail_cli::install::upgrade::check_server(ctx).await {
            warn!(error = %format!("{e:#}"), "looking for a newer release");
        }
        if let Err(e) = ctx.store.put_bytes(DAILY_KEY, serde_json::to_vec(&Daily { day }).expect("a number serializes"), "application/json").await {
            warn!(error = %format!("{e:#}"), "writing down that the daily run was made");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daily_run_is_due_once_its_time_has_come() {
        let day = 20_000;
        assert_eq!(due(day * DAY + DAILY_AT - 1), day - 1);
        assert_eq!(due(day * DAY + DAILY_AT), day);
        assert_eq!(due((day + 1) * DAY - 1), day);
        assert_eq!(due((day + 1) * DAY), day);
    }
}
