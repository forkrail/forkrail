//! The server's own Postgres, for whoever wants a database without an account anywhere: made and kept
//! running by the helper (`crates/helper/src/postgres.rs`), from a pack that's fetched for the first
//! database (`tools.rs`). What's in it is made here: a database and a user of the same name for each
//! one on the Storage page (`forkrail_cli::databases`), which can't open any other.
//!
//! This process is its owner by the kernel's word, over the Unix socket, so there's no password to
//! keep; and it speaks no more of Postgres's protocol than that takes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use forkrail_common::boxes::{HOST_ADDRESS, Job, POSTGRES_DATA, POSTGRES_PACK, POSTGRES_PORT, POSTGRES_SOCKETS, ask_within};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::warn;

use crate::tools::Tools;

/// How long its first start may take, which makes its data.
const START: Duration = Duration::from_secs(90);
/// And anything it's asked for here.
const ANSWER: Duration = Duration::from_secs(60);
/// How often its connections are counted.
const LOOK: Duration = Duration::from_secs(10);
const AGAIN: Duration = Duration::from_secs(60);
/// Of its connections, those that one database may have.
const ONE_DATABASE: (u32, u32) = (6, 10);
/// An answer here is a few numbers and names.
const LONGEST: usize = 1 << 20;

/// Apps that are asleep keep their connections, and one that wakes can open another, so past 7 of 10
/// the ones that were unused longest end.
const MAKE_ROOM: &str = "SELECT count(pg_terminate_backend(pid)) FROM (
  SELECT pid FROM pg_stat_activity WHERE backend_type = 'client backend' AND usename <> 'postgres' AND state = 'idle' ORDER BY state_change
  LIMIT greatest(0, (SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend') - current_setting('max_connections')::int * 7 / 10)
) AS longest";

pub struct Postgres {
    helper: PathBuf,
    tools: Arc<Tools>,
}

impl Postgres {
    pub fn start(helper: PathBuf, tools: Arc<Tools>) -> Arc<Self> {
        let postgres = Arc::new(Self { helper, tools });
        tokio::spawn(postgres.clone().look_after());
        postgres
    }

    /// Where there's one, have it run from this release's pack, and its connections never run out.
    async fn look_after(self: Arc<Self>) {
        while !Path::new(POSTGRES_DATA).exists() || self.runs().await.inspect_err(|e| warn!(error = %format!("{e:#}"), "starting Postgres")).is_err() {
            tokio::time::sleep(if Path::new(POSTGRES_DATA).exists() { AGAIN } else { LOOK }).await;
        }
        loop {
            tokio::time::sleep(LOOK).await;
            let ended = async { Client::open().await?.first(MAKE_ROOM).await };
            match ended.await {
                Ok(Some(ended)) if ended != "0" => warn!(ended, "ended connections to Postgres that nothing had used for long, to have room for others"),
                Ok(_) => {}
                Err(e) => {
                    warn!(error = %format!("{e:#}"), "looking at Postgres's connections");
                    tokio::time::sleep(AGAIN).await;
                }
            }
        }
    }

    async fn runs(&self) -> Result<()> {
        self.tools.need(POSTGRES_PACK).await.map_err(anyhow::Error::msg)?;
        ask_within(&self.helper, &Job::Postgres {}, START).await.map(drop).map_err(anyhow::Error::msg)
    }

    /// What's asked through the store, as `forkrail_cli::databases` does.
    pub async fn answer(&self, request: &Value) -> Result<Value> {
        let text = |name: &str| request[name].as_str().with_context(|| format!("{name} is missing"));
        match request["op"].as_str() {
            Some("postgres_make") => self.make(text("name")?, text("password")?).await,
            Some("postgres_drop") => self.drop(text("name")?).await,
            // Before one is brought here: what it runs on is fetched while nothing waits for it yet.
            Some("postgres_ready") => self.tools.need(POSTGRES_PACK).await.map(|()| json!({"ready": true})).map_err(anyhow::Error::msg),
            Some("postgres_stats") => self.stats(text("name")?).await,
            _ => bail!("not something Postgres is asked"),
        }
    }

    /// A database called `name`, or the like if there's one, that its user of the same name owns.
    async fn make(&self, name: &str, password: &str) -> Result<Value> {
        if !(16..=128).contains(&password.len()) || !password.bytes().all(|b| b.is_ascii_alphanumeric()) {
            bail!("a password of letters and digits");
        }
        self.runs().await?;
        let mut db = Client::open().await?;
        let taken = db.rows("SELECT datname FROM pg_database UNION SELECT rolname FROM pg_roles").await?;
        let name = free(name, &taken);
        let most: u32 = db.first("SHOW max_connections").await?.and_then(|n| n.parse().ok()).context("Postgres doesn't say how many connections it takes")?;
        db.rows("REVOKE CONNECT, TEMPORARY ON DATABASE postgres, template1 FROM PUBLIC").await?;
        db.rows(&format!("CREATE ROLE \"{name}\" LOGIN PASSWORD '{password}' CONNECTION LIMIT {}", most * ONE_DATABASE.0 / ONE_DATABASE.1)).await?;
        if let Err(e) = db.rows(&format!("CREATE DATABASE \"{name}\" OWNER \"{name}\"")).await {
            let _ = db.rows(&format!("DROP ROLE \"{name}\"")).await;
            return Err(e);
        }
        db.rows(&format!("REVOKE ALL ON DATABASE \"{name}\" FROM PUBLIC")).await?;
        Ok(json!({"name": name}))
    }

    async fn drop(&self, name: &str) -> Result<Value> {
        let name = checked(name)?;
        let mut db = Client::open().await?;
        db.rows(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)")).await?;
        db.rows(&format!("DROP ROLE IF EXISTS \"{name}\"")).await?;
        Ok(json!({}))
    }

    /// What all the databases take on the disk.
    pub async fn bytes(&self) -> Result<u64> {
        let sum = Client::open().await?.first("SELECT sum(pg_database_size(oid))::bigint FROM pg_database").await?;
        Ok(sum.and_then(|n| n.parse().ok()).unwrap_or(0))
    }

    async fn stats(&self, name: &str) -> Result<Value> {
        let name = checked(name)?;
        let mut db = Client::open().await?;
        let number = |n: Option<String>| n.and_then(|n| n.parse::<u64>().ok());
        let bytes = number(db.first(&format!("SELECT pg_database_size(oid) FROM pg_database WHERE datname = '{name}'")).await?).with_context(|| format!("there's no database {name} on this server"))?;
        let connections = number(db.first(&format!("SELECT count(*) FROM pg_stat_activity WHERE datname = '{name}'")).await?);
        Ok(json!({"bytes": bytes, "connections": connections, "version": db.first("SHOW server_version").await?}))
    }
}

/// A name of ours, which needs nothing done to it to be part of a statement.
fn checked(name: &str) -> Result<&str> {
    let ours = (1..=63).contains(&name.len()) && name.starts_with(|c: char| c.is_ascii_lowercase()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') && !name.starts_with("pg_") && !["postgres", "template0", "template1"].contains(&name);
    if ours { Ok(name) } else { Err(anyhow!("{name:?} isn't a database's name")) }
}

/// `wanted` as Postgres takes it without quotes, and with a number if it's `taken`.
fn free(wanted: &str, taken: &[Vec<Option<String>>]) -> String {
    let mut name: String = wanted.chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '_' }).take(55).collect();
    if checked(&name).is_err() {
        name = format!("db_{name}");
    }
    let is_taken = |name: &str| taken.iter().flatten().flatten().any(|t| t == name);
    (1u32..).map(|n| if n == 1 { name.clone() } else { format!("{name}_{n}") }).find(|name| !is_taken(name)).expect("numbers don't end")
}

