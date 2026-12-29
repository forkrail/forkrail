//! Locked boxes on a server: what the router and control ask the helper for. The helper
//! (`crates/helper`) is the only part of a server install that runs as root, so this is all it
//! can be asked: a short list of jobs, each naming a box by its number and a deployment by its id.
//! Nothing here is a path, a command or a setting for Linux; the helper makes those itself.
//!
//! One JSON line each way on a Unix socket, answered in order.
//!
//! A box is a Linux service with its own user, files, network and limits. Its number (`slot`)
//! names them, so two boxes never share one: user, network namespace and interface `frb<slot>`,
//! address `address(slot)`.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

/// Where the helper listens. Only root and forkrail's own user may open it.
pub const SOCKET: &str = "/run/forkrail/helper.sock";
/// Boxes one server can have at once: their users are systemd's dynamic ones, of which there are
/// 4,336 (61184 to 65519), and other services use a few.
pub const MAX_SLOT: u16 = 4000;
/// The boxes' own network, 198.18.0.0/16: set aside for tests between networks (RFC 2544), so it
/// is neither on the internet nor what a home, office or VPN network uses.
pub const HOST_ADDRESS: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
/// Whose boxes are whose, by number, so that the helper's rules for their networks can say it: the
/// apps', their daemons' (`crate::daemons`), which a router that starts anew leaves the time to end,
/// forkrail's own apps' (the dashboard), which reach the store too, and the builds'.
pub const APP_SLOTS: RangeInclusive<u16> = 1..=3500;
pub const DAEMON_SLOTS: RangeInclusive<u16> = 3501..=3900;
pub const OWN_SLOTS: RangeInclusive<u16> = 3901..=3968;
pub const BUILD_SLOTS: RangeInclusive<u16> = 3969..=MAX_SLOT;
/// Where an app's box asks for its next invocation, as on Lambda (the router's `boxes.rs`).
pub const RUNTIME_API_PORT: u16 = 9001;
/// Where a box's runtime dials the router's tunnel.
pub const TUNNEL_PORT: u16 = 7443;
/// Where a build's box asks for its build, the same way (`crates/server`).
pub const BUILD_API_PORT: u16 = 9002;
/// Where the store answers for AWS (`crates/local`).
pub const STORE_PORT: u16 = 9003;
/// Where the log store answers for ClickHouse (`crates/logs`).
pub const LOGS_PORT: u16 = 9004;
/// Where the router answers the server's own programs, over plain HTTP: no name has to resolve and
/// no certificate has to be there. (Its default elsewhere, 8080, is often another program's.)
pub const ROUTER_PORT: u16 = 9005;
/// Where the server's own Postgres answers. A box finds it at the port that everyone knows
/// (`POSTGRES_PORT_IN_BOX`), whatever else the server has there.
pub const POSTGRES_PORT: u16 = 9006;
pub const POSTGRES_PORT_IN_BOX: u16 = 5432;
/// Where boxes' connections to the server's own addresses end, whichever port they asked for: the
/// router tells them from visitors' that way, and still takes them while it stops (its `ports.rs`).
pub const OWN_PORT: u16 = 9007;
/// The pack a new one is made with (`crates/server/src/tools.rs`), its data, and its socket's folder.
pub const POSTGRES_PACK: &str = "postgres18";
pub const POSTGRES_DATA: &str = "/var/lib/forkrail/postgres";
pub const POSTGRES_SOCKETS: &str = "/run/forkrail/postgres";
/// Where a browser or a terminal sends a deploy's source, at the dashboard's address: the router
/// hands it to the store, which nobody outside the server reaches (the router's `uploads.rs`).
pub const UPLOADS_PATH: &str = "/_forkrail/upload/";
/// Where an app's box has its project's disk (`Disk`).
pub const DISK_FOLDER: &str = "/data";
/// The variable that says so to an app, which has it only where there is one.
pub const DISK_ENV: &str = "FORKRAIL_DISK";
/// The largest a disk may be: beyond that it's a server of another kind.
pub const MAX_DISK_GB: u32 = 4096;
/// A build's folder to write in, which goes with its box.
pub const BUILD_FOLDER: &str = "/build";
/// Where a build's box has the runtime that goes in the packages it makes.
pub const RUNTIME_FOR_PACKAGES: &str = "/var/runtime/forkrail-runtime";
/// What isn't in the base because few apps need it (Node 22, Go, Rust, a C compiler…): a folder each,
/// which control unpacks here when the first build asks for it (`crates/server/src/tools.rs`).
pub const TOOLS: &str = "/var/lib/forkrail/tools";
/// Where a build's box has them, also those that come while it runs.
pub const TOOLS_IN_BUILD: &str = "/opt/tools";
/// Where a build's box asks for one (`POST`, with its name), on `BUILD_API_PORT`.
pub const TOOLS_PATH: &str = "/forkrail/tools/";
/// The longest job line, its variables included: ten times what Lambda allows for them.
pub const MAX_LINE: usize = 1 << 20;
/// A disk's content goes over the socket in frames of this at most, each after its length (four
/// bytes, the highest first). One of none is the end: without it something was cut short.
pub const MAX_FRAME: usize = 256 << 10;
/// Where the program that reads or fills a disk has it (`forkrail-server disk-out`, `disk-in`).
pub const DISK_FOR_BACKUPS: &str = "/mnt";

