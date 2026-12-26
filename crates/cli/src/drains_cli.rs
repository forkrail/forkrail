//! `forkrail drains …`: a project's drains (drains.rs), which send its logs or its Web Analytics
//! events to an HTTPS endpoint of yours within seconds, in Vercel's shapes and with its signature.
//! Signed in, each op goes through the dashboard's API as you (`POST /api/v1/projects/<p>/drains`);
//! with `--aws`, straight to the install. A drain is named by its id or its name. Header values,
//! which often hold an API key, can be read from stdin, so the shell's history doesn't keep them.

use std::io::{IsTerminal, Read};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use forkrail_common::drains::{Format, Kind};
use serde_json::Value;

use crate::drains::{self as d, DrainsOp, Header};
use crate::routing_cli::Via;

/// The log sources the routers send (`drains::SOURCES` also keeps Vercel's `edge`, which none is).
const LOG_SOURCES: [&str; 6] = ["lambda", "static", "external", "firewall", "redirect", "build"];

#[derive(Subcommand)]
pub enum DrainsCommand {
    /// PROJECT's drains, and how each did over the last day (signed in).
    Ls { project: String },
    /// Send PROJECT's logs (or, with --type analytics, its page views and events) to URL. Prints
    /// the drain's signing secret, the only time it's shown, and sends a test record.
    Add {
        project: String,
        name: String,
        /// Where it's sent: an HTTPS address.
        url: String,
        /// logs (requests, functions' and builds' output) or analytics (page views and events).
        #[arg(long = "type", default_value = "logs")]
        kind: String,
        /// Only these log sources: lambda, static, external, firewall, redirect, build (again for
        /// more). Default: every one.
        #[arg(long = "source")]
        sources: Vec<String>,
        /// Only production or preview. Default: both.
        #[arg(long = "env")]
        environments: Vec<String>,
        /// Keep this percent of requests (with their lines), or of visitors: 1 to 100.
        #[arg(long)]
        sample: Option<u8>,
        /// One record a line (NDJSON) instead of one JSON array.
        #[arg(long)]
        ndjson: bool,
        /// Send payloads as they are, not gzipped.
        #[arg(long)]
        no_gzip: bool,
        /// A header sent with every payload, as `Name: value` (again for more).
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Read more headers from stdin, one `Name: value` a line: keys stay out of the shell's history.
        #[arg(long)]
        headers_stdin: bool,
        /// Read the signing secret from stdin instead of making one (16 to 256 characters).
        #[arg(long, conflicts_with = "headers_stdin")]
        secret_stdin: bool,
    },
    /// Send DRAIN one test record now, and say how it went.
    Test { project: String, drain: String },
    /// Stop sending to DRAIN until it's resumed.
    Pause { project: String, drain: String },
    /// Send to DRAIN again.
    Resume { project: String, drain: String },
    /// Delete DRAIN: nothing more is sent to it.
    Rm { project: String, drain: String },
}

