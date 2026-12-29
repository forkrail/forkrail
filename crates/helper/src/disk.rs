//! A project's disk: the files its apps keep, at `/data` in each of their boxes, across deploys,
//! restarts and copies. It's a file on the server's disk with a file system of its own, which makes
//! it exactly as large as its project asked for: an app that writes without end fills that, and
//! the server's disk keeps its room.
//!
//! The files belong to a user made for the disk (`forkrail-disk-1`…), which the boxes that have it
//! run as: the same one tomorrow, unlike the dynamic users of the others. The image's owner is the
//! record of which.

use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::process::Command;
use std::sync::Mutex;

use forkrail_common::boxes::{DISK_FOR_BACKUPS, Disk, DiskUse, MAX_DISK_GB, valid_disk};

use crate::pipe;
use crate::run::run;
use crate::scratch;

const IMAGES: &str = "/var/lib/forkrail/disks";
const MOUNTS: &str = "/run/forkrail/disks";
/// Before the name of a disk that a restore filled, until it takes the place of the one there. No
/// disk's own name begins so (`valid_disk`).
const FILLED: &str = ".filled-";
/// Reads a disk for a backup and fills one from it, as the disk's own user (`crates/server`).
pub const PROGRAM: &str = "/usr/local/lib/forkrail/forkrail-server";
/// Their users': above every account a server's own tools give out, below those of containers.
pub const USERS: std::ops::RangeInclusive<u32> = 66_001..=69_999;

/// One at a time: two copies of an app that start together share what the first one mounts.
static ALONE: Mutex<()> = Mutex::new(());

pub fn folder(name: &str) -> String {
    format!("{MOUNTS}/{name}")
}

fn image(name: &str) -> String {
    format!("{IMAGES}/{name}")
}

pub fn user_name(user: u32) -> String {
    format!("forkrail-disk-{}", user - USERS.start() + 1)
}

pub fn prepare() -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    for dir in [IMAGES, MOUNTS] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{dir}: {e}"))?;
    }
    // Of a restore that was cut short.
    drop_filled()
}

/// The disk mounted at `folder(name)`, made if it's new and grown if more is asked than it has. The
/// name of its user.
pub fn ready(disk: &Disk) -> Result<String, String> {
    if !valid(disk) {
        return Err("not a disk".to_owned());
    }
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    open(&disk.name, disk.gb)
}

fn valid(disk: &Disk) -> bool {
    valid_disk(&disk.name) && (1..=MAX_DISK_GB).contains(&disk.gb)
}

/// `ready`, for the image `file`: a disk's name, or that of one being filled.
fn open(file: &str, gb: u32) -> Result<String, String> {
    let (image, folder) = (image(file), folder(file));
    let bytes = u64::from(gb) << 30;
    let has = std::fs::metadata(&image).ok();
    if has.as_ref().is_none_or(|m| m.len() < bytes) {
        // What the disks there may still grow to is taken, and so is what builds and the system need.
        let more = (bytes - has.as_ref().map_or(0, |m| m.len())) >> 20;
        let free = room_mb()?;
        if more > free {
            return Err(format!("the server's disk has room for {} GB more, and this needs {}", free >> 10, more.div_ceil(1024)));
        }
    }
    let user = match &has {
        Some(image) => image.uid(),
        None => make(&image, bytes)?,
    };
    if !USERS.contains(&user) {
        return Err(format!("{image} belongs to user {user}, which isn't a disk's"));
    }
    let name = user_name(user);
    if run("id", &["-u", &name], "").is_err() {
        run("useradd", &["--system", "--no-create-home", "--home-dir", "/", "--shell", "/usr/sbin/nologin", "--uid", &user.to_string(), "--user-group", &name], "")?;
    }
    if !mounted(&folder) {
        std::fs::create_dir_all(&folder).map_err(|e| format!("{folder}: {e}"))?;
        // `discard`: a file that's deleted gives its room back to the server's disk.
        run("mount", &["-o", "loop,nosuid,nodev,noatime,discard", &image, &folder], "")?;
        // The app's from its first look at it on, and nothing in it that it didn't put there.
        let _ = std::fs::remove_dir(format!("{folder}/lost+found"));
        run("chown", &["--no-dereference", &format!("{name}:{name}"), &folder], "")?;
        run("chmod", &["0750", &folder], "")?;
    }
    if has.is_some_and(|m| m.len() < bytes) {
        grow(&image, &folder, bytes)?;
    }
    Ok(name)
}

