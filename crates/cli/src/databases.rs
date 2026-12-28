//! Databases on the Storage page: Postgres, Redis and SQLite that the install makes at a provider,
//! in its own account there, and connects to its projects. The provider runs and bills it; forkrail
//! makes it through the provider's API with the key linked once (Settings, Integrations), and
//! writes its connection into the project's env vars, by the names Vercel's integrations use, so
//! code moved from Vercel runs unchanged. Nothing runs in the install's AWS account, so there's
//! nothing for spend to count.
//!
//! - Providers ("partners" here): Neon, Supabase and Prisma Postgres (Postgres), Upstash (Redis) and
//!   Turso (SQLite), each linked once with a key made there; and "Another provider", any Postgres or
//!   Redis by its URL. On a server of one's own there's "This server" too: its own Postgres, with no
//!   account anywhere (`crates/server/src/postgres.rs`).
//! - `state/databases/install.json` in the home bucket: the links (which provider, which account,
//!   who linked it) and the databases (name, kind, provider, the provider's own id, region,
//!   connected projects and the env var names each got). No secret is ever in it.
//! - SSM SecureStrings under the install's env key: a link's key at
//!   `/forkrail/databases/install/links/<partner>`, and what a database needs that its provider
//!   can't give again (Supabase's and the server's own database passwords, Prisma's and Turso's
//!   connection, another provider's URL) at `/forkrail/databases/install/db/<id>`. Only control reads them (and anyone
//!   with the AWS account's own credentials, as `forkrail db --aws`); the dashboard's role can't
//!   decrypt them, and they never go back to a browser. A connection string is asked of the provider
//!   each time it's needed, and lives on only in the env vars of the projects it's connected to.
//!
//! `team` in what follows is `None` here: the install's own. An install shared by several teams
//! names the asker's, which names its own file and parameters (`state/databases/team-<n>.json`,
//! `/forkrail/databases/<n>/...`), so one team's databases and keys can't reach another's.

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result, bail};
use base64::Engine;
use forkrail_common::boxes::{HOST_ADDRESS, POSTGRES_PORT_IN_BOX};
use forkrail_common::install::ENV_KEY_ALIAS;
use forkrail_common::regions::{FUNCTION_REGIONS, function_region, nearest};
use hyper::Method;
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::deploy::{Ctx, check_project, check_user_env_key};
use crate::fetch::Http;
use crate::{place, server_care};
use crate::state::{EnvTarget, Project, now_rfc3339, project_key};

const ALL_TARGETS: [EnvTarget; 3] = [EnvTarget::Production, EnvTarget::Preview, EnvTarget::Development];
/// Databases kept here, across providers: a guard on the file's size, not a limit anyone should
/// meet (each provider has its own).
pub const MAX_DATABASES: usize = 1000;
/// Where links' keys and databases' own secrets are kept in SSM.
pub const SECRET_PREFIX: &str = "/forkrail/databases/";

const NEON_API: &str = "https://console.neon.tech/api/v2";
const SUPABASE_API: &str = "https://api.supabase.com/v1";
const UPSTASH_API: &str = "https://api.upstash.com/v2";
const PRISMA_API: &str = "https://api.prisma.io/v1";
const TURSO_API: &str = "https://api.turso.tech/v1";
/// How long making a Prisma Postgres database waits for it to be ready before asking for its
/// connection: Prisma says ready in a few seconds.
const PRISMA_READY_TRIES: u32 = 15;
const NEON_PG_VERSION: u32 = 17;
/// Where a framework reads env vars the browser may see: Supabase's public URL and key get one.
pub const PUBLIC_PREFIXES: [&str; 6] = ["NEXT_PUBLIC_", "NUXT_PUBLIC_", "EXPO_PUBLIC_", "REACT_APP_", "VITE_", "PUBLIC_"];
/// Every prefix a framework puts in the browser's code: a connection's prefix starts with none.
const BROWSER_PREFIXES: [&str; 11] = ["NEXT_PUBLIC_", "NUXT_PUBLIC_", "EXPO_PUBLIC_", "REACT_APP_", "VITE_", "PUBLIC_", "VUE_APP_", "GATSBY_", "REDWOOD_ENV_", "STORYBOOK_", "SANITY_STUDIO_"];
/// Upstash's regions on AWS: where a database is made, and those it may also be read from (its
/// Developer API's `primary_region` and `read_regions`).
pub const UPSTASH_READ_REGIONS: [&str; 14] = [
    "us-east-1", "us-east-2", "us-west-1", "us-west-2", "ca-central-1", "eu-central-1", "eu-west-1", "eu-west-2", "sa-east-1", "ap-south-1", "ap-northeast-1", "ap-southeast-1", "ap-southeast-2", "af-south-1",
];
/// Neon's regions on AWS (its `aws-<region>` ids); it makes no new projects on Azure.
const NEON_REGIONS: [&str; 8] = ["us-east-1", "us-east-2", "us-west-2", "eu-central-1", "eu-west-2", "ap-southeast-1", "ap-southeast-2", "sa-east-1"];
/// Supabase's regions (Zurich, its 17th, isn't a region functions run in, so it's never nearest).
const SUPABASE_REGIONS: [&str; 16] = [
    "us-east-1", "us-east-2", "us-west-1", "us-west-2", "ca-central-1", "eu-west-1", "eu-west-2", "eu-west-3", "eu-central-1", "eu-north-1", "ap-south-1", "ap-southeast-1", "ap-southeast-2", "ap-northeast-1", "ap-northeast-2", "sa-east-1",
];
/// Prisma Postgres's regions.
const PRISMA_REGIONS: [&str; 6] = ["us-east-1", "us-west-1", "eu-west-3", "eu-central-1", "ap-northeast-1", "ap-southeast-1"];
/// Turso's locations on AWS (its `aws-<region>` ids).
const TURSO_REGIONS: [&str; 6] = ["us-east-1", "us-east-2", "us-west-2", "eu-west-1", "ap-south-1", "ap-northeast-1"];
/// Upstash's plans a database is made on (its Developer API's `plan`).
pub const UPSTASH_PLANS: [&str; 9] = ["free", "payg", "fixed_250mb", "fixed_1gb", "fixed_5gb", "fixed_10gb", "fixed_50gb", "fixed_100gb", "fixed_500gb"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Postgres,
    Redis,
    /// SQLite, as Turso runs it (libSQL).
    Sqlite,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Postgres => "postgres",
            Kind::Redis => "redis",
            Kind::Sqlite => "sqlite",
        }
    }
}

/// Who runs a database: a provider, in the install's own account there, the server the install is on,
/// or `url`, any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Partner {
    Neon,
    Supabase,
    Upstash,
    Prisma,
    Turso,
    Server,
    Url,
}

impl Partner {
    pub fn name(self) -> &'static str {
        match self {
            Partner::Neon => "neon",
            Partner::Supabase => "supabase",
            Partner::Upstash => "upstash",
            Partner::Prisma => "prisma",
            Partner::Turso => "turso",
            Partner::Server => "server",
            Partner::Url => "url",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Partner::Neon => "Neon",
            Partner::Supabase => "Supabase",
            Partner::Upstash => "Upstash",
            Partner::Prisma => "Prisma Postgres",
            Partner::Turso => "Turso",
            Partner::Server => "This server",
            Partner::Url => "Another provider",
        }
    }

    fn kinds(self) -> &'static [Kind] {
        match self {
            Partner::Neon | Partner::Supabase | Partner::Prisma | Partner::Server => &[Kind::Postgres],
            Partner::Upstash => &[Kind::Redis],
            Partner::Turso => &[Kind::Sqlite],
            Partner::Url => &[Kind::Postgres, Kind::Redis],
        }
    }

    /// Whether an account is linked there.
    fn linked(self) -> bool {
        !matches!(self, Partner::Server | Partner::Url)
    }

    /// The environments it's connected for when none is named. A laptop doesn't reach the server's own.
    fn targets(self) -> Vec<EnvTarget> {
        if self == Partner::Server { vec![EnvTarget::Production, EnvTarget::Preview] } else { all_targets() }
    }

    /// Where its API keys are made, for messages.
    fn key_page(self) -> &'static str {
        match self {
            Partner::Neon => "Neon's organization settings, API keys",
            Partner::Supabase => "Supabase's account settings, Access tokens",
            Partner::Upstash => "Upstash's console, Account, Management API",
            Partner::Prisma => "Prisma Console, your workspace's Settings, Service tokens",
            Partner::Turso => "Turso's dashboard, Settings, API tokens",
            Partner::Server | Partner::Url => "",
        }
    }

    /// The AWS regions it makes databases in.
    fn places(self) -> &'static [&'static str] {
        match self {
            Partner::Neon => &NEON_REGIONS,
            Partner::Supabase => &SUPABASE_REGIONS,
            Partner::Upstash => &UPSTASH_READ_REGIONS,
            Partner::Prisma => &PRISMA_REGIONS,
            Partner::Turso => &TURSO_REGIONS,
            Partner::Server | Partner::Url => &[],
        }
    }

    /// Its region nearest one functions run in (`ours`), as AWS names it: the same one where it
    /// has it, else the nearest (Neon has none in N. California: Oregon). None for a region
    /// functions don't run in.
    pub fn place(self, ours: &str) -> Option<&'static str> {
        let ours = function_region(ours)?.aws;
        let places = self.places();
        places.iter().copied().find(|p| *p == ours).or_else(|| nearest(ours, places.iter().copied()))
    }

    /// `place`, as its API names it: Neon's and Turso's are `aws-us-east-1`.
    fn region(self, ours: &str) -> Option<String> {
        let place = self.place(ours)?;
        Some(match self {
            Partner::Neon | Partner::Turso => format!("aws-{place}"),
            _ => place.to_owned(),
        })
    }
}

/// Where each file is: the install's, and on an install shared by teams each team's.
const FILES_PREFIX: &str = "state/databases/";

/// The file for `team`'s links and databases: the install's own, for none.
pub fn team_key(team: Option<u64>) -> String {
    match team {
        Some(team) => format!("{FILES_PREFIX}team-{team}.json"),
        None => format!("{FILES_PREFIX}install.json"),
    }
}

/// Where `team`'s secrets are kept in SSM.
fn secrets_of(team: Option<u64>) -> String {
    match team {
        Some(team) => format!("{SECRET_PREFIX}{team}"),
        None => format!("{SECRET_PREFIX}install"),
    }
}

fn link_param(team: Option<u64>, partner: Partner) -> String {
    format!("{}/links/{}", secrets_of(team), partner.name())
}

fn db_param(team: Option<u64>, id: &str) -> String {
    format!("{}/db/{id}", secrets_of(team))
}

/// For each region functions run in, where each provider would make a database for it (AWS's
/// names): what the dashboard shows as a database is made.
pub fn places() -> Value {
    let linked = [Partner::Neon, Partner::Supabase, Partner::Prisma, Partner::Upstash, Partner::Turso];
    let mut out = serde_json::Map::new();
    for p in linked {
        let by_region: serde_json::Map<String, Value> = FUNCTION_REGIONS.iter().filter_map(|r| Some((r.aws.to_owned(), json!(p.place(r.aws)?)))).collect();
        out.insert(p.name().to_owned(), Value::Object(by_region));
    }
    Value::Object(out)
}

/// The links and databases, as the home bucket keeps them: no secret, ever.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamDatabases {
    #[serde(default)]
    pub links: Vec<Link>,
    #[serde(default)]
    pub databases: Vec<Database>,
}

/// An account at a partner the team linked, by a key it made there (kept in SSM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub partner: Partner,
    /// The account as people know it: Neon's or Supabase's organization, Upstash's email.
    pub account: String,
    pub linked_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    /// `d` and 15 lowercase letters and digits.
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub partner: Partner,
    /// Its id at the partner: Neon's project id, Supabase's project ref, Upstash's database id.
    #[serde(default)]
    pub external: String,
    /// Our region it was made nearest; none for another provider's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub created: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub projects: Vec<Connection>,
    /// What else the partner's API needs to find it again: Neon's database and role names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// The env vars it wrote, so a disconnect takes exactly those away.
    pub envs: Vec<String>,
    /// The environments they were written to; all three for a connection made before this was kept.
    #[serde(default = "all_targets")]
    pub targets: Vec<EnvTarget>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

fn all_targets() -> Vec<EnvTarget> {
    ALL_TARGETS.to_vec()
}