/// `forkrail-server postgres-certificate`: one of its own making into its data's `folder`, for code
/// that asks for an encrypted connection, as every provider's is. Nobody checks it: between a box
/// and its server there's nobody to be in the middle.
pub fn certificate(folder: &Path) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut params = rcgen::CertificateParams::new(vec!["forkrail-postgres".to_owned(), HOST_ADDRESS.to_string()])?;
    params.not_after = rcgen::date_time_ymd(2120, 1, 1);
    let key = rcgen::KeyPair::generate()?;
    for (name, text) in [("server.crt", params.self_signed(&key)?.pem()), ("server.key", key.serialize_pem())] {
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(folder.join(name))?.write_all(text.as_bytes())?;
    }
    Ok(())
}

/// A connection as Postgres's owner.
struct Client(BufReader<UnixStream>);

impl Client {
    async fn open() -> Result<Self> {
        let socket = format!("{POSTGRES_SOCKETS}/.s.PGSQL.{POSTGRES_PORT}");
        let opened = async {
            let mut client = Self(BufReader::new(UnixStream::connect(&socket).await?));
            let hello = [&196_608u32.to_be_bytes()[..], b"user\0postgres\0database\0postgres\0application_name\0forkrail\0\0"].concat();
            client.0.write_u32(hello.len() as u32 + 4).await?;
            client.0.write_all(&hello).await?;
            client.answer().await?;
            anyhow::Ok(client)
        };
        tokio::time::timeout(ANSWER, opened).await.context("it didn't answer")?.context("this server's Postgres")
    }

