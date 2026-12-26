//! WebSockets between the router and a worker: what both sides share.
//!
//! The router takes a visitor's upgrade (an HTTP/1.1 `Upgrade: websocket`, or an HTTP/2 extended
//! CONNECT, RFC 8441) and sends each socket to a worker as one extended CONNECT stream on the
//! worker's tunnel. The runtime opens a connection of its own to the app for it and asks the app to
//! upgrade, as a browser would. Once both sides are open, the bytes go through as they are, both
//! ways: frames, masks and compression are the visitor's and the app's.
//!
//! Bytes move with [`pump`]. A side that is an HTTP/2 stream is drained: HTTP/2 counts the small
//! DATA frames a connection holds unread, and a connection holding too many is closed with every
//! stream on it (h2's `too_many_data_frames`), so a socket whose reader stalls must never leave
//! many small frames unread on a shared connection. What can't be written on yet waits in the pump.
//! Large reads are held up to a high water mark ([`Source::Stream`]): past it the stream is left
//! unread until the writer catches up, and HTTP/2's flow control holds the sender back, so a big
//! message reaches a slow reader whole. A stream left unread keeps its share of the connection's
//! window, which every stream on that connection shares, so the router holds far more for a slow
//! visitor than the runtime does for a slow app. Even then it's looked at every [`PEEK`]: small
//! frames behind the large ones are drained as ever, so they never pile up unread. Small reads are
//! held up to [`DRAIN_CAP`] past the high water mark. Past that, or when a side takes nothing for
//! [`STALL`], that socket alone ends.
//!
//! Waiting bytes past a socket's first [`OWN_HOLD`] are counted against [`Room`]s: the router's
//! are one per project and one for the process, so one app's stalled sockets can fill their own
//! share, never another project's. A socket whose own share is full ends; one that finds only the
//! shared room full waits at its own hold, unless its reads are small. A side that is a plain connection (the visitor's HTTP/1.1 one,
//! the app's) is read only as fast as the other side takes its bytes, as TCP itself would.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, watch};

/// The `:protocol` of an extended CONNECT that carries a WebSocket.
pub const PROTOCOL: &str = "websocket";
/// RFC 6455's GUID, appended to `Sec-WebSocket-Key` for `Sec-WebSocket-Accept`.
pub const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// The status of an app's answer to an upgrade that didn't open a socket, when it's a 2xx: on the
/// tunnel's CONNECT stream a 2xx is the socket opening (RFC 8441), and HTTP/2 libraries treat it
/// as such, so the runtime sends a 502 with the app's own status here, and the router puts it back.
/// The runtime always takes an app's own header of this name off first.
pub const ANSWER_STATUS: &str = "x-forkrail-answer-status";
/// Most sockets a worker takes at once: each costs one file descriptor in the runtime and one in
/// the app, of Lambda's 1,024 per process, besides what the app opens itself.
pub const MAX_PER_WORKER: usize = 500;
/// Bytes a socket may hold from an HTTP/2 side for a reader that isn't keeping up, past its high
/// water mark, when they come in small reads (large ones stop at the mark).
pub const DRAIN_CAP: usize = 4 << 20;
/// What one socket may hold past a room others share that is full, counted in its own room and
/// that room's overdraft (`Room::with_overdraft`): a reader that keeps up is back under `OWN_HOLD`
/// long before. Past it, the socket ends (tested on the Mac 2026-12-23: without it, a visitor taking
/// a byte now and then held 48 MB in 10 minutes, in no room at all).
pub const OWE_CAP: usize = 256 << 10;
/// How often a stream left unread is read once anyway: small frames that came behind its large
/// ones count against h2's budget for the whole connection while they wait unread (tested on the
/// Mac 2026-12-23: three paused sockets sent a 60-byte message every millisecond ended their
/// tunnel's connection, `too_many_data_frames`, in 19 s).
pub const PEEK: Duration = Duration::from_millis(100);
/// A high water mark for [`Source::Stream`] where the writer is the app: an app that isn't reading
/// its socket is busy, and the little the runtime holds for it keeps its memory for the app.
pub const HIGH_WATER: usize = 256 << 10;
/// Waiting bytes each socket holds of its own, before any `Room`: a socket that keeps up never ends
/// because other sockets filled the rooms.
pub const OWN_HOLD: usize = 16 << 10;
/// A writer with bytes waiting that takes none of them for this long has stopped reading.
pub const STALL: Duration = Duration::from_secs(60);
/// Reads shorter than this are what h2's small-frame budget counts (its
/// `DEFAULT_DATA_FRAME_OVERHEAD_THRESHOLD`): such a side is never left unread.
const SMALL_READ: usize = 256;
/// What a pump reads at once, and holds from a plain connection before it waits for the writer.
const CHUNK: usize = 8 << 10;
/// A pump's buffer is let go once it's empty and its allocation is past this: an idle socket keeps
/// no more than its own hold, which the router's seat for it covers (bytes waiting past `OWN_HOLD`
/// are the rooms').
const KEEP_CAPACITY: usize = OWN_HOLD;

/// Whether `value` (a `Connection` or `Upgrade` header's) names `token` among its comma-separated
/// parts, as HTTP compares them: without case.
pub fn names(value: &[u8], token: &str) -> bool {
    value.split(|b| *b == b',').any(|part| part.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
}

/// Bytes waiting in sockets' pumps, against a total for the whole process.
pub struct Room {
    free: Semaphore,
    /// For bytes held over past it when it was full (`Hold::owe`): only a room that others share,
    /// the last of a socket's, has any.
    over: Semaphore,
}

impl Room {
    pub fn new(bytes: usize) -> Arc<Self> {
        Self::with_overdraft(bytes, 0)
    }

    /// A room that others share, which holds `over` more over all its sockets past it when it's
    /// full: what they hold over is counted in their own rooms, but those are one per project.
    pub fn with_overdraft(bytes: usize, over: usize) -> Arc<Self> {
        let permits = |n: usize| Semaphore::new(n.min(Semaphore::MAX_PERMITS));
        Arc::new(Self { free: permits(bytes), over: permits(over) })
    }

    fn take_over(&self, n: usize) -> bool {
        match u32::try_from(n).ok().and_then(|n| self.over.try_acquire_many(n).ok()) {
            Some(permit) => {
                permit.forget();
                true
            }
            None => false,
        }
    }

    fn give_over(&self, n: usize) {
        if n > 0 {
            self.over.add_permits(n);
        }
    }

    fn take(&self, n: usize) -> bool {
        match u32::try_from(n).ok().and_then(|n| self.free.try_acquire_many(n).ok()) {
            Some(permit) => {
                permit.forget();
                true
            }
            None => false,
        }
    }

    fn give(&self, n: usize) {
        if n > 0 {
            self.free.add_permits(n);
        }
    }

    /// `n` bytes from every one of `rooms`, or from none: then which of them was full.
    fn take_all(rooms: &[&Room], n: usize) -> Result<(), usize> {
        for (i, room) in rooms.iter().enumerate() {
            if !room.take(n) {
                Self::give_all(&rooms[..i], n);
                return Err(i);
            }
        }
        Ok(())
    }

    fn give_all(rooms: &[&Room], n: usize) {
        for room in rooms {
            room.give(n);
        }
    }
}

/// How a pump ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// Its reader ended (and the writer was shut down after the last byte), or, after a close it
    /// sent itself, the peer's close came back.
    Done,
    /// Reading or writing failed.
    Failed,
    /// Its reader is an HTTP/2 stream and its writer fell too far behind (`DRAIN_CAP`, or its own
    /// `Room` full, or a shared one for small reads), or a writer with bytes waiting took none for
    /// `STALL`.
    Behind,
    /// Told to stop (`Signal::stop`).
    Stopped,
}