pub async fn run(via: Via<'_>, command: DrainsCommand) -> Result<()> {
    match command {
        DrainsCommand::Ls { project } => {
            let list = send(&via, DrainsOp::List { project: project.clone() }).await?;
            let drains = list["drains"].as_array().cloned().unwrap_or_default();
            if drains.is_empty() {
                println!("{project} has no drains: forkrail drains add {project} NAME https://…");
                return Ok(());
            }
            println!("{:<22} {:<22} {:<10} {:<12} {:<9}  URL", "ID", "NAME", "TYPE", "STATE", "LAST DAY");
            for drain in &drains {
                let s = |k: &str| drain[k].as_str().unwrap_or("-").to_owned();
                let kind = if s("type") == "analytics" { "analytics" } else { "logs" };
                let (state, day) = state_of(drain);
                println!("{:<22} {:<22} {:<10} {:<12} {:<9}  {}", s("id"), clip(&s("name"), 22), kind, state, day, s("url"));
            }
        }
        command @ DrainsCommand::Add { .. } => {
            let op = add_op(command)?;
            let project = op.project().to_owned();
            let made = send(&via, op).await?;
            let drain = &made["drain"];
            let id = drain["id"].as_str().unwrap_or("?");
            eprintln!("==> drain {} ({id}) sends {project}'s {} to {}", drain["name"].as_str().unwrap_or("?"), if drain["type"] == "analytics" { "page views and events" } else { "logs" }, drain["url"].as_str().unwrap_or("?"));
            eprintln!("    Each payload is signed: x-vercel-signature is the HMAC-SHA1 (hex) of the body with this secret. It isn't shown again.");
            println!("{}", made["secret"].as_str().unwrap_or_default());
            if let Some(test) = drain["test"]["id"].as_str() {
                report(&tested(&via, &project, id, test).await?);
            }
        }
        DrainsCommand::Test { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            let asked = send(&via, DrainsOp::Test { project: project.clone(), id: id.clone() }).await?;
            let test = asked["test"].as_str().context("no test was asked for")?.to_owned();
            report(&tested(&via, &project, &id, &test).await?);
        }
        DrainsCommand::Pause { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            send(&via, paused(&project, &id, true)).await?;
            eprintln!("==> paused {drain}: nothing is sent to it until `forkrail drains resume {project} {drain}`");
        }
        DrainsCommand::Resume { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            send(&via, paused(&project, &id, false)).await?;
            eprintln!("==> {drain} sends again");
        }
        DrainsCommand::Rm { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            send(&via, DrainsOp::Delete { project: project.clone(), id }).await?;
            eprintln!("==> deleted drain {drain} of {project}");
        }
    }
    Ok(())
}

/// `--json`: the answer as it came, one document. A new drain's test is waited for.
pub async fn json(via: Via<'_>, command: DrainsCommand) -> Result<Value> {
    Ok(match command {
        DrainsCommand::Ls { project } => send(&via, DrainsOp::List { project }).await?,
        command @ DrainsCommand::Add { .. } => {
            let op = add_op(command)?;
            let project = op.project().to_owned();
            let mut made = send(&via, op).await?;
            if let (Some(id), Some(test)) = (made["drain"]["id"].as_str().map(str::to_owned), made["drain"]["test"]["id"].as_str().map(str::to_owned)) {
                made["tested"] = tested(&via, &project, &id, &test).await?;
            }
            made
        }
        DrainsCommand::Test { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            let asked = send(&via, DrainsOp::Test { project: project.clone(), id: id.clone() }).await?;
            let test = asked["test"].as_str().context("no test was asked for")?.to_owned();
            tested(&via, &project, &id, &test).await?
        }
        DrainsCommand::Pause { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            send(&via, paused(&project, &id, true)).await?
        }
        DrainsCommand::Resume { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            send(&via, paused(&project, &id, false)).await?
        }
        DrainsCommand::Rm { project, drain } => {
            let id = resolve(&via, &project, &drain).await?;
            send(&via, DrainsOp::Delete { project, id }).await?
        }
    })
}

fn paused(project: &str, id: &str, paused: bool) -> DrainsOp {
    DrainsOp::Update { project: project.to_owned(), id: id.to_owned(), name: None, url: None, format: None, gzip: None, sources: None, environments: None, sample: None, paused: Some(paused), secret: None, headers: None }
}

