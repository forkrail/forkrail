//! What has to be in the store for the rest to work: the tables and queues that AWS's stacks make
//! (deploy/install's templates), and the install's own settings. Looked at on every start.

use std::net::IpAddr;

use anyhow::{Context, Result};
use aws_sdk_dynamodb::types::{AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection, ProjectionType, ScalarAttributeType, TimeToLiveSpecification};
use aws_sdk_lambda::types::{Environment, FunctionCode, Runtime};
use aws_sdk_sqs::types::QueueAttributeName;
use aws_sdk_ssm::types::ParameterType;
use forkrail_cli::deploy::Ctx;
use forkrail_cli::state::{DeploymentRecord, ROUTES_KEY, Settings};
use forkrail_cli::table::{Mode, StoreConfig};
use forkrail_common::files::TOKEN_KEY_PARAM;
use forkrail_common::install::{BY_KIND_INDEX, BY_PROJECT_INDEX, CHALLENGE_KEY_PARAM, DEPLOYMENTS_PREFIX, EVENTS_QUEUE, PEER_KEY_PARAM, SETTINGS_KEY, SPEND_QUEUE, STATE_TABLE, STORE_KEY, WEB_TABLE};
use forkrail_common::routes::Routes;
use forkrail_common::{codecache, queue, schedules};
use forkrail_local::Expiry;


/// An index: its name, its two keys, and whether it has whole items or only their version (`v`).
type Index = (&'static str, [&'static str; 2], bool);

struct Table {
    name: &'static str,
    keys: &'static [&'static str],
    indexes: &'static [Index],
    ttl: Option<&'static str>,
}

const TABLES: [Table; 4] = [
    Table { name: STATE_TABLE, keys: &["pk"], indexes: &[(BY_KIND_INDEX, ["kind", "pk"], false), (BY_PROJECT_INDEX, ["project", "created"], true)], ttl: None },
    Table { name: WEB_TABLE, keys: &["pk", "sk"], indexes: &[("by-user", ["uid", "pk"], true)], ttl: Some("ttl") },
    Table { name: queue::LINE, keys: &["pk"], indexes: &[], ttl: Some("until") },
    Table { name: queue::WORKFLOW_TABLE, keys: &["pk", "sk"], indexes: &[], ttl: Some("ttl") },
];
/// The one key that's a number: GitHub's id of a person.
const NUMBER: &str = "uid";

/// A queue: how long it keeps a message, how long one is hidden once read (seconds), and after how
/// many reads it goes to `<name>-dead`.
const QUEUES: [(&str, u32, u32, Option<u32>); 5] = [
    (queue::LINE, 1_209_600, 300, None),
    (schedules::QUEUE, 86_400, 30, None),
    (EVENTS_QUEUE, 172_800, 540, Some(5)),
    (SPEND_QUEUE, 345_600, 960, Some(5)),
    (codecache::QUEUE, 3_600, 960, None),
];

/// Where setup.sh puts the image optimizer's package.
const IMAGE_ZIP: &str = "/usr/local/lib/forkrail/image.zip";
pub const IMAGE_FUNCTION: &str = "forkrail-image";
/// The most it may hold: a large picture decoded, and AVIF's encoder at work.
const IMAGE_MEMORY_MB: i32 = 1024;

pub async fn ensure(ctx: &Ctx, base_domain: &str, address: Option<IpAddr>) -> Result<()> {
    let tables = aws_sdk_dynamodb::Client::new(&ctx.config);
    for table in &TABLES {
        make(&tables, table).await.with_context(|| format!("the table {}", table.name))?;
    }
    let queues = aws_sdk_sqs::Client::new(&ctx.config);
    for (name, kept, hidden, tries) in QUEUES {
        let queue = queues.create_queue().queue_name(name).attributes(QueueAttributeName::MessageRetentionPeriod, kept.to_string()).attributes(QueueAttributeName::VisibilityTimeout, hidden.to_string());
        let queue = match tries {
            Some(tries) => {
                let dead = format!("{name}-dead");
                queues.create_queue().queue_name(&dead).attributes(QueueAttributeName::MessageRetentionPeriod, "1209600").send().await.map_err(|e| said(&e)).with_context(|| format!("the queue {dead}"))?;
                let policy = serde_json::json!({"deadLetterTargetArn": format!("arn:aws:sqs:{}:{}:{dead}", ctx.install.home_region, ctx.install.account), "maxReceiveCount": tries});
                queue.attributes(QueueAttributeName::RedrivePolicy, policy.to_string())
            }
            None => queue,
        };
        queue.send().await.map_err(|e| said(&e)).with_context(|| format!("the queue {name}"))?;
    }
    // What's due in more than 15 minutes, which a queue doesn't hold back, waits in this group.
    let made = aws_sdk_scheduler::Client::new(&ctx.config).create_schedule_group().name(queue::LINE).send().await;
    if let Err(e) = made
        && !e.as_service_error().is_some_and(|e| e.is_conflict_exception())
    {
        return Err(said(&e)).context("the schedule group of the queues");
    }
    if ctx.store.get_value::<StoreConfig>(STORE_KEY).await?.is_none() {
        // One copy: the bucket and the table are the same file here.
        let config = StoreConfig { mode: Mode::Dynamodb, table: STATE_TABLE.to_owned(), s3_copy: false };
        ctx.store.put_bytes(STORE_KEY, serde_json::to_vec_pretty(&config)?, "application/json").await?;
    }
    // The router's and Files' keys, made here once: 64 hex digits, as the installer makes them.
    let secrets = aws_sdk_ssm::Client::new(&ctx.config);
    for name in [CHALLENGE_KEY_PARAM, PEER_KEY_PARAM, TOKEN_KEY_PARAM] {
        secret(&secrets, name).await?;
    }
    image_optimizer(ctx).await.context("the image optimizer")?;
    name(ctx, base_domain, address).await.context("the deployments' names")
}