/// The address of box `slot`.
pub fn address(slot: u16) -> Ipv4Addr {
    let [_, _, hi, lo] = (u32::from(slot) + 256).to_be_bytes();
    Ipv4Addr::new(198, 18, hi, lo)
}

/// Which box an address is, if it's one.
pub fn slot_of(address: Ipv4Addr) -> Option<u16> {
    let [a, b, hi, lo] = address.octets();
    let slot = u16::from_be_bytes([hi, lo]).checked_sub(256)?;
    ((a, b) == (198, 18) && valid_slot(slot)).then_some(slot)
}

pub fn valid_slot(slot: u16) -> bool {
    (1..=MAX_SLOT).contains(&slot)
}

/// A deployment's id as it may name a folder: letters, digits and dashes, not starting with one.
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && !id.starts_with('-') && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The folder of a version's code, by its `CodeSha256`: the same code is unpacked once.
#[cfg(feature = "boxes")]
pub fn code_folder(sha256: &str) -> String {
    folder(sha256)
}

/// The folder of a version's layers, one over the other, by their ARNs: a layer's version never
/// changes, and its number isn't given again.
#[cfg(feature = "boxes")]
pub fn layers_folder<'a>(arns: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let arns: Vec<&str> = arns.into_iter().collect();
    (!arns.is_empty()).then(|| format!("opt-{}", folder(&arns.join("\n"))))
}

#[cfg(feature = "boxes")]
fn folder(of: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(of.as_bytes())[..20].iter().map(|b| format!("{b:02x}")).collect()
}

/// The disk of a project's production, or the one that all its previews share: a preview is somebody's
/// try, and never writes where production does.
pub fn disk(project: &str, production: bool, gb: u32) -> Disk {
    Disk { name: disk_name(project, production), gb: if production { gb } else { gb.min(PREVIEWS_GB) } }
}

/// The most that previews get, whatever production has: tries need little, and it's promised twice.
pub const PREVIEWS_GB: u32 = 2;

/// Its name, which no project has.
pub fn disk_name(project: &str, production: bool) -> String {
    if production { project.to_owned() } else { format!("{project}{PREVIEWS}") }
}

/// In no project's name.
const PREVIEWS: &str = ".previews";

pub fn valid_disk(name: &str) -> bool {
    valid_id(name.strip_suffix(PREVIEWS).unwrap_or(name))
}

/// A variable a process can be given: a shell's name for it, and a value without a NUL.
pub fn valid_var(name: &str, value: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') && !value.contains('\0')
}

