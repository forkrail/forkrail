//! `forkrail db …`: the install's Postgres, Redis and SQLite databases (databases.rs), made at a
//! provider in your own account there (Neon, Supabase, Prisma Postgres, Upstash, Turso), or added
//! by a connection string; and on a server of your own, on that server's Postgres.
//! Signed in, each op goes through the dashboard's API as you (`POST /api/v1/databases/op`); with
//! `--aws`, straight to the install. A database is named by its id or its name. A partner's key is
//! read from stdin, never from the command line, where the shell's history would keep it.

use std::io::{IsTerminal, Read};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};

use crate::databases::{self as d, DbOp, Kind, Partner, Setup};
use crate::state::EnvTarget;
use crate::routing_cli::Via;

#[derive(Subcommand)]
pub enum DbCommand {
    /// The databases, and the provider accounts linked.
    Ls,
    /// Make a database: `postgres` at neon, supabase or prisma, `redis` at upstash, `sqlite` at
    /// turso, in the account linked there; or add one you have elsewhere with `--url` (its
    /// connection string is read from stdin). On a server of your own, `postgres` without a partner
    /// is made on that server.
    Create {
        /// postgres, redis or sqlite (Turso).
        kind: String,
        name: String,
        /// neon, supabase, prisma, upstash, turso or server (a server of your own).
        #[arg(long, conflicts_with = "url")]
        partner: Option<String>,
        /// The region your functions run in that it's made nearest (us-east-1, fra1, ...): the
        /// install's own region if left out. (`--region` is the install's region, for every command.)
        #[arg(long)]
        near: Option<String>,
        /// Add a database from another provider by its connection string, read from stdin.
        #[arg(long)]
        url: bool,
        /// Neon: turn on Neon Auth in it.
        #[arg(long)]
        auth: bool,
        /// Supabase: the prefix your framework's browser variables take (NEXT_PUBLIC_, VITE_, PUBLIC_, ...).
        #[arg(long)]
        public_prefix: Option<String>,
        /// Upstash: also read it from this region (again for more).
        #[arg(long = "read-region")]
        read_regions: Vec<String>,
        /// Upstash: its plan there (free, payg, fixed_250mb, ...).
        #[arg(long)]
        plan: Option<String>,
        /// Upstash: drop the least used keys when it's full.
        #[arg(long)]
        eviction: bool,
    },
    /// A database: where it is, its projects, and its connection string with the password hidden.
    Show { db: String },
    /// Its connection string, password and all.
    Url { db: String },
    /// Write its connection into PROJECT's env vars, on every target: the names Vercel's
    /// integrations write (DATABASE_URL, KV_REST_API_URL, …). Redeploy it to use the database.
    Connect {
        db: String,
        project: String,
        /// Put PREFIX_ before each name (after NEXT_PUBLIC_), for a second database.
        #[arg(long)]
        prefix: Option<String>,
        /// Only this environment: production, preview or development (again for more). Default: all three.
        #[arg(long = "target")]
        targets: Vec<String>,
    },
    /// Take its env vars off PROJECT.
    Disconnect { db: String, project: String },
    Rename { db: String, name: String },
    /// Remove a database from Forkrail, with its projects' env vars. With --at-partner, delete it
    /// at its partner too, with all its data, as one on your own server always is.
    Rm {
        db: String,
        #[arg(long)]
        at_partner: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Link your account at neon, supabase, prisma, upstash or turso, with a key made there
    /// (Supabase: an access token; Prisma: a service token), read from stdin.
    Link {
        partner: String,
        /// Upstash: the account's email, which its key goes with.
        #[arg(long)]
        email: Option<String>,
        /// Neon, Supabase or Turso: the organization (Prisma: the workspace) to make databases in,
        /// when the key reaches several.
        #[arg(long)]
        org: Option<String>,
    },
    /// Forget a linked account and its key. Its databases, and the env vars written, stay.
    Unlink { partner: String },
}

pub async fn run(via: Via<'_>, command: DbCommand) -> Result<()> {
    match command {
        DbCommand::Ls => {
            let list = send(&via, DbOp::List).await?;
            let dbs = list["databases"].as_array().cloned().unwrap_or_default();
            if dbs.is_empty() {
                println!("no databases yet: forkrail db create postgres NAME{}", if list["here"] == true { "" } else { " --partner neon" });
            } else {
                println!("{:<24} {:<18} {:<9} {:<17} {:<10}  PROJECTS", "NAME", "ID", "KIND", "PROVIDER", "REGION");
                for db in &dbs {
                    let projects: Vec<&str> = db["projects"].as_array().into_iter().flatten().filter_map(|c| c["project"].as_str()).collect();
                    println!(
                        "{:<24} {:<18} {:<9} {:<17} {:<10}  {}",
                        db["name"].as_str().unwrap_or(""),
                        db["id"].as_str().unwrap_or(""),
                        db["kind"].as_str().unwrap_or(""),
                        label(db["partner"].as_str().unwrap_or("")),
                        db["region"].as_str().unwrap_or("-"),
                        if projects.is_empty() { "-".to_owned() } else { projects.join(", ") }
                    );
                }
            }
            let links = list["links"].as_array().cloned().unwrap_or_default();
            if !links.is_empty() {
                println!();
                for l in links {
                    println!("linked: {} ({})", label(l["partner"].as_str().unwrap_or("")), l["account"].as_str().unwrap_or(""));
                }
            }
        }
        command @ DbCommand::Create { .. } => {
            let op = create_op(&via, command).await?;
            let partner = op.partner().unwrap_or(Partner::Url);
            let made = send(&via, op).await?;
            let name = made["name"].as_str().unwrap_or("");
            let at = if partner == Partner::Server { "on this server".to_owned() } else { format!("at {}", partner.label()) };
            println!("created {name} ({}) {at}", made["id"].as_str().unwrap_or(""));
            if let Some(warning) = made["warning"].as_str() {
                eprintln!("{warning}");
            }
            println!("connect it to a project: forkrail db connect {name} PROJECT");
        }
        DbCommand::Show { db } => {
            let id = resolve(&via, &db).await?;
            let it = send(&via, DbOp::Get { id }).await?;
            println!("name:      {}", it["name"].as_str().unwrap_or(""));
            println!("id:        {}", it["id"].as_str().unwrap_or(""));
            println!("kind:      {}", it["kind"].as_str().unwrap_or(""));
            println!("provider:  {}", label(it["partner"].as_str().unwrap_or("")));
            if let Some(region) = it["region"].as_str() {
                println!("region:    {region}");
            }
            println!("url:       {}", it["shown"].as_str().unwrap_or(""));
            if let Some(bytes) = it["stats"]["bytes"].as_u64() {
                println!("size:      {}", size(bytes));
            }
            if let Some(open) = it["openUrl"].as_str() {
                println!("open:      {open}");
            }
            for c in it["projects"].as_array().into_iter().flatten() {
                let prefix = c["prefix"].as_str().map(|p| format!(" (prefix {p})")).unwrap_or_default();
                println!("project:   {}{prefix}", c["project"].as_str().unwrap_or(""));
            }
            if let Some(problem) = it["problem"].as_str() {
                eprintln!("couldn't reach it just now: {problem}");
            }
        }
        DbCommand::Url { db } => {
            let id = resolve(&via, &db).await?;
            println!("{}", send(&via, DbOp::Secret { id }).await?["url"].as_str().unwrap_or(""));
        }
        DbCommand::Connect { db, project, prefix, targets } => {
            let targets = targets_of(&targets)?;
            let id = resolve(&via, &db).await?;
            let done = send(&via, DbOp::Connect { id, project: project.clone(), prefix, targets }).await?;
            let envs: Vec<&str> = done["envs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let on: Vec<&str> = done["targets"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            println!("{project} connected: {} set on {}. Redeploy it to use the database.", envs.join(", "), on.join(", "));
        }
        DbCommand::Disconnect { db, project } => {
            let id = resolve(&via, &db).await?;
            send(&via, DbOp::Disconnect { id, project: project.clone() }).await?;
            println!("{project} disconnected: its env vars for {db} are gone");
        }
        DbCommand::Rename { db, name } => {
            let id = resolve(&via, &db).await?;
            send(&via, DbOp::Rename { id, name: name.clone() }).await?;
            println!("renamed to {name}");
        }
        DbCommand::Rm { db, at_partner, yes } => {
            let id = resolve(&via, &db).await?;
            confirm_rm(&db, at_partner, yes)?;
            let done = send(&via, DbOp::Delete { id, partner: at_partner }).await?;
            if done["atPartner"].as_bool() == Some(true) {
                println!("{db} deleted, with all its data");
            } else {
                println!("{db} removed from Forkrail");
            }
        }
        DbCommand::Link { partner, email, org } => {
            let op = link_op(&partner, email, org)?;
            let partner = op.partner().unwrap_or(Partner::Url);
            let link = send(&via, op).await?;
            println!("{} linked: {}", partner.label(), link["account"].as_str().unwrap_or(""));
        }
        DbCommand::Unlink { partner } => {
            let partner = partner_of(&partner)?;
            send(&via, DbOp::Unlink { partner }).await?;
            println!("{} unlinked: its databases and the env vars written stay", partner.label());
        }
    }
    Ok(())
}

/// `forkrail db … --json`, through a login: the install's answer as it is, for scripts and coding
/// agents. A connection string is in it only for `url`, as without --json.
pub async fn json(via: Via<'_>, command: DbCommand) -> Result<Value> {
    let op = match command {
        DbCommand::Ls => DbOp::List,
        command @ DbCommand::Create { .. } => create_op(&via, command).await?,
        DbCommand::Show { db } => DbOp::Get { id: resolve(&via, &db).await? },
        DbCommand::Url { db } => DbOp::Secret { id: resolve(&via, &db).await? },
        DbCommand::Connect { db, project, prefix, targets } => DbOp::Connect { id: resolve(&via, &db).await?, project, prefix, targets: targets_of(&targets)? },
        DbCommand::Disconnect { db, project } => DbOp::Disconnect { id: resolve(&via, &db).await?, project },
        DbCommand::Rename { db, name } => DbOp::Rename { id: resolve(&via, &db).await?, name },
        DbCommand::Rm { db, at_partner, yes } => {
            let id = resolve(&via, &db).await?;
            confirm_rm(&db, at_partner, yes)?;
            DbOp::Delete { id, partner: at_partner }
        }
        DbCommand::Link { partner, email, org } => link_op(&partner, email, org)?,
        DbCommand::Unlink { partner } => DbOp::Unlink { partner: partner_of(&partner)? },
    };
    send(&via, op).await
}

/// `db create`'s op; another provider's connection string is read from stdin.
async fn create_op(via: &Via<'_>, command: DbCommand) -> Result<DbOp> {
    let DbCommand::Create { kind, name, partner, near: region, url, auth, public_prefix, read_regions, plan, eviction } = command else {
        bail!("not a create");
    };
    let kind: Kind = serde_json::from_value(json!(kind)).context("KIND: postgres, redis or sqlite")?;
    let (partner, region, url) = if url {
        (Partner::Url, None, Some(read_secret("connection string")?))
    } else if partner.is_none() && kind == Kind::Postgres && send(via, DbOp::List).await?["here"] == true {
        (Partner::Server, region, None)
    } else {
        let partner = partner.context(match kind {
            Kind::Postgres => "name its --partner: neon, supabase or prisma (or add one you have with --url)",
            Kind::Redis => "name its --partner: upstash (or add one you have with --url)",
            Kind::Sqlite => "name its --partner: turso",
        })?;
        (partner_of(&partner)?, region, None)
    };
    let setup = Setup { auth: auth.then_some(true), public_prefix, read_regions, plan, eviction: eviction.then_some(true) };
    Ok(DbOp::Create { kind, partner, name, region, url, setup })
}

/// `db link`'s op; the key is read from stdin, never from the command line.
fn link_op(partner: &str, email: Option<String>, org: Option<String>) -> Result<DbOp> {
    let partner = partner_of(partner)?;
    match partner {
        Partner::Url => bail!("another provider has no account to link: forkrail db create KIND NAME --url"),
        Partner::Server => bail!("your own server has no account to link: forkrail db create postgres NAME"),
        _ => {}
    }
    if partner == Partner::Upstash && email.is_none() {
        bail!("Upstash's key goes with your Upstash account's --email");
    }
    let what = if partner == Partner::Supabase { "Supabase access token" } else { "API key" };
    let key = read_secret(what)?;
    Ok(DbOp::Link { partner, key, email, org })
}

/// `--target`s, or every target for none.
fn targets_of(targets: &[String]) -> Result<Option<Vec<EnvTarget>>> {
    let targets: Vec<EnvTarget> = targets.iter().map(|t| serde_json::from_value(json!(t.to_ascii_lowercase())).with_context(|| format!("{t:?}: production, preview or development"))).collect::<Result<_>>()?;
    Ok((!targets.is_empty()).then_some(targets))
}

fn confirm_rm(db: &str, at_partner: bool, yes: bool) -> Result<()> {
    if yes {
        return Ok(());
    }
    if at_partner {
        bail!("this deletes {db} at its provider too, with all its data, and its projects' env vars: add --yes");
    }
    bail!("this removes {db} from Forkrail and its projects' env vars (at a provider it stays there, on your own server its data goes too): add --yes")
}

fn partner_of(name: &str) -> Result<Partner> {
    let name = name.to_ascii_lowercase();
    let name = if name == "prisma-postgres" { "prisma".to_owned() } else { name };
    serde_json::from_value(json!(name)).with_context(|| format!("{name:?}: neon, supabase, upstash, prisma, turso, or server on a server of your own"))
}

fn label(partner: &str) -> &'static str {
    partner_of(partner).map_or("", Partner::label)
}

/// A secret from stdin, without echoing it, or piped in. A trailing newline is dropped.
fn read_secret(what: &str) -> Result<String> {
    let value = if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("paste the {what} (it isn't shown): "))?
    } else {
        let mut value = String::new();
        std::io::stdin().read_to_string(&mut value)?;
        value
    };
    let value = value.trim().to_owned();
    if value.is_empty() {
        bail!("no {what} given");
    }
    Ok(value)
}

