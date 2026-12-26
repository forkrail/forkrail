//! What the router reads of a response ahead of its visitor, and who gets how much of the room.
//!
//! The router reads a response faster than its visitor takes it, so the worker that made it is free
//! sooner (`proxy::relay_task`). What waits is held out of one buffer for every app on the router
//! (`FORKRAIL_BUFFER_TOTAL_BYTES`), up to `FORKRAIL_BUFFER_BYTES` a response. A visitor who stops
//! reading keeps what's held for them as long as they like, so nobody ever waits for another's to
//! go: each response, and each owner's responses together, may hold only a part of what is *free*
//! now (dynamic thresholds, as switches share a buffer between ports: Choudhury and Hahne, 1998).
//! The more is held, the less any one of them may add, so some of the buffer is always free, and
//! responses that aren't behind always find room:
//!
//! - an owner's (a project's) together hold at most what is free over
//!   `OWNER_PART`: one app's stalled downloads take at most a third of the buffer;
//! - one response holds at most what its owner may still hold over `RESPONSE_PART`;
//! - a response's first `FREE` bytes are always its own, whatever anyone else holds, even with
//!   nothing free: a small page never waits. They're counted while there's room to count them in,
//!   so with thousands of visitors behind, the parts above shrink rather than the memory grow.
//!
//! Request bodies the router reads for itself (`Upload`) have a part of their own the same way, so
//! an app whose visitors stop reading still takes uploads.
//!
//! A response past its part waits for its own visitor to take some of it, with the rest left
//! unread on the connection it comes on. That connection has a window all its streams share, so a
//! stream left unread takes some of it from the others. A worker's tunnel has room for every
//! request a worker takes at once (`tunnel::windows`). The link to another region's router
//! (`relay.rs`) carries any number, every customer's: with more than `Unread` allows left unread on
//! it at once, the one whose visitor takes it slowest ends, if that's next to nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// What of a response is always held if its visitor is behind.
pub const FREE: usize = 64 << 10;
/// One owner holds at most what's free over this.
const OWNER_PART: usize = 2;
/// One response holds at most what its owner may still hold over this.
const RESPONSE_PART: usize = 4;
/// One response holds at most this many frames, however small.
pub const FRAMES: usize = 1024;
/// Of the buffer, this part is kept for what the router loads for itself (`Proxy::room`: files,
/// images), which holds it only while it loads.
const KEPT: usize = 8;
/// How often a response that waits looks again: its part grows as others' go.
const LOOK: Duration = Duration::from_secs(1);
/// The same for a request's body, which waits for others alone.
const LOOK_UPLOAD: Duration = Duration::from_millis(25);
/// How long a response is timed for, while it's left unread, before its visitor's pace is known.
const TIMED: Duration = Duration::from_secs(10);
/// A visitor who takes fewer bytes a second than this may be cut off by `Unread`: far below what
/// anyone needs to watch or download anything, and what a stopped one takes is none.
const SLOW: u64 = 32 << 10;

/// What one owner's responses and request bodies hold.
#[derive(Default)]
pub struct Share {
    held: AtomicUsize,
}

/// The router's buffer, and each owner's part of it.
pub struct Buffers {
    total: Total,
    owners: Mutex<HashMap<String, Weak<Share>>>,
}

impl Buffers {
    /// Out of what `buffer` has now, which is all of it.
    pub fn new(buffer: Arc<Semaphore>) -> Self {
        let kept = buffer.available_permits() / KEPT;
        Self { total: Total { buffer, kept }, owners: Mutex::default() }
    }

    /// Room for a whole answer of at most `FREE` bytes, which goes with none too.
    pub fn page(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        self.total.take(len)
    }

    /// `owner`'s part for its responses: one for as long as anything of theirs uses it.
    pub fn share(&self, owner: &str) -> Arc<Share> {
        let mut owners = self.owners.lock().unwrap();
        if let Some(share) = owners.get(owner).and_then(Weak::upgrade) {
            return share;
        }
        // Those nobody uses go, but not on every request of a router with many quiet owners.
        if owners.len() >= 1024 && owners.len().is_power_of_two() {
            owners.retain(|_, share| share.strong_count() > 0);
        }
        let share = Arc::new(Share::default());
        owners.insert(owner.to_owned(), Arc::downgrade(&share));
        share
    }