/// A new image, `bytes` at most, of which only what's written takes room, for a user no other has.
fn make(image: &str, bytes: u64) -> Result<u32, String> {
    // A box that still runs has its user although the disk is gone, and the account with it.
    let accounts = std::fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
    let taken: Vec<u32> = accounts.lines().filter_map(|l| l.split(':').nth(2)?.parse().ok()).chain(std::fs::read_dir(IMAGES).map_err(|e| format!("{IMAGES}: {e}"))?.filter_map(|e| Some(e.ok()?.metadata().ok()?.uid()))).chain(users_that_run()).collect();
    let user = USERS.clone().find(|user| !taken.contains(user)).ok_or("this server has as many disks as it can")?;
    // Under its name only once it's whole.
    let new = format!("{IMAGES}/.new");
    let made = (|| {
        let _ = std::fs::remove_file(&new);
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new).map_err(|e| format!("{new}: {e}"))?;
        file.set_len(bytes).map_err(|e| format!("{new}: {e}"))?;
        run("mkfs.ext4", &["-q", "-F", "-m", "0", "-E", "nodiscard,lazy_itable_init=1", &new], "")?;
        std::os::unix::fs::chown(&new, Some(user), Some(0)).and_then(|()| file.sync_all()).and_then(|()| std::fs::rename(&new, image)).map_err(|e| format!("{image}: {e}"))
    })();
    made.inspect_err(|_| drop(std::fs::remove_file(&new)))?;
    Ok(user)
}

/// The users that any process runs as.
fn users_that_run() -> Vec<u32> {
    let Ok(processes) = std::fs::read_dir("/proc") else { return Vec::new() };
    let status = processes.filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("status")).ok());
    status.filter_map(|s| s.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().next()?.parse().ok()).collect()
}

/// Make it larger while its apps use it.
fn grow(image: &str, folder: &str, bytes: u64) -> Result<(), String> {
    let file = std::fs::OpenOptions::new().write(true).open(image).map_err(|e| format!("{image}: {e}"))?;
    file.set_len(bytes).map_err(|e| format!("{image}: {e}"))?;
    let device = device(folder)?;
    run("losetup", &["--set-capacity", &device], "")?;
    run("resize2fs", &[&device], "").map(drop)
}

/// The loop device mounted at `folder`.
fn device(folder: &str) -> Result<String, String> {
    let mounts = std::fs::read_to_string("/proc/self/mounts").map_err(|e| e.to_string())?;
    mounts.lines().filter_map(|l| l.split_once(' ')).find(|(_, rest)| rest.split(' ').next() == Some(folder)).map(|(device, _)| device.to_owned()).ok_or_else(|| format!("{folder} isn't mounted"))
}

fn mounted(folder: &str) -> bool {
    device(folder).is_ok()
}

/// What the disks may still take of the server's: what they were promised, less what they have.
pub fn promised_mb() -> u64 {
    let Ok(images) = std::fs::read_dir(IMAGES) else { return 0 };
    images.filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len().saturating_sub(m.blocks() * 512) >> 20).sum()
}

/// What new disks and larger ones may take.
fn room_mb() -> Result<u64, String> {
    Ok(scratch::free_mb()?.saturating_sub(promised_mb()).saturating_sub(scratch::KEPT_MB))
}

/// `room_mb`, in whole GB.
pub fn room_gb() -> u64 {
    room_mb().map_or(0, |mb| mb >> 10)
}

/// Every disk, and how full it is.
pub fn list() -> Vec<DiskUse> {
    let Ok(images) = std::fs::read_dir(IMAGES) else { return Vec::new() };
    let mut disks: Vec<DiskUse> = images
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok().filter(|n| valid_disk(n))?;
            let image = entry.metadata().ok()?;
            let folder = folder(&name);
            // One that's not in use since the server started: about what its image has.
            let (used, free) = if mounted(&folder) { used_and_free_mb(&folder) } else { None }.unzip();
            Some(DiskUse { name, gb: (image.len() >> 30) as u32, used_mb: used.unwrap_or((image.blocks() * 512) >> 20), free_mb: free })
        })
        .collect();
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    disks
}

fn used_and_free_mb(folder: &str) -> Option<(u64, u64)> {
    let path = CString::new(folder).ok()?;
    // SAFETY: all zeros is a valid `statvfs`, and it and the path outlive the call.
    let (got, stat) = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &raw mut stat), stat)
    };
    let mb = |blocks: u64| blocks.saturating_mul(stat.f_frsize as u64) >> 20;
    (got == 0).then(|| (mb((stat.f_blocks as u64).saturating_sub(stat.f_bfree as u64)), mb(stat.f_bavail as u64)))
}

/// Remove a disk and all that's on it. Its name is free at once; a box that still has it keeps the
/// files until it ends, and then they're gone from the server's disk.
pub fn remove(name: &str) -> Result<(), String> {
    if !valid_disk(name) {
        return Err("not a disk".to_owned());
    }
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    delete(name)
}