/// What a socket's keeper asks of its pumps. Each pump acts on a change once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Signal {
    /// Sent a ping (the pump toward the visitor), one per increment.
    pub pings: u32,
    /// Close the socket: a close frame (`Framing::close_frame`) at the next frame boundary, then
    /// what comes from the reader is dropped until the peer's close or the reader's end.
    pub close: bool,
    /// End now.
    pub stop: bool,
}

/// What a pump knows of the frames it carries, and puts in among them (the router's pumps). The
/// runtime's carry bytes only (`Plain`).
pub trait Frames: Send {
    /// Bytes as they're queued, in order.
    fn seen(&mut self, bytes: &[u8]);
    /// A frame to put in now, if one is wanted and the queue is at a frame's end.
    fn insert(&mut self, signal: &Signal, last: &mut Signal) -> Option<Vec<u8>>;
    /// It sent a close of its own: drop what the reader sends from now on.
    fn closing(&self) -> bool;
    /// After its own close: the peer's close has come back whole.
    fn answered(&self) -> bool;
    /// The reader ended (or failed) with everything written: a last frame to write before the
    /// writer is shut, if one is wanted. Asked until it says None.
    fn last_words(&mut self) -> Option<Vec<u8>> {
        None
    }
}

/// No frames: bytes through as they are.
pub struct Plain;

impl Frames for Plain {
    fn seen(&mut self, _: &[u8]) {}
    fn insert(&mut self, _: &Signal, _: &mut Signal) -> Option<Vec<u8>> {
        None
    }
    fn closing(&self) -> bool {
        false
    }
    fn answered(&self) -> bool {
        false
    }
}

/// When anything last went either way on a socket, for its keeper's pings.
#[derive(Default)]
pub struct Activity {
    started: Option<Instant>,
    last_ms: AtomicU64,
}

impl Activity {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { started: Some(Instant::now()), last_ms: AtomicU64::new(0) })
    }

    fn touch(&self) {
        if let Some(started) = self.started {
            self.last_ms.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    /// How long since anything went either way.
    pub fn quiet(&self) -> std::time::Duration {
        let Some(started) = self.started else { return std::time::Duration::ZERO };
        let last = std::time::Duration::from_millis(self.last_ms.load(Ordering::Relaxed));
        started.elapsed().saturating_sub(last)
    }
}

/// What a pump reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A plain connection: read only as fast as the writer takes its bytes.
    Plain,
    /// An HTTP/2 stream: read whenever it has bytes, up to `high_water` waiting from large reads
    /// (and `DRAIN_CAP` more from small ones), and what waits past `OWN_HOLD` is counted in the
    /// rooms, the first of which is the socket's own share.
    Stream { high_water: usize },
}