    /// A response of `share`'s owner, which may hold `limit` bytes and `FRAMES` frames at most.
    pub fn response(&self, share: Arc<Share>, limit: usize) -> Arc<Response> {
        Arc::new(Response {
            total: self.total.clone(),
            share,
            limit,
            held: AtomicUsize::new(0),
            frames: AtomicUsize::new(0),
            taken: Notify::new(),
            took: AtomicU64::new(0),
            pace: AtomicU64::new(u64::MAX),
            waited: Mutex::default(),
        })
    }

    /// A request's body of `owner`'s, read into the router.
    pub fn upload(&self, owner: &str) -> Upload {
        Upload { total: self.total.clone(), share: self.share(&format!("up {owner}")), held: 0, room: None }
    }
}

/// The buffer, less what's kept for others than those here.
#[derive(Clone)]
struct Total {
    buffer: Arc<Semaphore>,
    kept: usize,
}

impl Total {
    fn free(&self) -> usize {
        self.buffer.available_permits().saturating_sub(self.kept)
    }

    fn take(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        if len > self.free() {
            return None;
        }
        self.buffer.clone().try_acquire_many_owned(u32::try_from(len).ok()?).ok()
    }
}

impl Share {
    /// None if there's no room for `len` now.
    fn take(self: &Arc<Self>, total: &Total, len: usize) -> Option<Room> {
        let permit = total.take(len)?;
        self.held.fetch_add(len, Ordering::Relaxed);
        Some(Room { share: self.clone(), len, permit })
    }

    /// What the owner may still hold when `free` of the buffer is.
    fn may_hold(&self, free: usize) -> usize {
        (free / OWNER_PART).saturating_sub(self.held.load(Ordering::Relaxed))
    }
}

/// Bytes held in the buffer, in their owner's part of it. Given back when it's dropped.
struct Room {
    share: Arc<Share>,
    len: usize,
    permit: OwnedSemaphorePermit,
}

impl Room {
    /// Both as one. They're one owner's.
    fn merge(&mut self, mut other: Self) {
        debug_assert!(Arc::ptr_eq(&self.share, &other.share));
        self.len += std::mem::take(&mut other.len);
        let permit = other.permit.split(other.permit.num_permits()).expect("all it has");
        self.permit.merge(permit);
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.share.held.fetch_sub(self.len, Ordering::Relaxed);
    }
}

/// A request's body as it's read. What it holds is given back when it's dropped.
pub struct Upload {
    total: Total,
    share: Arc<Share>,
    held: usize,
    room: Option<Room>,
}

impl Upload {
    /// Whether it holds `len` more bytes: at once up to `FREE`, past that if its owner may hold
    /// them within `wait`.
    pub async fn hold(&mut self, len: usize, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        let free = self.held + len <= FREE;
        loop {
            let room = if free || self.share.may_hold(self.total.free()) >= len { self.share.take(&self.total, len) } else { None };
            if free || room.is_some() {
                self.held += len;
                match (&mut self.room, room) {
                    (Some(room), Some(more)) => room.merge(more),
                    (room @ None, more) => *room = more,
                    (Some(_), None) => {}
                }
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(LOOK_UPLOAD).await;
        }
    }
}

/// A response being read ahead of its visitor.
pub struct Response {
    total: Total,
    share: Arc<Share>,
    limit: usize,
    /// What it holds.
    held: AtomicUsize,
    frames: AtomicUsize,
    /// Its visitor took some of it.
    taken: Notify,
    /// Bytes its visitor took, and how long it was left unread, since its pace was worked out.
    took: AtomicU64,
    waited: Mutex<Duration>,
    /// Bytes its visitor takes for each second it's left unread; `u64::MAX` until that's known.
    pace: AtomicU64,
}

impl Response {
    /// Room for `len` more bytes of it, if it may hold them now. The next bytes of one that holds
    /// nothing always may, whatever their size.
    pub fn try_hold(self: &Arc<Self>, len: usize) -> Option<Held> {
        if self.frames.load(Ordering::Relaxed) >= FRAMES {
            return None;
        }
        let held = self.held.load(Ordering::Relaxed);
        let always = held == 0 || held + len <= FREE;
        if !always && held + len > self.limit.min(self.share.may_hold(self.total.free()) / RESPONSE_PART) {
            return None;
        }
        let room = self.share.take(&self.total, len);
        if room.is_none() && !always {
            return None;
        }
        self.held.fetch_add(len, Ordering::Relaxed);
        self.frames.fetch_add(1, Ordering::Relaxed);
        Some(Held { response: self.clone(), len, _room: room })
    }

