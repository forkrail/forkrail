//! The server's own Postgres, there from its first database on: one service for all projects, locked
//! as the apps' boxes are. It runs from a pack of its own (`deploy/server/tools.py`), so the server
//! needs none installed and one that is there isn't touched; it can write to its data and to nothing
//! else, and speak with the boxes' network alone.
//!
//! Who may do what in it, control says over its Unix socket, where a name is the kernel's word and no
//! password exists. An app comes over the boxes' network with the password control gave its project.

use std::os::unix::fs::DirBuilderExt;
use std::process::Command;
use std::sync::Mutex;

use forkrail_common::boxes::{DISK_FOR_BACKUPS, HOST_ADDRESS, POSTGRES_DATA, POSTGRES_PACK, POSTGRES_PORT, POSTGRES_SOCKETS, TOOLS};

use crate::disk::PROGRAM;
use crate::run::run;
use crate::unit::write;
use crate::{CONTROL_USER, account, network, own, pipe, scratch};

const USER: &str = "forkrail-postgres";
const UNIT: &str = "forkrail-postgres.service";
/// Its settings, written anew at each start.
const SETTINGS: &str = "/run/forkrail/postgres.d";
/// The server's owner's own, which come after ours.
const MORE: &str = "/etc/forkrail/postgres-more.conf";
/// Where its box has its data, as the program that fills a restore's has.
const DATA: &str = DISK_FOR_BACKUPS;

static ALONE: Mutex<()> = Mutex::new(());

pub fn there() -> bool {
    std::path::Path::new(POSTGRES_DATA).is_dir()
}

/// Start it with the server, in its own time: nothing else waits for it.
pub fn prepare() -> Result<(), String> {
    // Of a restore, or of a first start, that was cut short.
    drop_filled()?;
    remove(&beside("new"))?;
    if there() {
        std::thread::spawn(|| {
            if let Err(e) = start() {
                eprintln!("forkrail-helper: Postgres: {e}");
            }
        });
    }
    Ok(())
}

/// Have it run, made if it's new, from the pack that's there now.
pub fn start() -> Result<(), String> {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    if run("id", &["-u", USER], "").is_err() {
        run("useradd", &["--system", "--no-create-home", "--home-dir", "/", "--shell", "/usr/sbin/nologin", "--user-group", USER], "")?;
    }
    let (user, group) = account(USER)?;
    // In its folder everyone may look for the socket, and the folder above lets in forkrail's own.
    folder(POSTGRES_SOCKETS, user, group, 0o755)?;
    folder(SETTINGS, 0, group, 0o750)?;
    if !there() {
        make(user, group)?;
    }
    let version = std::fs::read_to_string(format!("{POSTGRES_DATA}/PG_VERSION")).map_err(|e| format!("{POSTGRES_DATA}: {e}"))?;
    let version = version.trim();
    let pack = pack(&format!("postgres{version}"))?;
    network::open_postgres()?;
    let runs = run("systemctl", &["show", "--property=ActiveState,RootDirectory", UNIT], "")?;
    if runs.contains("ActiveState=active\n") && runs.contains(&format!("RootDirectory={pack}\n")) {
        return Ok(());
    }
    let more = std::fs::read_to_string(MORE).unwrap_or_default();
    for (name, content) in [("postgresql.conf", settings(memory_mb()?) + &more), ("pg_hba.conf", WHO.to_owned()), ("pg_ident.conf", names())] {
        let path = format!("{SETTINGS}/{name}");
        write(&path, &content, 0o440)?;
        own(path.as_ref(), 0, group, 0o440)?;
    }
    stop();
    let program = format!("/usr/lib/postgresql/{version}/bin/postgres");
    let args = ["--quiet".to_owned(), "--collect".to_owned(), "--service-type=notify".to_owned(), "--slice=forkrail-data.slice".to_owned(), format!("--unit={UNIT}")];
    let properties = properties(&pack).into_iter().map(|p| format!("--property={p}"));
    let args: Vec<String> = args.into_iter().chain(properties).chain(["--".to_owned(), program, format!("--config-file={IN_BOX}/postgresql.conf")]).collect();
    run("systemd-run", &args.iter().map(String::as_str).collect::<Vec<_>>(), "").map(drop)
}