/// Move bytes from `from` to `to` until `from` ends (then `to` is shut down once everything is
/// written), either fails, or `signal` says to stop. How `from` is read is `source`'s. Returns how
/// it ended and the bytes it moved.
pub async fn pump<R, W, F>(from: &mut R, to: &mut W, source: Source, rooms: &[&Room], frames: &mut F, mut signal: watch::Receiver<Signal>, activity: &Activity) -> (End, u64)
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
    F: Frames + ?Sized,
{
    let (drain, high_water) = match source {
        Source::Plain => (false, usize::MAX),
        Source::Stream { high_water } => (true, high_water.max(2 * CHUNK)),
    };
    let mut queue = BytesMut::new();
    // What's waiting of the reader's bytes, and what of that is counted in `rooms`: given back
    // however the pump ends, its future dropped before it returns included.
    let mut held = Held { hold: Hold::default(), rooms };
    let hold = &mut held.hold;
    let mut moved = 0u64;
    let mut chunk = [0u8; CHUNK];
    let mut last = *signal.borrow_and_update();
    let mut reading = true;
    // The reader failed (not a plain end): what's queued still goes, then `Failed`, the writer left
    // open for its keeper to end (`Way::last_close`).
    let mut read_failed = false;
    // A drained side not read for now: large reads past `high_water`, or the rooms full.
    let mut paused: Option<Pause> = None;
    // While paused: read anyway, to drain small frames. Until a large read, then again at `peek_at`.
    let mut peeking = false;
    let mut peek_at = tokio::time::Instant::now();
    // Written, but the writer may still hold it: TLS takes up to 64 KB for a peer that reads nothing,
    // and only its flush waits for the peer. Never waited for on its own: the reader is read
    // meanwhile, or a visitor who stops reading leaves the worker's stream, and its share of the
    // tunnel's window, unread.
    let mut flushing = false;
    // When the writer last took anything, or there was nothing for it to take.
    let mut progress = tokio::time::Instant::now();
    let end = loop {
        let now = *signal.borrow();
        if now.stop {
            break End::Stopped;
        }
        if let Some(frame) = frames.insert(&now, &mut last) {
            queue.extend_from_slice(&frame);
        }
        if frames.answered() {
            // Our close and the peer's answer: what's queued (our close among it) goes, then the end.
            match unless_stopped(&mut signal, write_out(to, &mut queue, hold, rooms, activity)).await {
                None => break End::Stopped,
                Some(Err(_)) => break End::Failed,
                Some(Ok(())) => {}
            }
            let _ = unless_stopped(&mut signal, to.shutdown()).await;
            break End::Done;
        }
        // After a failed read, what the writer still holds goes first too: nothing shuts it down here.
        if !reading && queue.is_empty() && !(read_failed && flushing) {
            if let Some(frame) = frames.last_words() {
                queue.extend_from_slice(&frame);
                continue;
            }
            if read_failed {
                break End::Failed;
            }
            let _ = unless_stopped(&mut signal, to.shutdown()).await;
            break End::Done;
        }
        paused = paused.filter(|why| match why {
            Pause::High => queue.len() >= high_water / 2,
            // Read again once the socket's own hold covers what waits: no room is needed for it.
            Pause::Room => hold.waiting > OWN_HOLD - CHUNK,
        });
        if paused.is_none() {
            peeking = false;
        }
        if queue.is_empty() && !flushing {
            progress = tokio::time::Instant::now();
        }
        // After our close the reader's bytes are only looked at, never held: it's always read.
        let room_to_read = reading && (frames.closing() || if drain { paused.is_none() || peeking } else { queue.len() < CHUNK });
        let stalls_at = progress + STALL;
        tokio::select! {
            biased;
            changed = signal.changed() => {
                if changed.is_err() {
                    break End::Stopped;
                }
            }
            // Writing first: a reader that always has more must never keep the writer from its turn.
            wrote = write_or_flush(to, &queue), if !queue.is_empty() || flushing => match wrote {
                Ok(0) if queue.is_empty() => flushing = false,
                Ok(0) | Err(_) => break End::Failed,
                Ok(n) => {
                    activity.touch();
                    progress = tokio::time::Instant::now();
                    moved += n as u64;
                    queue.advance(n);
                    hold.sent(n, rooms);
                    if queue.is_empty() {
                        flushing = true;
                        let_go_if_grown(&mut queue);
                    }
                }
            },
            read = from.read(&mut chunk), if room_to_read => match read {
                Ok(0) => reading = false,
                Ok(n) => {
                    activity.touch();
                    if frames.closing() {
                        // After our close: the peer's frames are only looked at for its answer.
                        frames.seen(&chunk[..n]);
                        continue;
                    }
                    if drain {
                        let small = n < SMALL_READ;
                        let was_paused = paused.is_some();
                        if was_paused && !small {
                            // A large one: held (the rooms count it), and the stream waits again.
                            peeking = false;
                            peek_at = tokio::time::Instant::now() + PEEK;
                        }
                        if small && queue.len() + n > high_water.saturating_add(DRAIN_CAP) {
                            break End::Behind;
                        }
                        match hold.add(n, rooms) {
                            Ok(()) => {
                                if !small && queue.len() + n >= high_water {
                                    paused = Some(Pause::High);
                                }
                            }
                            // Its own share is full: this socket is the one too far behind.
                            Err(0) => break End::Behind,
                            // Only a room others share is full. Small reads can't be left unread.
                            Err(_) if small => break End::Behind,
                            // Large ones wait, held over in the socket's own room, up to `OWE_CAP`.
                            Err(_) => {
                                if !hold.owe(n, rooms) {
                                    break End::Behind;
                                }
                                paused = Some(Pause::Room);
                            }
                        }
                        if !was_paused && paused.is_some() {
                            peeking = false;
                            peek_at = tokio::time::Instant::now() + PEEK;
                        }
                    }
                    frames.seen(&chunk[..n]);
                    queue.extend_from_slice(&chunk[..n]);
                }
                // A TLS peer gone without its close_notify, as an edge ends a connection: the
                // end of input, as a plain one's.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => reading = false,
                Err(_) => {
                    reading = false;
                    read_failed = true;
                }
            },
            () = tokio::time::sleep_until(peek_at), if paused.is_some() && !peeking && reading => peeking = true,
            () = tokio::time::sleep_until(stalls_at), if drain && (flushing || !queue.is_empty()) => break End::Behind,
            // What's left after a failed read waits no longer than a stall either.
            () = tokio::time::sleep_until(stalls_at), if read_failed && !drain && (flushing || !queue.is_empty()) => break End::Failed,
        }
    };
    drop(held);
    (end, moved)
}

/// An empty `queue` whose allocation grew past `KEEP_CAPACITY` is let go. `capacity()` alone can't
/// tell: it counts only what's past the bytes already written, so a buffer that held 16 MB for a
/// slow visitor reads as nearly full once they're all written, and would stay allocated, counted
/// in no room, for as long as its socket is quiet.
fn let_go_if_grown(queue: &mut BytesMut) {
    debug_assert!(queue.is_empty());
    // On an empty buffer this moves its start back to the allocation's (no copy, no allocation), so
    // it holds `KEEP_CAPACITY + 1` more exactly when its allocation is bigger than `KEEP_CAPACITY`.
    if queue.try_reclaim(KEEP_CAPACITY + 1) {
        *queue = BytesMut::new();
    }
}

/// Why a drained side isn't read for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pause {
    /// Its large reads reached the high water mark.
    High,
    /// A room others share had no room for a large read.
    Room,
}

/// A pump's waiting bytes from its reader, and what of them is counted in its rooms.
#[derive(Debug, Default)]
struct Hold {
    /// The reader's bytes still waiting (not the frames put in among them).
    waiting: usize,
    /// Of those, counted in every room.
    counted: usize,
    /// Of those, held over though a room others share was full: counted in the socket's own room
    /// (the first) only, and first to be paid off.
    owed: usize,
}

impl Hold {
    /// `n` more bytes waiting, unless one of the rooms hasn't room for what's past `OWN_HOLD`:
    /// then which.
    fn add(&mut self, n: usize, rooms: &[&Room]) -> Result<(), usize> {
        let need = (self.waiting + n).saturating_sub(OWN_HOLD).saturating_sub(self.counted + self.owed);
        if need > 0 {
            Room::take_all(rooms, need)?;
        }
        self.counted += need;
        self.waiting += n;
        Ok(())
    }

    /// `n` bytes held over though a room others share is full (a large read already made),
    /// counted in the socket's own room and in the shared room's overdraft: false if either is
    /// full too, or the socket owes `OWE_CAP`.
    fn owe(&mut self, n: usize, rooms: &[&Room]) -> bool {
        let need = (self.waiting + n).saturating_sub(OWN_HOLD).saturating_sub(self.counted + self.owed);
        if need > 0 {
            if self.owed + need > OWE_CAP {
                return false;
            }
            let Some(own) = rooms.first() else { return false };
            if !own.take(need) {
                return false;
            }
            if let Some(shared) = Self::shared(rooms)
                && !shared.take_over(need)
            {
                own.give(need);
                return false;
            }
        }
        self.owed += need;
        self.waiting += n;
        true
    }

    /// The room others share whose overdraft owed bytes count in: the last, if it isn't the own.
    fn shared<'a>(rooms: &[&'a Room]) -> Option<&'a Room> {
        if rooms.len() > 1 { rooms.last().copied() } else { None }
    }

    /// `n` owed bytes paid off.
    fn repay(n: usize, rooms: &[&Room]) {
        if let Some(own) = rooms.first() {
            own.give(n);
        }
        if let Some(shared) = Self::shared(rooms) {
            shared.give_over(n);
        }
    }

    /// `n` bytes written (some may be frames put in, which were never counted).
    fn sent(&mut self, n: usize, rooms: &[&Room]) {
        self.waiting = self.waiting.saturating_sub(n);
        let keep = self.waiting.saturating_sub(OWN_HOLD);
        let paid = self.owed.min((self.counted + self.owed).saturating_sub(keep));
        self.owed -= paid;
        Self::repay(paid, rooms);
        let back = self.counted.saturating_sub(keep.saturating_sub(self.owed));
        self.counted -= back;
        Room::give_all(rooms, back);
    }

    fn release(&mut self, rooms: &[&Room]) {
        Room::give_all(rooms, self.counted);
        Self::repay(self.owed, rooms);
        *self = Self::default();
    }
}