fn delete(file: &str) -> Result<(), String> {
    let image = image(file);
    let Ok(has) = std::fs::metadata(&image) else { return Ok(()) };
    std::fs::remove_file(&image).map_err(|e| format!("{image}: {e}"))?;
    unmount(file);
    if USERS.contains(&has.uid()) {
        // Also while a box runs as it, which userdel doesn't see: no other disk gets the number (`make`).
        let _ = run("userdel", &[&user_name(has.uid())], "");
    }
    Ok(())
}

/// Not there for anyone new; who has it keeps it.
fn unmount(file: &str) {
    let folder = folder(file);
    let target = CString::new(folder.as_str()).expect("no zero byte");
    // SAFETY: the pointer is to a string that ends in a zero byte and outlives the call.
    while unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) } == 0 {}
    let _ = std::fs::remove_dir(&folder);
}

/// All that's on a disk to `out`, in frames, while its apps go on.
pub fn send(name: &str, out: &mut impl Write) -> Result<(), String> {
    let reading = list().into_iter().find(|d| d.name == name).ok_or_else(|| format!("there's no disk {name:?}")).and_then(|disk| {
        let user = ready(&Disk { name: disk.name, gb: disk.gb })?;
        Ok(program("disk-out", name, &user))
    });
    pipe::send(reading, out)
}

/// A new disk with what comes in frames `from` whoever restores it, which waits for `use_filled`.
pub fn fill(disk: &Disk, from: &mut impl Read) -> Result<(), String> {
    let file = format!("{FILLED}{}", disk.name);
    let new = (|| {
        if !valid(disk) {
            return Err("not a disk".to_owned());
        }
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        delete(&file)?;
        Ok(program("disk-in", &file, &open(&file, disk.gb)?))
    })();
    let filled = pipe::fill(new, from).and_then(|()| run("umount", &[&folder(&file)], "").map(drop));
    if filled.is_err() && valid(disk) {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let _ = delete(&file);
    }
    let _ = std::fs::remove_dir(folder(&file));
    filled
}

/// `forkrail-server disk-out` or `disk-in`, as the disk's user, with that disk and nothing else to
/// write to but a `/tmp`: it reads what an app wrote.
fn program(what: &str, file: &str, user: &str) -> Command {
    let mut command = pipe::locked(&format!("{user}-{what}"), user, &[format!("BindPaths={}:{DISK_FOR_BACKUPS}", folder(file))]);
    command.args([PROGRAM, what]);
    command
}

/// Put what a restore filled in the place of every disk there is. Those go to a folder of their own,
/// with their users, for whoever wants them back.
pub fn use_filled(stamp: u64) -> Result<(), String> {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let (filled, had): (Vec<String>, Vec<String>) = images()?.into_iter().partition(|name| name.starts_with(FILLED));
    let aside = format!("{IMAGES}.before-restore-{stamp}");
    if !had.is_empty() {
        std::fs::create_dir(&aside).map_err(|e| format!("{aside}: {e}"))?;
    }
    let moved = |from: String, to: String| std::fs::rename(&from, to).map_err(|e| format!("{from}: {e}"));
    for name in had {
        unmount(&name);
        moved(image(&name), format!("{aside}/{name}"))?;
    }
    filled.iter().try_for_each(|name| moved(image(name), image(&name[FILLED.len()..])))
}

pub fn drop_filled() -> Result<(), String> {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    images()?.iter().filter(|name| name.starts_with(FILLED)).try_for_each(|name| delete(name))
}

/// The images' names, also of those being filled.
fn images() -> Result<Vec<String>, String> {
    let there = std::fs::read_dir(IMAGES).map_err(|e| format!("{IMAGES}: {e}"))?;
    Ok(there.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_whom_processes_run_as() {
        // SAFETY: it only answers.
        assert!(users_that_run().contains(&unsafe { libc::getuid() }));
    }

    #[test]
    fn a_disk_has_a_user_of_its_own() {
        assert_eq!(user_name(*USERS.start()), "forkrail-disk-1");
        assert_eq!(user_name(66_042), "forkrail-disk-42");
    }

    #[test]
    fn only_a_disks_name_is_taken() {
        for name in ["../x", "", ".new", "a/b"] {
            assert!(ready(&Disk { name: name.into(), gb: 1 }).is_err() && remove(name).is_err(), "{name}");
        }
        assert!(ready(&Disk { name: "a".into(), gb: 0 }).is_err());
        assert!(!valid_disk(&format!("{FILLED}a")), "one that waits is no app's");
    }
}
