//! Remote builds whose end never reached the control function.
//!
//! Lambda reports a builder's end once, to the topic `forkrail-builds` (remote.rs). When that report
//! is lost, the deployment would read `building` until its time is up (`state::STALE_AFTER_S`),
//! built or not, and its commit would wait for a status that never comes. So the builder also leaves
//! how the build ended beside its output (`remote::END_FILE`), and the control function looks at every
//! build once in a while until it has ended:
//!
//! - `begin` sends the first look as a message of the queue `forkrail-code-cache`, held back for
//!   `EVERY_S`. That queue is one the control function sends itself messages in already
//!   (codecache.rs); one of its own would be read all day long for nothing, and cost for it.
//! - `take` is a look. An end that has been there for `SETTLED_AFTER_S`, and that nobody is handling
//!   (`remote::claim`), is handled as Lambda's report would have been. A build with none and no time
//!   left has failed. One still going is looked at again.
//!
//! Nearly every build ends by Lambda's report, and its next look finds nothing to do.

use std::time::Duration;

use anyhow::{Context, Result};
use forkrail_common::codecache::QUEUE;
use forkrail_common::install::build_key;
use forkrail_common::routes::valid_id;
use serde::{Deserialize, Serialize};

use crate::deploy::{Ctx, check_project};
use crate::remote::{self, END_FILE, End, Rejected};
use crate::state::{self, DeploymentRecord, Failure, STALE_AFTER_S, STOPPED_REPORTING, Status, s3_error};
use crate::track::{self, LogEnd};

/// How long between two looks at a build.
const EVERY_S: u64 = 60;
/// How long Lambda's report has the end to itself: it comes a moment after the builder's own word.
const SETTLED_AFTER_S: u64 = 30;
/// No build is looked at for longer, whatever its record says: its time is up long before, even
/// when it was built again on the large builder.
const GIVE_UP_AFTER_S: u64 = 2 * STALE_AFTER_S;
/// What the builder leaves is a few KB. More than this is something else's doing (the build's own
/// code could write it), and isn't read.
const MAX_END_BYTES: i64 = 1 << 20;

/// One look at a build, as a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Look {
    /// The deployment. No other message of the queue has this field.
    build: String,
    project: String,
    /// When the build was sent, Unix seconds.
    since: u64,
}

/// The build that a message of the queue is a look at, if it's one.
pub fn build_of(message: &str) -> Option<String> {
    serde_json::from_str::<Look>(message).ok().map(|look| look.build)
}

/// Deployment `id`'s build was sent to the builder: look at it from now on. The build goes on
/// whether or not that works.
pub async fn begin(ctx: &Ctx, project: &str, id: &str) {
    if let Err(e) = send(ctx, &Look { build: id.to_owned(), project: project.to_owned(), since: state::now_secs() }).await {
        eprintln!("warning: deployment {id}'s build won't be looked after, should the report of its end get lost: {e:#}");
    }
}

async fn send(ctx: &Ctx, look: &Look) -> Result<()> {
    crate::schedules::sqs(ctx)
        .send_message()
        .queue_url(ctx.install.code_cache_queue_url())
        .message_body(serde_json::to_string(look)?)
        .delay_seconds(EVERY_S as i32)
        .send()
        .await
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("sending to the queue {QUEUE}: {}", aws_sdk_sqs::error::DisplayErrorContext(&e)))
}

/// A look at a build, for the control function's request `by`: what it came to, None when there was
/// nothing to do. A build that hasn't ended is looked at again, which an error here says couldn't be
/// arranged: the message is then to be taken again.
pub async fn take(ctx: &Ctx, message: &str, by: &str) -> Result<Option<Result<String>>> {
    let look: Look = serde_json::from_str(message).context("not a look at a build")?;
    if !valid_id(&look.build) || check_project(&look.project).is_err() || state::now_secs().saturating_sub(look.since) > GIVE_UP_AFTER_S {
        return Ok(None);
    }
    let done = at(ctx, &look, by).await.transpose();
    // Whatever that came to: an end that couldn't be handled, a build sent again on the large
    // builder and one whose record can't be read are all still going.
    let status = match ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(&look.build)).await {
        Ok(rec) => rec.map(|rec| rec.status),
        Err(_) => Some(Status::Building),
    };
    match status {
        // On a server, where it waits for its turn as long as that takes.
        Some(Status::Queued) => send(ctx, &Look { since: state::now_secs(), ..look }).await?,
        Some(Status::Building) => send(ctx, &look).await?,
        _ => {}
    }
    Ok(done)
}