/// A pump's `Hold`, given back to its rooms when it drops: a pump whose future is dropped before it
/// returns (the runtime's other way, once one way has failed) never keeps its bytes counted.
struct Held<'r, 'a> {
    hold: Hold,
    rooms: &'r [&'a Room],
}

impl Drop for Held<'_, '_> {
    fn drop(&mut self) {
        self.hold.release(self.rooms);
    }
}

/// `work`, unless `signal` says to stop first: a writer that takes nothing never holds a pump past
/// its stop.
async fn unless_stopped<T>(signal: &mut watch::Receiver<Signal>, work: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = signal.wait_for(|s| s.stop) => None,
        done = work => Some(done),
    }
}

/// The next of `queue` written, or with nothing queued what `to` holds flushed (0). Either may be
/// dropped before it's done: nothing is lost, and the next call goes on from there.
async fn write_or_flush<W: AsyncWrite + Unpin + ?Sized>(to: &mut W, queue: &[u8]) -> std::io::Result<usize> {
    if queue.is_empty() { to.flush().await.map(|()| 0) } else { to.write(queue).await }
}

/// Write all of `queue` to `to`.
async fn write_out<W: AsyncWrite + Unpin + ?Sized>(to: &mut W, queue: &mut BytesMut, hold: &mut Hold, rooms: &[&Room], activity: &Activity) -> std::io::Result<()> {
    while !queue.is_empty() {
        let n = to.write(queue).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        activity.touch();
        queue.advance(n);
        hold.sent(n, rooms);
    }
    to.flush().await
}

/// RFC 6455's status code for a close the server makes because it's restarting: the client may
/// connect again (after a random delay, the registry says), and lands on another instance.
pub const CLOSE_RESTART: u16 = 1012;

/// Where a stream of WebSocket frames is, frame by frame, as one side sends them; and the frames
/// the router puts in among them: pings to the visitor, and a close to each side. Only lengths are
/// read, never payloads: masks, compression and fragments are the two ends' business.
#[derive(Debug)]
pub struct Framing {
    /// The frames go to the app: a frame put in is masked, as a client's must be.
    to_app: bool,
    header: [u8; 14],
    /// Header bytes read of the frame being read; zero at a frame boundary.
    have: usize,
    /// How long its header is, once its first two bytes are in.
    need: usize,
    /// Payload bytes left of the current frame.
    left: u64,
    /// The opcode of the frame whose payload is going by.
    opcode: u8,
    /// Something that isn't frames went by: nothing is put in from then on.
    broken: bool,
    /// The sender's close went by: nothing more is put in.
    closed: bool,
    /// The router sent its own close this way.
    sent_close: bool,
    /// After `sent_close`: the peer's close has come back whole (looked at on the other way's
    /// framing, which `seen` is then called on).
    answered: bool,
    pending_ping: bool,
}

impl Framing {
    pub fn new(to_app: bool) -> Self {
        Self { to_app, header: [0; 14], have: 0, need: 2, left: 0, opcode: 0, broken: false, closed: false, sent_close: false, answered: false, pending_ping: false }
    }

    fn at_boundary(&self) -> bool {
        self.have == 0 && self.left == 0
    }

    fn frame(&self, opcode: u8, payload: &[u8]) -> Vec<u8> {
        debug_assert!(payload.len() <= 125);
        let mut frame = vec![0x80 | opcode];
        if self.to_app {
            let mut mask = [0u8; 4];
            getrandom::fill(&mut mask).expect("OS random source unavailable");
            frame.push(0x80 | payload.len() as u8);
            frame.extend_from_slice(&mask);
            frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        } else {
            frame.push(payload.len() as u8);
            frame.extend_from_slice(payload);
        }
        frame
    }

    /// A close with `code`, as this side's frames must be (masked toward the app).
    pub fn close_frame(&self, code: u16) -> Vec<u8> {
        self.frame(0x8, &code.to_be_bytes())
    }

    /// A ping with no payload.
    pub fn ping_frame(&self) -> Vec<u8> {
        self.frame(0x9, &[])
    }

    /// Whether a close went by from this side's sender.
    pub fn closed(&self) -> bool {
        self.closed
    }

    fn header_len(first_two: [u8; 2]) -> usize {
        let len7 = first_two[1] & 0x7f;
        let masked = first_two[1] & 0x80 != 0;
        2 + match len7 {
            126 => 2,
            127 => 8,
            _ => 0,
        } + if masked { 4 } else { 0 }
    }

    /// Read `bytes` as the sender sent them.
    pub fn read(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && !self.broken {
            if self.left > 0 {
                let n = (self.left.min(bytes.len() as u64)) as usize;
                self.left -= n as u64;
                bytes = &bytes[n..];
                if self.left == 0 {
                    self.frame_ended();
                }
                continue;
            }
            // A header, a byte at a time until its length is known, then the rest.
            let take = (self.need - self.have).min(bytes.len());
            self.header[self.have..self.have + take].copy_from_slice(&bytes[..take]);
            self.have += take;
            bytes = &bytes[take..];
            if self.have == 2 && self.need == 2 {
                self.need = Self::header_len([self.header[0], self.header[1]]);
                if self.need > 2 {
                    continue;
                }
            }
            if self.have < self.need {
                continue;
            }
            let len7 = self.header[1] & 0x7f;
            let len = match len7 {
                126 => u64::from(u16::from_be_bytes([self.header[2], self.header[3]])),
                127 => u64::from_be_bytes(self.header[2..10].try_into().expect("eight bytes")),
                n => u64::from(n),
            };
            self.opcode = self.header[0] & 0x0f;
            // RFC 6455: the length's top bit is zero; control frames carry at most 125 bytes.
            if len >> 63 != 0 || (self.opcode >= 0x8 && len > 125) {
                self.broken = true;
                return;
            }
            if self.opcode == 0x8 {
                self.closed = true;
            }
            self.have = 0;
            self.need = 2;
            self.left = len;
            if len == 0 {
                self.frame_ended();
            }
        }
    }

    fn frame_ended(&mut self) {
        if self.opcode == 0x8 && self.sent_close {
            self.answered = true;
        }
        self.opcode = 0;
    }

    /// Ask for a ping at the next frame boundary.
    pub fn want_ping(&mut self) {
        self.pending_ping = true;
    }