/// A database's id, from its id or its name.
async fn resolve(via: &Via<'_>, db: &str) -> Result<String> {
    let list = send(via, DbOp::List).await?;
    let dbs = list["databases"].as_array().cloned().unwrap_or_default();
    let found = dbs.iter().find(|s| s["id"].as_str() == Some(db)).or_else(|| dbs.iter().find(|s| s["name"].as_str() == Some(db))).and_then(|s| s["id"].as_str());
    found.map(str::to_owned).with_context(|| format!("no database named {db}: forkrail db ls"))
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b if b < 1024 * 1024 * 1024 => format!("{:.1} MB", b as f64 / 1024.0 / 1024.0),
        b => format!("{:.2} GB", b as f64 / 1024.0 / 1024.0 / 1024.0),
    }
}

async fn send(via: &Via<'_>, op: DbOp) -> Result<Value> {
    match via {
        Via::Aws(ctx) => {
            let actor = crate::git::deployer(&std::env::current_dir()?);
            // A project named by what it was renamed to means that project (its id); the API does the same.
            let op = match op {
                DbOp::Connect { id, project, prefix, targets } => DbOp::Connect { id, project: crate::project::resolve(ctx, &project).await?, prefix, targets },
                DbOp::Disconnect { id, project } => DbOp::Disconnect { id, project: crate::project::resolve(ctx, &project).await? },
                op => op,
            };
            d::run(ctx, None, op, actor.as_deref()).await
        }
        Via::Api(client) => {
            // Only what changes nothing is asked again after a dropped connection.
            let changes = op.changes();
            let body = serde_json::to_value(&op)?;
            if changes { client.post("databases/op", body).await } else { client.ask("databases/op", body).await }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_go_to_the_api_as_it_reads_them() {
        let op = DbOp::Create { kind: Kind::Postgres, partner: partner_of("Neon").unwrap(), name: "shop-db".into(), region: Some("us-east-1".into()), url: None, setup: Setup::default() };
        assert_eq!(serde_json::to_value(&op).unwrap(), json!({"op": "create", "kind": "postgres", "partner": "neon", "name": "shop-db", "region": "us-east-1"}));
        let op = DbOp::Link { partner: Partner::Upstash, key: "k".into(), email: Some("a@b.c".into()), org: None };
        assert_eq!(serde_json::to_value(&op).unwrap(), json!({"op": "link", "partner": "upstash", "key": "k", "email": "a@b.c"}));
        assert!(partner_of("mongo").is_err());
        assert_eq!(label("url"), "Another provider");
        assert_eq!(size(1536), "1.5 KB");
    }
}