impl Database {
    /// What was chosen when it was made, each partner's own: never a secret.
    fn setup(&self) -> Value {
        match self.partner {
            Partner::Neon => json!({"auth": self.extra.contains_key("auth_url")}),
            Partner::Supabase => json!({"publicPrefix": self.extra.get("public_prefix").map_or("NEXT_PUBLIC_", String::as_str)}),
            Partner::Upstash => json!({
                "plan": self.extra.get("plan"),
                "readRegions": self.extra.get("read_regions").map(|r| r.split(',').filter(|r| !r.is_empty()).collect::<Vec<_>>()).unwrap_or_default(),
                "eviction": self.extra.get("eviction").is_some_and(|e| e == "true"),
            }),
            Partner::Turso => json!({"group": self.extra.get("group")}),
            Partner::Prisma | Partner::Server | Partner::Url => json!({}),
        }
    }

    fn open_url(&self) -> Option<String> {
        match self.partner {
            Partner::Neon => Some(format!("https://console.neon.tech/app/projects/{}", self.external)),
            Partner::Supabase => Some(format!("https://supabase.com/dashboard/project/{}", self.external)),
            Partner::Upstash => Some(format!("https://console.upstash.com/redis/{}", self.external)),
            Partner::Prisma => Some("https://console.prisma.io".to_owned()),
            Partner::Turso => Some(match self.extra.get("org") {
                Some(org) => format!("https://app.turso.tech/{org}/databases/{}", self.external),
                None => "https://app.turso.tech".to_owned(),
            }),
            Partner::Server | Partner::Url => None,
        }
    }

    /// For lists and its page: names, never a secret.
    fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "partner": self.partner,
            "region": self.region,
            // Where it is at its provider: the region asked for, or the provider's nearest it.
            "place": self.region.as_deref().and_then(|r| self.partner.place(r)),
            "createdAt": self.created,
            "createdBy": self.created_by,
            "projects": self.projects.iter().map(|c| json!({"project": c.project, "prefix": c.prefix, "envs": c.envs, "targets": c.targets, "at": c.at, "by": c.by})).collect::<Vec<_>>(),
            "openUrl": self.open_url(),
            "setup": self.setup(),
        })
    }
}

impl Link {
    fn summary(&self) -> Value {
        json!({"partner": self.partner, "account": self.account, "how": "key", "linkedAt": self.linked_at, "linkedBy": self.linked_by})
    }
}

/// What's asked, from the dashboard, the CLI or the API.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DbOp {
    /// The databases and links.
    List,
    /// A database, with its connection string's password hidden and what it holds.
    Get { id: String },
    /// Make a database at `partner`, in the linked account there, nearest `region` (the install's
    /// own region when none is named); or, for
    /// `url`, add one by its connection string.
    Create {
        kind: Kind,
        partner: Partner,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        /// The partner's own choices, as each asks them.
        #[serde(default, skip_serializing_if = "Setup::is_empty")]
        setup: Setup,
    },
    Rename { id: String, name: String },
    /// Take it off forkrail, with its projects' env vars; with `partner`, delete it at the partner too.
    /// One on this server is always deleted.
    Delete {
        id: String,
        #[serde(default)]
        partner: bool,
    },
    /// Write its connection into `project`'s env vars, for `targets` (when none is named, every one
    /// where its database can be reached).
    Connect {
        id: String,
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        targets: Option<Vec<EnvTarget>>,
    },
    Disconnect { id: String, project: String },
    /// Its connection string, for a person to copy.
    Secret { id: String },
    /// Link the account at `partner` with a key made there (Upstash's goes with the
    /// account's email); `org` picks one of several organizations the key reaches.
    Link {
        partner: Partner,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        org: Option<String>,
    },
    /// Forget the account and its key; its databases stay, and so do the env vars written.
    Unlink { partner: Partner },
}

/// What a partner lets a person choose as a database is made, as Vercel's integrations ask it:
/// Neon's Auth; Supabase's prefix for the variables the browser reads; Upstash's read regions,
/// plan and eviction. A choice another partner doesn't have is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setup {
    /// Neon: turn on Neon Auth (Better Auth, run by Neon) in the database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<bool>,
    /// Supabase: the framework's prefix for its public URL and key (`NEXT_PUBLIC_`, `VITE_`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_prefix: Option<String>,
    /// Upstash: regions it's also read from, besides the one it's made in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_regions: Vec<String>,
    /// Upstash: its plan there (`free`, `payg`, `fixed_250mb`, ...); left out, Upstash's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Upstash: drop the least used keys when it's full, rather than refuse writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eviction: Option<bool>,
}

impl Setup {
    pub fn is_empty(&self) -> bool {
        *self == Setup::default()
    }

    /// The choices `partner` has, and only those, each one it knows.
    fn check(&self, partner: Partner, primary: Option<&str>) -> Result<()> {
        let label = partner.label();
        if self.auth.is_some() && partner != Partner::Neon {
            bail!("{label} has no Auth to turn on here: only Neon's is");
        }
        if let Some(p) = &self.public_prefix {
            if partner != Partner::Supabase {
                bail!("only Supabase takes a prefix for public variables");
            }
            if !PUBLIC_PREFIXES.contains(&p.as_str()) {
                bail!("{p:?} isn't a framework's public prefix: one of {}", PUBLIC_PREFIXES.join(", "));
            }
        }
        if (!self.read_regions.is_empty() || self.plan.is_some() || self.eviction.is_some()) && partner != Partner::Upstash {
            bail!("read regions, a plan and eviction are Upstash's choices, not {label}'s");
        }
        for r in &self.read_regions {
            if !UPSTASH_READ_REGIONS.contains(&r.as_str()) {
                bail!("{r:?} isn't one of Upstash's read regions: {}", UPSTASH_READ_REGIONS.join(", "));
            }
            if Some(r.as_str()) == primary {
                bail!("{r} is where it's made already: pick other read regions");
            }
        }
        if self.read_regions.iter().enumerate().any(|(i, r)| self.read_regions[..i].contains(r)) {
            bail!("a read region named twice");
        }
        if let Some(plan) = &self.plan
            && !UPSTASH_PLANS.contains(&plan.as_str())
        {
            bail!("{plan:?} isn't an Upstash plan: one of {}", UPSTASH_PLANS.join(", "));
        }
        Ok(())
    }
}

/// Never a key or a URL, which carry secrets.
impl fmt::Debug for DbOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DbOp::{} {{ id: {:?}, project: {:?} }}", self.name(), self.id(), self.project())
    }
}

impl DbOp {
    pub fn name(&self) -> &'static str {
        match self {
            DbOp::List => "list",
            DbOp::Get { .. } => "get",
            DbOp::Create { .. } => "create",
            DbOp::Rename { .. } => "rename",
            DbOp::Delete { .. } => "delete",
            DbOp::Connect { .. } => "connect",
            DbOp::Disconnect { .. } => "disconnect",
            DbOp::Secret { .. } => "secret",
            DbOp::Link { .. } => "link",
            DbOp::Unlink { .. } => "unlink",
        }
    }

    /// Whether it changes anything. A secret changes nothing, but it is a value: `reads_values`.
    pub fn changes(&self) -> bool {
        !matches!(self, DbOp::List | DbOp::Get { .. } | DbOp::Secret { .. })
    }

    /// Whether it shows a connection string: a viewer sees names, not values.
    pub fn reads_values(&self) -> bool {
        matches!(self, DbOp::Secret { .. })
    }

    /// The database it's about, if one.
    pub fn id(&self) -> Option<&str> {
        match self {
            DbOp::Get { id } | DbOp::Rename { id, .. } | DbOp::Delete { id, .. } | DbOp::Connect { id, .. } | DbOp::Disconnect { id, .. } | DbOp::Secret { id } => Some(id),
            _ => None,
        }
    }

    /// The project it's about, if one.
    pub fn project(&self) -> Option<&str> {
        match self {
            DbOp::Connect { project, .. } | DbOp::Disconnect { project, .. } => Some(project),
            _ => None,
        }
    }

    /// The partner it's about, for the audit log.
    pub fn partner(&self) -> Option<Partner> {
        match self {
            DbOp::Create { partner, .. } | DbOp::Link { partner, .. } | DbOp::Unlink { partner } => Some(*partner),
            _ => None,
        }
    }
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.starts_with('d') && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn new_id() -> String {
    format!("d{}", &forkrail_common::random_hex(8)[..15])
}

fn check_name(name: &str) -> Result<()> {
    let ok = (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !ok {
        bail!("{name:?}: a name is 1 to 64 lowercase letters, digits, _ and -");
    }
    Ok(())
}

fn check_prefix(prefix: &str) -> Result<()> {
    let ok = (1..=32).contains(&prefix.len()) && prefix.as_bytes()[0].is_ascii_uppercase() && prefix.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !ok {
        bail!("{prefix:?}: a prefix is up to 32 uppercase letters, digits and _, starting with a letter (MAIN, CACHE)");
    }
    // NEXT_PUBLIC_DATABASE_URL would put the password in the browser's code: the names a browser
    // should read get the framework's prefix already (NEXT_PUBLIC_MAIN_SUPABASE_URL).
    if let Some(public) = BROWSER_PREFIXES.iter().find(|p| format!("{prefix}_").starts_with(*p)) {
        bail!("{prefix:?}: a prefix can't start with {public}, which frameworks put in the browser's code; pick another (MAIN, CACHE)");
    }
    Ok(())
}

/// `name` with `prefix`, after a framework's public prefix when it has one so the browser still
/// gets it: `NEXT_PUBLIC_MAIN_SUPABASE_URL`, `VITE_MAIN_NEON_AUTH_URL`.
pub fn prefixed(name: &str, prefix: Option<&str>) -> String {
    let Some(p) = prefix else { return name.to_owned() };
    match PUBLIC_PREFIXES.iter().find_map(|public| name.strip_prefix(public).map(|rest| (public, rest))) {
        Some((public, rest)) => format!("{public}{p}_{rest}"),
        None => format!("{p}_{name}"),
    }
}

/// A connection string's parts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Url {
    scheme: String,
    user: String,
    password: String,
    host: String,
    port: Option<u16>,
    database: String,
    query: String,
}

impl Url {
    fn parse(text: &str) -> Option<Url> {
        let (scheme, rest) = text.split_once("://")?;
        let (auth, rest) = rest.rsplit_once('@').map_or(("", rest), |(a, r)| (a, r));
        let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
        let (place, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (hostport, database) = place.split_once('/').unwrap_or((place, ""));
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse().ok()),
            _ => (hostport, None),
        };
        (!host.is_empty()).then(|| Url {
            scheme: scheme.to_owned(),
            user: decode(user),
            password: decode(password),
            host: host.to_owned(),
            port,
            database: decode(database),
            query: query.to_owned(),
        })
    }
}

/// Percent-decoding, for a user, password or database name in a URL.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Query keys whose values say nothing secret (`?sslmode=require`): every other value is hidden,
/// so a `?password=`, `?sslpassword=`, a libSQL URL's `?authToken=` or a name we don't know
/// never shows.
const SHOWN_PARAMS: [&str; 14] = [
    "sslmode", "ssl", "channel_binding", "connect_timeout", "application_name", "target_session_attrs", "pgbouncer", "connection_limit", "pool_timeout", "schema", "user", "dbname", "port", "family",
];