/// Its settings' folder in its box.
const IN_BOX: &str = "/etc/postgresql";

fn stop() {
    // One that isn't there has stopped.
    let _ = run("systemctl", &["stop", UNIT], "");
}

/// The folder a pack's link leads to: what runs keeps its files when a newer pack takes the link.
fn pack(name: &str) -> Result<String, String> {
    let folder = std::fs::canonicalize(format!("{TOOLS}/{name}")).map_err(|e| format!("this server has no {name}: {e}"))?;
    match folder.to_str().filter(|f| f.strip_prefix(TOOLS).is_some_and(|f| f.starts_with('/'))) {
        Some(folder) => Ok(folder.to_owned()),
        None => Err(format!("{TOOLS}/{name} leads out of its folder")),
    }
}

/// Its first data: under its name only once it's whole.
fn make(user: u32, group: u32) -> Result<(), String> {
    if scratch::free_mb()? < scratch::KEPT_MB {
        return Err("the server's disk has no room for a database".to_owned());
    }
    let pack = pack(POSTGRES_PACK)?;
    let new = beside("new");
    remove(&new)?;
    folder(&new, user, group, 0o700)?;
    let version = POSTGRES_PACK.trim_start_matches("postgres");
    let mut initdb = inside(&pack, "forkrail-postgres-new", &[format!("BindPaths={new}:{DATA}")]);
    initdb.arg(format!("/usr/lib/postgresql/{version}/bin/initdb"));
    initdb.args(["--username=postgres", "--auth-local=peer", "--auth-host=scram-sha-256", "--encoding=UTF8", "--locale-provider=builtin", "--builtin-locale=C.UTF-8", "--locale=C.UTF-8", DATA]);
    let out = initdb.output().map_err(|e| format!("systemd-run: {e}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(format!("making Postgres's data: {}", said.trim().chars().take(500).collect::<String>()));
    }
    let mut certificate = pipe::locked("forkrail-postgres-new", USER, &[format!("BindPaths={new}:{DATA}")]);
    let made = certificate.args([PROGRAM, "postgres-certificate"]).output().map_err(|e| format!("systemd-run: {e}"))?;
    if !made.status.success() {
        return Err(format!("making Postgres's certificate: {}", String::from_utf8_lossy(&made.stderr).trim()));
    }
    std::fs::rename(&new, POSTGRES_DATA).map_err(|e| format!("{POSTGRES_DATA}: {e}"))
}

/// One of its tools, run as it is but without a network.
fn inside(pack: &str, unit: &str, more: &[String]) -> Command {
    let mut properties = vec![format!("RootDirectory={pack}"), "BindReadOnlyPaths=/etc/passwd /etc/group".to_owned(), "MountAPIVFS=yes".to_owned()];
    properties.extend_from_slice(more);
    pipe::locked(unit, USER, &properties)
}

/// Everything in it to `out`, in frames, as it was at one moment, while its apps go on.
pub fn send(out: &mut impl std::io::Write) -> Result<(), String> {
    let program = std::fs::read_to_string(format!("{POSTGRES_DATA}/PG_VERSION")).map_err(|e| format!("{POSTGRES_DATA}: {e}")).and_then(|version| {
        let version = version.trim();
        let mut copy = inside(&pack(&format!("postgres{version}"))?, "forkrail-postgres-out", &[format!("BindReadOnlyPaths={POSTGRES_SOCKETS}:/run/postgresql")]);
        copy.arg(format!("/usr/lib/postgresql/{version}/bin/pg_basebackup"));
        copy.args(["--host=/run/postgresql", &format!("--port={POSTGRES_PORT}"), "--username=postgres", "--no-password", "--pgdata=-", "--format=tar", "--wal-method=fetch", "--checkpoint=fast"]);
        Ok(copy)
    });
    pipe::send(program, out)
}

/// New data with what comes in frames `from` whoever restores it, which waits for `use_filled`.
pub fn fill(from: &mut impl std::io::Read) -> Result<(), String> {
    let filled = beside("filled");
    let new = (|| {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        if run("id", &["-u", USER], "").is_err() {
            run("useradd", &["--system", "--no-create-home", "--home-dir", "/", "--shell", "/usr/sbin/nologin", "--user-group", USER], "")?;
        }
        let (user, group) = account(USER)?;
        remove(&filled)?;
        folder(&filled, user, group, 0o700)?;
        let mut program = pipe::locked("forkrail-postgres-in", USER, &[format!("BindPaths={filled}:{DATA}")]);
        program.args([PROGRAM, "disk-in"]);
        Ok(program)
    })();
    let done = pipe::fill(new, from).and_then(|()| match std::fs::metadata(format!("{filled}/PG_VERSION")) {
        Ok(_) => Ok(()),
        Err(_) => Err("what came isn't a Postgres's data".to_owned()),
    });
    done.inspect_err(|_| drop(remove(&filled)))
}

/// Put what a restore filled in the place of what's there, which stays in a folder of its own. It
/// starts when control next asks for it, or the server does.
pub fn use_filled(stamp: u64) -> Result<(), String> {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let moved = |from: &str, to: &str| std::fs::rename(from, to).map_err(|e| format!("{from}: {e}"));
    if there() {
        stop();
        moved(POSTGRES_DATA, &beside(&format!("before-restore-{stamp}")))?;
    }
    let filled = beside("filled");
    if std::path::Path::new(&filled).is_dir() { moved(&filled, POSTGRES_DATA) } else { Ok(()) }
}

pub fn drop_filled() -> Result<(), String> {
    remove(&beside("filled"))
}

fn beside(what: &str) -> String {
    format!("{POSTGRES_DATA}.{what}")
}

fn remove(folder: &str) -> Result<(), String> {
    match std::fs::remove_dir_all(folder) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{folder}: {e}")),
        _ => Ok(()),
    }
}