    /// The same, once it may. On a link (`unread`), None if it's the one to end there.
    pub async fn hold(self: &Arc<Self>, len: usize, unread: Option<&Arc<Unread>>) -> Option<Held> {
        let mut left = unread.map(|unread| unread.leave(self));
        loop {
            // `taken` keeps one notice for a visitor who takes some between the two lines.
            if let Some(held) = self.try_hold(len) {
                if let Some(left) = &mut left {
                    left.time();
                }
                return Some(held);
            }
            if left.as_mut().is_some_and(LeftUnread::ends) {
                return None;
            }
            let _ = tokio::time::timeout(LOOK, self.taken.notified()).await;
        }
    }
}

/// Bytes of a response that wait for its visitor. Dropped as they're taken.
pub struct Held {
    response: Arc<Response>,
    len: usize,
    _room: Option<Room>,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.response.held.fetch_sub(self.len, Ordering::Relaxed);
        self.response.frames.fetch_sub(1, Ordering::Relaxed);
        self.response.took.fetch_add(self.len as u64, Ordering::Relaxed);
        self.response.taken.notify_one();
    }
}

/// The responses left unread on a connection that carries every owner's: how many may be, and how
/// many of one owner's. Each holds a stream's window of the connection's, so with too many the
/// connection itself would stand still, for everyone on it. Visitors who are behind but reading
/// give theirs back all the time, so only those who take next to nothing (`SLOW`) ever end.
pub struct Unread {
    most: usize,
    of_one: usize,
    waiting: Mutex<Vec<Arc<Response>>>,
}

impl Unread {
    pub fn new(most: usize, of_one: usize) -> Arc<Self> {
        Arc::new(Self { most, of_one, waiting: Mutex::default() })
    }

    /// `response` is left unread from now until what this returns is dropped.
    fn leave(self: &Arc<Self>, response: &Arc<Response>) -> LeftUnread {
        self.waiting.lock().unwrap().push(response.clone());
        LeftUnread { of: self.clone(), response: response.clone(), since: Instant::now() }
    }
}

/// A response's place in `Unread`.
struct LeftUnread {
    of: Arc<Unread>,
    response: Arc<Response>,
    since: Instant,
}

impl LeftUnread {
    /// Count the wait until now.
    fn time(&mut self) {
        let now = Instant::now();
        let mut waited = self.response.waited.lock().unwrap();
        *waited += now - std::mem::replace(&mut self.since, now);
        if *waited >= TIMED {
            let took = self.response.took.swap(0, Ordering::Relaxed);
            self.response.pace.store((took as f64 / waited.as_secs_f64()) as u64, Ordering::Relaxed);
            *waited = Duration::ZERO;
        }
    }

    /// Whether this one is to end: its owner has too many left unread, or the connection has and
    /// no other owner has more, and of the owner's, its visitor is the slowest.
    fn ends(&mut self) -> bool {
        self.time();
        let pace = |r: &Arc<Response>| r.pace.load(Ordering::Relaxed);
        if pace(&self.response) >= SLOW {
            return false;
        }
        let mut waiting = self.of.waiting.lock().unwrap();
        let mut counts: HashMap<*const Share, usize> = HashMap::new();
        for r in waiting.iter() {
            *counts.entry(Arc::as_ptr(&r.share)).or_default() += 1;
        }
        let own = counts[&Arc::as_ptr(&self.response.share)];
        let over = own > self.of.of_one || (waiting.len() > self.of.most && counts.values().all(|&n| n <= own));
        let slower = |r: &Arc<Response>| Arc::ptr_eq(&r.share, &self.response.share) && pace(r) < pace(&self.response);
        if !over || waiting.iter().any(slower) {
            return false;
        }
        // Gone from here at once, so the next to look counts without it.
        waiting.retain(|r| !Arc::ptr_eq(r, &self.response));
        true
    }
}