/// A release's number, as `Job::Upgrade` may name it.
pub fn valid_version(version: &str) -> bool {
    version.len() <= 40 && version.starts_with(|c: char| c.is_ascii_digit()) && version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Who asked for an upgrade, as `Job::Upgrade` may name them: an email address or an account's
/// name. Not an option's name, since it's passed to a command.
pub fn valid_by(by: &str) -> bool {
    (1..=100).contains(&by.len()) && !by.starts_with('-') && by.chars().all(|c| c.is_alphanumeric() || " @.+_-".contains(c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A deployment's app: its package read-only, `/tmp` its own.
    App,
    /// A build: a folder of its own to write in, the lowest priority, and swap once its memory
    /// runs out.
    Build,
}

impl Kind {
    /// Whether a box of this kind may have this number.
    pub fn may_have(self, slot: u16) -> bool {
        BUILD_SLOTS.contains(&slot) == (self == Kind::Build) && valid_slot(slot)
    }
}

/// The language a box has in `/var/lang`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[serde(rename = "node24")]
    Node24,
    #[serde(rename = "node22")]
    Node22,
    #[serde(rename = "python3.13")]
    Python313,
    #[serde(rename = "python3.12")]
    Python312,
    #[serde(rename = "python3.14")]
    Python314,
    /// None: a program of its own (Go, Rust).
    #[serde(rename = "none")]
    None,
}

impl Language {
    /// For a deployment's Lambda runtime (`nodejs24.x`, `python3.13`, `provided.al2023`).
    pub fn of_runtime(runtime: &str) -> Option<Self> {
        match runtime {
            "" | "nodejs24.x" => Some(Self::Node24),
            "nodejs22.x" => Some(Self::Node22),
            "python3.13" => Some(Self::Python313),
            "python3.12" => Some(Self::Python312),
            "python3.14" => Some(Self::Python314),
            r if r.starts_with("provided") => Some(Self::None),
            _ => None,
        }
    }

    /// Its folder, in the base (`/var/lib/forkrail/base/<name>`) or, when it isn't one that every
    /// server has (`in_base`), in `TOOLS`.
    pub fn folder(self) -> Option<&'static str> {
        match self {
            Self::Node24 => Some("node24"),
            Self::Node22 => Some("node22"),
            Self::Python313 => Some("python3.13"),
            Self::Python312 => Some("python3.12"),
            Self::Python314 => Some("python3.14"),
            Self::None => None,
        }
    }

    pub fn in_base(self) -> bool {
        matches!(self, Self::Node24 | Self::Python313 | Self::None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub slot: u16,
    pub kind: Kind,
    /// The folder of the package an app runs. A build's id, which names nothing.
    pub id: String,
    /// The folder of an app's layers (`layers_folder`), its `/opt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<String>,
    /// An app's. A build has them all.
    pub language: Language,
    /// What it may hold in memory at most.
    pub memory_mb: u32,
    pub env: BTreeMap<String, String>,
    /// An app's, whose files outlive its boxes (`DISK_FOLDER`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<Disk>,
    /// An app's share of the processors when several want them (`busy::Priority::weight`), if it isn't
    /// the ordinary one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
}

/// What a box's share of the processors may be.
pub const WEIGHTS: std::ops::RangeInclusive<u32> = 1..=1000;

/// A project's disk: `gb` at most, of which only what's written takes room on the server's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    /// `disk_name`.
    pub name: String,
    pub gb: u32,
}

/// A disk there is, and how full.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUse {
    pub name: String,
    pub gb: u32,
    pub used_mb: u64,
    /// What an app can still write to it: its file system takes a little of `gb` for itself. Known
    /// while it's in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_mb: Option<u64>,
}

/// What's worth saying of a disk that fills up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fills {
    /// Less than a tenth is left.
    Nearly,
    /// Next to nothing is: what the app writes fails, or is about to.
    Full,
}

impl DiskUse {
    /// The project it's of, and whether its production has it: its previews share the other.
    pub fn project(&self) -> (&str, bool) {
        match self.name.strip_suffix(PREVIEWS) {
            Some(project) => (project, false),
            None => (&self.name, true),
        }
    }

    pub fn left_mb(&self) -> u64 {
        self.free_mb.unwrap_or_else(|| (u64::from(self.gb) << 10).saturating_sub(self.used_mb))
    }

    pub fn fills(&self) -> Option<Fills> {
        let (left, size) = (self.left_mb(), u64::from(self.gb) << 10);
        match () {
            () if left * 50 < size => Some(Fills::Full),
            () if left * 10 < size => Some(Fills::Nearly),
            () => None,
        }
    }