/// The key `name`, made if there's none yet.
pub async fn secret(secrets: &aws_sdk_ssm::Client, name: &str) -> Result<String> {
    let new = forkrail_common::random_hex(32);
    let made = secrets.put_parameter().name(name).value(&new).r#type(ParameterType::SecureString).overwrite(false).send().await;
    match made {
        Ok(_) => return Ok(new),
        Err(e) if e.as_service_error().is_some_and(|e| e.is_parameter_already_exists()) => {}
        Err(e) => return Err(said(&e)).with_context(|| format!("the key {name}")),
    }
    let kept = secrets.get_parameter().name(name).with_decryption(true).send().await.map_err(|e| said(&e)).with_context(|| format!("the key {name}"))?;
    kept.parameter.and_then(|p| p.value).with_context(|| format!("the key {name} is empty"))
}

/// Have every deployment under `base_domain`, also those made under the one before: a server gets
/// its domain when its owner has one. With a private one, apps are at ports of `address`; the
/// dashboard always is (`forkrail_common::ports`).
async fn name(ctx: &Ctx, base_domain: &str, address: Option<IpAddr>) -> Result<()> {
    let address = address.map(|a| a.to_string());
    let settings = ctx.store.get_value::<Settings>(SETTINGS_KEY).await?;
    let before = settings.as_ref().map(|s| s.base_domain.clone()).filter(|before| before != base_domain);
    if let Some(before) = &before {
        // The settings are last: a server that stops half way does it again.
        for key in ctx.store.list(DEPLOYMENTS_PREFIX).await? {
            let is = ctx.store.get_value::<DeploymentRecord>(&key).await?;
            if is.is_some_and(|record| record.hosts.iter().any(|host| moved(host, before, base_domain).is_some())) {
                ctx.store.update::<DeploymentRecord, _>(&key, |record| {
                    let mut record = record.context("it's gone")?;
                    for host in &mut record.hosts {
                        *host = moved(host, before, base_domain).unwrap_or_else(|| std::mem::take(host));
                    }
                    Ok(record)
                })
                .await?;
            }
        }
    }
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    let storage = routes.storage_host.as_ref().filter(|host| !host.is_empty());
    if before.is_some() || routes.address != address || address.is_some() && storage.is_some_and(|host| !routes.ports.contains_key(host)) {
        forkrail_cli::edge::update_routes(ctx, |routes| {
            let mut routes = routes.unwrap_or_default();
            if let Some(before) = &before {
                routes.storage_host = routes.storage_host.take().map(|host| moved(&host, before, base_domain).unwrap_or(host));
                routes.hosts = std::mem::take(&mut routes.hosts).into_iter().map(|(host, id)| (moved(&host, before, base_domain).unwrap_or(host), id)).collect();
            }
            routes.address.clone_from(&address);
            Ok(routes)
        })
        .await?;
    }
    if settings.is_none() || before.is_some() {
        let settings = Settings { base_domain: base_domain.to_owned(), ..settings.unwrap_or_default() };
        ctx.store.put_bytes(SETTINGS_KEY, serde_json::to_vec_pretty(&settings)?, "application/json").await?;
    }
    Ok(())
}

/// What `host` is called under `to`, if it's a name under `from`.
fn moved(host: &str, from: &str, to: &str) -> Option<String> {
    let label = host.strip_suffix(from)?.strip_suffix('.')?;
    (!label.contains('.')).then(|| format!("{label}.{to}"))
}