    /// The frame to put in now, if any: a close when asked (and none went by yet), else a ping.
    fn take(&mut self, close: bool) -> Option<Vec<u8>> {
        if self.broken || self.closed || self.sent_close || !self.at_boundary() {
            return None;
        }
        if close {
            self.sent_close = true;
            self.pending_ping = false;
            return Some(self.close_frame(CLOSE_RESTART));
        }
        if std::mem::take(&mut self.pending_ping) {
            return Some(self.ping_frame());
        }
        None
    }
}

/// One way of a socket at the router, as its pump sees it: the frames its reader sends, and
/// whether the other way's sender has closed. A close is put in only while neither side has sent
/// one: once either has, the two ends close by themselves, through.
pub struct Way {
    framing: Framing,
    own_closed: Arc<AtomicBool>,
    other_closed: Arc<AtomicBool>,
    /// Whether to close this way (1012) when its sender's side ends without a close of its own.
    close_at_end: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Way {
    /// The two ways of a socket: toward the visitor (the app's frames, what's put in unmasked) and
    /// toward the app (the visitor's frames, what's put in masked).
    pub fn pair() -> (Way, Way) {
        let (app_closed, visitor_closed) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let to_visitor = Way { framing: Framing::new(false), own_closed: app_closed.clone(), other_closed: visitor_closed.clone(), close_at_end: None };
        let to_app = Way { framing: Framing::new(true), own_closed: visitor_closed, other_closed: app_closed, close_at_end: None };
        (to_visitor, to_app)
    }

    /// Whether the router put a close in this way.
    pub fn sent_close(&self) -> bool {
        self.framing.sent_close
    }

    /// Whether this way's sender sent its close.
    pub fn sender_closed(&self) -> bool {
        self.framing.closed
    }

    /// When its sender's side ends without a close of its own and `when` says so, this way gets
    /// the router's close (1012) before it's shut, if one may go: no close went either way and
    /// what went ended at a frame's end.
    pub fn close_at_end(&mut self, when: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.close_at_end = Some(when);
    }
}

impl Frames for Way {
    fn seen(&mut self, bytes: &[u8]) {
        self.framing.read(bytes);
        if self.framing.closed {
            self.own_closed.store(true, Ordering::Relaxed);
        }
    }

    fn insert(&mut self, signal: &Signal, last: &mut Signal) -> Option<Vec<u8>> {
        if signal.pings != last.pings {
            last.pings = signal.pings;
            if !last.close {
                self.framing.want_ping();
            }
        }
        last.close |= signal.close;
        let close = last.close && !self.other_closed.load(Ordering::Relaxed);
        if last.close && !close {
            return None;
        }
        self.framing.take(close)
    }

    fn closing(&self) -> bool {
        self.framing.sent_close
    }

    fn answered(&self) -> bool {
        self.framing.answered
    }

