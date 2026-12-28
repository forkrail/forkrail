//! A box as a systemd service. What an app or a build can do is what this file leaves it.
//!
//! - User: one of systemd's dynamic users, which exists while the box does and owns nothing else.
//!   No capabilities, no setuid, no new namespaces.
//! - Files: the shared base (Amazon Linux, as on Lambda), its language and its own package, all
//!   read-only; `/tmp` is its own, in memory and counted as its memory. An app whose project has a disk
//!   (`disk.rs`) has it at `/data`, and runs as that disk's user. A build has every tool, and
//!   a disk of its own to write to (`scratch.rs`). The server's files aren't there to be protected:
//!   the box has another root.
//! - Network: `network.rs`.
//! - Kernel: the calls a service needs and no others, no devices, nothing of the kernel's to set.
//! - Limits: memory, processes, open files, and a share of the processor that only matters when
//!   it's busy (the slices below).

use std::ffi::CString;
use std::time::{Duration, Instant};

use forkrail_common::boxes::{BUILD_FOLDER, DISK_FOLDER, Kind, RUNTIME_FOR_PACKAGES, Start, TOOLS, TOOLS_IN_BUILD, WEIGHTS};

use crate::cgroup;
use crate::disk;
use crate::network::{RESOLV_CONF, interface, namespace_path};
use crate::postgres;
use crate::run::run;
use crate::scratch;

/// What setup unpacked: `os`, a folder per language, and `build` with the builds' tools. A link to
/// the newest one's folder.
const BASE: &str = "/var/lib/forkrail/base";
/// A folder per package, unpacked, and per set of layers. Control writes them; no box may.
const DEPLOYMENTS: &str = "/var/lib/forkrail/deployments";
const RUNTIME: &str = "/usr/local/lib/forkrail/forkrail-runtime";
/// What runs in a build's box (`crates/builder`), as on Lambda.
const BUILDER: &str = "/usr/local/lib/forkrail/forkrail-builder";
/// Where a box has it: Lambda's place for what a function starts with.
const IN_BOX: &str = "/var/runtime/bootstrap";
/// Each box's variables until it has started, for root's eyes: a unit's own settings can be read
/// by any user of the server (`systemctl show`), and those are secrets.
const ENV_DIR: &str = "/run/forkrail/env";
const HOSTS: &str = "/run/forkrail/hosts";
/// The base's accounts and one for whoever a box runs as, whose number is known only once it does:
/// what asks for its own user (`os.userInfo()`, git, ssh) finds one, as on Lambda.
const ACCOUNTS: &str = "/run/forkrail/passwd";
/// systemd's dynamic users.
const DYNAMIC: std::ops::RangeInclusive<u32> = 61_184..=65_519;
/// Processes and threads: Node has about 11, a Next.js build a few hundred.
const APP_TASKS: u32 = 1024;
const BUILD_TASKS: u32 = 4096;
/// What an app may keep in `/tmp`, as on Lambda, though it's memory here: at most half of the
/// box's, or a full `/tmp` would leave the app none.
const TMP_MB: u32 = 512;
/// Each box's `/tmp`, as this helper mounts it, where only root can go. A dynamic user always gets
/// a private `/tmp` from systemd, and that one is on the server's disk, which an app could fill:
/// of what may take its place in the box, a folder bound there goes first.
const TMP_DIR: &str = "/run/forkrail/tmp";

/// System calls beyond systemd's `@system-service` list that are refused, and those in it that no
/// app needs and holes in the kernel have often been in.
const REFUSED_CALLS: &str = "~@privileged @resources @keyring @mount @debug @cpu-emulation @obsolete @swap @reboot @module @raw-io @clock bpf userfaultfd perf_event_open io_uring_setup io_uring_enter io_uring_register process_vm_readv process_vm_writev pidfd_getfd";
/// Of `@resources`, what runtimes do ask for: threads' priorities and processors, and limits.
const ALLOWED_AGAIN: &str = "sched_setaffinity sched_setscheduler sched_setattr setpriority setrlimit prlimit64 ioprio_set mbind set_mempolicy";

pub fn name(slot: u16) -> String {
    format!("forkrail-box-{slot}.service")
}

/// Folders and files every box uses.
pub fn prepare() -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    for dir in [ENV_DIR, TMP_DIR, scratch::IMAGES, scratch::MOUNTS] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{dir}: {e}"))?;
    }
    scratch::prepare();
    let base = std::fs::read_to_string(format!("{BASE}/os/etc/passwd")).unwrap_or_else(|_| "root:x:0:0:root:/root:/sbin/nologin\n".to_owned());
    write(ACCOUNTS, &accounts(&base), 0o444)?;
    write(HOSTS, "127.0.0.1 localhost\n::1 localhost\n", 0o444)
}

