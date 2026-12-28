//! What is done to a running box through its control group: freezing, thawing, moving its memory
//! to swap, killing, and reading what it uses.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use forkrail_common::boxes::{Kind, Running, valid_slot};

use crate::unit;

const ROOT: &str = "/sys/fs/cgroup/forkrail.slice";
/// A freeze takes effect once every thread has stopped, which is at its next step in the kernel.
const FREEZE_WAIT: Duration = Duration::from_secs(2);
/// Not in `libc` for every target.
const MADV_PAGEOUT: libc::c_int = 21;
/// Ranges one call takes (`UIO_MAXIOV`).
const RANGES: usize = 1024;

/// The box's folder, whichever slice it's in.
fn folder(slot: u16) -> Option<(PathBuf, Kind)> {
    [Kind::App, Kind::Build].into_iter().map(|kind| (PathBuf::from(format!("{ROOT}/{}/{}", unit::slice(kind), unit::name(slot))), kind)).find(|(path, _)| path.is_dir())
}

pub fn exists(slot: u16) -> bool {
    folder(slot).is_some()
}

fn there(slot: u16) -> Result<(PathBuf, Kind), String> {
    folder(slot).ok_or_else(|| "there is no such box".to_owned())
}

pub fn freeze(slot: u16, frozen: bool) -> Result<(), String> {
    let (dir, kind) = there(slot)?;
    let set = |file: &str, value: &str| fs::write(dir.join(file), value).map_err(|e| format!("{file}: {e}"));
    if !frozen {
        set("cgroup.freeze", "0")?;
        // Awake, it swaps no more out; what is out comes back as it's touched.
        return if kind == Kind::App { set("memory.swap.max", "0") } else { Ok(()) };
    }
    set("cgroup.freeze", "1")?;
    let until = Instant::now() + FREEZE_WAIT;
    while !is_frozen(&dir) {
        if Instant::now() > until {
            let _ = set("cgroup.freeze", "0");
            return Err("it didn't stop in time".to_owned());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    set("memory.swap.max", "max")
}

fn is_frozen(dir: &std::path::Path) -> bool {
    fs::read_to_string(dir.join("cgroup.events")).is_ok_and(|e| e.lines().any(|l| l == "frozen 1"))
}

/// Move a frozen box's own memory to swap. Process by process and range by range, not with the
/// group's `memory.reclaim`, which would also drop the pages of Node itself that this box was
/// first to read and every other box is using.
pub fn page_out(slot: u16) -> Result<(), String> {
    let (dir, _) = there(slot)?;
    if !is_frozen(&dir) {
        return Err("it isn't frozen".to_owned());
    }
    let processes = fs::read_to_string(dir.join("cgroup.procs")).map_err(|e| e.to_string())?;
    for pid in processes.lines().filter_map(|l| l.parse::<libc::pid_t>().ok()) {
        page_out_process(pid).map_err(|e| format!("process {pid}: {e}"))?;
    }
    Ok(())
}

fn page_out_process(pid: libc::pid_t) -> io::Result<()> {
    // SAFETY: a plain syscall; the descriptor is ours when it isn't negative.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, and nobody else's.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let maps = fs::read_to_string(format!("/proc/{pid}/maps"))?;
    let ranges: Vec<libc::iovec> = own_ranges(&maps).map(|(start, end)| libc::iovec { iov_base: start as *mut libc::c_void, iov_len: end - start }).collect();
    for some in ranges.chunks(RANGES) {
        let mut some = some;
        while !some.is_empty() {
            // SAFETY: the ranges are addresses in the other process, which the kernel checks;
            // `some` is ours and as long as said.
            let done = unsafe { libc::syscall(libc::SYS_process_madvise, fd.as_raw_fd(), some.as_ptr(), some.len(), MADV_PAGEOUT, 0) };
            // It stops at a range it can't take (one being locked, say): go on after it.
            let taken = if done > 0 { whole_ranges(some, done as usize) } else { 0 };
            some = &some[(taken + usize::from(taken < some.len())).min(some.len())..];
        }
    }
    Ok(())
}

/// How many of `ranges` `bytes` covers.
fn whole_ranges(ranges: &[libc::iovec], bytes: usize) -> usize {
    let mut left = bytes;
    ranges.iter().take_while(|r| left.checked_sub(r.iov_len).inspect(|l| left = *l).is_some()).count()
}

/// The ranges of a process's map that are its own: written by it, not a file as it is on disk.
fn own_ranges(maps: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    maps.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (range, rights) = (fields.next()?, fields.next()?);
        let name = fields.nth(3).unwrap_or_default();
        if !rights.starts_with("rw") || rights.ends_with('s') && !name.is_empty() || matches!(name, "[vvar]" | "[vdso]" | "[vsyscall]") {
            return None;
        }
        let (start, end) = range.split_once('-')?;
        Some((usize::from_str_radix(start, 16).ok()?, usize::from_str_radix(end, 16).ok()?))
    })
}

