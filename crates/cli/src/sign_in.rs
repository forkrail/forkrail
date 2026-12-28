//! `forkrail sign-in`, on a server of one's own: a link that signs whoever opens it in to the
//! server's dashboard, as the person who holds the server. It works once and for a quarter of an
//! hour, and only root can make one, so it needs no account anywhere: it's how someone comes in the
//! first time, and back in when they've lost every other way.
//!
//! The dashboard finds the link in its own table by its secret's SHA-256 (`accounts.ts`,
//! `signInByLink`). The secret is after the address's `#`: browsers don't send that part, so it's
//! in no log.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use aws_sdk_dynamodb::types::AttributeValue;
use forkrail_common::install::{DASHBOARD_PROJECT, ROUTES_KEY, WEB_TABLE};
use forkrail_common::routes::{Routes, private_base};
use sha2::{Digest, Sha256};

use crate::deploy::Ctx;

const LASTS: Duration = Duration::from_secs(15 * 60);

/// Print a new link. With `first`, only while nobody has signed in here; the address alone after.
pub async fn link(ctx: &Ctx, first: bool) -> Result<()> {
    if !crate::place::on_server() {
        bail!("this is for a server of your own: run it there, as root. An install on AWS signs people in with GitHub (`forkrail git setup`)");
    }
    let settings = ctx.store.settings().await?;
    let host = format!("{DASHBOARD_PROJECT}.{}", settings.base_domain);
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    if !routes.hosts.contains_key(&host) {
        bail!("this server has no dashboard yet: `forkrail upgrade` puts it there");
    }
    let dashboard = settings.dashboard.clone().unwrap_or_else(|| settings.url(&host));
    let dashboard = dashboard.trim_end_matches('/');
    let table = aws_sdk_dynamodb::Client::new(&ctx.config);
    if first {
        // The team is made when the first person comes (the dashboard's accounts.ts).
        let team = |name: &str| (name.to_owned(), AttributeValue::S("team".into()));
        let made = table.get_item().table_name(WEB_TABLE).set_key(Some([team("pk"), team("sk")].into())).send().await;
        if made.map_err(|e| failed("reading", e))?.item.is_some() {
            println!("{dashboard}");
            return Ok(());
        }
    }

    let secret = forkrail_common::random_hex(32);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let expires = now + LASTS;
    table
        .put_item()
        .table_name(WEB_TABLE)
        .item("pk", AttributeValue::S(format!("signin#{}", hash(&secret))))
        .item("sk", AttributeValue::S("link".into()))
        .item("created", AttributeValue::N(now.as_millis().to_string()))
        .item("expires", AttributeValue::N(expires.as_millis().to_string()))
        .item("ttl", AttributeValue::N(expires.as_secs().to_string()))
        .send()
        .await
        .map_err(|e| failed("writing to", e))?;
    println!("{dashboard}/sign-in#{secret}");
    eprintln!("Open it within 15 minutes. It signs one browser in, as the owner of this server.");
    // The way in while a new domain's records aren't there yet, or are broken.
    if !private_base(&settings.base_domain)
        && let Some((address, port)) = routes.address.as_ref().zip(routes.ports.get(&host))
    {
        eprintln!("If the domain isn't reachable yet, the same link works at https://{address}:{port}/sign-in#{secret}");
    }
    Ok(())
}

fn failed<E: std::error::Error + Send + Sync + 'static>(doing: &str, e: E) -> anyhow::Error {
    anyhow!("{doing} {WEB_TABLE}: {}", aws_sdk_dynamodb::error::DisplayErrorContext(&e))
}

fn hash(secret: &str) -> String {
    forkrail_common::hex(&Sha256::digest(secret))
}

#[cfg(test)]
mod tests {
    /// As the dashboard's `digest` has it.
    #[test]
    fn a_secret_is_kept_as_its_hash() {
        assert_eq!(super::hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
