//! `forkrail-helper`: the only part of a server install that runs as root. It makes the locked
//! box each app and each build runs in, freezes and thaws it, moves its memory to swap, and
//! removes it. The router, which faces the internet, and control each run as an ordinary user and
//! ask it over a Unix socket for one of the jobs in `forkrail_common::boxes`, and nothing else: no
//! job holds a path, a command or a Linux setting. The router's are about apps' boxes, control's
//! about builds', and going to another release (`upgrade.rs`), which the dashboard may ask for.
//!
//! The boxes are systemd services (`unit.rs`), so the locks are systemd's and the kernel's, not
//! ours. Each has a network of its own (`network.rs`) that reaches the internet and the router,
//! but not the server, other boxes, or any private network.
//!
//! It runs no shell. The programs it starts are `systemd-run`, `systemctl`, `ip`, `nft`, for a
//! build's disk and a project's (`disk.rs`) `mkfs.ext4`, `mount` and the few that make a user and grow
//! one, and `forkrail upgrade`, each with arguments made here from numbers and checked names. What a
//! backup keeps of a project's disk, or of the server's Postgres (`postgres.rs`), is read by another
//! program, as the user whose files they are (`pipe.rs`).

mod cgroup;
mod disk;
mod network;
mod pipe;
mod postgres;
mod run;
mod scratch;
mod tool;
mod unit;
mod upgrade;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

use forkrail_common::boxes::{Answer, Job, Kind, MAX_LINE, MAX_SLOT, SOCKET, TOOLS, valid_id, valid_slot, valid_var};

/// The user the router runs as, whose group may reach the socket, and the one control does.
const ROUTER_USER: &str = "forkrail";
const CONTROL_USER: &str = "forkrail-control";
/// Connections at once: the router and control hold a few each.
const MAX_CONNECTIONS: usize = 64;
/// Less than this and Node doesn't start; more than any server has.
const MEMORY_MB: std::ops::RangeInclusive<u32> = 64..=1_048_576;

struct Helper {
    /// Who may ask, beside root, and for which kind of box.
    users: [(u32, Kind); 2],
    /// One lock per box, so its jobs run one after another and others' don't wait.
    boxes: Vec<Mutex<()>>,
}

fn main() {
    if let Err(e) = serve() {
        eprintln!("forkrail-helper: {e}");
        std::process::exit(1);
    }
}

fn serve() -> Result<(), String> {
    // SAFETY: a plain syscall.
    if unsafe { libc::geteuid() } != 0 {
        return Err("runs as root".to_owned());
    }
    // `setup.sh` asks a new release's helper before it stops anything.
    if std::env::args().nth(1).as_deref() == Some("check") {
        return network::check();
    }
    // What it makes is for root alone unless it says otherwise.
    // SAFETY: a plain syscall, before any thread.
    unsafe { libc::umask(0o077) };
    let (router, group) = account(ROUTER_USER)?;
    let (control, _) = account(CONTROL_USER)?;
    let dir = Path::new(SOCKET).parent().expect("the socket is in a folder");
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    own(dir, 0, group, 0o750)?;
    unit::prepare()?;
    disk::prepare()?;
    network::prepare()?;
    postgres::prepare()?;
    std::thread::Builder::new().stack_size(256 << 10).spawn(network::stay_let_through).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(|e| format!("{SOCKET}: {e}"))?;
    own(Path::new(SOCKET), 0, group, 0o660)?;
    let helper = Arc::new(Helper { users: [(router, Kind::App), (control, Kind::Build)], boxes: (0..=MAX_SLOT).map(|_| Mutex::new(())).collect() });
    eprintln!("forkrail-helper: ready");
    // The boxes' network and the socket are there: who needs them may start.
    forkrail_common::service::ready();
    let open = Arc::new(());
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                eprintln!("forkrail-helper: accept: {e}");
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        if Arc::strong_count(&open) > MAX_CONNECTIONS {
            continue;
        }
        let (helper, held) = (helper.clone(), open.clone());
        // Jobs are small: most of a thread's usual 2 MB stack would only be reserved, but say so.
        let _ = std::thread::Builder::new().stack_size(256 << 10).spawn(move || {
            let _held = held;
            if let Err(e) = helper.connection(stream) {
                eprintln!("forkrail-helper: {e}");
            }
        });
    }
    Ok(())
}

impl Helper {
    fn connection(&self, stream: UnixStream) -> Result<(), String> {
        let peer = peer_user(&stream)?;
        // Root may have both.
        let kind = self.users.iter().find(|(user, _)| *user == peer).map(|(_, kind)| *kind);
        if peer != 0 && kind.is_none() {
            return Err(format!("refused user {peer}"));
        }
        let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut stream = stream;
        loop {
            let mut line = Vec::new();
            let read = (&mut reader).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
            if read == 0 {
                return Ok(());
            }
            if line.len() > MAX_LINE {
                return Err("a job longer than a job can be".to_owned());
            }
            let answer = match serde_json::from_slice::<Job>(&line) {
                // Those with more on the connection than a line each way.
                Ok(Job::ReadDisk { name }) if kind != Some(Kind::App) => done(disk::send(&name, &mut stream)),
                Ok(Job::FillDisk(new)) if kind != Some(Kind::App) => done(disk::fill(&new, &mut reader)),
                Ok(Job::ReadPostgres {}) if kind != Some(Kind::App) => done(postgres::send(&mut stream)),
                Ok(Job::FillPostgres {}) if kind != Some(Kind::App) => done(postgres::fill(&mut reader)),
                Ok(job) => self.answer(kind, job),
                Err(e) => Answer { error: format!("not a job: {e}"), ..Answer::default() },
            };
            let mut out = serde_json::to_vec(&answer).expect("an answer serializes");
            out.push(b'\n');
            stream.write_all(&out).map_err(|e| e.to_string())?;
        }
    }