impl Drop for LeftUnread {
    fn drop(&mut self) {
        self.of.waiting.lock().unwrap().retain(|r| !Arc::ptr_eq(r, &self.response));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = 16 << 10;
    const MB: usize = 1 << 20;

    fn buffers(bytes: usize) -> Buffers {
        Buffers::new(Arc::new(Semaphore::new(bytes)))
    }

    /// What a response takes when its visitor takes nothing.
    fn fill(response: &Arc<Response>) -> Vec<Held> {
        std::iter::from_fn(|| response.try_hold(FRAME)).collect()
    }

    fn size(held: &[Held]) -> usize {
        held.iter().map(|h| h.len).sum()
    }

    #[test]
    fn a_response_alone_is_read_as_far_ahead_as_ever() {
        let buffers = buffers(512 * MB);
        let held = fill(&buffers.response(buffers.share("project:1"), 8 * MB));
        assert_eq!(size(&held), 8 * MB);
        assert_eq!(buffers.total.buffer.available_permits(), 504 * MB);
        drop(held);
        assert_eq!(buffers.total.buffer.available_permits(), 512 * MB);
        assert_eq!(buffers.share("project:1").held.load(Ordering::Relaxed), 0);
    }

    /// Before, 64 of them held all 512 MB, and every app's next page waited for one of their
    /// visitors to read or go (found 2026-12-25).
    #[test]
    fn one_apps_stalled_downloads_never_take_the_room_of_another() {
        let buffers = buffers(512 * MB);
        let stalled: Vec<Vec<Held>> = (0..1000).map(|_| fill(&buffers.response(buffers.share("project:1"), 8 * MB))).collect();
        let free = buffers.total.buffer.available_permits();
        assert!(free >= 256 * MB, "a third at most is one owner's, and each one's first bytes: {} MB free", free / MB);
        // Another customer's responses are read ahead as if nothing were wrong.
        let other = fill(&buffers.response(buffers.share("project:2"), 8 * MB));
        assert_eq!(size(&other), 8 * MB);
        // And the same app's next page still goes.
        assert!(size(&fill(&buffers.response(buffers.share("project:1"), 8 * MB))) >= FREE);
        drop((stalled, other));
        assert_eq!(buffers.total.buffer.available_permits(), 512 * MB);
    }

    #[test]
    fn many_apps_stalled_downloads_leave_room_for_the_next() {
        let buffers = buffers(512 * MB);
        let _stalled: Vec<Vec<Held>> = (0..200).map(|i| fill(&buffers.response(buffers.share(&format!("project:{}", i % 20)), 8 * MB))).collect();
        let next = size(&fill(&buffers.response(buffers.share("project:next"), 8 * MB)));
        assert!(next >= 2 * MB, "{next}");
    }

    /// Thousands of visitors who are behind on small pages fill the buffer; past that a page's
    /// first bytes go uncounted, and what's behind waits for its own visitor only.
    #[test]
    fn with_nothing_free_a_page_still_goes() {
        let buffers = buffers(64 * MB);
        let _stalled: Vec<Vec<Held>> = (0..2000).map(|i| fill(&buffers.response(buffers.share(&format!("project:{}", i % 20)), 8 * MB))).collect();
        assert!(buffers.total.free() < FREE && buffers.page(FREE).is_none());
        assert!(buffers.total.buffer.available_permits() >= 8 * MB, "what's kept for files is");
        assert_eq!(size(&fill(&buffers.response(buffers.share("project:next"), 8 * MB))), FREE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_past_its_part_goes_on_as_its_visitor_takes_it() {
        let buffers = buffers(512 * MB);
        let response = buffers.response(buffers.share("project:1"), 8 * MB);
        let mut held = fill(&response);
        let waits = { let r = response.clone(); tokio::spawn(async move { r.hold(FRAME, None).await.unwrap() }) };
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!waits.is_finished(), "nobody took any");
        held.pop();
        let more = tokio::time::timeout(Duration::from_millis(1), waits).await.expect("at once").unwrap();
        assert_eq!(more.len, FRAME);
        // One frame larger than all it may hold still goes, once nothing of it waits.
        drop((held, more));
        assert!(response.try_hold(9 * MB).is_some());
        // However small they are, so many frames.
        let _small: Vec<Held> = std::iter::from_fn(|| response.try_hold(1)).collect();
        assert_eq!(_small.len(), FRAMES);
    }

    #[tokio::test(start_paused = true)]
    async fn one_owners_uploads_wait_for_their_own() {
        let buffers = buffers(64 * MB);
        let second = Duration::from_secs(1);
        let mut uploads = Vec::new();
        loop {
            let mut upload = buffers.upload("project:1");
            // In frames, the first of them free.
            let mut whole = true;
            for _ in 0..MB / FRAME {
                whole = whole && upload.hold(FRAME, second).await;
            }
            if !whole {
                break;
            }
            uploads.push(upload);
        }
        assert!((17..=19).contains(&uploads.len()), "a third: {}", uploads.len());
        assert!(buffers.upload("project:1").hold(FREE, Duration::ZERO).await, "a small one goes");
        assert!(buffers.upload("project:2").hold(4 * MB, Duration::ZERO).await, "another's doesn't wait");
        uploads.pop();
        assert!(buffers.upload("project:1").hold(MB, Duration::ZERO).await, "one went");
        assert!(size(&fill(&buffers.response(buffers.share("project:1"), 2 * MB))) == 2 * MB, "its responses have a part of their own");
        let share = uploads[0].share.clone();
        assert_eq!(share.held.load(Ordering::Relaxed), uploads.len() * MB);
        drop(uploads);
        assert_eq!((share.held.load(Ordering::Relaxed), buffers.total.buffer.available_permits()), (0, 64 * MB));
    }

    /// A response whose visitor takes a frame every `every`, for as long as it isn't ended.
    fn downloads(buffers: &Buffers, unread: &Arc<Unread>, owner: &str, every: Option<Duration>) -> tokio::task::JoinHandle<()> {
        let (response, unread) = (buffers.response(buffers.share(owner), MB), unread.clone());
        tokio::spawn(async move {
            let mut held = std::collections::VecDeque::from(fill(&response));
            loop {
                let more = response.hold(FRAME, Some(&unread));
                tokio::pin!(more);
                let more = loop {
                    tokio::select! {
                        more = &mut more => break more,
                        () = async { match every { Some(every) => tokio::time::sleep(every).await, None => std::future::pending().await } } => drop(held.pop_front()),
                    }
                };
                match more {
                    Some(more) => held.push_back(more),
                    None => return,
                }
            }
        })
    }

    #[tokio::test(start_paused = true)]
    async fn with_too_many_left_unread_on_a_link_only_stopped_visitors_end() {
        let buffers = buffers(512 * MB);
        let unread = Unread::new(8, 4);
        let running = |all: &[tokio::task::JoinHandle<()>]| all.iter().filter(|d| !d.is_finished()).count();
        // Readers who are behind but reading, however many, stay: here 160 KB a second each.
        let readers: Vec<_> = (0..20).map(|_| downloads(&buffers, &unread, "project:1", Some(Duration::from_millis(100)))).collect();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(running(&readers), 20);
        for reader in &readers {
            reader.abort();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(unread.waiting.lock().unwrap().is_empty());
        // One owner's stopped ones: four may stay for as long as they like.
        let stopped: Vec<_> = (0..10).map(|_| downloads(&buffers, &unread, "project:1", None)).collect();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(running(&stopped), 10, "not before their pace is known");
        tokio::time::sleep(Duration::from_secs(25)).await;
        assert_eq!(running(&stopped), 4);
        // Others fill the link: the owner with the most loses one at a time, never one of a few.
        let others: Vec<_> = (2..8).map(|project| downloads(&buffers, &unread, &format!("project:{project}"), None)).collect();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!((running(&stopped), running(&others)), (2, 6));
    }

    /// A visitor who read fast and then stopped is seen as stopped.
    #[tokio::test(start_paused = true)]
    async fn a_pace_is_the_latest() {
        let buffers = buffers(512 * MB);
        let unread = Unread::new(8, 0);
        let response = buffers.response(buffers.share("project:1"), MB);
        let mut left = unread.leave(&response);
        for _ in 0..100 {
            tokio::time::advance(Duration::from_millis(150)).await;
            drop(response.try_hold(MB));
            left.time();
        }
        assert!(!left.ends());
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!left.ends());
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(left.ends());
        assert!(unread.waiting.lock().unwrap().is_empty());
    }
}