/// The look itself.
async fn at(ctx: &Ctx, look: &Look, by: &str) -> Result<Option<String>> {
    let id = look.build.as_str();
    let rec = ctx.store.get_value::<DeploymentRecord>(&state::deployment_key(id)).await?;
    // Being published, or whatever its end asks for, by another request: Lambda's report, mostly.
    if rec.as_ref().is_some_and(|rec| rec.status.in_progress() && !remote::may_claim(rec.closing.as_ref(), by, state::now_secs())) {
        return Ok(None);
    }
    // An end is there until it's handled, so one that's there for a deployment that was canceled, or
    // whose project was deleted, is still to be cleaned up after.
    if let Some((end, written_ms)) = left(ctx, &look.project, id).await? {
        // One of the build before it, when it was sent again on the large builder.
        let current = rec.as_ref().is_none_or(|rec| end.run.builder.is_none() || end.run.builder == rec.builder);
        if current {
            if state::now_ms().saturating_sub(written_ms) < Duration::from_secs(SETTLED_AFTER_S).as_millis() as u64 {
                return Ok(None);
            }
            match remote::finished_as_left(ctx, end, written_ms, by).await {
                // Not this build's: something else its code wrote there.
                Err(e) if rec.is_some() && e.is::<Rejected>() => eprintln!("warning: what deployment {id}'s build left as its end isn't: {e:#}"),
                done => return done.map(Some),
            }
        }
    }
    // It never said how it ended, and neither did Lambda: its time is up.
    let Some(rec) = rec.filter(|rec| rec.project == look.project && rec.status.in_progress() && !rec.status_now().in_progress()) else { return Ok(None) };
    let why = Failure { step: None, message: STOPPED_REPORTING.to_owned() };
    track::ended(ctx, &rec.project, id, Status::Error, Some(why), LogEnd::default()).await?;
    remote::cleanup(ctx, &rec.project, id).await;
    Ok(Some(format!("failed: {STOPPED_REPORTING}")))
}