    /// The next size worth having: twice as large, or what the server has room for when that's less.
    /// None when there's no room at all.
    pub fn larger(&self, room_gb: u64) -> Option<u32> {
        let gb = u64::from(self.gb);
        let to = (gb * 2).min(gb + room_gb).min(u64::from(MAX_DISK_GB));
        (to > gb).then_some(to as u32)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum Job {
    Start(Start),
    /// Stop its processes where they are, as Lambda does between invocations.
    Freeze { slot: u16 },
    Thaw { slot: u16 },
    /// Move a frozen box's memory to swap.
    PageOut { slot: u16 },
    /// Change a running box's share of the processors (`Start::weight`).
    Weigh { slot: u16, weight: u32 },
    /// End it and remove everything it had.
    Stop { slot: u16 },
    /// The ports the router listens on for apps (`crate::ports`), all of them, which boxes may
    /// reach too: an app calls itself, or another, by its public address. `apart`: such calls go to
    /// `OWN_PORT`, where the router listens for them.
    Ports {
        ports: Vec<u16>,
        #[serde(default)]
        apart: bool,
    },
    /// Go to the published release `to`, or `back` to a kept one (the one from before, unless it
    /// says which), as `by` asked in the dashboard: `forkrail upgrade`, which checks the release's
    /// signature. Control's.
    Upgrade {
        back: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        by: String,
    },
    /// What `forkrail server doctor` finds, in the answer's `report`. Control's.
    Doctor {},
    /// Every box there is.
    List {},
    /// Every project's disk there is, and how full.
    Disks {},
    /// Make a disk, or make the one there is larger, before the boxes that will have it start:
    /// whoever asks for it hears that there's no room. Control's, as the next one.
    MakeDisk(Disk),
    /// Remove a disk with its files. A box that still has it keeps them until it ends.
    RemoveDisk { name: String },
    /// Remove a pack's folder in `TOOLS` that no link leads to: Postgres's box has one as its `/`,
    /// where systemd made folders of root's, which control can't remove. Control's.
    RemoveTool { folder: String },
    /// All that's on a disk, for a backup: a tar in frames (`MAX_FRAME`), then the answer.
    ReadDisk { name: String },
    /// The other way: frames of such a tar follow the job, and fill a new disk that waits beside the
    /// ones in use until all that a restore needs is there.
    FillDisk(Disk),
    /// Have the server's own Postgres run, made if there's none, once its pack is there. Control's,
    /// as the next two, which are what `ReadDisk` and `FillDisk` are to a disk.
    Postgres {},
    ReadPostgres {},
    FillPostgres {},
    /// The disks and the Postgres that were filled take the place of all there are, which are kept in
    /// folders that say `stamp`. Nothing runs that uses them.
    UseFilled { stamp: u64 },
    /// Those that wait aren't needed.
    DropFilled {},
}

impl Job {
    /// The box it's about, when it's about one.
    pub fn slot(&self) -> Option<u16> {
        match self {
            Self::Start(start) => Some(start.slot),
            Self::Freeze { slot } | Self::Thaw { slot } | Self::PageOut { slot } | Self::Stop { slot } => Some(*slot),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Running {
    pub slot: u16,
    pub frozen: bool,
    pub memory_kb: u64,
    pub swap_kb: u64,
    /// A build's: what it holds that isn't a file on the disk too, wherever it is.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub own_kb: u64,
    /// A build's: something in it was ended because there was no more memory for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ran_out: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boxes: Vec<Running>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<DiskUse>,
    /// `Job::Disks`'s: how much larger all of them together may still be made, in GB.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub disk_room_gb: u64,
    /// `Job::Doctor`'s, as JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
}

/// The helper must answer within this: making a box is the longest.
#[cfg(feature = "boxes")]
const HELPER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// One job for the helper at `socket`, on a connection of its own.
#[cfg(feature = "boxes")]
pub async fn ask(socket: &std::path::Path, job: &Job) -> Result<Answer, String> {
    ask_within(socket, job, HELPER_TIMEOUT).await
}

/// The CLI for Windows has the commands a server runs too, and no helper to ask.
#[cfg(all(feature = "boxes", not(unix)))]
pub async fn ask_within(_: &std::path::Path, _: &Job, _: std::time::Duration) -> Result<Answer, String> {
    Err("this computer has no helper: it's for a server".to_owned())
}

/// `ask`, for a job that may take longer than a box does.
#[cfg(all(feature = "boxes", unix))]
pub async fn ask_within(socket: &std::path::Path, job: &Job, within: std::time::Duration) -> Result<Answer, String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let asked = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await?;
        let mut line = serde_json::to_vec(job).expect("a job serializes");
        line.push(b'\n');
        stream.write_all(&line).await?;
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer).await?;
        serde_json::from_str::<Answer>(&answer).map_err(std::io::Error::other)
    };
    let answer = tokio::time::timeout(within, asked).await.map_err(|_| "the helper didn't answer in time".to_owned())?.map_err(|e| format!("the helper: {e}"))?;
    if answer.ok { Ok(answer) } else { Err(answer.error) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_of_one_kind() {
        for slot in 0..=u16::MAX {
            let kinds = [APP_SLOTS, DAEMON_SLOTS, OWN_SLOTS, BUILD_SLOTS].iter().filter(|r| r.contains(&slot)).count();
            assert_eq!(kinds, usize::from(valid_slot(slot)), "{slot}");
            assert_eq!([Kind::App, Kind::Build].iter().filter(|k| k.may_have(slot)).count(), kinds, "{slot}");
        }
    }

    #[test]
    fn a_disk_says_when_it_fills_up() {
        let disk = |gb, used_mb, free_mb| DiskUse { name: "shop".into(), gb, used_mb, free_mb };
        assert_eq!(disk(10, 9_000, None).fills(), None);
        assert_eq!(disk(10, 9_300, None).fills(), Some(Fills::Nearly));
        // Its file system took the rest.
        assert_eq!(disk(10, 9_900, Some(20)).fills(), Some(Fills::Full));
        assert_eq!(disk(1, 940, Some(5)).fills(), Some(Fills::Full));
        assert_eq!((disk(10, 0, None).larger(100), disk(10, 0, None).larger(4), disk(10, 0, None).larger(0)), (Some(20), Some(14), None));
        assert_eq!(disk(MAX_DISK_GB, 0, None).larger(9_999), None);
        assert_eq!(disk(10, 0, None).project(), ("shop", true));
        assert_eq!(DiskUse { name: disk_name("shop", false), ..DiskUse::default() }.project(), ("shop", false));
    }

    #[test]
    fn every_box_has_an_address_of_its_own() {
        assert_eq!(address(1), Ipv4Addr::new(198, 18, 1, 1));
        assert_eq!(address(MAX_SLOT), Ipv4Addr::new(198, 18, 16, 160));
        for slot in 1..=MAX_SLOT {
            assert_eq!(slot_of(address(slot)), Some(slot));
        }
        for other in ["198.18.0.1", "198.18.1.0", "198.18.0.255", "198.19.1.1", "198.18.16.161", "10.0.0.1"] {
            assert_eq!(slot_of(other.parse().unwrap()), None, "{other}");
        }
    }

    #[test]
    fn ids_never_leave_their_folder() {
        for id in ["a", "dpl-5f0c", "my-app-2"] {
            assert!(valid_id(id), "{id}");
        }
        for id in ["", ".", "..", "a/b", "../x", "-x", "A", "a b", "a%b", "a\nb", "a:b", &"a".repeat(65)] {
            assert!(!valid_id(id), "{id:?}");
        }
    }

    #[test]
    fn a_disk_is_a_projects() {
        assert_eq!((disk_name("shop", true).as_str(), disk_name("shop", false).as_str()), ("shop", "shop.previews"));
        for name in ["shop", "shop.previews", "a-1"] {
            assert!(valid_disk(name), "{name}");
        }
        for name in ["", ".previews", ".new", "..", "a/b", "../a.previews", "a.b", "a.previews.previews", "A"] {
            assert!(!valid_disk(name), "{name:?}");
        }
    }

    #[test]
    fn only_known_jobs_with_known_fields_are_read() {
        let start = r#"{"do":"start","slot":3,"kind":"app","id":"d1","language":"node24","memory_mb":512,"env":{"A":"1"}}"#;
        assert!(matches!(serde_json::from_str::<Job>(start).unwrap(), Job::Start(s) if s.slot == 3));
        assert_eq!(serde_json::from_str::<Job>(r#"{"do":"list"}"#).unwrap(), Job::List {});
        for bad in [
            r#"{"do":"run","slot":3}"#,
            r#"{"do":"freeze","slot":3,"unit":"ssh.service"}"#,
            r#"{"do":"freeze","slot":-1}"#,
            r#"{"do":"freeze","slot":70000}"#,
            r#"{"do":"start","slot":3,"kind":"app","id":"d1","language":"node24","memory_mb":512,"env":{},"exec":"/bin/sh"}"#,
            r#"{"do":"start","slot":3,"kind":"root","id":"d1","language":"node24","memory_mb":512,"env":{}}"#,
        ] {
            assert!(serde_json::from_str::<Job>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn variables_are_names_a_shell_would_take() {
        assert!(valid_var("DATABASE_URL", "postgres://x\n\"y\""));
        for (name, value) in [("", "x"), ("1A", "x"), ("A-B", "x"), ("A=B", "x"), ("A\nB", "x"), ("A", "x\0y")] {
            assert!(!valid_var(name, value), "{name:?}");
        }
    }
}