/// The image optimizer (deploy/image), which the router runs in a box like an app's: the package
/// this version of forkrail came with.
async fn image_optimizer(ctx: &Ctx) -> Result<()> {
    let zip = std::env::var_os("FORKRAIL_IMAGE_ZIP").map_or_else(|| IMAGE_ZIP.into(), std::path::PathBuf::from);
    let zip = match tokio::fs::read(&zip).await {
        Ok(zip) => zip,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(zip = %zip.display(), "without its package, no image is optimized");
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", zip.display())),
    };
    let functions = aws_sdk_lambda::Client::new(&ctx.config);
    let (sha, key) = (sha256(&zip), format!("image/{IMAGE_FUNCTION}.zip"));
    let there = functions.get_function_configuration().function_name(IMAGE_FUNCTION).send().await;
    if there.as_ref().is_ok_and(|f| f.code_sha256() == Some(&sha)) {
        return Ok(());
    }
    ctx.store.put_bytes(&key, zip, "application/zip").await?;
    if there.is_ok() {
        functions.update_function_code().function_name(IMAGE_FUNCTION).s3_bucket(&ctx.install.bucket).s3_key(&key).send().await.map_err(|e| said(&e))?;
        return Ok(());
    }
    let code = FunctionCode::builder().s3_bucket(&ctx.install.bucket).s3_key(&key).build();
    // It has no key to the store: what it reads and makes goes through the router.
    let env = Environment::builder().variables("FORKRAIL_APP_ENTRY", "serve.mjs").build();
    let role = format!("arn:aws:iam::{}:role/{IMAGE_FUNCTION}", ctx.install.account);
    let made = functions.create_function().function_name(IMAGE_FUNCTION).role(role).runtime(Runtime::from("nodejs24.x")).handler("serve.mjs").memory_size(IMAGE_MEMORY_MB).timeout(30).environment(env).code(code);
    made.send().await.map(drop).map_err(|e| said(&e))
}

/// A package's hash as Lambda says it.
fn sha256(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

fn said<E: std::error::Error + 'static>(e: &E) -> anyhow::Error {
    anyhow::anyhow!("{}", aws_sdk_sqs::error::DisplayErrorContext(e))
}

async fn make(tables: &aws_sdk_dynamodb::Client, table: &Table) -> Result<()> {
    let keys = |names: &[&str]| -> Result<Vec<KeySchemaElement>> {
        let kinds = [KeyType::Hash, KeyType::Range];
        names.iter().zip(kinds).map(|(name, kind)| Ok(KeySchemaElement::builder().attribute_name(*name).key_type(kind).build()?)).collect()
    };
    let mut named: Vec<&str> = table.keys.iter().chain(table.indexes.iter().flat_map(|(_, keys, _)| keys)).copied().collect();
    named.sort_unstable();
    named.dedup();
    let named = named.into_iter().map(|name| {
        let kind = if name == NUMBER { ScalarAttributeType::N } else { ScalarAttributeType::S };
        Ok(AttributeDefinition::builder().attribute_name(name).attribute_type(kind).build()?)
    });
    let indexes = table.indexes.iter().map(|(name, on, whole)| {
        let projection = match whole {
            true => Projection::builder().projection_type(ProjectionType::All),
            false => Projection::builder().projection_type(ProjectionType::Include).non_key_attributes("v"),
        };
        Ok(GlobalSecondaryIndex::builder().index_name(*name).set_key_schema(Some(keys(on)?)).projection(projection.build()).build()?)
    });
    let indexes: Vec<GlobalSecondaryIndex> = indexes.collect::<Result<_>>()?;
    let made = tables
        .create_table()
        .table_name(table.name)
        .billing_mode(BillingMode::PayPerRequest)
        .set_attribute_definitions(Some(named.collect::<Result<_>>()?))
        .set_key_schema(Some(keys(table.keys)?))
        .set_global_secondary_indexes((!indexes.is_empty()).then_some(indexes))
        .send()
        .await;
    match made {
        Err(e) if e.as_service_error().is_some_and(|e| e.is_resource_in_use_exception()) => return Ok(()),
        made => made.map_err(|e| said(&e))?,
    };
    if let Some(ttl) = table.ttl {
        let ttl = TimeToLiveSpecification::builder().attribute_name(ttl).enabled(true).build()?;
        tables.update_time_to_live().table_name(table.name).time_to_live_specification(ttl).send().await.map_err(|e| said(&e))?;
    }
    Ok(())
}

/// What the buckets' lifecycle rules delete on AWS (the installer's `with_own_rules`, queues.yaml).
pub fn expiries(ctx: &Ctx) -> Vec<Expiry> {
    let own = forkrail_cli::install::steps::EXPIRING.iter().map(|(_, prefix, days)| Expiry { bucket: ctx.install.bucket.clone(), prefix: (*prefix).to_owned(), days: *days as u32 });
    own.chain([Expiry { bucket: ctx.install.queue_bucket(), prefix: String::new(), days: 8 }]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_domain_takes_the_deployments_along() {
        let to = |host| moved(host, "forkrail.internal", "apps.example.com");
        assert_eq!(to("shop-a1b2c3d4.forkrail.internal").as_deref(), Some("shop-a1b2c3d4.apps.example.com"));
        for other in ["shop.example.com", "forkrail.internal", "a.b.forkrail.internal", "shopforkrail.internal"] {
            assert_eq!(to(other), None, "{other}");
        }
    }
}