/// End every process in it at once, frozen or not.
pub fn kill(slot: u16) {
    if let Some((dir, _)) = folder(slot) {
        let _ = fs::write(dir.join("cgroup.kill"), "1");
    }
}

/// Remove an ended box's group, if systemd has forgotten it. The kernel refuses while anything is
/// in it.
pub fn remove(slot: u16) {
    if let Some((dir, _)) = folder(slot) {
        let _ = std::fs::remove_dir(dir);
    }
}

pub fn list() -> Vec<Running> {
    let mut found: Vec<Running> = [Kind::App, Kind::Build]
        .into_iter()
        .filter_map(|kind| Some(fs::read_dir(format!("{ROOT}/{}", unit::slice(kind))).ok()?.map(move |entry| (kind, entry))))
        .flatten()
        .filter_map(|(kind, entry)| {
            let entry = entry.ok()?;
            let slot = entry.file_name().to_str()?.strip_prefix("forkrail-box-")?.strip_suffix(".service")?.parse().ok().filter(|s| valid_slot(*s))?;
            let kb = |file: &str| fs::read_to_string(entry.path().join(file)).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) / 1024;
            let mut running = Running { slot, frozen: is_frozen(&entry.path()), memory_kb: kb("memory.current"), swap_kb: kb("memory.swap.current"), ..Running::default() };
            if kind == Kind::Build {
                let text = |file: &str| fs::read_to_string(entry.path().join(file)).unwrap_or_default();
                running.own_kb = own_kb(&text("memory.stat")) + running.swap_kb;
                running.ran_out = ran_out(&text("memory.events"));
            }
            Some(running)
        })
        .collect();
    found.sort_by_key(|b| b.slot);
    found
}

/// What a group holds that the kernel can't take back by dropping a file's pages (`memory.stat`).
fn own_kb(stat: &str) -> u64 {
    let of = |name: &str| stat.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.parse::<u64>().ok()).unwrap_or(0);
    ["anon", "shmem", "kernel_stack", "pagetables", "slab_unreclaimable"].map(of).iter().sum::<u64>() / 1024
}

/// Whether the kernel ended anything in a group for memory, its own limit's or the server's.
fn ran_out(events: &str) -> bool {
    events.lines().any(|l| l.strip_prefix("oom_kill ").is_some_and(|n| n != "0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_builds_own_memory_is_without_its_files() {
        let stat = "anon 1048576000\nfile 2097152000\nkernel 9\nkernel_stack 1048576\npagetables 2097152\nshmem 10485760\nslab_reclaimable 5000000\nslab_unreclaimable 1048576\n";
        assert_eq!(own_kb(stat), 1_024_000 + 1_024 + 2_048 + 10_240 + 1_024);
        assert_eq!(own_kb(""), 0);
        assert!(ran_out("low 0\nhigh 0\nmax 12\noom 1\noom_kill 2\noom_group_kill 0\n"));
        assert!(!ran_out("oom 1\noom_kill 0\noom_group_kill 3\n") && !ran_out(""));
    }

    #[test]
    fn only_what_a_process_wrote_is_moved() {
        let maps = "00400000-06000000 r-xp 00000000 fe:00 12 /var/lang/bin/node\n\
                    06000000-06100000 rw-p 05c00000 fe:00 12 /var/lang/bin/node\n\
                    07000000-09000000 rw-p 00000000 00:00 0 [heap]\n\
                    7f0000000000-7f0000100000 rw-p 00000000 00:00 0 \n\
                    7f0000200000-7f0000300000 r--p 00000000 00:00 0 \n\
                    7f0000400000-7f0000500000 rw-s 00000000 00:01 9 /dev/shm/x\n\
                    7ffff0000000-7ffff0004000 r--p 00000000 00:00 0 [vvar]\n";
        let ranges: Vec<_> = own_ranges(maps).collect();
        assert_eq!(ranges, [(0x06000000, 0x06100000), (0x07000000, 0x09000000), (0x7f0000000000, 0x7f0000100000)]);
    }

    #[test]
    fn a_call_that_stopped_partway_goes_on_after_the_range_it_stopped_at() {
        let r = |len| libc::iovec { iov_base: std::ptr::null_mut(), iov_len: len };
        let ranges = [r(10), r(20), r(30)];
        assert_eq!(whole_ranges(&ranges, 60), 3);
        assert_eq!(whole_ranges(&ranges, 30), 2);
        assert_eq!(whole_ranges(&ranges, 35), 2);
        assert_eq!(whole_ranges(&ranges, 5), 0);
    }
}
