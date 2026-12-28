//! Which builds run at once. One always may; how many more depends on the server they're on, and on
//! what it has left at that moment, unless its owner says a number:
//!
//! - One for every two processors: a build has work for two, and more of them would only be slower
//!   together.
//! - Together they hold no more than half of the memory, by what each project's last builds held. The
//!   helper sees to that half too (`forkrail-builds.slice`), for a build that turns out larger.
//! - Another one starts only while the apps leave the memory for it, with a tenth of the server's to
//!   spare.
//!
//! The others wait, the oldest first: a small one that came later doesn't pass a large one, which
//! would else wait for as long as small ones come.

use std::collections::{BTreeMap, VecDeque};

use forkrail_common::boxes::BUILD_SLOTS;
use serde::{Deserialize, Serialize};

/// What the owner asked for (`Wish`), and what the projects' builds held (`Sizes`).
pub const WISH_KEY: &str = "state/server/builds-at-once.json";
pub const SIZES_KEY: &str = "state/server/build-sizes.json";
/// What a build is taken to need while its project had none here: a Next.js app of some size.
const UNKNOWN_MB: u32 = 2048;
/// A project's builds that count, the newest.
const KEPT: usize = 3;
/// What a build is taken to need more than the largest of them.
const MORE_PCT: u32 = 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wish {
    /// How many at most; by the server's size when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_once: Option<u16>,
}

/// What each project's last builds held at most, in MB.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sizes(BTreeMap<String, VecDeque<u32>>);

impl Sizes {
    pub fn note(&mut self, project: &str, mb: u32) {
        let last = self.0.entry(project.to_owned()).or_default();
        last.push_front(mb);
        last.truncate(KEPT);
    }

    /// What a build of `project` needs, as far as anyone knows.
    pub fn of(&self, project: &str) -> u32 {
        let largest = self.0.get(project).and_then(|last| last.iter().max());
        largest.map_or(UNKNOWN_MB, |mb| mb.saturating_add(mb / 100 * MORE_PCT))
    }
}

/// The server.
#[derive(Debug, Clone, Copy)]
pub struct Server {
    pub processors: u16,
    pub memory_mb: u32,
}

impl Server {
    /// Its memory as it's sold: the system keeps a little of it from the start.
    pub fn memory_gb(&self) -> u32 {
        let gb = self.memory_mb.div_ceil(1024);
        if gb > 12 { gb.next_multiple_of(4) } else { gb }
    }

    /// How many builds it takes at once at most, by its processors and its memory.
    pub fn most(&self) -> u16 {
        let by_memory = u16::try_from(self.memory_gb() * 1024 / 2 / UNKNOWN_MB).unwrap_or(u16::MAX);
        (self.processors / 2).min(by_memory).clamp(1, BUILD_SLOTS.len() as u16)
    }

    /// Whether a build that needs `next_mb` can start while `running` do, with `free_mb` of memory
    /// left on the server.
    pub fn takes(&self, wish: Wish, running: &[Held], next_mb: u32, free_mb: u32) -> bool {
        let (promised, held) = running.iter().fold((0u32, 0u32), |(p, h), r| (p.saturating_add(r.needs_mb.max(r.holds_mb)), h.saturating_add(r.holds_mb)));
        running.is_empty()
            || running.len() < wish.at_once.unwrap_or_else(|| self.most()).into()
                && !running.iter().any(|r| r.alone)
                && promised.saturating_add(next_mb) <= self.memory_gb() * 1024 / 2
                // What the running ones hold is gone from it already, and what they'll still take isn't.
                && (promised - held).saturating_add(next_mb).saturating_add(self.memory_mb / 10) <= free_mb
    }
}

/// A build that runs: what it's taken to need, and the most it has held so far.
#[derive(Debug, Clone, Default)]
pub struct Held {
    pub deployment: String,
    pub project: String,
    pub needs_mb: u32,
    pub holds_mb: u32,
    /// It ran out of memory beside others, and is made again by itself.
    pub alone: bool,
    /// Others ran while it did.
    pub beside: bool,
    /// Something in it was ended for memory.
    pub ran_out: bool,
}