/// `drains add`'s op: headers from the command line and stdin, a secret from stdin.
fn add_op(command: DrainsCommand) -> Result<DrainsOp> {
    let DrainsCommand::Add { project, name, url, kind, sources, environments, sample, ndjson, no_gzip, headers, headers_stdin, secret_stdin } = command else {
        bail!("not an add");
    };
    let kind = match kind.to_ascii_lowercase().as_str() {
        "logs" | "log" => Kind::Log,
        "analytics" | "web-analytics" => Kind::Analytics,
        other => bail!("--type {other:?}: logs or analytics"),
    };
    if kind == Kind::Analytics && !sources.is_empty() {
        bail!("a Web Analytics drain takes page views and events: --source is for logs");
    }
    if let Some(s) = sources.iter().find(|s| !LOG_SOURCES.contains(&s.to_ascii_lowercase().as_str())) {
        bail!("--source {s:?}: lambda, static, external, firewall, redirect or build");
    }
    if let Some(e) = environments.iter().find(|e| !forkrail_common::drains::ENVIRONMENTS.contains(&e.to_ascii_lowercase().as_str())) {
        bail!("--env {e:?}: production or preview");
    }
    if sample.is_some_and(|p| !(1..=100).contains(&p)) {
        bail!("--sample: 1 to 100 percent");
    }
    if let Some(why) = forkrail_common::drains::url_problem(url.trim()) {
        bail!("{url}: {why}");
    }
    let mut parsed = headers.iter().map(|h| header_of(h)).collect::<Result<Vec<_>>>()?;
    if headers_stdin {
        for line in read_stdin("headers, one `Name: value` a line")?.lines().filter(|l| !l.trim().is_empty()) {
            parsed.push(header_of(line)?);
        }
    }
    let secret = if secret_stdin { Some(read_stdin("signing secret")?.trim().to_owned()) } else { None };
    Ok(DrainsOp::Create {
        project,
        name,
        kind,
        url: url.trim().to_owned(),
        format: if ndjson { Format::Ndjson } else { Format::Json },
        gzip: !no_gzip,
        sources: sources.iter().map(|s| s.to_ascii_lowercase()).collect(),
        environments: environments.iter().map(|e| e.to_ascii_lowercase()).collect(),
        sample,
        secret,
        headers: parsed,
    })
}

/// `Name: value`, checked as control checks it again.
fn header_of(text: &str) -> Result<Header> {
    let (name, value) = text.split_once(':').with_context(|| format!("{:?}: write a header as `Name: value`", text.chars().take(40).collect::<String>()))?;
    if let Some(why) = forkrail_common::drains::header_problem(name, value.trim()) {
        bail!("{why}");
    }
    Ok(Header { name: name.trim().to_owned(), value: value.trim().to_owned() })
}

/// Everything on stdin, or, at a terminal, one hidden line.
fn read_stdin(what: &str) -> Result<String> {
    let value = if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("paste the {what} (it isn't shown): "))?
    } else {
        let mut value = String::new();
        std::io::stdin().read_to_string(&mut value)?;
        value
    };
    if value.trim().is_empty() {
        bail!("no {what} given");
    }
    Ok(value)
}

/// How a test went, waiting up to 30 s for a router to send it.
async fn tested(via: &Via<'_>, project: &str, id: &str, test: &str) -> Result<Value> {
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let answer = send(via, DrainsOp::Tested { project: project.to_owned(), id: id.to_owned(), test: test.to_owned() }).await?;
        if answer["pending"] != true || std::time::Instant::now() > until {
            return Ok(answer);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn report(t: &Value) {
    if t["pending"] == true {
        eprintln!("    The test record hasn't gone yet: `forkrail drains ls` shows how deliveries go.");
    } else if t["ok"] == true {
        eprintln!("    Test record delivered: the endpoint answered {} in {} ms.", t["status"].as_u64().unwrap_or(200), t["ms"].as_u64().unwrap_or(0));
    } else if let Some(status) = t["status"].as_u64() {
        eprintln!("    Test record not delivered: the endpoint answered {status}.{}", t["error"].as_str().map(|e| format!(" ({e})")).unwrap_or_default());
    } else {
        eprintln!("    Test record not delivered: {}.", t["error"].as_str().unwrap_or("the endpoint didn't answer"));
    }
}

/// A drain's state and its last day, as the list has them.
fn state_of(drain: &Value) -> (String, String) {
    if drain["paused"] == true {
        return ("paused".into(), "-".into());
    }
    let r = &drain["deliveries"];
    if r.is_null() {
        return ("-".into(), "-".into());
    }
    let n = |k: &str| r[k].as_u64().unwrap_or(0);
    let state = if r["lastAt"].is_u64() && r["lastOk"] == false {
        "failing"
    } else if r["lastDeliveredAt"].is_u64() {
        "active"
    } else {
        "no data yet"
    };
    (state.into(), size(n("bytes")))
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_owned() } else { format!("{}…", text.chars().take(max - 1).collect::<String>()) }
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b if b < 1024 * 1024 * 1024 => format!("{:.1} MB", b as f64 / 1024.0 / 1024.0),
        b => format!("{:.2} GB", b as f64 / 1024.0 / 1024.0 / 1024.0),
    }
}