    /// Run one statement: the rows it gives, as text.
    async fn rows(&mut self, statement: &str) -> Result<Vec<Vec<Option<String>>>> {
        let asked = async {
            self.0.write_u8(b'Q').await?;
            self.0.write_u32(statement.len() as u32 + 5).await?;
            self.0.write_all(statement.as_bytes()).await?;
            self.0.write_u8(0).await?;
            self.answer().await
        };
        tokio::time::timeout(ANSWER, asked).await.context("Postgres didn't answer")?
    }

    async fn first(&mut self, statement: &str) -> Result<Option<String>> {
        Ok(self.rows(statement).await?.into_iter().next().and_then(|row| row.into_iter().next()).flatten())
    }

    /// What it says until it's ready for the next statement.
    async fn answer(&mut self) -> Result<Vec<Vec<Option<String>>>> {
        let (mut rows, mut failed) = (Vec::new(), None);
        loop {
            let kind = match self.0.read_u8().await {
                Ok(kind) => kind,
                // One that ends the connection says why first.
                Err(e) => return Err(failed.unwrap_or_else(|| e.into())),
            };
            let size = (self.0.read_u32().await? as usize).checked_sub(4).filter(|s| *s <= LONGEST).context("not an answer of Postgres's")?;
            let mut body = vec![0; size];
            self.0.read_exact(&mut body).await?;
            match kind {
                b'Z' => return failed.map_or(Ok(rows), Err),
                b'D' => rows.push(row(&body).context("not a row of Postgres's")?),
                b'E' => failed = Some(anyhow!("Postgres: {}", said(&body))),
                b'R' if body[..] != [0; 4] => bail!("Postgres wants a password"),
                _ => {}
            }
        }
    }
}

/// A row's values: how many, then each one's length (or -1 for none) and text.
fn row(mut body: &[u8]) -> Option<Vec<Option<String>>> {
    let count = u16::from_be_bytes(body.split_off(..2)?.try_into().ok()?);
    (0..count)
        .map(|_| {
            let size = i32::from_be_bytes(body.split_off(..4)?.try_into().ok()?);
            match usize::try_from(size) {
                Ok(size) => Some(Some(String::from_utf8_lossy(body.split_off(..size)?).into_owned())),
                Err(_) => Some(None),
            }
        })
        .collect()
}

/// An error's message, of its fields: a letter each, then text up to a zero.
fn said(body: &[u8]) -> String {
    let message = body.split(|b| *b == 0).find_map(|field| field.strip_prefix(b"M"));
    message.map_or_else(|| "it failed".to_owned(), |m| String::from_utf8_lossy(m).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_needs_no_quotes() {
        for name in ["shop", "shop_2", "db_1"] {
            assert!(checked(name).is_ok(), "{name}");
        }
        for name in ["", "1shop", "Shop", "a-b", "a\"; DROP", "a'b", "postgres", "template1", "pg_shop", &"a".repeat(64)] {
            assert!(checked(name).is_err(), "{name:?}");
        }
        let taken = [vec![Some("shop".to_owned())], vec![Some("shop_2".to_owned())], vec![Some("postgres".to_owned())]];
        assert_eq!(free("crm", &taken), "crm");
        assert_eq!(free("shop", &taken), "shop_3");
        assert_eq!(free("my-shop", &taken), "my_shop");
        assert_eq!(free("postgres", &taken), "db_postgres");
        assert_eq!(free("2nd", &taken), "db_2nd");
        assert!(checked(&free(&"x-".repeat(32), &taken)).is_ok());
    }

    #[tokio::test]
    async fn it_reads_what_postgres_says() {
        let message = |kind: u8, body: &[u8]| [&[kind][..], &(body.len() as u32 + 4).to_be_bytes(), body].concat();
        let said = |parts: Vec<Vec<u8>>| async move {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            theirs.write_all(&parts.concat()).await.unwrap();
            drop(theirs);
            Client(BufReader::new(ours)).answer().await
        };
        let row = message(b'D', b"\0\x02\0\0\0\x01a\xff\xff\xff\xff");
        let rows = said(vec![message(b'T', b"\0\0"), row, message(b'C', b"SELECT 1\0"), message(b'Z', b"I")]).await.unwrap();
        assert_eq!(rows, [[Some("a".to_owned()), None]]);
        let refused = message(b'E', b"SERROR\0C42P04\0Mdatabase \"shop\" already exists\0\0");
        let why = said(vec![refused.clone(), message(b'Z', b"I")]).await.unwrap_err();
        assert_eq!(why.to_string(), "Postgres: database \"shop\" already exists");
        // And where it ends there, as when it's shutting down.
        assert!(said(vec![refused]).await.unwrap_err().to_string().contains("already exists"));
        assert!(said(vec![message(b'R', &[0, 0, 0, 10])]).await.is_err(), "a password");
        assert!(said(vec![message(b'D', b"\0\x02\0\0\0\x09a")]).await.is_err(), "cut short");
    }
}