/// How the builder said deployment `id`'s build ended, and when (Unix milliseconds), if it did.
/// What can't be one is as good as none.
async fn left(ctx: &Ctx, project: &str, id: &str) -> Result<Option<(End, u64)>> {
    let (bucket, key) = (&ctx.store.bucket, build_key(project, id, END_FILE));
    let object = match ctx.store.s3.get_object().bucket(bucket).key(&key).send().await {
        Ok(object) => object,
        Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_key()) => return Ok(None),
        Err(e) => anyhow::bail!("reading s3://{bucket}/{key}: {}", s3_error(&e)),
    };
    let written_ms = object.last_modified().and_then(|t| t.to_millis().ok()).and_then(|ms| u64::try_from(ms).ok()).unwrap_or(0);
    if object.content_length().is_none_or(|bytes| bytes > MAX_END_BYTES) {
        eprintln!("warning: s3://{bucket}/{key} isn't read: it's too large to be a build's end");
        return Ok(None);
    }
    let bytes = object.body.collect().await.with_context(|| format!("reading s3://{bucket}/{key}"))?.into_bytes();
    match serde_json::from_slice::<End>(&bytes) {
        Ok(end) if end.run.id == id && end.run.project == project => Ok(Some((end, written_ms))),
        Ok(_) => Ok(None),
        Err(e) => {
            eprintln!("warning: s3://{bucket}/{key} isn't a build's end: {e}");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn a_look_is_told_from_a_code_caches_round() {
        let look = Look { build: "shop-1a2b3c4d".into(), project: "shop".into(), since: 1 };
        assert_eq!(build_of(&serde_json::to_string(&look).unwrap()).as_deref(), Some("shop-1a2b3c4d"));
        assert_eq!(build_of(r#"{"deployment": "shop-1a2b3c4d", "round": 0, "since": 1}"#), None);
        assert_eq!((build_of(""), build_of("{}")), (None, None));
    }

    /// Against a stand-in AWS:
    ///
    ///   moto_server -p 5055   (with `127.0.0.1 forkrail-e2e.localhost` in /etc/hosts)
    ///   AWS_ENDPOINT_URL=http://localhost:5055 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test \
    ///   AWS_REGION=us-east-1 cargo test -p forkrail-cli --lib buildcheck_e2e -- --ignored --nocapture
    #[test]
    #[ignore = "needs a stand-in AWS: moto_server on localhost:5055 (see its comment)"]
    fn buildcheck_e2e_a_build_whose_report_is_lost_ends() {
        // A debug build's stack frame for this long test is more than a test thread's stack holds.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        std::thread::Builder::new().stack_size(16 << 20).spawn(move || runtime.block_on(a_build_whose_report_is_lost_ends())).unwrap().join().unwrap();
    }

    async fn a_build_whose_report_is_lost_ends() {
        const BUCKET: &str = "forkrail-e2e";
        let aws = aws_config::defaults(aws_config::BehaviorVersion::latest()).load().await;
        let _ = aws_sdk_s3::Client::new(&aws).create_bucket().bucket(BUCKET).send().await;
        let ctx = &Ctx::connect(aws, "us-east-1", Some(BUCKET)).await.unwrap();
        let queue = crate::schedules::sqs(ctx).create_queue().queue_name(QUEUE).send().await.unwrap().queue_url.unwrap();
        let project = format!("bc-{}", forkrail_common::random_hex(3));
        let put = async |key: &str, value: serde_json::Value| ctx.store.put_bytes(key, serde_json::to_vec(&value).unwrap(), "application/json").await.unwrap();
        // Looks sent, held back or due.
        let held = async || {
            let got = crate::schedules::sqs(ctx).get_queue_attributes().queue_url(&queue).attribute_names(aws_sdk_sqs::types::QueueAttributeName::All).send().await.unwrap();
            let count = |name| got.attributes().unwrap().get(&name).unwrap().parse::<u32>().unwrap();
            count(aws_sdk_sqs::types::QueueAttributeName::ApproximateNumberOfMessagesDelayed) + count(aws_sdk_sqs::types::QueueAttributeName::ApproximateNumberOfMessages)
        };
        let now = state::now_secs();
        // A deployment building since `ago` seconds, in the project's list and with its record.
        let building = async |id: &str, ago: u64, more: serde_json::Value| {
            let since = state::rfc3339(now - ago);
            let mut file = serde_json::to_value(crate::deploy::new_project(&project)).unwrap();
            file["deployments"] = json!([{"id": id, "target": "preview", "created": since, "version": "", "status": "building"}]);
            put(&state::project_key(&project), file).await;
            let mut record = json!({
                "id": id, "project": project, "target": "preview", "created": since, "building_at": since, "status": "building",
                "builder": "forkrail-builder", "log": {"key_sha256": forkrail_common::hex(&Sha256::digest(b"the key"))},
            });
            record.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            put(&state::deployment_key(id), record).await;
            for name in [remote::ORDER_FILE, remote::OUTPUT_FILE] {
                put(&build_key(&project, id, name), json!({})).await;
            }
        };
        let said = |id: &str, key: &str, builder: &str| {
            json!({
                "run": {"id": id, "project": project, "key": key, "sent_ms": 1, "builder": builder},
                "outcome": {"ending": "failed", "error": {"step": "Building", "message": "`npm run build` failed"}, "lines": 7, "bytes": 70, "log_kept": true},
            })
        };
        let look = |id: &str| serde_json::to_string(&Look { build: id.into(), project: project.clone(), since: now }).unwrap();
        let record = async |id: &str| crate::deploy::record(ctx, id).await.unwrap();
        let files = async |id: &str| ctx.store.bucket_list(&format!("builds/{project}/{id}/")).await.unwrap().len();
        let settled = || tokio::time::sleep(Duration::from_secs(SETTLED_AFTER_S + 1));

        // Sent to the builder, and nothing heard yet: looked at again.
        let id = format!("{project}-aaaa1111");
        let before = held().await;
        begin(ctx, &project, &id).await;
        building(&id, 90, json!({})).await;
        assert!(take(ctx, &look(&id), "one").await.unwrap().is_none());
        assert_eq!(held().await - before, 2);

        // The builder said how it ended, just now: Lambda's report goes first.
        put(&build_key(&project, &id, END_FILE), said(&id, "the key", "forkrail-builder")).await;
        assert!(take(ctx, &look(&id), "one").await.unwrap().is_none());
        // And others' ends: one with another build's key, one of the build before it on the
        // smaller builder, one that's no end at all, and one that another request is handling.
        let (forged, again, odd, taken) = (format!("{project}-bbbb2222"), format!("{project}-cccc3333"), format!("{project}-dddd4444"), format!("{project}-eeee5555"));
        put(&build_key(&project, &forged, END_FILE), said(&forged, "a guess", "forkrail-builder")).await;
        put(&build_key(&project, &again, END_FILE), said(&again, "the key", "forkrail-builder")).await;
        put(&build_key(&project, &odd, END_FILE), json!(["?"])).await;
        put(&build_key(&project, &taken, END_FILE), said(&taken, "the key", "forkrail-builder")).await;
        settled().await;

        // No report came: its end is handled, once, and the build looked at no more.
        let before = held().await;
        let done = take(ctx, &look(&id), "one").await.unwrap().unwrap().unwrap();
        assert!(done.starts_with("failed: `npm run build` failed"), "{done}");
        let rec = record(&id).await;
        assert_eq!((rec.status, rec.error.unwrap().step.as_deref(), rec.closing, rec.log.unwrap().lines), (Status::Error, Some("Building"), None, 7));
        let file: state::Project = ctx.store.get_value(&state::project_key(&project)).await.unwrap().unwrap();
        assert_eq!(file.deployments[0].status, Status::Error);
        assert_eq!(files(&id).await, 0);
        assert!(take(ctx, &look(&id), "two").await.unwrap().is_none());
        assert_eq!(held().await, before);

        for (id, more) in [(&forged, json!({})), (&again, json!({"builder": "forkrail-builder-large"})), (&odd, json!({}))] {
            building(id, 90, more).await;
            assert!(take(ctx, &look(id), "one").await.unwrap().is_none(), "{id}");
            assert_eq!((record(id).await.status, files(id).await), (Status::Building, 3), "{id}");
        }

        // Another request has it, and Lambda's report is left to it too; then that one's time is up.
        building(&taken, 90, json!({"closing": {"by": "another", "until": state::now_secs() + 5}})).await;
        assert!(take(ctx, &look(&taken), "one").await.unwrap().is_none());
        let notice = json!({
            "requestContext": {"condition": "Success", "functionArn": "arn:aws:lambda:us-east-1:123456789012:function:forkrail-builder"},
            "requestPayload": {"id": taken, "project": project, "key": "the key", "order_url": "o", "source_url": "s", "record_url": "r", "output_url": "u", "log_url": "l", "sent_ms": 1},
            "responsePayload": said(&taken, "", "")["outcome"],
        });
        assert!(remote::finished(ctx, &notice, "two").await.unwrap().ends_with("left to it"));
        assert_eq!((record(&taken).await.status, files(&taken).await), (Status::Building, 3));
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(remote::finished(ctx, &notice, "two").await.unwrap().starts_with("failed: "));
        assert_eq!((record(&taken).await.status, files(&taken).await), (Status::Error, 0));

        // Built, but its order is gone: nothing can be published, and the next look may try again.
        let built = format!("{project}-ffff6666");
        building(&built, 90, json!({})).await;
        ctx.store.delete(&build_key(&project, &built, remote::ORDER_FILE)).await.unwrap();
        let mut notice = notice;
        notice["requestPayload"]["id"] = json!(built);
        notice["responsePayload"] = json!({"ending": "built", "lines": 7, "bytes": 70});
        assert!(remote::finished(ctx, &notice, "three").await.is_err());
        let rec = record(&built).await;
        assert_eq!((rec.status, rec.closing, files(&built).await), (Status::Building, None, 1));

        // Nobody said anything, and its time is up.
        let silent = format!("{project}-abab7777");
        building(&silent, STALE_AFTER_S + 60, json!({})).await;
        let before = held().await;
        assert_eq!(take(ctx, &look(&silent), "one").await.unwrap().unwrap().unwrap(), format!("failed: {STOPPED_REPORTING}"));
        let rec = record(&silent).await;
        assert_eq!((rec.status, rec.error.unwrap().message.as_str(), files(&silent).await, held().await), (Status::Error, STOPPED_REPORTING, 0, before));

        // Its project was deleted while it built: what the builder left goes.
        let gone = format!("{project}-cdcd8888");
        put(&build_key(&project, &gone, END_FILE), said(&gone, "the key", "forkrail-builder")).await;
        settled().await;
        assert!(take(ctx, &look(&gone), "one").await.unwrap().unwrap().unwrap_err().is::<Rejected>());
        assert_eq!((files(&gone).await, held().await), (0, before));
    }
}