/// A drain's id, from its id or its name.
async fn resolve(via: &Via<'_>, project: &str, drain: &str) -> Result<String> {
    let list = send(via, DrainsOp::List { project: project.to_owned() }).await?;
    let drains = list["drains"].as_array().cloned().unwrap_or_default();
    let found = drains.iter().find(|s| s["id"].as_str() == Some(drain)).or_else(|| drains.iter().find(|s| s["name"].as_str() == Some(drain))).and_then(|s| s["id"].as_str());
    found.map(str::to_owned).with_context(|| format!("{project} has no drain named {drain}: forkrail drains ls {project}"))
}

async fn send(via: &Via<'_>, op: DrainsOp) -> Result<Value> {
    match via {
        Via::Aws(ctx) => {
            let actor = crate::git::deployer(&std::env::current_dir()?);
            // A project named by what it was renamed to means that project (its id); the API does the same.
            let project = crate::project::resolve(ctx, op.project()).await?;
            d::run(ctx, op.with_project(project), actor.as_deref()).await
        }
        Via::Api(client) => {
            let path = format!("projects/{}/drains", op.project());
            // Only what changes nothing is asked again after a dropped connection.
            let changes = op.changes();
            let mut body = serde_json::to_value(&op)?;
            body.as_object_mut().map(|o| o.remove("project"));
            if changes { client.post(&path, body).await } else { client.ask(&path, body).await }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn add(args: &[&str]) -> Result<DrainsOp> {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(subcommand)]
            c: DrainsCommand,
        }
        let mut all = vec!["t", "add", "shop", "Axiom", "https://api.axiom.co/v1/datasets/x/ingest"];
        all.extend_from_slice(args);
        add_op(T::try_parse_from(all)?.c)
    }

    #[test]
    fn add_sends_what_control_reads() {
        let op = add(&["--source", "Lambda", "--env", "preview", "--sample", "25", "--header", "Authorization: Bearer abc", "--ndjson"]).unwrap();
        let v = serde_json::to_value(&op).unwrap();
        assert_eq!((v["op"].as_str(), v["type"].as_str(), v["format"].as_str(), v["gzip"].as_bool()), (Some("create"), Some("log"), Some("ndjson"), Some(true)));
        assert_eq!((v["sources"][0].as_str(), v["environments"][0].as_str(), v["sample"].as_u64()), (Some("lambda"), Some("preview"), Some(25)));
        assert_eq!(v["headers"][0], json!({"name": "Authorization", "value": "Bearer abc"}));
        let op = add(&["--type", "analytics", "--no-gzip"]).unwrap();
        assert!(matches!(op, DrainsOp::Create { kind: Kind::Analytics, gzip: false, .. }));
        assert!(add(&["--type", "analytics", "--source", "lambda"]).is_err(), "analytics has no sources");
        assert!(add(&["--source", "traces"]).is_err());
        assert!(add(&["--source", "edge"]).is_err(), "nothing here sends Vercel's Edge runtime's");
        assert!(add(&["--env", "development"]).is_err());
        assert!(add(&["--sample", "0"]).is_err());
        assert!(add(&["--header", "Host: evil"]).is_err(), "the request's own headers aren't a drain's");
        assert!(add(&["--header", "no colon"]).is_err());
    }

    #[test]
    fn the_list_says_how_each_did() {
        assert_eq!(state_of(&json!({"paused": true})).0, "paused");
        assert_eq!(state_of(&json!({"deliveries": null})).0, "-");
        assert_eq!(state_of(&json!({"deliveries": {"lastAt": 5, "lastOk": false, "bytes": 10}})), ("failing".into(), "10 B".into()));
        assert_eq!(state_of(&json!({"deliveries": {"lastAt": 5, "lastOk": true, "lastDeliveredAt": 5, "bytes": 2048}})), ("active".into(), "2.0 KB".into()));
        assert_eq!(clip("a-very-long-drain-name-indeed", 10), "a-very-lo…");
    }
}