fn folder(path: &str, user: u32, group: u32, mode: u32) -> Result<(), String> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(|e| format!("{path}: {e}"))?;
    own(path.as_ref(), user, group, mode)
}

/// The server's.
pub fn memory_mb() -> Result<u64, String> {
    let info = std::fs::read_to_string("/proc/meminfo").map_err(|e| format!("/proc/meminfo: {e}"))?;
    let kb = info.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok());
    kb.map(|kb| kb / 1024).ok_or_else(|| "/proc/meminfo has no MemTotal".to_owned())
}

/// Who may come in and how: control as the owner of all, by the kernel's word for who it is, and an
/// app with its own database's name and password.
const WHO: &str = "local all postgres peer map=forkrail
local replication postgres peer map=forkrail
host all postgres all reject
host all all 198.18.0.0/16 scram-sha-256
";

fn names() -> String {
    [CONTROL_USER, USER, "root"].map(|user| format!("forkrail {user} postgres\n")).concat()
}

/// For a server with `mb` of memory, most of it the apps'.
fn settings(mb: u64) -> String {
    format!(
        "# Written anew at each start. Settings of your own go in {MORE}.
data_directory = '{DATA}'
hba_file = '{IN_BOX}/pg_hba.conf'
ident_file = '{IN_BOX}/pg_ident.conf'
listen_addresses = '{HOST_ADDRESS}'
port = {POSTGRES_PORT}
unix_socket_directories = '/run/postgresql'
max_connections = {connections}
# Its certificate is in its data. Most of what connects doesn't ask for it.
ssl = on
# A box that's gone without a word, or asleep in the middle of a change, doesn't hold others up.
tcp_keepalives_idle = 60
tcp_keepalives_interval = 10
tcp_keepalives_count = 3
client_connection_check_interval = 10s
idle_in_transaction_session_timeout = 5min
shared_buffers = {buffers}MB
effective_cache_size = {cache}MB
maintenance_work_mem = {buffers}MB
random_page_cost = 1.1
io_method = sync
jit = off
min_wal_size = 32MB
max_wal_size = 512MB
# For the nightly backup, which reads what was written since it began.
wal_keep_size = 256MB
max_wal_senders = 4
max_replication_slots = 0
autovacuum_worker_slots = 3
timezone = 'UTC'
log_timezone = 'UTC'
# An app's own words aren't for the server's journal.
log_min_error_statement = panic
",
        connections = (mb / 20).clamp(100, 500),
        buffers = (mb / 32).clamp(32, 1024),
        cache = mb / 2,
    )
}