/// One number of `/proc/meminfo`, in MB.
pub fn meminfo_mb(meminfo: &str, name: &str) -> u32 {
    let kb: Option<u64> = meminfo.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse().ok());
    u32::try_from(kb.unwrap_or(0) / 1024).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As `/proc/meminfo` says them, a little under what the server is sold with.
    const SMALL: Server = Server { processors: 2, memory_mb: 3_814 };
    const MIDDLE: Server = Server { processors: 4, memory_mb: 7_747 };
    const LARGE: Server = Server { processors: 16, memory_mb: 31_340 };

    fn held(needs_mb: u32, holds_mb: u32) -> Held {
        Held { needs_mb, holds_mb, ..Held::default() }
    }

    #[test]
    fn a_larger_server_makes_more_at_once() {
        assert_eq!((SMALL.most(), MIDDLE.most(), LARGE.most()), (1, 2, 8));
        assert_eq!([SMALL, MIDDLE, LARGE].map(|s| s.memory_gb()), [4, 8, 32]);
        assert_eq!(Server { processors: 192, memory_mb: 772_000 }.most(), 32, "as many as there are boxes for");
        assert_eq!(Server { processors: 1, memory_mb: 960 }.most(), 1);
        // Many processors with little memory, and the other way round.
        assert_eq!(Server { processors: 16, memory_mb: 7_747 }.most(), 2);
        assert_eq!(Server { processors: 2, memory_mb: 31_340 }.most(), 1);
    }

    #[test]
    fn one_always_may_and_more_while_there_is_room() {
        let any = Wish::default();
        // By itself, whatever the server has left.
        assert!(SMALL.takes(any, &[], 5_000, 0));
        assert!(!SMALL.takes(any, &[held(400, 300)], 400, 3_000));
        assert!(MIDDLE.takes(any, &[held(2_048, 0)], 2_048, 6_000));
        // Two are its most, and its owner may say another number.
        let two = [held(500, 400), held(500, 400)];
        assert!(!MIDDLE.takes(any, &two, 500, 6_000));
        assert!(MIDDLE.takes(Wish { at_once: Some(3) }, &two, 500, 6_000));
        assert!(!LARGE.takes(Wish { at_once: Some(1) }, &[held(500, 400)], 500, 20_000));
    }

    #[test]
    fn together_they_leave_the_apps_their_memory() {
        let any = Wish::default();
        // Half of the server's is the builds'.
        assert!(!MIDDLE.takes(any, &[held(3_000, 1_000)], 2_048, 6_000));
        // One that holds more than was thought counts with that.
        assert!(!MIDDLE.takes(any, &[held(1_000, 3_000)], 2_048, 6_000));
        // The apps have the rest: 1,000 MB that the first will still take, 2,048 for this one and a
        // tenth of the server's to spare.
        assert!(MIDDLE.takes(any, &[held(2_000, 1_000)], 2_048, 3_900));
        assert!(!MIDDLE.takes(any, &[held(2_000, 1_000)], 2_048, 3_800));
    }

    #[test]
    fn one_that_ran_out_beside_others_has_the_server_to_itself() {
        let again = Held { alone: true, ..held(500, 400) };
        assert!(!LARGE.takes(Wish::default(), &[again], 500, 30_000));
    }

    #[test]
    fn a_project_is_known_by_its_last_builds() {
        let mut sizes = Sizes::default();
        assert_eq!(sizes.of("shop"), UNKNOWN_MB);
        for mb in [3_000, 500, 400, 600] {
            sizes.note("shop", mb);
        }
        // The large one is long ago.
        assert_eq!(sizes.of("shop"), 720);
    }

    #[test]
    fn meminfo_is_read() {
        let text = "MemTotal:        3906252 kB\nMemFree:          200000 kB\nMemAvailable:    2097152 kB\n";
        assert_eq!((meminfo_mb(text, "MemTotal"), meminfo_mb(text, "MemAvailable"), meminfo_mb(text, "Mem")), (3_814, 2_048, 0));
    }
}