/// A connection string as anyone who may look sees it: the password after the user hidden, and
/// every query value but `SHOWN_PARAMS`'.
pub fn masked(url: &str) -> String {
    // The user's password first, by the last @ (a password may hold ?, / or &): an @ in the query
    // makes this hide more, never less.
    let url = match url.split_once("://").and_then(|(scheme, rest)| Some((scheme, rest.rsplit_once('@')?))) {
        Some((scheme, (auth, place))) => match auth.split_once(':') {
            Some((user, _)) => format!("{scheme}://{user}:••••@{place}"),
            // redis://s3cr3t@host: some Redis clients read a lone name there as the password.
            None if scheme.starts_with("redis") => format!("{scheme}://••••@{place}"),
            None => url.to_owned(),
        },
        None => url.to_owned(),
    };
    // Then each value a ? or & starts, wherever it is (the above may have taken the query's ?):
    // it runs to the next &, so one holding ? or @ is hidden whole.
    let mut out = String::with_capacity(url.len());
    let mut rest = url.as_str();
    while let Some(at) = rest.find(['?', '&']) {
        out.push_str(&rest[..=at]);
        let after = &rest[at + 1..];
        let end = after.find('&').unwrap_or(after.len());
        match after[..end].split_once('=') {
            Some((key, value)) if !value.is_empty() && !SHOWN_PARAMS.contains(&key.to_ascii_lowercase().as_str()) => {
                out.push_str(key);
                out.push_str("=••••");
            }
            _ => out.push_str(&after[..end]),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// A database's connection, as its partner gives it: what its env vars are made from.
#[derive(Clone, PartialEq, Eq)]
enum Conn {
    /// Neon's pooled and direct connection strings, its project id, and Neon Auth's URL if it's on.
    Neon { pooled: String, direct: String, project: String, auth_url: Option<String> },
    /// Supabase's project ref, its pooler's host, user and database, the password, its API keys,
    /// and the prefix the framework reads public variables by.
    Supabase { project: String, pooler_host: String, user: String, database: String, password: String, keys: SupabaseKeys, public_prefix: String },
    /// Upstash's host, port, password and REST tokens.
    Upstash { host: String, port: u16, password: String, rest_token: String, read_only_token: Option<String> },
    /// Prisma Postgres's direct and pooled connection strings.
    Prisma { direct: String, pooled: String },
    /// Turso's database URL (libsql://) and a token for it.
    Turso { url: String, token: String },
    /// A database on this server, which its user is called as too, and the password.
    Server { name: String, password: String },
    /// Another provider's URL.
    Url { kind: Kind, url: String },
}

#[derive(Clone, Default, PartialEq, Eq)]
struct SupabaseKeys {
    publishable: Option<String>,
    secret: Option<String>,
    anon: Option<String>,
    service_role: Option<String>,
}

impl Conn {
    /// The connection string people copy: pooled Postgres, or Redis.
    fn main_url(&self) -> String {
        match self {
            Conn::Neon { pooled, .. } => pooled.clone(),
            Conn::Supabase { .. } => self.envs()["POSTGRES_URL"].clone(),
            Conn::Upstash { .. } => self.envs()["REDIS_URL"].clone(),
            Conn::Prisma { pooled, .. } => pooled.clone(),
            Conn::Turso { url, token } => format!("{url}?authToken={token}"),
            Conn::Server { name, password } => format!("postgresql://{name}:{password}@{HOST_ADDRESS}:{POSTGRES_PORT_IN_BOX}/{name}"),
            Conn::Url { url, .. } => url.clone(),
        }
    }

    /// Its env vars, before any prefix: the names Vercel's integrations write.
    fn envs(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut put = |k: &str, v: String| {
            out.insert(k.to_owned(), v);
        };
        match self {
            Conn::Neon { pooled, direct, project, auth_url } => {
                let p = Url::parse(pooled).unwrap_or_else(|| Url::parse("postgresql://x@x/x").expect("parses"));
                let d = Url::parse(direct).unwrap_or_else(|| p.clone());
                put("DATABASE_URL", pooled.clone());
                put("DATABASE_URL_UNPOOLED", direct.clone());
                put("PGHOST", p.host.clone());
                put("PGHOST_UNPOOLED", d.host.clone());
                put("PGUSER", p.user.clone());
                put("PGDATABASE", p.database.clone());
                put("PGPASSWORD", p.password.clone());
                put("POSTGRES_URL", pooled.clone());
                put("POSTGRES_URL_NON_POOLING", direct.clone());
                put("POSTGRES_URL_NO_SSL", without_query(pooled));
                put("POSTGRES_PRISMA_URL", with_query(pooled, "pgbouncer=true&connect_timeout=15"));
                put("POSTGRES_USER", p.user.clone());
                put("POSTGRES_HOST", p.host.clone());
                put("POSTGRES_PASSWORD", p.password.clone());
                put("POSTGRES_DATABASE", p.database.clone());
                put("NEON_PROJECT_ID", project.clone());
                if let Some(url) = auth_url {
                    put("NEON_AUTH_BASE_URL", url.clone());
                    put("VITE_NEON_AUTH_URL", url.clone());
                }
            }
            Conn::Supabase { project, pooler_host, user, database, password, keys, public_prefix } => {
                let auth = format!("{}:{}", encode(user), encode(password));
                // The transaction pooler for functions; the session pooler (5432 on the same host)
                // where a direct connection is wanted, since the database's own host is IPv6 only.
                let pooled = format!("postgres://{auth}@{pooler_host}:6543/{database}?sslmode=require");
                put("POSTGRES_URL", pooled.clone());
                put("POSTGRES_PRISMA_URL", with_query(&pooled, "pgbouncer=true"));
                put("POSTGRES_URL_NON_POOLING", format!("postgres://{auth}@{pooler_host}:5432/{database}?sslmode=require"));
                put("POSTGRES_USER", user.clone());
                put("POSTGRES_HOST", format!("db.{project}.supabase.co"));
                put("POSTGRES_POOLER_HOST", pooler_host.clone());
                put("POSTGRES_PASSWORD", password.clone());
                put("POSTGRES_DATABASE", database.clone());
                let url = format!("https://{project}.supabase.co");
                put("SUPABASE_URL", url.clone());
                put(&format!("{public_prefix}SUPABASE_URL"), url);
                put("SUPABASE_PROJECT_REF", project.clone());
                if let Some(k) = &keys.publishable {
                    put("SUPABASE_PUBLISHABLE_KEY", k.clone());
                    put(&format!("{public_prefix}SUPABASE_PUBLISHABLE_KEY"), k.clone());
                }
                if let Some(k) = &keys.secret {
                    put("SUPABASE_SECRET_KEY", k.clone());
                }
                // The older keys too, which most code written before Supabase's new keys reads.
                if let Some(k) = &keys.anon {
                    put("SUPABASE_ANON_KEY", k.clone());
                    put(&format!("{public_prefix}SUPABASE_ANON_KEY"), k.clone());
                }
                if let Some(k) = &keys.service_role {
                    put("SUPABASE_SERVICE_ROLE_KEY", k.clone());
                }
            }
            Conn::Upstash { host, port, password, rest_token, read_only_token } => {
                let rest = format!("https://{host}");
                let redis = format!("rediss://default:{}@{host}:{port}", encode(password));
                put("KV_REST_API_URL", rest.clone());
                put("KV_REST_API_TOKEN", rest_token.clone());
                if let Some(t) = read_only_token {
                    put("KV_REST_API_READ_ONLY_TOKEN", t.clone());
                }
                put("KV_URL", redis.clone());
                put("REDIS_URL", redis);
                put("UPSTASH_REDIS_REST_URL", rest);
                put("UPSTASH_REDIS_REST_TOKEN", rest_token.clone());
            }
            // As Vercel's Prisma integration writes them: the direct string under three names, and the
            // pooled one, which functions should read.
            Conn::Prisma { direct, pooled } => {
                put("DATABASE_URL", direct.clone());
                put("POSTGRES_URL", direct.clone());
                put("PRISMA_DATABASE_URL", direct.clone());
                put("DATABASE_URL_POOLED", pooled.clone());
            }
            Conn::Turso { url, token } => {
                put("TURSO_DATABASE_URL", url.clone());
                put("TURSO_AUTH_TOKEN", token.clone());
            }
            // The names Neon's are, since code moved from Vercel mostly reads those.
            Conn::Server { name, password } => {
                let url = self.main_url();
                for key in ["DATABASE_URL", "DATABASE_URL_UNPOOLED", "POSTGRES_URL", "POSTGRES_URL_NON_POOLING", "POSTGRES_URL_NO_SSL", "POSTGRES_PRISMA_URL"] {
                    put(key, url.clone());
                }
                for key in ["PGHOST", "PGHOST_UNPOOLED", "POSTGRES_HOST"] {
                    put(key, HOST_ADDRESS.to_string());
                }
                for key in ["PGUSER", "PGDATABASE", "POSTGRES_USER", "POSTGRES_DATABASE"] {
                    put(key, name.clone());
                }
                for key in ["PGPASSWORD", "POSTGRES_PASSWORD"] {
                    put(key, password.clone());
                }
            }
            Conn::Url { kind: Kind::Postgres, url } => put("DATABASE_URL", url.clone()),
            Conn::Url { kind: Kind::Redis, url } => put("REDIS_URL", url.clone()),
            Conn::Url { kind: Kind::Sqlite, url } => put("DATABASE_URL", url.clone()),
        }
        out
    }
}

fn without_query(url: &str) -> String {
    url.split_once('?').map_or(url, |(u, _)| u).to_owned()
}

fn with_query(url: &str, more: &str) -> String {
    if url.contains('?') { format!("{url}&{more}") } else { format!("{url}?{more}") }
}

/// Percent-encoding for a URL's user or password.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A link's key, as SSM keeps it.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Creds {
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    /// Neon's organization id, Supabase's or Turso's organization slug, or Prisma's workspace id:
    /// where the databases are made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org: Option<String>,
}

async fn put_secret(ctx: &Ctx, name: &str, value: &str) -> Result<()> {
    aws_sdk_ssm::Client::new(&ctx.config)
        .put_parameter()
        .name(name)
        .value(value)
        .r#type(aws_sdk_ssm::types::ParameterType::SecureString)
        .key_id(ENV_KEY_ALIAS)
        .overwrite(true)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("saving a secret: {}", aws_sdk_ssm::error::DisplayErrorContext(&e)))?;
    Ok(())
}

async fn get_secret(ctx: &Ctx, name: &str) -> Result<Option<String>> {
    match aws_sdk_ssm::Client::new(&ctx.config).get_parameter().name(name).with_decryption(true).send().await {
        Ok(out) => Ok(out.parameter().and_then(|p| p.value()).map(str::to_owned)),
        Err(e) if e.as_service_error().is_some_and(|e| e.is_parameter_not_found()) => Ok(None),
        Err(e) => bail!("reading a secret: {}", aws_sdk_ssm::error::DisplayErrorContext(&e)),
    }
}

async fn delete_secret(ctx: &Ctx, name: &str) -> Result<()> {
    match aws_sdk_ssm::Client::new(&ctx.config).delete_parameter().name(name).send().await {
        Ok(_) => Ok(()),
        Err(e) if e.as_service_error().is_some_and(|e| e.is_parameter_not_found()) => Ok(()),
        Err(e) => bail!("deleting a secret: {}", aws_sdk_ssm::error::DisplayErrorContext(&e)),
    }
}

async fn creds(ctx: &Ctx, team: Option<u64>, partner: Partner) -> Result<Creds> {
    let text = get_secret(ctx, &link_param(team, partner)).await?.with_context(|| format!("link your {} account first, in Settings, Integrations", partner.label()))?;
    serde_json::from_str(&text).with_context(|| format!("the {} link is unreadable: link it again", partner.label()))
}

/// A partner's API, with the linked key.
struct Api {
    http: Http,
    partner: Partner,
    base: &'static str,
    auth: String,
}

impl Api {
    fn new(partner: Partner, creds: &Creds) -> Result<Api> {
        let (base, auth) = match partner {
            Partner::Neon => (NEON_API, format!("Bearer {}", creds.key)),
            Partner::Supabase => (SUPABASE_API, format!("Bearer {}", creds.key)),
            Partner::Upstash => {
                let email = creds.email.as_deref().context("Upstash's key goes with your Upstash account's email")?;
                (UPSTASH_API, format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{email}:{}", creds.key))))
            }
            Partner::Prisma => (PRISMA_API, format!("Bearer {}", creds.key)),
            Partner::Turso => (TURSO_API, format!("Bearer {}", creds.key)),
            Partner::Server | Partner::Url => bail!("{} has no API here", partner.label()),
        };
        Ok(Api { http: Http::new()?, partner, base, auth })
    }

    /// Whatever the partner answers: its status and the body read as JSON (null if it isn't).
    async fn exchange(&self, method: Method, path: &str, body: Option<Value>) -> Result<(u16, Value)> {
        let url = format!("{}{path}", self.base);
        let headers = [("authorization", self.auth.as_str()), ("content-type", "application/json"), ("accept", "application/json")];
        let (status, text) = self.http.exchange(method, &url, &headers, body.map(|b| Bytes::from(b.to_string()))).await.with_context(|| format!("{} didn't answer", self.partner.label()))?;
        let answer = serde_json::from_slice(&text).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&text).chars().take(300).collect()));
        Ok((status, answer))
    }

    /// A 2xx answer's body, else the partner's own words.
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let (status, answer) = self.exchange(method, path, body).await?;
        if (200..300).contains(&status) {
            return Ok(answer);
        }
        bail!("{}", refusal(self.partner, status, &answer))
    }
}