    /// Do `job` for one who may have boxes of `kind`.
    fn answer(&self, kind: Option<Kind>, job: Job) -> Answer {
        if let (Some(kind), Some(slot)) = (kind, job.slot())
            && !kind.may_have(slot)
        {
            return Answer { error: "not a box of yours".to_owned(), ..Answer::default() };
        }
        let done = match job {
            Job::Ports { .. } if kind == Some(Kind::Build) => Err("the router's to say".to_owned()),
            Job::Ports { ports, apart } => network::open(&ports, apart),
            Job::Upgrade { .. } if kind == Some(Kind::App) => Err("control's to say".to_owned()),
            Job::Upgrade { back, to, by } => upgrade::start(back, to.as_deref(), &by),
            Job::MakeDisk(_) | Job::RemoveDisk { .. } | Job::ReadDisk { .. } | Job::FillDisk(_) if kind == Some(Kind::App) => Err("control's to say".to_owned()),
            Job::Postgres {} | Job::ReadPostgres {} | Job::FillPostgres {} | Job::UseFilled { .. } | Job::DropFilled {} if kind == Some(Kind::App) => Err("control's to say".to_owned()),
            Job::MakeDisk(new) => disk::ready(&new).map(drop),
            Job::RemoveDisk { name } => disk::remove(&name),
            Job::RemoveTool { .. } if kind == Some(Kind::App) => Err("control's to say".to_owned()),
            Job::RemoveTool { folder } => tool::remove(TOOLS.as_ref(), &folder),
            Job::Postgres {} => postgres::start(),
            Job::UseFilled { stamp } => disk::use_filled(stamp).and_then(|()| postgres::use_filled(stamp)),
            Job::DropFilled {} => disk::drop_filled().and_then(|()| postgres::drop_filled()),
            Job::ReadDisk { .. } | Job::FillDisk(_) | Job::ReadPostgres {} | Job::FillPostgres {} => Err("not here".to_owned()),
            Job::Doctor {} if kind == Some(Kind::App) => Err("control's to say".to_owned()),
            Job::Doctor {} => match upgrade::doctor() {
                Ok(report) => return Answer { ok: true, report: Some(report), ..Answer::default() },
                Err(e) => Err(e),
            },
            Job::Disks {} => return Answer { ok: true, disks: disk::list(), disk_room_gb: disk::room_gb(), ..Answer::default() },
            Job::List {} => return Answer { ok: true, boxes: cgroup::list(), ..Answer::default() },
            Job::Start(start) => self.on(start.slot, |slot| {
                if !start.kind.may_have(slot) {
                    return Err("not a number for a box of this kind".to_owned());
                }
                if !start.layers.iter().chain([&start.id]).all(|id| valid_id(id)) {
                    return Err("not an id".to_owned());
                }
                if !MEMORY_MB.contains(&start.memory_mb) {
                    return Err(format!("memory_mb: {} to {}", MEMORY_MB.start(), MEMORY_MB.end()));
                }
                if let Some((name, _)) = start.env.iter().find(|(name, value)| !valid_var(name, value)) {
                    return Err(format!("not a variable: {name:?}"));
                }
                if start.disk.is_some() && start.kind != Kind::App {
                    return Err("a disk is an app's".to_owned());
                }
                if cgroup::exists(slot) {
                    return Err("there is a box with this number".to_owned());
                }
                network::add(slot)?;
                unit::start(&start).inspect_err(|_| {
                    let _ = network::remove(slot);
                })
            }),
            Job::Freeze { slot } => self.on(slot, |slot| cgroup::freeze(slot, true)),
            Job::Thaw { slot } => self.on(slot, |slot| cgroup::freeze(slot, false)),
            Job::PageOut { slot } => self.on(slot, cgroup::page_out),
            Job::Weigh { slot, weight } => self.on(slot, |slot| unit::weigh(slot, weight)),
            Job::Stop { slot } => self.on(slot, |slot| {
                unit::stop(slot)?;
                network::remove(slot)
            }),
        };
        self::done(done)
    }

    /// Do a job on box `slot`, alone.
    fn on(&self, slot: u16, job: impl FnOnce(u16) -> Result<(), String>) -> Result<(), String> {
        if !valid_slot(slot) {
            return Err("not a box's number".to_owned());
        }
        let _alone = self.boxes[usize::from(slot)].lock().unwrap_or_else(|e| e.into_inner());
        job(slot)
    }
}

fn done(done: Result<(), String>) -> Answer {
    match done {
        Ok(()) => Answer { ok: true, ..Answer::default() },
        Err(error) => Answer { error, ..Answer::default() },
    }
}

/// Who is at the other end, by the kernel's word.
fn peer_user(stream: &UnixStream) -> Result<u32, String> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are ours and as large as said.
    let got = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &raw mut len) };
    if got != 0 { Err(std::io::Error::last_os_error().to_string()) } else { Ok(cred.uid) }
}

/// The user and group ids of a system account.
fn account(name: &str) -> Result<(u32, u32), String> {
    let accounts = std::fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
    accounts
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            (fields.next()? == name).then_some(())?;
            Some((fields.nth(1)?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .ok_or_else(|| format!("there is no user {name}"))
}

fn own(path: &Path, user: u32, group: u32, mode: u32) -> Result<(), String> {
    std::os::unix::fs::chown(path, Some(user), Some(group))
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)))
        .map_err(|e| format!("{}: {e}", path.display()))
}