fn accounts(base: &str) -> String {
    DYNAMIC.chain(disk::USERS).fold(base.to_owned(), |all, user| all + &format!("app:x:{user}:{user}::/tmp:/sbin/nologin\n"))
}

/// Write a file whole, with its mode from the start.
pub fn write(path: &str, content: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let new = format!("{path}.new");
    let _ = std::fs::remove_file(&new);
    let put = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&new)?;
        file.write_all(content.as_bytes())?;
        // Whatever the umask took off.
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&new, path)
    };
    put().map_err(|e| format!("{path}: {e}"))
}

/// Start a box, its network made. Returns once its program runs, or with why it doesn't.
pub fn start(start: &Start) -> Result<(), String> {
    // The folder itself: the box keeps this base while an upgrade puts another in its place, and
    // systemd makes no root of a path with a link in it.
    let base = std::fs::canonicalize(BASE).map_err(|e| format!("{BASE}: {e}"))?;
    let base = base.to_str().ok_or("the base's path isn't text")?;
    let language = language(start, base)?;
    let folders: Vec<String> = match start.kind {
        Kind::App => start.layers.iter().chain([&start.id]).map(|id| format!("{DEPLOYMENTS}/{id}")).collect(),
        Kind::Build => vec![format!("{base}/build")],
    };
    // The folder itself, not a link that control put there to another.
    if let Some(gone) = folders.iter().find(|f| !std::fs::symlink_metadata(f).is_ok_and(|m| m.is_dir())) {
        return Err(format!("there is no {gone}"));
    }
    let user = start.disk.as_ref().map(disk::ready).transpose()?;
    let env_file = format!("{ENV_DIR}/{}", start.slot);
    let vars: String = start.env.iter().map(|(name, value)| format!("{name}={}\n", quoted(value))).collect();
    write(&env_file, &vars, 0o600)?;
    make_tmp(start.slot, TMP_MB.min(start.memory_mb / 2))?;
    if start.kind == Kind::Build {
        scratch::make(start.slot)?;
        share_with_apps(start.memory_mb)?;
    }
    let mut args = vec![
        "--quiet".to_owned(),
        // Gone from systemd's list once it ends, however it ends.
        "--collect".to_owned(),
        // Returns once the program itself has started, so a box that can't be made says so here.
        "--service-type=exec".to_owned(),
        format!("--unit={}", name(start.slot)),
        format!("--slice={}", slice(start.kind)),
    ];
    args.extend(properties(start, base, language.as_deref(), user.as_deref(), &env_file).into_iter().map(|p| format!("--property={p}")));
    args.extend(["--".to_owned(), IN_BOX.to_owned()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let started = run("systemd-run", &args, "");
    let _ = std::fs::remove_file(&env_file);
    started.map(drop)
}

pub fn slice(kind: Kind) -> &'static str {
    match kind {
        Kind::App => "forkrail-apps.slice",
        Kind::Build => "forkrail-builds.slice",
    }
}

/// Hold all builds together to half of the server's memory, or to what one build may have when that's
/// more (a small server makes one at a time): control starts no more than fit, by what each held the
/// last time (`crates/server/src/turns.rs`), and one that takes more ends rather than an app.
fn share_with_apps(build_mb: u32) -> Result<(), String> {
    let half = postgres::memory_mb()?.div_ceil(1024) * 1024 / 2;
    run("systemctl", &["set-property", "--runtime", slice(Kind::Build), &format!("MemoryMax={}M", half.max(build_mb.into()))], "").map(drop)
}

/// The folder of an app's language: the base's, or the newest one that control fetched, which is a
/// link to a folder beside it. The box keeps that one while a newer takes its place.
fn language(start: &Start, base: &str) -> Result<Option<String>, String> {
    let Some(name) = start.language.folder().filter(|_| start.kind == Kind::App) else { return Ok(None) };
    if start.language.in_base() {
        return Ok(Some(format!("{base}/{name}")));
    }
    let folder = std::fs::canonicalize(format!("{TOOLS}/{name}")).map_err(|e| format!("this server has no {name}: {e}"))?;
    match folder.to_str().filter(|f| f.strip_prefix(TOOLS).is_some_and(|f| f.starts_with('/'))) {
        Some(folder) => Ok(Some(folder.to_owned())),
        None => Err(format!("{TOOLS}/{name} leads out of its folder")),
    }
}

/// `disk_user` is who the box runs as when it has its project's disk.
fn properties(start: &Start, base: &str, language: Option<&str>, disk_user: Option<&str>, env_file: &str) -> Vec<String> {
    let slot = start.slot;
    let mut p: Vec<String> = [
        "NoNewPrivileges=yes",
        "CapabilityBoundingSet=",
        "AmbientCapabilities=",
        "SupplementaryGroups=",
        "UMask=0022",
        "MountAPIVFS=yes",
        // Said, though a dynamic user has it anyway: from version 257 systemd else gives another
        // kind, mounted over the one below (`TMP_DIR`).
        "PrivateTmp=yes",
        "ProtectSystem=strict",
        "ProtectHome=read-only",
        "RemoveIPC=yes",
        "PrivateDevices=yes",
        "PrivateIPC=yes",
        "PrivateUsers=yes",
        "ProtectProc=invisible",
        "ProtectClock=yes",
        "ProtectHostname=yes",
        "ProtectControlGroups=yes",
        "ProtectKernelLogs=yes",
        "ProtectKernelModules=yes",
        "ProtectKernelTunables=yes",
        // `+`: in the box's root, not the server's. Nothing an app needs is in `/sys`; what the
        // server is and runs is.
        "InaccessiblePaths=-+/sys",
        // systemd makes places of its own there, which would else stay in the shared base.
        "TemporaryFileSystem=/run:ro,mode=755",
        "InaccessiblePaths=-+/run/host",
        "InaccessiblePaths=-+/dev/mqueue",
        // systemd's private `/dev` still has the server's own `/dev/shm`, which every user can
        // write: a way from box to box.
        "TemporaryFileSystem=/dev/shm:rw,nosuid,nodev,noexec,mode=1777,size=64M",
        "RestrictNamespaces=yes",
        "RestrictRealtime=yes",
        "RestrictSUIDSGID=yes",
        "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
        "LockPersonality=yes",
        "KeyringMode=private",
        "SystemCallArchitectures=native",
        "SystemCallFilter=@system-service",
        "SystemCallErrorNumber=EPERM",
        "LimitCORE=0",
        "LimitNOFILE=65536",
        "MemoryAccounting=yes",
        "IOAccounting=yes",
        // What systemd tells a service about itself: nothing of an app's.
        "UnsetEnvironment=MEMORY_PRESSURE_WATCH MEMORY_PRESSURE_WRITE INVOCATION_ID JOURNAL_STREAM SYSTEMD_EXEC_PID",
        "TimeoutStopSec=5",
    ]
    .map(str::to_owned)
    .to_vec();
    match (disk_user, &start.disk) {
        (Some(user), Some(d)) => p.extend([format!("User={user}"), format!("BindPaths={}:{DISK_FOLDER}", disk::folder(&d.name))]),
        _ => p.extend(["DynamicUser=yes".to_owned(), format!("User={}", interface(slot))]),
    }
    p.extend([
        format!("RootDirectory={base}/os"),
        format!("NetworkNamespacePath={}", namespace_path(slot)),
        format!("BindReadOnlyPaths={RESOLV_CONF}:/etc/resolv.conf"),
        format!("BindReadOnlyPaths={HOSTS}:/etc/hosts"),
        format!("BindReadOnlyPaths={ACCOUNTS}:/etc/passwd"),
        format!("SystemCallFilter={REFUSED_CALLS}"),
        format!("SystemCallFilter={ALLOWED_AGAIN}"),
        format!("EnvironmentFile={env_file}"),
        format!("BindPaths={TMP_DIR}/{slot}:/tmp"),
        // The private one systemd gives is on the server's disk, which an app could fill.
        "ReadOnlyPaths=-+/var/tmp".to_owned(),
        format!("MemoryMax={}M", start.memory_mb),
    ]);
    p.extend(start.weight.filter(|w| WEIGHTS.contains(w)).map(|w| format!("CPUWeight={w}")));
    match start.kind {
        Kind::App => {
            p.extend([
                format!("BindReadOnlyPaths={RUNTIME}:{IN_BOX}"),
                format!("BindReadOnlyPaths={DEPLOYMENTS}/{}:/var/task", start.id),
                "WorkingDirectory=/var/task".to_owned(),
                format!("TasksMax={APP_TASKS}"),
                // Swap is for its sleep, when the helper allows it (`cgroup.rs`): an app that needs
                // more memory than it may have ends, rather than crawl.
                "MemorySwapMax=0".to_owned(),
                "OOMScoreAdjust=300".to_owned(),
                "OOMPolicy=kill".to_owned(),
            ]);
            p.extend(language.map(|language| format!("BindReadOnlyPaths={language}:/var/lang")));
            p.extend(start.layers.iter().map(|layers| format!("BindReadOnlyPaths={DEPLOYMENTS}/{layers}:/opt")));
        }
        Kind::Build => p.extend([
            format!("BindReadOnlyPaths={BUILDER}:{IN_BOX}"),
            format!("BindReadOnlyPaths={RUNTIME}:{RUNTIME_FOR_PACKAGES}"),
            format!("BindReadOnlyPaths={base}/build/lang:/var/lang"),
            format!("BindReadOnlyPaths={base}/build/opt:/opt"),
            format!("BindReadOnlyPaths={TOOLS}:{TOOLS_IN_BUILD}"),
            format!("BindPaths={}:{BUILD_FOLDER}", scratch::folder(slot)),
            format!("WorkingDirectory={BUILD_FOLDER}"),
            format!("TasksMax={BUILD_TASKS}"),
            // Of a build out of memory the step that took it ends, and the builder says so.
            "OOMPolicy=continue".to_owned(),
            // First to go when the whole server runs out.
            "OOMScoreAdjust=900".to_owned(),
            "Nice=10".to_owned(),
            "IOSchedulingClass=idle".to_owned(),
        ]),
    }
    p
}

/// A value as systemd's environment files take it: between double quotes, with a backslash before
/// the four characters that mean something there. A line end stays one.
fn quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\' | '`' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Give a running box another share of the processors.
pub fn weigh(slot: u16, weight: u32) -> Result<(), String> {
    if !WEIGHTS.contains(&weight) {
        return Err("not a box's share".to_owned());
    }
    // Through systemd, which else puts back what it knows.
    run("systemctl", &["set-property", "--runtime", &name(slot), &format!("CPUWeight={weight}")], "").map(drop)
}

/// End a box and everything in it, frozen or not.
pub fn stop(slot: u16) -> Result<(), String> {
    cgroup::kill(slot);
    // Waits until the service has ended, and is how systemd learns that it was meant to.
    let stopped = run("systemctl", &["stop", &name(slot)], "");
    // systemd can be done with it a moment before the kernel is.
    let until = Instant::now() + Duration::from_secs(5);
    while cgroup::exists(slot) {
        if Instant::now() > until {
            return Err(format!("the box is still there: {}", stopped.err().unwrap_or_default()));
        }
        cgroup::kill(slot);
        std::thread::sleep(Duration::from_millis(20));
        cgroup::remove(slot);
    }
    remove_tmp(slot);
    scratch::remove(slot);
    Ok(())
}

/// A `/tmp` for box `slot`, in memory: its pages are counted as the box's, which writes them.
fn make_tmp(slot: u16, mb: u32) -> Result<(), String> {
    remove_tmp(slot);
    let dir = format!("{TMP_DIR}/{slot}");
    std::fs::create_dir(&dir).map_err(|e| format!("{dir}: {e}"))?;
    let (target, options) = (CString::new(dir.as_str()).expect("no zero byte"), CString::new(format!("size={mb}m,nr_inodes=100k,mode=1777")).expect("no zero byte"));
    // SAFETY: every pointer is to a string that ends in a zero byte and outlives the call.
    match unsafe { libc::mount(c"forkrail".as_ptr(), target.as_ptr(), c"tmpfs".as_ptr(), libc::MS_NOSUID | libc::MS_NODEV, options.as_ptr().cast()) } {
        0 => Ok(()),
        _ => Err(format!("{dir}: {}", std::io::Error::last_os_error())),
    }
}

fn remove_tmp(slot: u16) {
    let dir = format!("{TMP_DIR}/{slot}");
    let target = CString::new(dir.as_str()).expect("no zero byte");
    // SAFETY: as in `make_tmp`. Detached: it goes when the last file in it is closed.
    while unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) } == 0 {}
    // An empty folder, unless something is still mounted there: `create_dir` says so then.
    let _ = std::fs::remove_dir(&dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use forkrail_common::boxes::Language;

    fn a(kind: Kind) -> Start {
        Start { slot: 7, kind, id: "d1".into(), layers: Some("opt-1".into()), language: Language::Node24, memory_mb: 256, env: Default::default(), disk: None, weight: None }
    }

    #[test]
    fn a_value_cannot_leave_its_quotes() {
        assert_eq!(quoted("plain"), "\"plain\"");
        assert_eq!(quoted("a\"\nEVIL=1\n#"), "\"a\\\"\nEVIL=1\n#\"");
        assert_eq!(quoted(r"\"), r#""\\""#);
        assert_eq!(quoted("$HOME `id`"), r#""\$HOME \`id\`""#);
    }

    #[test]
    fn whoever_a_box_runs_as_has_an_account() {
        let all = accounts("root:x:0:0:root:/root:/bin/bash\n");
        assert!(all.starts_with("root:") && all.ends_with('\n') && all.len() < 400 << 10, "{}", all.len());
        for user in ["61184", "65519", "66001", "69999"] {
            assert!(all.contains(&format!("\napp:x:{user}:{user}::/tmp:")), "{user}");
        }
    }

    #[test]
    fn an_app_may_not_swap_and_a_build_may() {
        let weight = |weight| properties(&Start { weight, ..a(Kind::App) }, "/bases/1", None, None, "/run/e").into_iter().find(|p| p.starts_with("CPUWeight="));
        assert_eq!((weight(None), weight(Some(25)), weight(Some(20_000))), (None, Some("CPUWeight=25".to_owned()), None));
        let of = |kind| properties(&a(kind), "/bases/1", language(&a(kind), "/bases/1").unwrap().as_deref(), None, "/run/e");
        assert!(of(Kind::App).contains(&"MemorySwapMax=0".to_owned()));
        assert!(!of(Kind::Build).iter().any(|p| p.starts_with("MemorySwapMax")));
        for kind in [Kind::App, Kind::Build] {
            let p = of(kind);
            for needed in ["DynamicUser=yes", "NoNewPrivileges=yes", "CapabilityBoundingSet=", "PrivateUsers=yes", "PrivateTmp=yes", "RestrictNamespaces=yes", "NetworkNamespacePath=/run/netns/frb7", "RootDirectory=/bases/1/os", "MemoryMax=256M", "ReadOnlyPaths=-+/var/tmp"] {
                assert!(p.contains(&needed.to_owned()), "{needed}");
            }
            // The variables are never in the unit itself.
            assert!(!p.iter().any(|p| p.starts_with("Environment=")));
            // The only folders of the server's it can write are the ones mounted for it.
            let writes: Vec<&str> = p.iter().map(String::as_str).filter(|p| p.starts_with("BindPaths=") || p.starts_with("ReadWritePaths=") || p.contains("Directory=forkrail")).collect();
            assert_eq!(writes, &["BindPaths=/run/forkrail/tmp/7:/tmp", "BindPaths=/run/forkrail/scratch/7:/build"][..if kind == Kind::App { 1 } else { 2 }]);
        }
        assert!(of(Kind::App).contains(&"BindReadOnlyPaths=/var/lib/forkrail/deployments/opt-1:/opt".to_owned()));
        assert!(!of(Kind::Build).iter().any(|p| p.contains("/deployments/")));
        assert!(of(Kind::App).contains(&"BindReadOnlyPaths=/bases/1/node24:/var/lang".to_owned()));
        // The tools are for builds, to read; an app gets its own language alone.
        assert!(of(Kind::Build).contains(&"BindReadOnlyPaths=/var/lib/forkrail/tools:/opt/tools".to_owned()));
        assert!(!of(Kind::App).iter().any(|p| p.contains("/tools")));
        // A project's disk is the one more folder, and its user the one that isn't made for the box.
        let with = Start { disk: Some(forkrail_common::boxes::Disk { name: "shop".into(), gb: 5 }), ..a(Kind::App) };
        let p = properties(&with, "/bases/1", None, Some("forkrail-disk-3"), "/run/e");
        assert!(p.contains(&"BindPaths=/run/forkrail/disks/shop:/data".to_owned()) && p.contains(&"User=forkrail-disk-3".to_owned()));
        assert!(!p.iter().any(|p| p.starts_with("DynamicUser")));
        for same in of(Kind::App).iter().filter(|s| !s.starts_with("DynamicUser") && !s.starts_with("User=") && !s.starts_with("BindReadOnlyPaths=/bases/1/node24")) {
            assert!(p.contains(same), "{same}");
        }
        assert_eq!(language(&Start { language: Language::None, ..a(Kind::App) }, "/bases/1"), Ok(None));
    }
}
