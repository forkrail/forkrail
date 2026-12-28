//! The control function on Lambda (`forkrail_control`), and the upgrader, which is the same code.
//!
//! `forkrail-control --once` answers one request from stdin and exits, with the credentials of
//! whoever runs it: for trying a change before it's released.

use std::sync::atomic::Ordering;

use aws_config::BehaviorVersion;
use forkrail_cli::deploy::Ctx;
use forkrail_control::{ONCE, handle};
use lambda_runtime::{Error, LambdaEvent, service_fn};
use serde_json::Value;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let region = std::env::var("AWS_REGION").map_err(|_| "AWS_REGION isn't set")?;
    let config = aws_config::defaults(BehaviorVersion::latest()).load().await;
    // The same code as the install's upgrader (deploy/install/upgrade.yaml): it answers nothing
    // else, and control's own requests never reach it.
    if std::env::var("FORKRAIL_UPGRADER").as_deref() == Ok("1") {
        return lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| {
            let config = config.clone();
            async move { Ok::<Value, Error>(forkrail_cli::install::upgrade::in_account(config, event.payload, event.context.deadline).await) }
        }))
        .await;
    }
    let bucket = std::env::var("FORKRAIL_BUCKET").ok().filter(|b| !b.is_empty());
    let ctx: &'static Ctx = Box::leak(Box::new(Ctx::connect(config, &region, bucket.as_deref()).await?));
    if std::env::args().nth(1).as_deref() == Some("--once") {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        ONCE.store(true, Ordering::Relaxed);
        println!("{}", handle(ctx, serde_json::from_str(&text)?, "once").await);
        return Ok(());
    }
    lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| async move {
        // Lambda runs a request again under the same id.
        Ok::<Value, Error>(handle(ctx, event.payload, &event.context.request_id).await)
    }))
    .await
}