fn properties(pack: &str) -> Vec<String> {
    let mut p: Vec<String> = [
        "NoNewPrivileges=yes",
        "CapabilityBoundingSet=",
        "AmbientCapabilities=",
        "UMask=0077",
        "MountAPIVFS=yes",
        "BindReadOnlyPaths=/etc/passwd /etc/group",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "PrivateIPC=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "ProtectProc=invisible",
        "ProtectClock=yes",
        "ProtectHostname=yes",
        "ProtectControlGroups=yes",
        "ProtectKernelLogs=yes",
        "ProtectKernelModules=yes",
        "ProtectKernelTunables=yes",
        "InaccessiblePaths=-+/sys",
        "TemporaryFileSystem=/run:ro,mode=755",
        // What several of its processes work on together, and its own.
        "TemporaryFileSystem=/dev/shm:rw,nosuid,nodev,noexec,mode=1777,size=256M",
        "RestrictNamespaces=yes",
        "RestrictRealtime=yes",
        "RestrictSUIDSGID=yes",
        "RestrictAddressFamilies=AF_UNIX AF_INET",
        "IPAddressDeny=any",
        "IPAddressAllow=198.18.0.0/16",
        "LockPersonality=yes",
        "MemoryDenyWriteExecute=yes",
        "KeyringMode=private",
        "SystemCallArchitectures=native",
        "SystemCallFilter=@system-service",
        "SystemCallFilter=~@privileged @resources",
        "SystemCallFilter=prlimit64",
        "SystemCallErrorNumber=EPERM",
        "LimitCORE=0",
        "LimitNOFILE=65536",
        "TasksMax=1024",
        // More than its share of the memory is its own to give back, as the apps' is theirs.
        "MemoryMax=50%",
        "OOMScoreAdjust=-500",
        // One of its processes that's ended for memory takes no other with it: Postgres starts anew.
        "OOMPolicy=continue",
        // Reads its log again after a crash, however long that takes.
        "TimeoutStartSec=infinity",
        // Ends what apps have open, and writes everything down.
        "KillSignal=SIGINT",
        "KillMode=mixed",
        "TimeoutStopSec=120",
        "Restart=always",
        "RestartSec=1",
        "StartLimitIntervalSec=0",
    ]
    .map(str::to_owned)
    .to_vec();
    p.extend([
        format!("User={USER}"),
        format!("RootDirectory={pack}"),
        format!("BindReadOnlyPaths={SETTINGS}:{IN_BOX}"),
        format!("BindPaths={POSTGRES_DATA}:{DATA} {POSTGRES_SOCKETS}:/run/postgresql"),
    ]);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_share_grows_with_the_server() {
        let of = |mb| settings(mb).lines().filter(|l| l.starts_with("max_connections") || l.starts_with("shared_buffers")).map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(of(1900), ["max_connections = 100", "shared_buffers = 59MB"]);
        assert_eq!(of(7900), ["max_connections = 395", "shared_buffers = 246MB"]);
        assert_eq!(of(128_000), ["max_connections = 500", "shared_buffers = 1024MB"]);
    }

    #[test]
    fn nobody_is_its_owner_over_the_network() {
        let lines: Vec<&str> = WHO.lines().collect();
        let first = |start: &str| lines.iter().position(|l| l.starts_with(start)).unwrap();
        assert!(first("host all postgres all reject") < first("host all all"));
        assert!(!WHO.contains("trust") && lines.iter().filter(|l| l.starts_with("local")).all(|l| l.ends_with("peer map=forkrail")));
        assert!(!names().contains("forkrail forkrail postgres"), "the router faces the internet");
    }

    #[test]
    fn it_writes_to_its_data_and_socket_alone() {
        let p = properties("/packs/1");
        let writes: Vec<&String> = p.iter().filter(|p| p.starts_with("BindPaths=") || p.starts_with("ReadWritePaths=")).collect();
        assert_eq!(writes, ["BindPaths=/var/lib/forkrail/postgres:/mnt /run/forkrail/postgres:/run/postgresql"]);
        for needed in ["RootDirectory=/packs/1", "ProtectSystem=strict", "IPAddressDeny=any", "CapabilityBoundingSet=", "User=forkrail-postgres"] {
            assert!(p.iter().any(|p| p == needed), "{needed}");
        }
    }
}