/// What a partner said when it refused, in a sentence: never the key.
fn refusal(partner: Partner, status: u16, answer: &Value) -> String {
    let label = partner.label();
    if status == 401 || status == 403 {
        return format!("{label} refused the key: make a new one in {} and link {label} again", partner.key_page());
    }
    let said = answer["message"]
        .as_str()
        .or_else(|| answer["error"].as_str())
        .or_else(|| answer["error"]["message"].as_str())
        .or_else(|| answer.as_str())
        .map(|s| s.trim().chars().take(300).collect::<String>())
        .filter(|s| !s.is_empty());
    match said {
        Some(said) => format!("{label} said: {said}"),
        None => format!("{label} answered {status}"),
    }
}

/// Pick one of the organizations a key reaches: the one asked for, by id or name, or the only one.
fn pick_org<'a>(partner: Partner, orgs: &'a [(String, String)], asked: Option<&str>) -> Result<Option<&'a (String, String)>> {
    if let Some(asked) = asked.map(str::trim).filter(|a| !a.is_empty()) {
        return orgs.iter().find(|(id, name)| id == asked || name.eq_ignore_ascii_case(asked)).map(Some).with_context(|| format!("the key doesn't reach a {} organization {asked:?}", partner.label()));
    }
    match orgs {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        many => bail!(
            "the key reaches {} {} organizations ({}): name the one to use",
            many.len(),
            partner.label(),
            many.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Check a key with its partner, and what the account is called: the link's account, and the
/// organization it makes databases in.
async fn check_link(partner: Partner, creds: &Creds) -> Result<(String, Option<String>)> {
    let api = Api::new(partner, creds)?;
    match partner {
        Partner::Neon => {
            // A personal key lists its organizations; an organization's key makes databases there.
            let (status, answer) = api.exchange(Method::GET, "/users/me/organizations", None).await?;
            if status == 401 {
                bail!("{}", refusal(partner, status, &answer));
            }
            if (200..300).contains(&status) {
                let orgs: Vec<(String, String)> = answer["organizations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|o| Some((o["id"].as_str()?.to_owned(), o["name"].as_str().unwrap_or("Neon").to_owned())))
                    .collect();
                if let Some((id, name)) = pick_org(partner, &orgs, creds.org.as_deref())? {
                    return Ok((name.clone(), Some(id.clone())));
                }
                let me = api.call(Method::GET, "/users/me", None).await?;
                return Ok((me["email"].as_str().unwrap_or("Neon account").to_owned(), None));
            }
            api.call(Method::GET, "/projects?limit=1", None).await?;
            Ok(("Neon organization".to_owned(), None))
        }
        Partner::Supabase => {
            let answer = api.call(Method::GET, "/organizations", None).await?;
            let orgs: Vec<(String, String)> = answer
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| Some((o["slug"].as_str().or_else(|| o["id"].as_str())?.to_owned(), o["name"].as_str().unwrap_or("Supabase").to_owned())))
                .collect();
            let (slug, name) = pick_org(partner, &orgs, creds.org.as_deref())?.context("the key reaches no Supabase organization: make one in Supabase first")?;
            Ok((name.clone(), Some(slug.clone())))
        }
        Partner::Upstash => {
            api.call(Method::GET, "/redis/databases", None).await?;
            Ok((creds.email.clone().unwrap_or_default(), None))
        }
        Partner::Prisma => {
            // A service token belongs to one workspace; an account's token may reach several.
            let me = api.call(Method::GET, "/me", None).await?;
            if let Some(ws) = me["data"]["workspace"].as_object()
                && creds.org.as_deref().is_none_or(|o| o.trim().is_empty() || ws.get("id").and_then(Value::as_str) == Some(o.trim()) || ws.get("name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(o.trim())))
            {
                let id = ws.get("id").and_then(Value::as_str).context("Prisma gave no workspace id")?;
                return Ok((ws.get("name").and_then(Value::as_str).unwrap_or("Prisma workspace").to_owned(), Some(id.to_owned())));
            }
            let answer = api.call(Method::GET, "/workspaces", None).await?;
            let workspaces: Vec<(String, String)> = answer["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|w| Some((w["id"].as_str()?.to_owned(), w["name"].as_str().unwrap_or("Prisma").to_owned())))
                .collect();
            let (id, name) = pick_org(partner, &workspaces, creds.org.as_deref())?.context("the token reaches no Prisma workspace")?;
            Ok((name.clone(), Some(id.clone())))
        }
        Partner::Turso => {
            let answer = api.call(Method::GET, "/organizations", None).await?;
            let orgs: Vec<(String, String)> = answer["organizations"]
                .as_array()
                .or_else(|| answer.as_array())
                .into_iter()
                .flatten()
                .filter_map(|o| Some((o["slug"].as_str()?.to_owned(), o["name"].as_str().or_else(|| o["slug"].as_str()).unwrap_or("Turso").to_owned())))
                .collect();
            let (slug, name) = pick_org(partner, &orgs, creds.org.as_deref())?.context("the token reaches no Turso organization")?;
            Ok((name.clone(), Some(slug.clone())))
        }
        Partner::Server | Partner::Url => bail!("{} isn't linked", partner.label()),
    }
}

/// A database just made at its partner: its id there, what else finds it again or was chosen
/// (never a secret), a secret to keep, and what didn't go as asked.
struct Made {
    external: String,
    extra: BTreeMap<String, String>,
    secret: Option<String>,
    warning: Option<String>,
}

/// Make a database at its partner, with what `setup` chose.
async fn make(partner: Partner, creds: &Creds, name: &str, region: &str, setup: &Setup) -> Result<Made> {
    let api = Api::new(partner, creds)?;
    let place = partner.region(region).with_context(|| format!("{} has no place near {region}", partner.label()))?;
    match partner {
        Partner::Neon => {
            let mut project = json!({"name": name, "region_id": place, "pg_version": NEON_PG_VERSION});
            if let Some(org) = &creds.org {
                project["org_id"] = json!(org);
            }
            let made = api.call(Method::POST, "/projects", Some(json!({"project": project}))).await?;
            let id = made["project"]["id"].as_str().context("Neon made no project id")?.to_owned();
            let params = &made["connection_uris"][0]["connection_parameters"];
            let database = params["database"].as_str().unwrap_or("neondb").to_owned();
            let mut extra = BTreeMap::from([("database".to_owned(), database.clone()), ("role".to_owned(), params["role"].as_str().unwrap_or("neondb_owner").to_owned())]);
            // Neon Auth, on the branch just made: its URL is what apps are given. The database stands
            // without it, so a refusal is said, not failed on.
            let mut warning = None;
            if setup.auth == Some(true) {
                let branch = made["branch"]["id"].as_str().unwrap_or_default();
                let body = json!({"auth_provider": "better_auth", "database_name": database});
                match api.call(Method::POST, &format!("/projects/{id}/branches/{branch}/auth"), Some(body)).await {
                    Ok(auth) => match auth["base_url"].as_str().filter(|u| u.starts_with("https://")) {
                        Some(url) => {
                            extra.insert("auth_url".to_owned(), url.to_owned());
                        }
                        None => warning = Some("Neon turned Auth on but gave no URL for it: see it in Neon's console".to_owned()),
                    },
                    Err(e) => warning = Some(format!("Neon Auth isn't on: {e:#}. Turn it on in Neon's console")),
                }
            }
            Ok(Made { external: id, extra, secret: None, warning })
        }
        Partner::Supabase => {
            let org = creds.org.as_deref().context("link Supabase again: its organization isn't known")?;
            // Its database password: Supabase's API never gives it back, so it's kept in SSM.
            let password = forkrail_common::random_hex(16);
            let body = json!({"name": name, "organization_slug": org, "db_pass": password, "region": place});
            let made = api.call(Method::POST, "/projects", Some(body)).await?;
            let id = made["ref"].as_str().or_else(|| made["id"].as_str()).context("Supabase made no project ref")?.to_owned();
            let extra = BTreeMap::from([("public_prefix".to_owned(), setup.public_prefix.clone().unwrap_or_else(|| "NEXT_PUBLIC_".to_owned()))]);
            Ok(Made { external: id, extra, secret: Some(password), warning: None })
        }
        Partner::Upstash => {
            let mut body = json!({"database_name": name, "platform": "aws", "primary_region": place, "tls": true});
            if !setup.read_regions.is_empty() {
                body["read_regions"] = json!(setup.read_regions);
            }
            if let Some(plan) = &setup.plan {
                body["plan"] = json!(plan);
            }
            if let Some(eviction) = setup.eviction {
                body["eviction"] = json!(eviction);
            }
            let made = api.call(Method::POST, "/redis/database", Some(body)).await?;
            let id = made["database_id"].as_str().context("Upstash made no database id")?.to_owned();
            let mut extra = BTreeMap::new();
            if let Some(plan) = made["type"].as_str().map(str::to_owned).or_else(|| setup.plan.clone()) {
                extra.insert("plan".to_owned(), plan);
            }
            if !setup.read_regions.is_empty() {
                extra.insert("read_regions".to_owned(), setup.read_regions.join(","));
            }
            if setup.eviction == Some(true) {
                extra.insert("eviction".to_owned(), "true".to_owned());
            }
            Ok(Made { external: id, extra, secret: None, warning: None })
        }
        Partner::Prisma => {
            let mut body = json!({"name": name, "region": place});
            if let Some(ws) = &creds.org {
                body["workspaceId"] = json!(ws);
            }
            let made = api.call(Method::POST, "/projects", Some(body)).await?;
            let project = made["data"]["id"].as_str().context("Prisma made no project id")?.to_owned();
            let database = made["data"]["database"]["id"].as_str().context("Prisma made no database")?.to_owned();
            // Its password is given only when a connection is made, so the strings are kept in SSM.
            let given = |c: &Value| -> Option<(String, String)> {
                let direct = c["endpoints"]["direct"]["connectionString"].as_str()?.to_owned();
                let pooled = c["endpoints"]["pooled"]["connectionString"].as_str().map_or_else(|| direct.clone(), str::to_owned);
                Some((direct, pooled))
            };
            let mut strings = made["data"]["database"]["connections"].as_array().into_iter().flatten().find_map(given);
            if strings.is_none() {
                let mut ready = made["data"]["database"]["status"].as_str() == Some("ready");
                for _ in 0..PRISMA_READY_TRIES {
                    if ready {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    ready = api.call(Method::GET, &format!("/databases/{database}"), None).await.is_ok_and(|d| d["data"]["status"].as_str() == Some("ready"));
                }
                let made = api.call(Method::POST, &format!("/databases/{database}/connections"), Some(json!({"name": "forkrail"}))).await;
                strings = made.ok().and_then(|c| given(&c["data"]));
            }
            let (direct, pooled) = strings.context("Prisma made the database but gave no connection string: delete it in Prisma Console and try again")?;
            let extra = BTreeMap::from([("database".to_owned(), database)]);
            Ok(Made { external: project, extra, secret: Some(json!({"direct": direct, "pooled": pooled}).to_string()), warning: None })
        }
        Partner::Turso => {
            if name.contains('_') {
                bail!("Turso's database names take lowercase letters, digits and -, not _");
            }
            let org = creds.org.as_deref().context("link Turso again: its organization isn't known")?;
            // A database goes in a group, which sits in one place: the account's group there, else a
            // new one (Turso's free plan has one group, so its place decides).
            let groups = api.call(Method::GET, &format!("/organizations/{org}/groups"), None).await?;
            let groups = groups["groups"].as_array().cloned().unwrap_or_default();
            let here = groups.iter().find(|g| g["primary"].as_str() == Some(place.as_str()) || g["locations"].as_array().is_some_and(|l| l.iter().any(|x| x.as_str() == Some(place.as_str()))));
            let group = match here {
                Some(g) => g["name"].as_str().context("Turso gave a group no name")?.to_owned(),
                None => {
                    let named = if groups.is_empty() { "default".to_owned() } else { format!("forkrail-{}", place.trim_start_matches("aws-")) };
                    let (status, answer) = api.exchange(Method::POST, &format!("/organizations/{org}/groups"), Some(json!({"name": named, "location": place}))).await?;
                    if !(200..300).contains(&status) {
                        let elsewhere = groups.iter().filter_map(|g| g["primary"].as_str()).collect::<Vec<_>>().join(", ");
                        bail!("{}. Your Turso groups are in {elsewhere}: pick the region nearest that, or add a group in {place} in Turso", refusal(partner, status, &answer));
                    }
                    named
                }
            };
            let made = api.call(Method::POST, &format!("/organizations/{org}/databases"), Some(json!({"name": name, "group": group}))).await?;
            let db = &made["database"];
            let db_name = db["Name"].as_str().unwrap_or(name).to_owned();
            let hostname = db["Hostname"].as_str().context("Turso gave no hostname")?.to_owned();
            let token = api.call(Method::POST, &format!("/organizations/{org}/databases/{db_name}/auth/tokens?expiration=never&authorization=full-access"), Some(json!({}))).await?;
            let jwt = token["jwt"].as_str().filter(|t| !t.is_empty()).context("Turso gave no token for the database")?.to_owned();
            let extra = BTreeMap::from([("hostname".to_owned(), hostname), ("group".to_owned(), group), ("org".to_owned(), org.to_owned())]);
            Ok(Made { external: db_name, extra, secret: Some(jwt), warning: None })
        }
        Partner::Server | Partner::Url => bail!("{} has no account to make it in", partner.label()),
    }
}

/// Make a database on the server the install is on.
async fn make_here(ctx: &Ctx, name: &str) -> Result<Made> {
    if !place::on_server() {
        bail!("a database of the install's own is for one on a server: pick a provider");
    }
    let password = forkrail_common::random_hex(24);
    let made = server_care::ask(ctx, json!({"op": "postgres_make", "name": name, "password": password})).await?;
    let external = made["name"].as_str().context("the server gave the database no name")?.to_owned();
    Ok(Made { external, extra: BTreeMap::new(), secret: Some(password), warning: None })
}

/// Its connection, from its partner (or, for another provider's, from SSM).
async fn conn(ctx: &Ctx, team: Option<u64>, db: &Database) -> Result<Conn> {
    if db.partner == Partner::Url {
        let url = get_secret(ctx, &db_param(team, &db.id)).await?.context("its URL is gone: delete it and add it again")?;
        return Ok(Conn::Url { kind: db.kind, url });
    }
    if db.partner == Partner::Server {
        let password = get_secret(ctx, &db_param(team, &db.id)).await?.context("its password is gone")?;
        return Ok(Conn::Server { name: db.external.clone(), password });
    }
    // Prisma's and Turso's are kept here: neither gives a password or token again.
    match db.partner {
        Partner::Prisma => {
            let text = get_secret(ctx, &db_param(team, &db.id)).await?.context("its connection string is gone: make a new one in Prisma Console and add it as Another provider")?;
            let kept: Value = serde_json::from_str(&text).context("its connection string is unreadable")?;
            let direct = kept["direct"].as_str().context("its connection string is unreadable")?.to_owned();
            let pooled = kept["pooled"].as_str().map_or_else(|| direct.clone(), str::to_owned);
            return Ok(Conn::Prisma { direct, pooled });
        }
        Partner::Turso => {
            let token = get_secret(ctx, &db_param(team, &db.id)).await?.context("its token is gone: make a new one in Turso and add it again")?;
            let host = db.extra.get("hostname").context("its hostname is unknown")?;
            return Ok(Conn::Turso { url: format!("libsql://{host}"), token });
        }
        _ => {}
    }
    let creds = creds(ctx, team, db.partner).await?;
    let api = Api::new(db.partner, &creds)?;
    let id = &db.external;
    match db.partner {
        Partner::Neon => {
            let database = db.extra.get("database").map_or("neondb", String::as_str);
            let role = db.extra.get("role").map_or("neondb_owner", String::as_str);
            let uri = |pooled: bool| format!("/projects/{id}/connection_uri?database_name={}&role_name={}&pooled={pooled}", encode(database), encode(role));
            let pooled = api.call(Method::GET, &uri(true), None).await?["uri"].as_str().context("Neon gave no connection string")?.to_owned();
            let direct = api.call(Method::GET, &uri(false), None).await?["uri"].as_str().context("Neon gave no connection string")?.to_owned();
            Ok(Conn::Neon { pooled, direct, project: id.clone(), auth_url: db.extra.get("auth_url").cloned() })
        }
        Partner::Supabase => {
            let password = get_secret(ctx, &db_param(team, &db.id)).await?.context("its database password is gone: reset it in Supabase and add the database as Another provider")?;
            let (status, pooler) = api.exchange(Method::GET, &format!("/projects/{id}/config/database/pooler"), None).await?;
            if !(200..300).contains(&status) || pooler.as_array().is_none_or(|a| a.is_empty()) {
                if status == 401 || status == 403 {
                    bail!("{}", refusal(db.partner, status, &pooler));
                }
                bail!("Supabase is still starting this database: try again in a minute");
            }
            let entries = pooler.as_array().cloned().unwrap_or_default();
            let entry = entries
                .iter()
                .find(|e| e["database_type"].as_str() != Some("READ_REPLICA") && e["pool_mode"].as_str() == Some("transaction"))
                .or_else(|| entries.iter().find(|e| e["database_type"].as_str() != Some("READ_REPLICA")))
                .context("Supabase has no pooler for this database yet: try again in a minute")?;
            let keys = api.call(Method::GET, &format!("/projects/{id}/api-keys?reveal=true"), None).await?;
            let mut found = SupabaseKeys::default();
            for k in keys.as_array().into_iter().flatten() {
                let Some(value) = k["api_key"].as_str().filter(|v| !v.is_empty() && !v.contains('·')).map(str::to_owned) else { continue };
                match (k["type"].as_str(), k["name"].as_str()) {
                    (Some("publishable"), _) => found.publishable = found.publishable.or(Some(value)),
                    (Some("secret"), _) => found.secret = found.secret.or(Some(value)),
                    (_, Some("anon")) => found.anon = Some(value),
                    (_, Some("service_role")) => found.service_role = Some(value),
                    _ => {}
                }
            }
            Ok(Conn::Supabase {
                project: id.clone(),
                pooler_host: entry["db_host"].as_str().context("Supabase's pooler has no host")?.to_owned(),
                user: entry["db_user"].as_str().map_or_else(|| format!("postgres.{id}"), str::to_owned),
                database: entry["db_name"].as_str().unwrap_or("postgres").to_owned(),
                password,
                keys: found,
                public_prefix: db.extra.get("public_prefix").cloned().filter(|p| PUBLIC_PREFIXES.contains(&p.as_str())).unwrap_or_else(|| "NEXT_PUBLIC_".to_owned()),
            })
        }
        Partner::Upstash => {
            let got = api.call(Method::GET, &format!("/redis/database/{id}"), None).await?;
            let password = got["password"].as_str().filter(|p| !p.is_empty()).context(
                "Upstash didn't give this database's password: turn off credential protection for it in Upstash's console, or add it as Another provider with its URL",
            )?;
            let endpoint = got["endpoint"].as_str().context("Upstash gave no endpoint")?;
            let host = if endpoint.contains('.') { endpoint.to_owned() } else { format!("{endpoint}.upstash.io") };
            Ok(Conn::Upstash {
                host,
                port: got["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(6379),
                password: password.to_owned(),
                rest_token: got["rest_token"].as_str().unwrap_or_default().to_owned(),
                read_only_token: got["read_only_rest_token"].as_str().map(str::to_owned),
            })
        }
        Partner::Prisma | Partner::Turso | Partner::Server | Partner::Url => unreachable!("handled above"),
    }
}

/// What it holds, in bytes, where its partner says.
async fn bytes_held(ctx: &Ctx, team: Option<u64>, db: &Database) -> Option<u64> {
    if db.partner == Partner::Server {
        return server_care::ask(ctx, json!({"op": "postgres_stats", "name": db.external})).await.ok()?["bytes"].as_u64();
    }
    if db.partner != Partner::Neon {
        return None;
    }
    let creds = creds(ctx, team, db.partner).await.ok()?;
    let got = Api::new(db.partner, &creds).ok()?.call(Method::GET, &format!("/projects/{}", db.external), None).await.ok()?;
    got["project"]["synthetic_storage_size"].as_u64()
}

/// Delete it at its partner; one already gone there is fine.
async fn unmake(ctx: &Ctx, team: Option<u64>, db: &Database) -> Result<()> {
    if db.partner == Partner::Server {
        return server_care::ask(ctx, json!({"op": "postgres_drop", "name": db.external})).await.map(drop);
    }
    let creds = creds(ctx, team, db.partner).await?;
    let api = Api::new(db.partner, &creds)?;
    let path = match db.partner {
        Partner::Neon => format!("/projects/{}", db.external),
        Partner::Supabase => format!("/projects/{}", db.external),
        Partner::Upstash => format!("/redis/database/{}", db.external),
        Partner::Prisma => format!("/projects/{}", db.external),
        Partner::Turso => {
            let org = db.extra.get("org").or(creds.org.as_ref()).context("its Turso organization is unknown")?;
            format!("/organizations/{org}/databases/{}", db.external)
        }
        Partner::Server | Partner::Url => return Ok(()),
    };
    let (status, answer) = api.exchange(Method::DELETE, &path, None).await?;
    if (200..300).contains(&status) || status == 404 {
        return Ok(());
    }
    bail!("{}", refusal(db.partner, status, &answer))
}

/// The projects a database is connected to, which deleting it disconnects (none for one that
/// isn't there): control checks each as a disconnect would be.
pub async fn projects_of(ctx: &Ctx, team: Option<u64>, id: &str) -> Result<Vec<String>> {
    let all = read(ctx, team).await?;
    Ok(all.databases.iter().find(|d| d.id == id).map(|d| d.projects.iter().map(|c| c.project.clone()).collect()).unwrap_or_default())
}

async fn read(ctx: &Ctx, team: Option<u64>) -> Result<TeamDatabases> {
    Ok(ctx.store.get_value(&team_key(team)).await?.unwrap_or_default())
}

fn find<'a>(all: &'a TeamDatabases, id: &str) -> Result<&'a Database> {
    if !valid_id(id) {
        bail!("{id:?} isn't a database's id");
    }
    all.databases.iter().find(|d| d.id == id).with_context(|| format!("there's no database {id}"))
}

/// Change `team`'s file, starting from what's there now.
async fn change<F>(ctx: &Ctx, team: Option<u64>, mut f: F) -> Result<TeamDatabases>
where
    F: FnMut(&mut TeamDatabases) -> Result<()>,
{
    ctx.store
        .update::<TeamDatabases, _>(&team_key(team), |current| {
            let mut all = current.unwrap_or_default();
            f(&mut all)?;
            Ok(all)
        })
        .await
}

/// A project being deleted (project.rs): `team`'s databases (every file's, without one) let
/// go of it, as a disconnect does. The database itself stays, at its partner too, and the
/// env vars it set go with the project's own. Returns the databases' ids.
pub async fn forget_project(ctx: &Ctx, project: &str, team: Option<u64>) -> Result<Vec<String>> {
    let files = match team {
        Some(team) => vec![team_key(Some(team))],
        None => team_files(ctx).await?,
    };
    let mut forgot = Vec::new();
    for key in files {
        let Some(all) = ctx.store.get_value::<TeamDatabases>(&key).await? else { continue };
        if !all.databases.iter().any(|d| d.projects.iter().any(|c| c.project == project)) {
            continue;
        }
        let mut ids = Vec::new();
        ctx.store
            .update::<TeamDatabases, _>(&key, |current| {
                let mut all = current.unwrap_or_default();
                ids = forget(&mut all, project);
                Ok(all)
            })
            .await?;
        forgot.extend(ids);
    }
    Ok(forgot)
}

/// Every file: the install's, and each team's where an install has several.
async fn team_files(ctx: &Ctx) -> Result<Vec<String>> {
    Ok(ctx.store.bucket_list(FILES_PREFIX).await?.into_iter().filter(|k| k.ends_with(".json")).collect())
}

/// Every project a database is connected to, in every file.
pub async fn connected(ctx: &Ctx) -> Result<std::collections::BTreeSet<String>> {
    let mut named = std::collections::BTreeSet::new();
    for key in team_files(ctx).await? {
        if let Some(all) = ctx.store.get_value::<TeamDatabases>(&key).await? {
            named.extend(all.databases.into_iter().flat_map(|d| d.projects).map(|c| c.project));
        }
    }
    Ok(named)
}

/// `project`'s connections taken off the databases; the ids of those it was connected to.
fn forget(all: &mut TeamDatabases, project: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for db in &mut all.databases {
        let before = db.projects.len();
        db.projects.retain(|c| c.project != project);
        if db.projects.len() != before {
            ids.push(db.id.clone());
        }
    }
    ids
}

/// Take an env var off the targets a connection wrote it to (and no other, where a value may be
/// the project's own); one already gone is fine.
async fn remove_env(ctx: &Ctx, project: &str, env: &str, targets: &[EnvTarget]) -> Result<()> {
    match crate::env::remove(ctx, project, env, targets, None).await {
        Ok(_) => Ok(()),
        Err(e) if format!("{e:#}").contains("no project") => Ok(()),
        Err(e) => Err(e),
    }
}

/// Do `op` on `team`'s databases (the install's own, without one), for `actor`.
pub async fn run(ctx: &Ctx, team: Option<u64>, op: DbOp, actor: Option<&str>) -> Result<Value> {
    match op {
        DbOp::List => {
            let all = read(ctx, team).await?;
            let mut databases = all.databases.clone();
            databases.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(json!({
                "databases": databases.iter().map(Database::summary).collect::<Vec<_>>(),
                "links": all.links.iter().map(Link::summary).collect::<Vec<_>>(),
                // Where a new one would go: the install's own region unless another is picked.
                "home": ctx.install.home_region,
                "places": places(),
                // Whether Postgres can be made on the server the install is on.
                "here": place::on_server(),
            }))
        }
        DbOp::Get { id } => {
            let all = read(ctx, team).await?;
            let db = find(&all, &id)?;
            let mut out = db.summary();
            match conn(ctx, team, db).await {
                Ok(c) => out["shown"] = json!(masked(&c.main_url())),
                Err(e) => {
                    out["shown"] = json!("");
                    out["problem"] = json!(format!("{e:#}"));
                }
            }
            out["stats"] = match bytes_held(ctx, team, db).await {
                Some(bytes) => json!({"bytes": bytes}),
                None => Value::Null,
            };
            Ok(out)
        }
        DbOp::Create { kind, partner, name, region, url, setup } => {
            check_name(&name)?;
            if !partner.kinds().contains(&kind) {
                bail!("{} doesn't run {} databases", partner.label(), kind.name());
            }
            // The region functions run in that it's made nearest: the install's own unless one is named.
            let region = match (partner, region) {
                (Partner::Server | Partner::Url, _) => None,
                (_, Some(r)) => Some(function_region(&r).map(|f| f.aws.to_owned()).with_context(|| format!("{r:?} isn't a region functions run in: one of {}", FUNCTION_REGIONS.map(|f| f.aws).join(", ")))?),
                (_, None) => Some(ctx.install.home_region.clone()),
            };
            setup.check(partner, region.as_deref().and_then(|r| partner.place(r)))?;
            let all = read(ctx, team).await?;
            if all.databases.iter().any(|d| d.name == name) {
                bail!("there's a database named {name} already");
            }
            if all.databases.len() >= MAX_DATABASES {
                bail!("there are {MAX_DATABASES} databases here already: remove one first");
            }
            let id = new_id();
            let mut warning = None;
            let (external, extra, region) = if partner == Partner::Url {
                let url = url.map(|u| u.trim().to_owned()).context("paste the database's connection string")?;
                check_url(kind, &url)?;
                put_secret(ctx, &db_param(team, &id), &url).await?;
                (String::new(), BTreeMap::new(), None)
            } else {
                let made = match &region {
                    None => make_here(ctx, &name).await?,
                    Some(region) => make(partner, &creds(ctx, team, partner).await?, &name, region, &setup).await?,
                };
                if let Some(secret) = made.secret {
                    put_secret(ctx, &db_param(team, &id), &secret).await?;
                }
                warning = made.warning;
                (made.external, made.extra, region)
            };
            let db = Database { id: id.clone(), name: name.clone(), kind, partner, external, region, created: now_rfc3339(), created_by: actor.map(str::to_owned), projects: Vec::new(), extra };
            let saved = change(ctx, team, |all| {
                if all.databases.iter().any(|d| d.name == name) {
                    bail!("there's a database named {name} already: {} made it at {} as {}, which you may delete there", db.partner.label(), db.partner.label(), db.external);
                }
                all.databases.push(db.clone());
                Ok(())
            })
            .await?;
            let mut out = saved.databases.iter().find(|d| d.id == id).map(Database::summary).unwrap_or(Value::Null);
            if let Some(w) = warning {
                out["warning"] = json!(w);
            }
            Ok(out)
        }
        DbOp::Rename { id, name } => {
            check_name(&name)?;
            let saved = change(ctx, team, |all| {
                find(all, &id)?;
                if all.databases.iter().any(|d| d.name == name && d.id != id) {
                    bail!("there's a database named {name} already");
                }
                for d in all.databases.iter_mut().filter(|d| d.id == id) {
                    d.name = name.clone();
                }
                Ok(())
            })
            .await?;
            Ok(find(&saved, &id)?.summary())
        }
        DbOp::Delete { id, partner } => {
            let all = read(ctx, team).await?;
            let db = find(&all, &id)?.clone();
            // The server's own would be nobody's once it's off the list.
            let partner = partner && db.partner.linked() || db.partner == Partner::Server;
            if partner {
                unmake(ctx, team, &db).await?;
            }
            for c in &db.projects {
                for env in &c.envs {
                    remove_env(ctx, &c.project, env, &c.targets).await?;
                }
            }
            change(ctx, team, |all| {
                all.databases.retain(|d| d.id != id);
                Ok(())
            })
            .await?;
            delete_secret(ctx, &db_param(team, &id)).await?;
            Ok(json!({"id": id, "deleted": true, "atPartner": partner, "disconnected": db.projects.iter().map(|c| &c.project).collect::<Vec<_>>()}))
        }
        DbOp::Connect { id, project, prefix, targets } => {
            check_project(&project)?;
            let prefix = prefix.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
            if let Some(p) = &prefix {
                check_prefix(p)?;
            }
            let all = read(ctx, team).await?;
            let db = find(&all, &id)?;
            if db.projects.iter().any(|c| c.project == project) {
                bail!("{project} is connected to {} already", db.name);
            }
            let mut targets = targets.filter(|t| !t.is_empty()).unwrap_or_else(|| db.partner.targets());
            targets.sort();
            targets.dedup();
            let record: Project = ctx.store.get_value(&project_key(&project)).await?.with_context(|| format!("no project {project} yet: deploy it once, then connect the database"))?;
            let values: BTreeMap<String, String> = conn(ctx, team, db).await?.envs().into_iter().map(|(k, v)| (prefixed(&k, prefix.as_deref()), v)).collect();
            for key in values.keys() {
                check_user_env_key(key)?;
            }
            let taken: Vec<&str> = values.keys().filter(|k| targets.iter().any(|&t| record.env_names.get(t).contains(k.as_str()))).map(String::as_str).collect();
            if !taken.is_empty() {
                bail!("{project} has {} already: connect with a prefix, or remove {} first", taken.join(", "), if taken.len() == 1 { "it" } else { "them" });
            }
            crate::env::set(ctx, &project, &values, &targets, None, false).await?;
            let connection = Connection { project: project.clone(), prefix: prefix.clone(), envs: values.keys().cloned().collect(), targets: targets.clone(), at: now_rfc3339(), by: actor.map(str::to_owned) };
            change(ctx, team, |all| {
                let db = all.databases.iter_mut().find(|d| d.id == id).with_context(|| format!("there's no database {id}"))?;
                db.projects.retain(|c| c.project != project);
                db.projects.push(connection.clone());
                Ok(())
            })
            .await?;
            Ok(json!({"id": id, "project": project, "envs": connection.envs, "targets": connection.targets, "connected": true, "redeploy": true}))
        }
        DbOp::Disconnect { id, project } => {
            let all = read(ctx, team).await?;
            let db = find(&all, &id)?;
            let connection = db.projects.iter().find(|c| c.project == project).cloned().with_context(|| format!("{project} isn't connected to {}", db.name))?;
            for env in &connection.envs {
                remove_env(ctx, &project, env, &connection.targets).await?;
            }
            change(ctx, team, |all| {
                for d in all.databases.iter_mut().filter(|d| d.id == id) {
                    d.projects.retain(|c| c.project != project);
                }
                Ok(())
            })
            .await?;
            Ok(json!({"id": id, "project": project, "envs": connection.envs, "connected": false}))
        }
        DbOp::Secret { id } => {
            let all = read(ctx, team).await?;
            let db = find(&all, &id)?;
            Ok(json!({"id": id, "url": conn(ctx, team, db).await?.main_url()}))
        }
        DbOp::Link { partner, key, email, org } => {
            if !partner.linked() {
                bail!("{} has no account to link", partner.label());
            }
            let key = key.trim().to_owned();
            if key.len() < 16 || key.len() > 4096 || key.chars().any(char::is_whitespace) {
                bail!("that isn't a {} API key: make one in {}", partner.label(), partner.key_page());
            }
            let email = email.map(|e| e.trim().to_owned()).filter(|e| !e.is_empty());
            if partner == Partner::Upstash && email.as_deref().is_none_or(|e| !e.contains('@')) {
                bail!("Upstash's key goes with your Upstash account's email");
            }
            let mut creds = Creds { key, email, org };
            let (account, org) = check_link(partner, &creds).await?;
            creds.org = org;
            put_secret(ctx, &link_param(team, partner), &serde_json::to_string(&creds)?).await?;
            let link = Link { partner, account, linked_at: now_rfc3339(), linked_by: actor.map(str::to_owned) };
            change(ctx, team, |all| {
                all.links.retain(|l| l.partner != partner);
                all.links.push(link.clone());
                all.links.sort_by_key(|l| l.partner);
                Ok(())
            })
            .await?;
            Ok(link.summary())
        }
        DbOp::Unlink { partner } => {
            delete_secret(ctx, &link_param(team, partner)).await?;
            change(ctx, team, |all| {
                all.links.retain(|l| l.partner != partner);
                Ok(())
            })
            .await?;
            Ok(json!({"partner": partner, "linked": false}))
        }
    }
}

/// Another provider's connection string, for its kind.
fn check_url(kind: Kind, url: &str) -> Result<()> {
    let schemes: &[&str] = match kind {
        Kind::Postgres => &["postgres", "postgresql"],
        Kind::Redis => &["redis", "rediss"],
        Kind::Sqlite => &["libsql", "https"],
    };
    let parsed = Url::parse(url).filter(|u| schemes.contains(&u.scheme.as_str()));
    if parsed.is_none() || url.len() > 2000 || url.chars().any(char::is_whitespace) {
        bail!("that isn't a {} connection string: it starts {}://", kind.name(), schemes[schemes.len() - 1]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_read_as_the_dashboard_sends_them() {
        let op: DbOp = serde_json::from_value(json!({"op": "create", "kind": "postgres", "partner": "neon", "name": "shop-db", "region": "us-east-1"})).unwrap();
        assert!(matches!(&op, DbOp::Create { kind: Kind::Postgres, partner: Partner::Neon, .. }));
        assert_eq!((op.name(), op.changes(), op.partner()), ("create", true, Some(Partner::Neon)));
        let op: DbOp = serde_json::from_value(json!({"op": "connect", "id": "d0123456789abcde", "project": "shop", "prefix": "MAIN"})).unwrap();
        assert_eq!((op.id(), op.project()), (Some("d0123456789abcde"), Some("shop")));
        let op: DbOp = serde_json::from_value(json!({"op": "secret", "id": "d0123456789abcde"})).unwrap();
        assert!(!op.changes() && op.reads_values());
        let op: DbOp = serde_json::from_value(json!({"op": "delete", "id": "d0123456789abcde"})).unwrap();
        assert!(matches!(op, DbOp::Delete { partner: false, .. }), "kept at the partner unless asked");
        assert!(serde_json::from_value::<DbOp>(json!({"op": "create", "kind": "mysql", "partner": "neon", "name": "x"})).is_err());
        assert!(serde_json::from_value::<DbOp>(json!({"op": "link", "partner": "forkrail", "key": "x"})).is_err());
    }

    #[test]
    fn a_servers_own_reads_as_neons_does() {
        let conn = Conn::Server { name: "my_shop".into(), password: "abc123".into() };
        let envs = conn.envs();
        assert_eq!(envs["DATABASE_URL"], "postgresql://my_shop:abc123@198.18.0.1:5432/my_shop");
        assert_eq!((envs["PGHOST"].as_str(), envs["PGUSER"].as_str(), envs["PGDATABASE"].as_str(), envs["PGPASSWORD"].as_str()), ("198.18.0.1", "my_shop", "my_shop", "abc123"));
        let neon = Conn::Neon { pooled: "postgresql://u:p@h/d".into(), direct: "postgresql://u:p@h/d".into(), project: "n".into(), auth_url: None };
        let theirs: Vec<String> = neon.envs().into_keys().filter(|k| k != "NEON_PROJECT_ID").collect();
        assert_eq!(envs.into_keys().collect::<Vec<_>>(), theirs);
        assert!(!Partner::Server.targets().contains(&EnvTarget::Development) && Partner::Neon.targets().len() == 3);
        assert!(!Partner::Server.linked() && Partner::Server.place("us-east-1").is_none());
    }

    #[test]
    fn a_key_never_shows_in_debug() {
        let op = DbOp::Link { partner: Partner::Neon, key: "napi_s3cr3t_s3cr3t_s3cr3t".into(), email: None, org: None };
        let shown = format!("{op:?}");
        assert!(!shown.contains("s3cr3t"), "{shown}");
        let op = DbOp::Create { kind: Kind::Postgres, partner: Partner::Url, name: "crm".into(), region: None, url: Some("postgres://u:s3cr3t@h/db".into()), setup: Setup::default() };
        assert!(!format!("{op:?}").contains("s3cr3t"));
    }

    #[test]
    fn ids_names_and_prefixes() {
        for _ in 0..50 {
            let id = new_id();
            assert!(valid_id(&id), "{id}");
        }
        assert!(!valid_id("d0123456789abcdE") && !valid_id("s0123456789abcde") && !valid_id("d0123"));
        assert!(check_name("shop-db").is_ok() && check_name("Shop").is_err() && check_name("").is_err());
        assert!(check_prefix("MAIN").is_ok() && check_prefix("main").is_err() && check_prefix("1A").is_err());
        // A prefix never makes a secret one the browser's code gets.
        for public in ["NEXT_PUBLIC", "VITE", "VITE_DB", "PUBLIC", "REACT_APP_X", "NUXT_PUBLIC", "EXPO_PUBLIC", "VUE_APP", "GATSBY", "SANITY_STUDIO"] {
            assert!(check_prefix(public).is_err(), "{public}");
        }
        assert!(check_prefix("PUBLICDB").is_ok() && check_prefix("VITEDB").is_ok() && check_prefix("NEXT").is_ok() && check_prefix("DB_PUBLIC").is_ok());
        assert_eq!(prefixed("DATABASE_URL", None), "DATABASE_URL");
        assert_eq!(prefixed("DATABASE_URL", Some("MAIN")), "MAIN_DATABASE_URL");
        assert_eq!(prefixed("NEXT_PUBLIC_SUPABASE_URL", Some("DB1")), "NEXT_PUBLIC_DB1_SUPABASE_URL");
        assert_eq!(prefixed("VITE_NEON_AUTH_URL", Some("MAIN")), "VITE_MAIN_NEON_AUTH_URL");
        assert_eq!(prefixed("PUBLIC_SUPABASE_URL", Some("DB1")), "PUBLIC_DB1_SUPABASE_URL");
        assert_eq!(prefixed("POSTGRES_URL", Some("DB1")), "DB1_POSTGRES_URL");
    }

    #[test]
    fn each_partner_takes_only_its_own_choices() {
        let neon = Setup { auth: Some(true), ..Setup::default() };
        assert!(neon.check(Partner::Neon, Some("aws-us-east-1")).is_ok());
        assert!(neon.check(Partner::Supabase, Some("us-east-1")).is_err());
        let supabase = Setup { public_prefix: Some("VITE_".into()), ..Setup::default() };
        assert!(supabase.check(Partner::Supabase, Some("us-east-1")).is_ok());
        assert!(Setup { public_prefix: Some("SECRET_".into()), ..Setup::default() }.check(Partner::Supabase, None).is_err());
        assert!(supabase.check(Partner::Upstash, None).is_err());
        let upstash = Setup { read_regions: vec!["eu-west-1".into(), "ap-southeast-1".into()], plan: Some("payg".into()), eviction: Some(true), ..Setup::default() };
        assert!(upstash.check(Partner::Upstash, Some("us-east-1")).is_ok());
        assert!(upstash.check(Partner::Neon, Some("aws-us-east-1")).is_err());
        let here = Setup { read_regions: vec!["us-east-1".into()], ..Setup::default() };
        assert!(here.check(Partner::Upstash, Some("us-east-1")).unwrap_err().to_string().contains("made already"));
        assert!(Setup { read_regions: vec!["mars-1".into()], ..Setup::default() }.check(Partner::Upstash, None).is_err());
        assert!(Setup { plan: Some("gold".into()), ..Setup::default() }.check(Partner::Upstash, None).is_err());
        assert!(Setup::default().check(Partner::Url, None).is_ok());
        // As the dashboard sends it.
        let op: DbOp = serde_json::from_value(json!({"op": "create", "kind": "redis", "partner": "upstash", "name": "rl", "region": "us-east-1", "setup": {"read_regions": ["eu-west-1"], "plan": "free", "eviction": false}})).unwrap();
        assert!(matches!(op, DbOp::Create { setup: Setup { ref read_regions, .. }, .. } if read_regions == &["eu-west-1"]));
        let op: DbOp = serde_json::from_value(json!({"op": "connect", "id": "d0123456789abcde", "project": "shop", "targets": ["production", "preview"]})).unwrap();
        assert!(matches!(op, DbOp::Connect { targets: Some(ref t), .. } if t == &[EnvTarget::Production, EnvTarget::Preview]));
    }

    #[test]
    fn regions_are_each_partners_nearest() {
        assert_eq!(Partner::Neon.region("us-west-1").as_deref(), Some("aws-us-west-2"), "Neon has no N. California");
        assert_eq!(Partner::Neon.region("us-east-1").as_deref(), Some("aws-us-east-1"));
        assert_eq!(Partner::Neon.region("iad1").as_deref(), Some("aws-us-east-1"), "Vercel's names too");
        assert_eq!(Partner::Upstash.region("us-west-1").as_deref(), Some("us-west-1"));
        assert_eq!(Partner::Supabase.region("eu-west-1").as_deref(), Some("eu-west-1"));
        assert_eq!(Partner::Prisma.region("us-west-1").as_deref(), Some("us-west-1"));
        assert_eq!(Partner::Turso.region("us-west-1").as_deref(), Some("aws-us-west-2"), "Turso has no N. California");
        assert_eq!(Partner::Turso.region("us-east-1").as_deref(), Some("aws-us-east-1"));
        // An install anywhere: each provider's nearest.
        assert_eq!(Partner::Neon.place("eu-west-1"), Some("eu-west-2"), "Dublin's nearest Neon is London");
        assert_eq!(Partner::Neon.place("eu-west-3"), Some("eu-west-2"));
        assert_eq!(Partner::Neon.place("ap-northeast-1"), Some("ap-southeast-1"));
        assert_eq!(Partner::Prisma.place("eu-west-2"), Some("eu-west-3"), "London's nearest Prisma is Paris");
        assert_eq!(Partner::Prisma.place("ap-south-1"), Some("ap-southeast-1"));
        assert_eq!(Partner::Turso.place("eu-central-1"), Some("eu-west-1"));
        assert_eq!(Partner::Supabase.place("af-south-1"), Some("sa-east-1"), "Cape Town is nearer São Paulo than Europe");
        assert_eq!(Partner::Upstash.place("af-south-1"), Some("af-south-1"));
        assert_eq!(Partner::Neon.place("mars-1"), None, "not a region functions run in");
        assert_eq!(Partner::Url.place("us-east-1"), None);
        // Every region functions run in has a place at every provider, and it's one the provider has.
        for r in FUNCTION_REGIONS {
            for p in [Partner::Neon, Partner::Supabase, Partner::Prisma, Partner::Upstash, Partner::Turso] {
                let place = p.place(r.aws).unwrap_or_else(|| panic!("{} has no place for {}", p.label(), r.aws));
                assert!(p.places().contains(&place));
                assert!(function_region(place).is_some(), "{place} is a region functions run in, so it has a distance");
            }
        }
        let all = places();
        assert_eq!(all["neon"]["us-west-1"], "us-west-2");
        assert_eq!(all["turso"].as_object().unwrap().len(), FUNCTION_REGIONS.len());
        assert!(all.get("url").is_none());
    }

    #[test]
    fn prisma_and_turso_write_vercels_names() {
        let c = Conn::Prisma { direct: "postgres://u:p@db.prisma.io:5432/postgres?sslmode=require".into(), pooled: "postgres://u:p@pooled.db.prisma.io:5432/postgres?sslmode=require".into() };
        let e = c.envs();
        assert_eq!(e.keys().map(String::as_str).collect::<Vec<_>>(), ["DATABASE_URL", "DATABASE_URL_POOLED", "POSTGRES_URL", "PRISMA_DATABASE_URL"]);
        assert!(e["DATABASE_URL"].contains("@db.prisma.io"), "DATABASE_URL is the direct one, as on Vercel");
        assert!(e["DATABASE_URL_POOLED"].contains("@pooled.db.prisma.io"));
        assert_eq!(c.main_url(), e["DATABASE_URL_POOLED"]);
        assert_eq!(masked(&c.main_url()), "postgres://u:••••@pooled.db.prisma.io:5432/postgres?sslmode=require");

        let c = Conn::Turso { url: "libsql://shop-acme.aws-us-east-1.turso.io".into(), token: "eyJhbGciOi.s3cr3t".into() };
        let e = c.envs();
        assert_eq!(e.keys().map(String::as_str).collect::<Vec<_>>(), ["TURSO_AUTH_TOKEN", "TURSO_DATABASE_URL"]);
        assert_eq!(e["TURSO_DATABASE_URL"], "libsql://shop-acme.aws-us-east-1.turso.io");
        assert_eq!(masked(&c.main_url()), "libsql://shop-acme.aws-us-east-1.turso.io?authToken=••••", "the token never shows");
        assert!(Partner::Turso.kinds() == [Kind::Sqlite] && !Partner::Url.kinds().contains(&Kind::Sqlite));
        assert!(Partner::Prisma.kinds() == [Kind::Postgres]);
        assert_eq!(serde_json::to_value(Partner::Prisma).unwrap(), json!("prisma"));
        assert_eq!(serde_json::from_value::<Kind>(json!("sqlite")).unwrap(), Kind::Sqlite);
    }

    #[test]
    fn urls_parse_and_hide_their_password() {
        let u = Url::parse("postgresql://shop_owner:p%40ss@ep-quiet-snow-a5k2-pooler.us-east-1.aws.neon.tech/shop?sslmode=require").unwrap();
        assert_eq!((u.user.as_str(), u.password.as_str(), u.database.as_str()), ("shop_owner", "p@ss", "shop"));
        assert_eq!(u.host, "ep-quiet-snow-a5k2-pooler.us-east-1.aws.neon.tech");
        let r = Url::parse("rediss://default:abc@quick-fox-123.upstash.io:6379").unwrap();
        assert_eq!((r.host.as_str(), r.port), ("quick-fox-123.upstash.io", Some(6379)));
        assert_eq!(masked("postgresql://shop_owner:s3cr3t@host/shop?sslmode=require"), "postgresql://shop_owner:••••@host/shop?sslmode=require");
        assert_eq!(masked("rediss://default:s3cr3t@h:6379"), "rediss://default:••••@h:6379");
        assert_eq!(masked("postgres://host/db"), "postgres://host/db");
        // A password in the query, or one holding ?, @ or &, is hidden too; known harmless values stay.
        assert_eq!(masked("postgres://u@host/db?sslmode=require&password=s3cr3t"), "postgres://u@host/db?sslmode=require&password=••••");
        assert_eq!(masked("postgresql://host/db?user=u&PASSWORD=s3cr3t&sslpassword=x"), "postgresql://host/db?user=u&PASSWORD=••••&sslpassword=••••");
        assert_eq!(masked("postgres://u:pa?ss@w@host/db?sslmode=require"), "postgres://u:••••@host/db?sslmode=require");
        assert_eq!(masked("postgres://u@host/db?password=s3?cr3t&sslmode=require"), "postgres://u@host/db?password=••••&sslmode=require");
        assert_eq!(masked("postgres://u@host/db?password=s3@cr3t"), "postgres://u@host/db?password=••••");
        assert_eq!(masked("postgres://u@host/db?pass%77ord=s3cr3t&connect_timeout=15"), "postgres://u@host/db?pass%77ord=••••&connect_timeout=15");
        assert_eq!(masked("libsql://app-acme.turso.io?authToken=s3cr3t"), "libsql://app-acme.turso.io?authToken=••••");
        assert_eq!(masked("redis://s3cr3t@h:6379"), "redis://••••@h:6379");
        for url in [
            "postgres://u@host/db?password=s3cr3t",
            "postgres://u:s3cr3t@host/db",
            "postgres://u:s3&cr3t@host/db",
            "rediss://default:s3cr3t@h:6379/0?pass=s3cr3t",
            "postgres://host:5432/db?application_name=a@b&password=s3cr3t",
            "postgres://host/db?application_name=a:b@c&password=s3cr3t",
            "postgres://u@host/db?password=s3cr3t@x",
            "postgres://u@host/db?options=-c%20x&api_key=s3cr3t#s",
            "rediss://h:6379?token=s3cr3t",
        ] {
            assert!(!masked(url).contains("s3cr3t"), "{url}: {}", masked(url));
        }
        assert!(check_url(Kind::Postgres, "postgres://u:p@h:5432/db").is_ok());
        assert!(check_url(Kind::Postgres, "redis://h").is_err());
        assert!(check_url(Kind::Redis, "rediss://default:p@h:6379").is_ok());
        assert!(check_url(Kind::Redis, "rediss:// h").is_err());
    }

    #[test]
    fn neon_writes_vercels_names() {
        let c = Conn::Neon {
            pooled: "postgresql://shop_owner:pw@ep-a-pooler.us-east-1.aws.neon.tech/shop?sslmode=require".into(),
            direct: "postgresql://shop_owner:pw@ep-a.us-east-1.aws.neon.tech/shop?sslmode=require".into(),
            project: "quiet-snow-123".into(),
            auth_url: None,
        };
        let e = c.envs();
        assert_eq!(e["DATABASE_URL"], "postgresql://shop_owner:pw@ep-a-pooler.us-east-1.aws.neon.tech/shop?sslmode=require");
        assert_eq!(e["DATABASE_URL_UNPOOLED"], "postgresql://shop_owner:pw@ep-a.us-east-1.aws.neon.tech/shop?sslmode=require");
        assert_eq!((e["PGHOST"].as_str(), e["PGHOST_UNPOOLED"].as_str()), ("ep-a-pooler.us-east-1.aws.neon.tech", "ep-a.us-east-1.aws.neon.tech"));
        assert_eq!((e["PGUSER"].as_str(), e["PGPASSWORD"].as_str(), e["PGDATABASE"].as_str()), ("shop_owner", "pw", "shop"));
        assert_eq!(e["POSTGRES_URL_NO_SSL"], "postgresql://shop_owner:pw@ep-a-pooler.us-east-1.aws.neon.tech/shop");
        assert!(e["POSTGRES_PRISMA_URL"].ends_with("?sslmode=require&pgbouncer=true&connect_timeout=15"));
        assert_eq!(e["NEON_PROJECT_ID"], "quiet-snow-123");
        assert_eq!(e.len(), 16);
        assert_eq!(c.main_url(), e["DATABASE_URL"]);
        // With Neon Auth on: its URL as Vercel's integration names it.
        let Conn::Neon { pooled, direct, project, .. } = c else { unreachable!() };
        let e = Conn::Neon { pooled, direct, project, auth_url: Some("https://ep-a.neonauth.us-east-1.aws.neon.tech/shop/auth".into()) }.envs();
        assert_eq!(e["NEON_AUTH_BASE_URL"], "https://ep-a.neonauth.us-east-1.aws.neon.tech/shop/auth");
        assert_eq!(e["VITE_NEON_AUTH_URL"], e["NEON_AUTH_BASE_URL"]);
        assert_eq!(e.len(), 18);
    }

    #[test]
    fn supabase_writes_vercels_names() {
        let c = Conn::Supabase {
            project: "abcdefghijklmnopqrst".into(),
            pooler_host: "aws-0-us-east-1.pooler.supabase.com".into(),
            user: "postgres.abcdefghijklmnopqrst".into(),
            database: "postgres".into(),
            password: "0123abcd".into(),
            keys: SupabaseKeys { publishable: Some("sb_publishable_x".into()), secret: Some("sb_secret_y".into()), anon: Some("eyJanon".into()), service_role: None },
            public_prefix: "NEXT_PUBLIC_".into(),
        };
        let e = c.envs();
        assert_eq!(e["POSTGRES_URL"], "postgres://postgres.abcdefghijklmnopqrst:0123abcd@aws-0-us-east-1.pooler.supabase.com:6543/postgres?sslmode=require");
        assert_eq!(e["POSTGRES_URL_NON_POOLING"], "postgres://postgres.abcdefghijklmnopqrst:0123abcd@aws-0-us-east-1.pooler.supabase.com:5432/postgres?sslmode=require");
        assert!(e["POSTGRES_PRISMA_URL"].ends_with("&pgbouncer=true"));
        assert_eq!(e["SUPABASE_URL"], "https://abcdefghijklmnopqrst.supabase.co");
        assert_eq!(e["NEXT_PUBLIC_SUPABASE_URL"], e["SUPABASE_URL"]);
        assert_eq!(e["NEXT_PUBLIC_SUPABASE_PUBLISHABLE_KEY"], "sb_publishable_x");
        assert_eq!(e["SUPABASE_SECRET_KEY"], "sb_secret_y");
        assert_eq!(e["NEXT_PUBLIC_SUPABASE_ANON_KEY"], "eyJanon");
        assert!(!e.contains_key("SUPABASE_SERVICE_ROLE_KEY"), "only the keys the project has");
        assert_eq!(e["POSTGRES_HOST"], "db.abcdefghijklmnopqrst.supabase.co");
        assert_eq!(c.main_url(), e["POSTGRES_URL"]);
        // A Vite app's browser reads VITE_ variables.
        let Conn::Supabase { project, pooler_host, user, database, password, keys, .. } = c else { unreachable!() };
        let e = Conn::Supabase { project, pooler_host, user, database, password, keys, public_prefix: "VITE_".into() }.envs();
        assert_eq!(e["VITE_SUPABASE_URL"], "https://abcdefghijklmnopqrst.supabase.co");
        assert_eq!(e["VITE_SUPABASE_PUBLISHABLE_KEY"], "sb_publishable_x");
        assert!(!e.keys().any(|k| k.starts_with("NEXT_PUBLIC_")));
    }

    #[test]
    fn upstash_writes_vercels_names() {
        let c = Conn::Upstash { host: "quick-fox-123.upstash.io".into(), port: 6379, password: "p/w".into(), rest_token: "AX1".into(), read_only_token: Some("AR1".into()) };
        let e = c.envs();
        assert_eq!(e["KV_REST_API_URL"], "https://quick-fox-123.upstash.io");
        assert_eq!(e["KV_REST_API_TOKEN"], "AX1");
        assert_eq!(e["KV_REST_API_READ_ONLY_TOKEN"], "AR1");
        assert_eq!(e["REDIS_URL"], "rediss://default:p%2Fw@quick-fox-123.upstash.io:6379");
        assert_eq!(e["KV_URL"], e["REDIS_URL"]);
        assert_eq!((e["UPSTASH_REDIS_REST_URL"].as_str(), e["UPSTASH_REDIS_REST_TOKEN"].as_str()), ("https://quick-fox-123.upstash.io", "AX1"));
        assert_eq!(c.main_url(), e["REDIS_URL"]);
    }

    #[test]
    fn another_providers_url_is_one_env_var() {
        let e = Conn::Url { kind: Kind::Postgres, url: "postgres://u:p@h/db".into() }.envs();
        assert_eq!(e.into_iter().collect::<Vec<_>>(), [("DATABASE_URL".to_owned(), "postgres://u:p@h/db".to_owned())]);
        let e = Conn::Url { kind: Kind::Redis, url: "redis://h:6379".into() }.envs();
        assert_eq!(e.keys().collect::<Vec<_>>(), ["REDIS_URL"]);
    }

    #[test]
    fn organizations_are_picked_or_named() {
        let orgs = vec![("org-a".to_owned(), "Acme".to_owned()), ("org-b".to_owned(), "Side".to_owned())];
        assert!(pick_org(Partner::Neon, &orgs, None).unwrap_err().to_string().contains("Acme, Side"));
        assert_eq!(pick_org(Partner::Neon, &orgs, Some("side")).unwrap().unwrap().0, "org-b");
        assert_eq!(pick_org(Partner::Neon, &orgs, Some("org-a")).unwrap().unwrap().1, "Acme");
        assert!(pick_org(Partner::Neon, &orgs, Some("nope")).is_err());
        assert_eq!(pick_org(Partner::Neon, &orgs[..1], None).unwrap().unwrap().0, "org-a");
        assert!(pick_org(Partner::Neon, &[], None).unwrap().is_none());
    }

    #[test]
    fn refusals_never_carry_the_key() {
        let said = refusal(Partner::Neon, 401, &json!({"message": "bad key napi_x"}));
        assert!(said.contains("refused the key") && !said.contains("napi_x"));
        assert_eq!(refusal(Partner::Upstash, 400, &json!("database name taken")), "Upstash said: database name taken");
        assert_eq!(refusal(Partner::Supabase, 400, &json!({"message": "region invalid"})), "Supabase said: region invalid");
        assert_eq!(refusal(Partner::Neon, 500, &Value::Null), "Neon answered 500");
    }

    #[test]
    fn the_file_and_secrets_are_the_installs_or_a_teams() {
        assert_eq!(team_key(None), "state/databases/install.json");
        assert_eq!(link_param(None, Partner::Upstash), "/forkrail/databases/install/links/upstash");
        assert_eq!(db_param(None, "d0123456789abcde"), "/forkrail/databases/install/db/d0123456789abcde");
        // A team's, on an install shared by several: as Forkrail Cloud names them.
        assert_eq!(team_key(Some(7)), "state/databases/team-7.json");
        assert_eq!(link_param(Some(7), Partner::Upstash), "/forkrail/databases/7/links/upstash");
        assert_eq!(db_param(Some(7), "d0123456789abcde"), "/forkrail/databases/7/db/d0123456789abcde");
        assert!(team_key(None).starts_with(FILES_PREFIX) && team_key(Some(7)).starts_with(FILES_PREFIX), "a deleted project is looked for in both");
        let db = Database {
            id: "d0123456789abcde".into(),
            name: "shop-db".into(),
            kind: Kind::Postgres,
            partner: Partner::Neon,
            external: "quiet-snow-123".into(),
            region: Some("us-east-1".into()),
            created: "2026-12-22T00:00:00Z".into(),
            created_by: None,
            projects: vec![Connection { project: "shop".into(), prefix: None, envs: vec!["DATABASE_URL".into()], targets: all_targets(), at: "2026-12-22T00:00:00Z".into(), by: None }],
            extra: BTreeMap::from([("role".to_owned(), "shop_owner".to_owned()), ("auth_url".to_owned(), "https://x".to_owned())]),
        };
        let out = db.summary();
        assert_eq!(out["setup"], json!({"auth": true}));
        assert_eq!(out["projects"][0]["targets"], json!(["production", "preview", "development"]));
        // A connection kept before its environments were: all three.
        let old: Connection = serde_json::from_value(json!({"project": "shop", "envs": [], "at": "x"})).unwrap();
        assert_eq!(old.targets, all_targets());
        assert_eq!(out["openUrl"], "https://console.neon.tech/app/projects/quiet-snow-123");
        assert_eq!(out["place"], "us-east-1");
        let far = Database { region: Some("eu-west-3".into()), ..db.clone() };
        assert_eq!(far.summary()["place"], "eu-west-2", "Neon's nearest Paris is London");
        assert_eq!(out["projects"][0]["envs"][0], "DATABASE_URL");
        assert!(out.get("external").is_none() && out.get("extra").is_none());
    }

    #[test]
    fn a_deleted_project_is_forgotten_by_the_databases_it_was_connected_to() {
        let connection = |project: &str| Connection { project: project.into(), prefix: None, envs: vec!["DATABASE_URL".into()], targets: all_targets(), at: "x".into(), by: None };
        let db = |id: &str, projects: &[&str]| Database {
            id: id.into(),
            name: id.into(),
            kind: Kind::Postgres,
            partner: Partner::Neon,
            external: String::new(),
            region: None,
            created: "x".into(),
            created_by: None,
            projects: projects.iter().map(|p| connection(p)).collect(),
            extra: BTreeMap::new(),
        };
        let mut all = TeamDatabases { links: Vec::new(), databases: vec![db("d1", &["shop", "blog"]), db("d2", &["blog"]), db("d3", &["shop"])] };
        assert_eq!(forget(&mut all, "shop"), ["d1", "d3"]);
        assert_eq!(all.databases.iter().map(|d| d.projects.len()).collect::<Vec<_>>(), [1, 1, 0], "the databases themselves stay");
        assert!(forget(&mut all, "shop").is_empty());
    }
}