    fn last_words(&mut self) -> Option<Vec<u8>> {
        let when = self.close_at_end.as_ref()?;
        if self.other_closed.load(Ordering::Relaxed) || !when() {
            return None;
        }
        self.framing.take(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(opcode: u8, masked: bool, payload_len: usize) -> Vec<u8> {
        let mut f = vec![0x80 | opcode];
        let mask_bit = if masked { 0x80 } else { 0 };
        match payload_len {
            0..=125 => f.push(mask_bit | payload_len as u8),
            126..=0xffff => {
                f.push(mask_bit | 126);
                f.extend_from_slice(&(payload_len as u16).to_be_bytes());
            }
            _ => {
                f.push(mask_bit | 127);
                f.extend_from_slice(&(payload_len as u64).to_be_bytes());
            }
        }
        if masked {
            f.extend_from_slice(&[1, 2, 3, 4]);
        }
        f.extend(std::iter::repeat_n(b'x', payload_len));
        f
    }

    #[test]
    fn frames_are_followed_across_any_split() {
        let mut stream = Vec::new();
        for (opcode, len) in [(0x1, 5), (0x2, 200), (0x2, 70_000), (0x9, 0), (0x1, 0), (0x2, 125), (0x2, 126)] {
            stream.extend(frame(opcode, true, len));
        }
        for step in [1, 2, 3, 7, 13, 4096, stream.len()] {
            let mut f = Framing::new(false);
            for piece in stream.chunks(step) {
                f.read(piece);
            }
            assert!(f.at_boundary() && !f.broken && !f.closed, "split by {step}");
            // Half a frame in: not a boundary, so nothing is put in.
            let mut f = Framing::new(false);
            f.read(&stream[..stream.len() - 3]);
            assert!(!f.at_boundary());
            assert_eq!(f.take(true), None);
        }
    }

    #[test]
    fn a_close_goes_in_only_at_a_boundary_and_only_once() {
        let mut f = Framing::new(false);
        let text = frame(0x1, false, 10);
        f.read(&text[..4]);
        assert_eq!(f.take(true), None);
        f.read(&text[4..]);
        let close = f.take(true).expect("at a boundary");
        assert_eq!(close, vec![0x88, 0x02, 0x03, 0xf4]);
        assert_eq!(f.take(true), None);
        // Toward the app it's masked: the code reads back under the mask.
        let to_app = Framing::new(true).close_frame(CLOSE_RESTART);
        assert_eq!((to_app[0], to_app[1]), (0x88, 0x82));
        let mask = &to_app[2..6];
        assert_eq!([to_app[6] ^ mask[0], to_app[7] ^ mask[1]], [0x03, 0xf4]);
    }

    #[test]
    fn nothing_goes_in_after_the_senders_own_close_or_into_what_isnt_frames() {
        let mut f = Framing::new(false);
        f.read(&frame(0x8, false, 2));
        assert!(f.closed());
        assert_eq!(f.take(true), None);
        let mut f = Framing::new(false);
        f.want_ping();
        f.read(b"HTTP/1.1 200 OK\r\n");
        assert_eq!(f.take(false), None, "an over-long control frame or bad length stops it: {f:?}");
        // A ping comes once per ask.
        let mut f = Framing::new(false);
        f.want_ping();
        assert_eq!(f.take(false), Some(vec![0x89, 0x00]));
        assert_eq!(f.take(false), None);
    }

    #[test]
    fn the_peers_answer_to_our_close_is_seen() {
        let mut f = Framing::new(false);
        f.sent_close = true;
        let answer = frame(0x8, true, 2);
        f.read(&answer[..5]);
        assert!(!f.answered);
        f.read(&answer[5..]);
        assert!(f.answered);
    }

    #[test]
    fn upgrade_tokens_are_read_as_http_lists() {
        assert!(names(b"keep-alive, Upgrade", "upgrade"));
        assert!(names(b"WebSocket", "websocket"));
        assert!(!names(b"upgrades", "upgrade"));
    }

    /// A reader that hands out `data` `piece` bytes at a time, then has nothing more (never ends).
    struct Pieces {
        data: Vec<u8>,
        at: usize,
        piece: usize,
    }

    impl AsyncRead for Pieces {
        fn poll_read(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
            if self.at == self.data.len() {
                return std::task::Poll::Pending;
            }
            let n = self.piece.min(self.data.len() - self.at).min(buf.remaining());
            let at = self.at;
            buf.put_slice(&self.data[at..at + n]);
            self.at += n;
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Its bytes, then an error of `kind` (a TLS peer gone without close_notify: UnexpectedEof).
    struct ThenError {
        data: Vec<u8>,
        kind: std::io::ErrorKind,
    }

    impl AsyncRead for ThenError {
        fn poll_read(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
            if self.data.is_empty() {
                return std::task::Poll::Ready(Err(std::io::Error::new(self.kind, "gone")));
            }
            let n = self.data.len().min(buf.remaining());
            buf.put_slice(&self.data[..n]);
            self.data.drain(..n);
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A reader that ends without TLS's close_notify (as an edge closes) ends the pump as a plain
    /// end does; one that fails ends it `Failed`; either way what it sent before goes on whole.
    #[tokio::test]
    async fn a_reader_gone_without_close_notify_ends_as_a_plain_end_and_its_bytes_go_on() {
        for (kind, want) in [(std::io::ErrorKind::UnexpectedEof, End::Done), (std::io::ErrorKind::ConnectionReset, End::Failed)] {
            let mut from = ThenError { data: vec![7u8; 100_000], kind };
            let (mut to, mut visitor) = tokio::io::duplex(1 << 20);
            let (_tx, rx) = watch::channel(Signal::default());
            let (end, moved) = pump(&mut from, &mut to, Source::Plain, &[], &mut Plain, rx, &Activity::new()).await;
            assert_eq!((end, moved), (want, 100_000), "{kind:?}");
            drop(to);
            let mut got = Vec::new();
            visitor.read_to_end(&mut got).await.unwrap();
            assert_eq!(got.len(), 100_000);
        }
    }

    /// The app's side ended without a close of its own while `close_at_end` says so (its project
    /// was paused): the visitor gets the router's 1012 before its side is shut.
    #[tokio::test]
    async fn an_app_side_that_ends_without_a_close_gets_the_visitor_a_1012_when_asked() {
        for (asked, want) in [(true, Some(1012u16)), (false, None)] {
            let mut from = ThenError { data: frame(0x1, false, 3), kind: std::io::ErrorKind::UnexpectedEof };
            let (mut to, mut visitor) = tokio::io::duplex(1 << 16);
            let (_tx, rx) = watch::channel(Signal::default());
            let (mut to_visitor, _to_app) = Way::pair();
            to_visitor.close_at_end(Arc::new(move || asked));
            let room = Room::new(1 << 20);
            let (end, _) = pump(&mut from, &mut to, Source::Stream { high_water: HIGH_WATER }, &[&room], &mut to_visitor, rx, &Activity::new()).await;
            assert_eq!(end, End::Done);
            drop(to);
            let mut got = Vec::new();
            visitor.read_to_end(&mut got).await.unwrap();
            let rest = &got[5..];
            let code = (rest.len() == 4 && rest[0] == 0x88).then(|| u16::from_be_bytes([rest[2], rest[3]]));
            assert_eq!(code, want, "{got:?}");
        }
    }

    /// Frames as an HTTP/2 stream gives them, one per read; how many are still unread is shared.
    struct Frames2 {
        frames: std::collections::VecDeque<Vec<u8>>,
        left: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AsyncRead for Frames2 {
        fn poll_read(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
            match self.frames.pop_front() {
                None => std::task::Poll::Pending,
                Some(frame) => {
                    buf.put_slice(&frame);
                    self.left.fetch_sub(1, Ordering::Relaxed);
                    std::task::Poll::Ready(Ok(()))
                }
            }
        }
    }

    /// A stream left unread past its high water mark, its writer taking nothing, still has the
    /// small frames behind its large ones drained within `PEEK`: they never wait unread for long,
    /// counted against h2's budget for the whole connection.
    #[tokio::test(start_paused = true)]
    async fn small_frames_behind_a_paused_streams_large_ones_are_drained() {
        let room = Room::new(64 << 20);
        let mut frames: std::collections::VecDeque<Vec<u8>> = (0..12).map(|_| vec![1u8; CHUNK]).collect();
        frames.extend((0..5_000).map(|_| vec![2u8; 60]));
        let left = Arc::new(std::sync::atomic::AtomicUsize::new(frames.len()));
        let mut from = Frames2 { frames, left: left.clone() };
        let (mut to, _reads_nothing) = tokio::io::duplex(1);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let r = room.clone();
        let task = tokio::spawn(async move { pump(&mut from, &mut to, Source::Stream { high_water: 2 * CHUNK }, &[&r], &mut Plain, rx, &activity).await.0 });
        // Paused at once (two large frames reach the mark); the rest is read by peeks.
        tokio::time::sleep(PEEK * 12).await;
        assert_eq!(left.load(Ordering::Relaxed), 0, "every frame read, none left unread");
        // And the reader still takes nothing: the socket ends at `STALL`, giving everything back.
        assert_eq!(task.await.unwrap(), End::Behind);
        assert!(room.take(64 << 20));
    }

    /// The room others share is full and the socket's own isn't; its visitor takes a byte every
    /// 30 s, so it never stalls. What it holds over stays under `OWE_CAP` and in its own room,
    /// however long that goes on (the Mac's test, 2026-12-23: 48 MB after 10 minutes before).
    #[tokio::test(start_paused = true)]
    async fn a_socket_past_a_full_shared_room_holds_little_and_only_in_its_own() {
        let router = Room::with_overdraft(1 << 20, 64 << 20);
        assert!(router.take(1 << 20));
        let project = Room::new(64 << 20);
        let total = 20_000;
        let left = Arc::new(std::sync::atomic::AtomicUsize::new(total));
        let mut from = Frames2 { frames: (0..total).map(|_| vec![5u8; CHUNK]).collect(), left: left.clone() };
        let (mut to, mut visitor) = tokio::io::duplex(1);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let (t, r) = (project.clone(), router.clone());
        let task = tokio::spawn(async move { pump(&mut from, &mut to, Source::Stream { high_water: 16 << 20 }, &[&t, &r], &mut Plain, rx, &activity).await.0 });
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            if task.is_finished() {
                break;
            }
            let _ = visitor.read_u8().await;
        }
        let taken = (total - left.load(Ordering::Relaxed)) * CHUNK;
        assert!(taken < 4 << 20, "{} KB taken", taken >> 10);
        task.abort();
        let _ = task.await;
        // Everything back: the project's room and the router's overdraft whole, and the router's room
        // untouched by it.
        assert!(project.take(64 << 20));
        assert!(router.take_over(64 << 20));
        assert!(!router.take(1));
    }

    #[tokio::test]
    async fn small_reads_past_the_sockets_own_hold_and_its_room_end_it_alone() {
        let room = Room::new(1 << 10);
        let mut from = Pieces { data: vec![1u8; 40 << 10], at: 0, piece: 100 };
        // A writer that never takes anything.
        let (mut to, _held) = tokio::io::duplex(1);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let (end, _) = pump(&mut from, &mut to, Source::Stream { high_water: HIGH_WATER }, &[&room], &mut Plain, rx, &activity).await;
        assert_eq!(end, End::Behind);
        // Its bytes went back to the room.
        assert!(room.take(1 << 10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_writer_that_takes_nothing_for_a_minute_ends_the_socket() {
        let room = Room::new(1 << 20);
        let mut from = Pieces { data: vec![1u8; 4 << 10], at: 0, piece: 100 };
        let (mut to, _held) = tokio::io::duplex(1);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let started = tokio::time::Instant::now();
        let (end, _) = pump(&mut from, &mut to, Source::Stream { high_water: HIGH_WATER }, &[&room], &mut Plain, rx, &activity).await;
        assert_eq!(end, End::Behind);
        assert!(started.elapsed() >= STALL);
        assert!(room.take(1 << 20), "all of it back");
    }

    /// A TLS connection to a peer that reads nothing: 64 KB is taken at once, and its flush never
    /// comes back.
    struct Holding {
        room: usize,
    }

    impl AsyncWrite for Holding {
        fn poll_write(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
            let n = buf.len().min(self.room);
            self.room -= n;
            if n == 0 { std::task::Poll::Pending } else { std::task::Poll::Ready(Ok(n)) }
        }

        fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }

        fn poll_shutdown(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    /// Live, 2026-12-25: 60 visitors who read nothing froze their instance for a minute. Each pump
    /// waited in the TLS flush, its stream unread, until the tunnel's window was gone.
    #[tokio::test(start_paused = true)]
    async fn a_writer_that_cant_flush_never_stops_the_reading() {
        // The writer takes all there is, or fills up on the way.
        for frames in [4, 100] {
            let room = Room::new(64 << 20);
            let left = Arc::new(std::sync::atomic::AtomicUsize::new(frames));
            // Frames that come one by one, so that the queue empties, and flushes, after the first.
            let (mut app, mut from) = tokio::io::duplex(CHUNK);
            let sent = left.clone();
            let app = tokio::spawn(async move {
                for _ in 0..frames {
                    app.write_all(&[5u8; CHUNK]).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    sent.fetch_sub(1, Ordering::Relaxed);
                }
                app
            });
            let mut to = Holding { room: 64 << 10 };
            let (_tx, rx) = watch::channel(Signal::default());
            let activity = Activity::new();
            let r = room.clone();
            let task = tokio::spawn(async move { pump(&mut from, &mut to, Source::Stream { high_water: 16 << 20 }, &[&r], &mut Plain, rx, &activity).await.0 });
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(left.load(Ordering::Relaxed), 0, "everything is read while the flush waits");
            // Nothing is taken for a stall: the socket ends, and everything is given back.
            assert_eq!(tokio::time::timeout(STALL * 2, task).await.expect("ends at the stall").unwrap(), End::Behind);
            assert!(room.take(64 << 20));
            drop(app);
        }
    }

    /// The router closed (max duration, a release, a pause), the app answered its close, and the
    /// visitor reads nothing: the keeper's stop must still end the pump.
    #[tokio::test]
    async fn a_stop_ends_a_pump_whose_writer_takes_nothing() {
        let room = Room::new(1 << 20);
        let (mut app, mut from) = tokio::io::duplex(1024);
        let (mut to, _visitor_reads_nothing) = tokio::io::duplex(1);
        let (tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let task = tokio::spawn(async move {
            let (mut to_visitor, _to_app) = Way::pair();
            pump(&mut from, &mut to, Source::Stream { high_water: HIGH_WATER }, &[&room], &mut to_visitor, rx, &activity).await.0
        });
        tx.send_modify(|s| s.close = true);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        app.write_all(&frame(0x8, false, 2)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        tx.send_modify(|s| s.stop = true);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
        assert_eq!(ended.expect("ended once told to stop").unwrap(), End::Stopped);
    }

    /// One project's stalled sockets have filled the router's room as far as they can; another project's
    /// socket still passes a small message (its own hold) and a large one (at its reader's pace).
    #[tokio::test]
    async fn one_projects_full_rooms_leave_another_projects_sockets_alone() {
        let router = Room::with_overdraft(256 << 10, 1 << 20);
        let (project_a, project_b) = (Room::new(256 << 10), Room::new(256 << 10));
        // Project A's sockets hold all they may, which here is all of the router's.
        assert!(Room::take_all(&[&project_a, &router], 256 << 10).is_ok());
        for (size, piece) in [(5usize, 5usize), (1_500_000, CHUNK)] {
            let mut from = Pieces { data: vec![9u8; size], at: 0, piece };
            let (mut to, mut visitor) = tokio::io::duplex(64 << 10);
            let (_tx, rx) = watch::channel(Signal::default());
            let activity = Activity::new();
            let (router, project_b) = (router.clone(), project_b.clone());
            let task = tokio::spawn(async move { pump(&mut from, &mut to, Source::Stream { high_water: HIGH_WATER }, &[&project_b, &router], &mut Plain, rx, &activity).await.0 });
            let mut got = vec![0u8; size];
            let read = tokio::time::timeout(std::time::Duration::from_secs(10), visitor.read_exact(&mut got)).await;
            assert!(matches!(read, Ok(Ok(_))), "project B's {size}-byte message was lost");
            task.abort();
        }
        // Project A's share stays A's: B took nothing of it.
        assert!(!project_a.take(1));
    }

    /// A socket whose own share (its project's room) is full ends, large reads or not: it never waits
    /// on its tunnel for being behind past what its project may hold.
    #[tokio::test]
    async fn a_socket_whose_own_share_is_full_ends_even_with_large_reads() {
        let router = Room::new(64 << 20);
        let project = Room::new(256 << 10);
        let mut from = Pieces { data: vec![3u8; 2 << 20], at: 0, piece: CHUNK };
        let (mut to, _reads_nothing) = tokio::io::duplex(1);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let (end, _) = pump(&mut from, &mut to, Source::Stream { high_water: 16 << 20 }, &[&project, &router], &mut Plain, rx, &activity).await;
        assert_eq!(end, End::Behind);
        assert!(project.take(256 << 10) && router.take(64 << 20), "all of it back");
    }

    /// A pump dropped before it returns, with bytes held past its own and counted in the rooms (the
    /// runtime drops the other way's pump once one way has failed), gives them all back: the rooms
    /// live for the whole process, so a warm instance's later sockets find them whole.
    #[tokio::test]
    async fn a_pump_dropped_midway_gives_back_what_it_held() {
        let room = Room::new(4 << 20);
        let mut from = Pieces { data: vec![5u8; 2 << 20], at: 0, piece: CHUNK };
        let (mut to, _reads_nothing) = tokio::io::duplex(1);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let rooms = [&*room];
        let mut plain = Plain;
        {
            let pumping = pump(&mut from, &mut to, Source::Stream { high_water: 16 << 20 }, &rooms, &mut plain, rx, &activity);
            tokio::pin!(pumping);
            // Long enough to read past its own hold, never to its end: the writer takes nothing.
            tokio::select! {
                _ = &mut pumping => panic!("the pump ended"),
                () = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
            assert!(!room.take(4 << 20), "it holds some of the room");
        }
        assert!(room.take(4 << 20), "the dropped pump's bytes are back");
    }

    /// A queue that held a slow visitor's 1 MB, all of it written now, lets its allocation go: its
    /// `capacity()` reads nearly nothing (only what's past the written bytes), yet the megabyte would
    /// stay allocated, in no room, for as long as the socket is quiet. A small one is kept.
    #[test]
    fn an_emptied_queue_lets_a_grown_allocation_go() {
        // As the pump fills it: a read at a time, then the writer takes it all.
        let fill = |total: usize| {
            let mut queue = BytesMut::new();
            let chunk = [1u8; CHUNK];
            let mut put = 0;
            while put < total {
                let n = CHUNK.min(total - put);
                queue.extend_from_slice(&chunk[..n]);
                put += n;
            }
            queue.advance(total);
            queue
        };
        let mut big = fill(1 << 20);
        assert!(big.capacity() <= KEEP_CAPACITY, "capacity() alone reads it as small");
        let_go_if_grown(&mut big);
        assert!(!big.try_reclaim(KEEP_CAPACITY + 1), "its megabyte is let go");
        // `try_reclaim` never allocates: room for a read means the same allocation is still there.
        let mut small = fill(CHUNK);
        let_go_if_grown(&mut small);
        assert!(small.try_reclaim(CHUNK), "a small one stays");
    }

    /// The app sends 10 MB to a visitor who reads steadily but slower than the tunnel: it arrives
    /// whole, held back by flow control rather than cut, and every byte goes back to the rooms.
    #[tokio::test]
    async fn a_large_message_reaches_a_slower_reader_whole() {
        let room = Room::new(256 << 20);
        let (mut app, mut from) = tokio::io::duplex(1 << 20);
        let (mut to, mut visitor) = tokio::io::duplex(64 << 10);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let r = room.clone();
        let task = tokio::spawn(async move { pump(&mut from, &mut to, Source::Stream { high_water: HIGH_WATER }, &[&r], &mut Plain, rx, &activity).await });
        tokio::spawn(async move {
            let _ = app.write_all(&vec![7u8; 10 << 20]).await;
            let _ = app.shutdown().await;
        });
        let (mut got, mut buf) = (0usize, vec![0u8; 64 << 10]);
        while let Ok(n) = visitor.read(&mut buf).await {
            if n == 0 {
                break;
            }
            got += n;
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!((task.await.unwrap().0, got), (End::Done, 10 << 20));
        assert!(room.take(256 << 20), "all of it back");
    }

    #[test]
    fn a_hold_counts_only_past_the_sockets_own_and_gives_all_back() {
        let room = Room::new(1 << 20);
        let rooms = [&*room];
        let mut hold = Hold::default();
        assert!(hold.add(OWN_HOLD, &rooms).is_ok());
        assert_eq!(hold.counted, 0, "a socket's own hold takes nothing");
        assert!(hold.add(1000, &rooms).is_ok());
        assert_eq!(hold.counted, 1000);
        assert!(hold.owe(500, &rooms));
        assert_eq!((hold.counted, hold.owed), (1000, 500));
        // Owed bytes are counted in the socket's own room, up to `OWE_CAP`.
        assert!(!hold.owe(OWE_CAP, &rooms));
        // Written: what's owed is paid off first, then the rooms get theirs back.
        hold.sent(400, &rooms);
        assert_eq!((hold.counted, hold.owed), (1000, 100));
        hold.sent(600, &rooms);
        assert_eq!((hold.counted, hold.owed), (500, 0));
        hold.release(&rooms);
        assert!(room.take(1 << 20));
    }

    #[test]
    fn what_many_projects_hold_over_stays_in_the_shared_rooms_overdraft() {
        // Projects with rooms of their own, the shared room full: what they hold over counts in the
        // shared room's overdraft too, so the router's total stays bounded however many projects.
        let shared = Room::with_overdraft(0, 3 * OWE_CAP);
        let projects: Vec<_> = (0..10).map(|_| Room::new(64 << 20)).collect();
        let mut holds: Vec<Hold> = (0..10).map(|_| Hold::default()).collect();
        let mut owed = 0;
        for (project, hold) in projects.iter().zip(&mut holds) {
            let rooms = [&**project, &*shared];
            assert_eq!(hold.add(OWN_HOLD, &rooms), Ok(()));
            if hold.owe(OWE_CAP, &rooms) {
                owed += 1;
            } else {
                // Refused, its own room is as it was.
                assert!(project.take(64 << 20));
                project.give(64 << 20);
            }
        }
        assert_eq!(owed, 3, "the overdraft holds three sockets' worth, whichever projects");
        for (project, hold) in projects.iter().zip(&mut holds) {
            hold.release(&[&**project, &*shared]);
            assert!(project.take(64 << 20), "each project's room is whole again");
        }
        assert!(shared.take_over(3 * OWE_CAP), "and so is the overdraft");
    }

    #[tokio::test]
    async fn bytes_go_through_and_the_end_is_passed_on() {
        let room = Room::new(1 << 20);
        let (mut a, mut from) = tokio::io::duplex(64);
        let (mut to, mut b) = tokio::io::duplex(64);
        let (_tx, rx) = watch::channel(Signal::default());
        let activity = Activity::new();
        let task = tokio::spawn(async move {
            let mut plain = Plain;
            pump(&mut from, &mut to, Source::Plain, &[&room], &mut plain, rx, &activity).await
        });
        let sent: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        let writer = {
            let sent = sent.clone();
            tokio::spawn(async move {
                a.write_all(&sent).await.unwrap();
                a.shutdown().await.unwrap();
            })
        };
        let mut got = Vec::new();
        b.read_to_end(&mut got).await.unwrap();
        writer.await.unwrap();
        assert_eq!(got, sent);
        assert_eq!(task.await.unwrap(), (End::Done, 100_000));
    }
}
