//! A build's disk: a file on the server's, made for it with a file system of its own, as large as
//! what Lambda gives a build or as there's room for. A build that writes without end fills that and
//! fails, and the server's disk keeps `KEPT_MB`. The build goes with its file, however many files
//! it left.

use std::ffi::CString;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use forkrail_common::boxes::BUILD_SLOTS;

use crate::cgroup;
use crate::run::run;

pub const IMAGES: &str = "/var/lib/forkrail/scratch";
pub const MOUNTS: &str = "/run/forkrail/scratch";
/// Lambda's most for a function's `/tmp`, which the builder has there.
const MOST_MB: u64 = 10_240;
/// Less than this and a build of any size fails, later and with a worse reason.
const LEAST_MB: u64 = 2_048;
/// Never a build's: room for the apps, the store and the system.
pub const KEPT_MB: u64 = 2_048;

pub fn folder(slot: u16) -> String {
    format!("{MOUNTS}/{slot}")
}

fn image(slot: u16) -> String {
    format!("{IMAGES}/{slot}")
}

/// At the start: the disks of builds that ended with the server.
pub fn prepare() {
    for slot in BUILD_SLOTS.filter(|slot| Path::new(&image(*slot)).exists() && !cgroup::exists(*slot)) {
        remove(slot);
    }
}

/// How large a build's disk may be with `free_mb` left on the server's, of which the projects' disks
/// may still take `promised_mb`: they rarely do while one build runs, so the least that a build
/// needs isn't kept for them.
fn size_mb(free_mb: u64, promised_mb: u64) -> Result<u64, String> {
    let left = free_mb.saturating_sub(KEPT_MB);
    if left < LEAST_MB {
        return Err(format!("the server's disk has {free_mb} MB left, and a build needs {} MB", LEAST_MB + KEPT_MB));
    }
    Ok(left.saturating_sub(promised_mb).clamp(LEAST_MB, MOST_MB))
}

/// What the server's disk has left.
pub fn free_mb() -> Result<u64, String> {
    let path = CString::new(IMAGES).expect("no zero byte");
    // SAFETY: all zeros is a valid `statvfs`, and it and the path outlive the call.
    let (got, stat) = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &raw mut stat), stat)
    };
    if got != 0 { Err(format!("{IMAGES}: {}", std::io::Error::last_os_error())) } else { Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64) >> 20) }
}

/// Make box `slot`'s disk and mount it at `folder(slot)`, for any user to write to: the box's own
/// is the only one that gets there.
pub fn make(slot: u16) -> Result<(), String> {
    remove(slot);
    let (image, folder) = (image(slot), folder(slot));
    let mb = size_mb(free_mb()?, crate::disk::promised_mb())?;
    let made = (|| {
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&image).map_err(|e| format!("{image}: {e}"))?;
        // Only what's written takes room.
        file.set_len(mb << 20).map_err(|e| format!("{image}: {e}"))?;
        std::fs::create_dir(&folder).map_err(|e| format!("{folder}: {e}"))?;
        // No journal and no reserve: nothing of it is kept after a crash.
        run("mkfs.ext4", &["-q", "-F", "-m", "0", "-O", "^has_journal", "-E", "nodiscard,lazy_itable_init=1", &image], "")?;
        run("mount", &["-o", "loop,nosuid,nodev,noatime", &image, &folder], "")?;
        let _ = std::fs::remove_dir(format!("{folder}/lost+found"));
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o1777)).map_err(|e| format!("{folder}: {e}"))
    })();
    made.inspect_err(|_| remove(slot))
}

pub fn remove(slot: u16) {
    let folder = folder(slot);
    let target = CString::new(folder.as_str()).expect("no zero byte");
    // SAFETY: the pointer is to a string that ends in a zero byte and outlives the call. Detached:
    // it goes when the last file in it is closed.
    while unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) } == 0 {}
    let _ = std::fs::remove_dir(&folder);
    let _ = std::fs::remove_file(image(slot));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_never_gets_the_last_of_the_disk() {
        assert_eq!(size_mb(100_000, 0), Ok(10_240));
        assert_eq!(size_mb(8_000, 0), Ok(5_952));
        assert!(size_mb(4_095, 0).is_err() && size_mb(0, 0).is_err());
        assert_eq!(size_mb(4_096, 0), Ok(2_048));
        // What the projects' disks may still take is left to them, down to the least a build needs.
        assert_eq!(size_mb(8_000, 2_000), Ok(3_952));
        assert_eq!(size_mb(8_000, 50_000), Ok(2_048));
    }
}
