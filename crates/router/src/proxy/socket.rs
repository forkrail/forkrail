//! WebSockets, as Vercel serves them on its functions (https://vercel.com/docs/functions/websockets,
//! read 2026-12-22). A visitor's upgrade, an HTTP/1.1 `Upgrade: websocket` or an HTTP/2 extended
//! CONNECT (RFC 8441), goes through everything any request goes through first: the firewall, rate
//! limits, a paused project, deployment protection, Routing Middleware and the routes. Then it goes
//! to one of the deployment's workers as one extended CONNECT stream on the worker's tunnel, and
//! the worker's runtime asks the app to upgrade (crates/runtime/src/websocket.rs). The app's answer
//! comes back as its `101` (a `200` to an HTTP/2 visitor), with its headers, the router's own and
//! the routes' headers, as any answer; anything else the app answers goes back as it is.
//!
//! Once open, the socket's bytes go through as they are, both ways (`forkrail_common::websocket`).
//! It stays on the worker that took it, which keeps it apart from every other app and visitor as a
//! request is. It holds no request slot: a worker takes `MAX_PER_WORKER` of them beside its
//! requests, and isn't idle while one is open. The router ends it, with a close of code 1012
//! ("service restart") to both ends, at the function's maxDuration from when it opened, as Vercel
//! closes a socket when its function reaches its maximum duration; at the worker's own end if that
//! comes first; and when the router itself is stopped for a release, spread over a few seconds so
//! the visitors don't all come back at once. A socket nothing has gone over for `PING_AFTER` gets a
//! ping, so CloudFront, which closes a WebSocket idle for 10 minutes, keeps it.
//!
//! A deployment whose runtime is older than this gets an upgrade as the plain request it got
//! before (`exchange`).

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use forkrail_common::kept;
use forkrail_common::websocket::{self, Activity, End, Room, Signal, Source, Way, pump};
use hyper::header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, TRANSFER_ENCODING, UPGRADE};
use hyper::upgrade::OnUpgrade;
use tokio::sync::watch;

use super::*;
use crate::pool::SocketHold;

/// How long the worker has to answer an upgrade: the runtime gives the app 10 s.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// A socket nothing went over for this long gets a ping: CloudFront closes one idle for 10 minutes.
const PING_AFTER: Duration = Duration::from_secs(300);
const PING_CHECK: Duration = Duration::from_secs(30);
/// After the router's close went out, how long the two ends have to answer before the socket is cut.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// The same from a router that stops while every new visitor waits for the next (`kept.rs`).
const CLOSE_GRACE_KEPT: Duration = Duration::from_secs(1);
/// After one end has finished sending, how long the other has to finish too.
const HALF_CLOSED_GRACE: Duration = Duration::from_secs(10);
/// A socket ends this long before its worker's invocation does.
const END_MARGIN: Duration = Duration::from_secs(10);
/// A router stopping for a release closes its sockets over this long, in random order.
const DRAIN_SPREAD: Duration = Duration::from_secs(20);
/// The same where the next router starts only when this one is done (`kept.rs`).
const DRAIN_SPREAD_KEPT: Duration = Duration::from_secs(1);
/// Bytes the router holds, over all its sockets, for ends that aren't reading.
const ROOM: usize = 256 << 20;
/// Of `ROOM`, what one project's sockets may hold: one app's stalled sockets fill their own share,
/// never another project's.
const PROJECT_ROOM: usize = 64 << 20;
/// Bytes the router holds for one visitor reading slower than the app sends, before it leaves the
/// worker's stream unread. A stream left unread holds its HTTP/2 window (`tunnel::windows`) of the
/// worker's tunnel, whose own every request and socket of that instance shares, and any small frames
/// still coming count against h2's budget for that tunnel. Holding the bytes here instead, counted
/// in the project's room, at most `PROJECT_ROOM / VISITOR_HIGH_WATER` (4) of a project's sockets
/// are ever left unread for being behind (a socket whose project's room is full ends instead), so
/// a tunnel always has at least half of its window. Phones on a slow network are common; apps that
/// send this much to one visitor without waiting are not.
const VISITOR_HIGH_WATER: usize = 16 << 20;
/// What sockets may hold over past `ROOM` when it's full, over all projects (`Hold::owe`): each
/// project's own room bounds what one app holds over, this bounds all of them together.
const OVERDRAFT: usize = 64 << 20;
/// What one open socket may cost the router besides what waits in the rooms, at worst: 27 KB for an
/// idle one (measured on AWS, 2026-12-22, its two pumps' read buffers included), each way's own
/// hold (`websocket::OWN_HOLD` toward the visitor, a read's worth from it), and the 64 KB TLS keeps
/// for a visitor who reads a trickle (rustls's buffer, which the kernel's `UNSENT` doesn't cover).
/// Every socket held that way at once still fits the router's half of the box.
const SEAT_BYTES: usize = 128 << 10;
/// Sockets the router holds when it can't tell what its box has.
const DEFAULT_SEATS: usize = 5_000;
/// Fewer sockets than this the router always takes.
const MIN_SEATS: usize = 1_000;
/// Once this share of `seats()` is open (in quarters), a visitor address that holds
/// `seats() / SHARE` or more gets no new socket, so one visitor never takes everyone's. Until then
/// an address has no limit of its own: a whole office or mobile network behind one address opens as
/// many as it needs.
const PRESSURE_QUARTERS: usize = 3;
const SHARE: usize = 16;
/// What a visitor is asked to wait before it tries again when the router has no seat for it.
const FULL_RETRY: Duration = Duration::from_secs(5);

/// Sockets open now, which a stopping router waits for (`close_all`).
static OPEN: AtomicUsize = AtomicUsize::new(0);
/// What the runtime puts its carrier status on: see `forkrail_common::websocket::ANSWER_STATUS`.
const ANSWER_STATUS: &str = websocket::ANSWER_STATUS;

fn draining() -> &'static watch::Sender<bool> {
    static DRAINING: OnceLock<watch::Sender<bool>> = OnceLock::new();
    DRAINING.get_or_init(|| watch::channel(false).0)
}

fn room() -> &'static Arc<Room> {
    static ROOM_: OnceLock<Arc<Room>> = OnceLock::new();
    ROOM_.get_or_init(|| Room::with_overdraft(ROOM, OVERDRAFT))
}

/// Most sockets the router holds open at once, over every project, those still opening included:
/// what half the box's memory holds past the rooms, at `SEAT_BYTES` each, and half its open files.
/// The other half of each is for everything else the router does, so requests and pages never wait
/// on sockets. `FORKRAIL_SOCKETS_MAX` sets it instead. Past it, a new socket gets a 503 with
/// `Retry-After`; past three quarters, so does one from an address already holding a sixteenth
/// (a 429). The firewall's rate limits, which run before an upgrade, limit an address sooner.
fn seats() -> usize {
    static SEATS: OnceLock<usize> = OnceLock::new();
    *SEATS.get_or_init(|| {
        let set = std::env::var("FORKRAIL_SOCKETS_MAX").ok().and_then(|v| v.trim().parse::<usize>().ok());
        let seats = set.unwrap_or_else(|| {
            let memory = memory_bytes().map(|total| (total / 2).saturating_sub(ROOM + OVERDRAFT) / SEAT_BYTES);
            let files = open_files().map(|n| n / 2);
            memory.into_iter().chain(files).min().unwrap_or(DEFAULT_SEATS).max(MIN_SEATS)
        });
        info!(seats, set = set.is_some(), "WebSockets the router holds at once");
        seats
    })
}

/// The box's memory, from `/proc/meminfo` (Linux).
fn memory_bytes() -> Option<usize> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb << 10)
}

/// Files the router may open.
fn open_files() -> Option<usize> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit only writes the struct it's given.
    let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0;
    (ok && limit.rlim_cur != libc::RLIM_INFINITY).then(|| usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX))
}

/// Sockets open or opening: all of them, and each visitor address's (IPv6 by its /64).
#[derive(Default)]
struct Seated {
    all: usize,
    by_address: std::collections::HashMap<u128, usize>,
}

fn seated() -> &'static Mutex<Seated> {
    static SEATED: OnceLock<Mutex<Seated>> = OnceLock::new();
    SEATED.get_or_init(Default::default)
}

/// A socket's place among the router's `seats()`, from its upgrade until it ends, however it ends.
struct Seat {
    address: u128,
    table: &'static Mutex<Seated>,
}

/// Why there's no seat.
#[derive(Debug, PartialEq, Eq)]
enum NoSeat {
    /// The router is full.
    Router,
    /// The router is nearly full and the visitor's address holds its share.
    Address,
}

impl Seat {
    /// A seat for a socket from `visitor`, unless the router is full, or nearly and `visitor`
    /// already holds its share.
    fn take(visitor: std::net::IpAddr) -> Result<Seat, NoSeat> {
        Self::take_of(seated(), crate::shield::key(visitor), seats())
    }

    fn take_of(table: &'static Mutex<Seated>, address: u128, seats: usize) -> Result<Seat, NoSeat> {
        let mut seated = table.lock().unwrap();
        if seated.all >= seats {
            return Err(NoSeat::Router);
        }
        let pressed = seated.all >= seats / 4 * PRESSURE_QUARTERS;
        if pressed && seated.by_address.get(&address).is_some_and(|&n| n >= (seats / SHARE).max(1)) {
            return Err(NoSeat::Address);
        }
        seated.all += 1;
        *seated.by_address.entry(address).or_default() += 1;
        Ok(Seat { address, table })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut seated = self.table.lock().unwrap();
        seated.all -= 1;
        if let Some(n) = seated.by_address.get_mut(&self.address) {
            *n -= 1;
            if *n == 0 {
                seated.by_address.remove(&self.address);
            }
        }
    }
}

/// The router had no seat for an upgrade: logged, at most once a minute.
fn refused(project: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    static SINCE: AtomicUsize = AtomicUsize::new(0);
    let refused = SINCE.fetch_add(1, Ordering::Relaxed) + 1;
    let mut last = LAST.lock().unwrap();
    if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
        *last = Some(Instant::now());
        SINCE.store(0, Ordering::Relaxed);
        let open = seated().lock().unwrap().all;
        warn!(project, refused, open, seats = seats(), "WebSockets refused: the router holds all it may");
    }
}

/// The room of `project`'s sockets: one while any of them is open.
fn project_room(project: &str) -> Arc<Room> {
    static ROOMS: OnceLock<Mutex<std::collections::HashMap<String, Weak<Room>>>> = OnceLock::new();
    let mut rooms = ROOMS.get_or_init(Default::default).lock().unwrap();
    if let Some(room) = rooms.get(project).and_then(Weak::upgrade) {
        return room;
    }
    rooms.retain(|_, room| room.strong_count() > 0);
    let room = Room::new(PROJECT_ROOM);
    rooms.insert(project.to_owned(), Arc::downgrade(&room));
    room
}

/// The router is stopping: every socket closes within `DRAIN_SPREAD` and its grace.
pub fn close_all() {
    draining().send_replace(true);
}

/// How many sockets are open.
pub fn count() -> usize {
    OPEN.load(Ordering::Relaxed)
}

/// A visitor's WebSocket upgrade, taken off its request before anything else reads it.
pub(super) struct Ask {
    /// The visitor's `Sec-WebSocket-Key`: HTTP/1.1 only (RFC 8441 has none).
    key: Option<HeaderValue>,
    on_upgrade: OnUpgrade,
    /// The visitor's connection, which an HTTP/1.1 socket takes over.
    wire: Option<Wire>,
    /// Its place among its address's connections and its meter on the spend ledger, held from here
    /// to the socket's end: the HTTP server lets go of the connection at the `101`.
    standing: Option<Arc<crate::Standing>>,
}

/// A visitor's TCP connection, on each of its requests.
#[derive(Clone, Copy, Debug)]
pub struct Wire(pub std::os::fd::RawFd);

/// What the kernel holds for a visitor's socket. What waits for a visitor who is behind waits in
/// the rooms, counted, rather than in the kernel, which would take up to 4 MB to send and 6 MB
/// received for each connection (tcp_wmem, tcp_rmem; 3.9 MB a stalled visitor measured,
/// 2026-12-23) out of a total for every connection of the box (tcp_mem, about 170 MB on a 2 GB
/// one), pages and tunnels included.
///
/// Sending, only what isn't sent yet is kept small (`TCP_NOTSENT_LOWAT`): what's in flight to a
/// faraway visitor still grows with its round trip, so a large message reaches it as fast as
/// before, and a visitor who stopped reading has acknowledged all of it. Receiving is the kernel's
/// own: it grows a connection's window only as fast as the router reads it, and the router reads a
/// visitor only as fast as the app takes its bytes. A fixed receive buffer (128 KB) held uploads
/// from far away to 0.3 MB/s (measured live, 2026-12-23); what a stuck one holds, the box's
/// pressure valve (`pressed`) answers.
const UNSENT: libc::c_int = 64 << 10;

/// The visitor's connection is a socket's from now on: the kernel holds little of it.
fn narrow(wire: Wire) {
    let set = |level: libc::c_int, option: libc::c_int, value: libc::c_int| {
        // SAFETY: the connection's own descriptor, open while its request is answered, and an
        // int's worth of option.
        let rc = unsafe { libc::setsockopt(wire.0, level, option, (&raw const value).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
        if rc != 0 {
            debug!(error = %std::io::Error::last_os_error(), option, "couldn't narrow a socket's buffers");
        }
    };
    #[cfg(target_os = "linux")]
    set(libc::IPPROTO_TCP, libc::TCP_NOTSENT_LOWAT, UNSENT);
    #[cfg(not(target_os = "linux"))]
    set(libc::SOL_SOCKET, libc::SO_SNDBUF, UNSENT);
}

/// What the kernel holds for the visitor's connection, to send (sent but not acknowledged
/// included) and received but not read, and how far it has moved: bytes acknowledged and received
/// so far. Linux only.
fn kernel_state(wire: Wire) -> Option<(usize, u64)> {
    #[cfg(target_os = "linux")]
    {
        let (mut out, mut inq): (libc::c_int, libc::c_int) = (0, 0);
        let mut info = std::mem::MaybeUninit::<libc::tcp_info>::zeroed();
        let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
        // SAFETY: the socket's own descriptor, open while it's carried; ints and a `tcp_info` of
        // `len` bytes to write to, the kernel writing at most that many.
        let rc = unsafe {
            libc::ioctl(wire.0, libc::TIOCOUTQ, &raw mut out);
            libc::ioctl(wire.0, libc::FIONREAD, &raw mut inq);
            libc::getsockopt(wire.0, libc::IPPROTO_TCP, libc::TCP_INFO, info.as_mut_ptr().cast(), &mut len)
        };
        if rc != 0 || (len as usize) < std::mem::offset_of!(libc::tcp_info, tcpi_bytes_received) + 8 {
            return None;
        }
        // SAFETY: zeroed to begin with, and every field is a plain integer.
        let info = unsafe { info.assume_init() };
        let held = usize::try_from(out).unwrap_or(0) + usize::try_from(inq).unwrap_or(0);
        Some((held, info.tcpi_bytes_acked + info.tcpi_bytes_received))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = wire;
        None
    }
}

/// What the visitor's connection has carried by the kernel's counts: bytes received, bytes the
/// visitor acknowledged, and bytes still queued to send it. Linux only.
fn wire_counts(wire: Wire) -> Option<(u64, u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        let mut queued: libc::c_int = 0;
        let mut info = std::mem::MaybeUninit::<libc::tcp_info>::zeroed();
        let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
        // SAFETY: the socket's own descriptor, open while it's carried; an int and a `tcp_info` of
        // `len` bytes to write to, the kernel writing at most that many.
        let rc = unsafe {
            libc::ioctl(wire.0, libc::TIOCOUTQ, &raw mut queued);
            libc::getsockopt(wire.0, libc::IPPROTO_TCP, libc::TCP_INFO, info.as_mut_ptr().cast(), &mut len)
        };
        if rc != 0 || (len as usize) < std::mem::offset_of!(libc::tcp_info, tcpi_bytes_received) + 8 {
            return None;
        }
        // SAFETY: zeroed to begin with, and every field is a plain integer.
        let info = unsafe { info.assume_init() };
        Some((info.tcpi_bytes_received, info.tcpi_bytes_acked, u64::try_from(queued).unwrap_or(0)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = wire;
        None
    }
}

/// Where the socket's own bytes begin on its connection, read as its `101` is answered: what came
/// before was another request's (an edge keeps its connections for many, perhaps other projects'),
/// sent or still queued.
fn edge_base(wire: Wire) -> (u64, u64) {
    wire_counts(wire).map_or((0, 0), |(received, acked, queued)| (received, acked + queued))
}

/// What the socket itself has carried on its connection since `base`: received, and acknowledged.
fn carried_since(wire: Wire, base: (u64, u64)) -> Option<(u64, u64)> {
    let (received, acked, _) = wire_counts(wire)?;
    Some((received.saturating_sub(base.0), acked.saturating_sub(base.1)))
}

/// What an open socket through CloudFront has carried since it was last charged, charged now, so
/// spend limits see it within half a minute rather than at its end.
fn charge_edge(log: &mut AccessLog, wire: Option<Wire>, base: (u64, u64)) {
    if log.via.is_none() {
        return;
    }
    let Some((now_in, now_out)) = wire.and_then(|wire| carried_since(wire, base)) else {
        return;
    };
    let (charged_in, charged_out) = log.edge_charged;
    if now_in > charged_in || now_out > charged_out {
        let zone = log.location.country.as_deref().and_then(forkrail_common::prices::Zone::of_country);
        crate::spend::ledger().edge_bytes(&log.spend_owner(), zone, now_in.saturating_sub(charged_in), now_out.saturating_sub(charged_out));
        log.edge_charged = (now_in.max(charged_in), now_out.max(charged_out));
    }
}

/// A socket ended for being behind: its connection is reset rather than closed, so what the kernel
/// holds for it goes now, not after the minutes a closed connection's last bytes may wait.
fn reset(wire: Wire) {
    let linger = libc::linger { l_onoff: 1, l_linger: 0 };
    // SAFETY: the socket's own descriptor, still open, and a linger's worth of option.
    unsafe { libc::setsockopt(wire.0, libc::SOL_SOCKET, libc::SO_LINGER, (&raw const linger).cast(), size_of::<libc::linger>() as libc::socklen_t) };
}

/// What a visitor's connection may hold in the kernel, with nothing moving on it for a look, before
/// its socket ends while the box's TCP memory is short. A socket that is slow but moving stays.
const HELD_WHEN_PRESSED: usize = 16 << 10;
/// How often the box's TCP memory is read.
const PRESSURE_EVERY: Duration = Duration::from_secs(1);

/// Whether the kernel's memory for every TCP connection of the box is past its first mark
/// (tcp_mem's "low", under which the kernel lets every connection have what it asks for):
/// `FORKRAIL_SOCKETS_TCP_PAGES` sets the mark instead, in pages. While it is, no new socket opens
/// and sockets whose visitors hold more than `HELD_WHEN_PRESSED` in the kernel with nothing moving
/// end, so the pages and tunnels every project shares keep theirs. Linux only.
fn pressed() -> watch::Receiver<bool> {
    static PRESSED: OnceLock<watch::Sender<bool>> = OnceLock::new();
    PRESSED
        .get_or_init(|| {
            let mark = std::env::var("FORKRAIL_SOCKETS_TCP_PAGES").ok().and_then(|v| v.trim().parse::<u64>().ok()).or_else(|| {
                let tcp_mem = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_mem").ok()?;
                tcp_mem.split_whitespace().next()?.parse().ok()
            });
            let (tx, _) = watch::channel(mark.is_some_and(|mark| tcp_pages().is_some_and(|pages| pages >= mark)));
            if let Some(mark) = mark {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut every = tokio::time::interval(PRESSURE_EVERY);
                    loop {
                        every.tick().await;
                        let Some(pages) = tcp_pages() else { continue };
                        let now = pages >= mark;
                        if tx.send_if_modified(|was| std::mem::replace(was, now) != now) {
                            if now {
                                warn!(pages, mark, open = count(), "the box's TCP memory is past its mark: no new WebSockets, and those behind end");
                            } else {
                                info!(pages, mark, "the box's TCP memory is back under its mark");
                            }
                        }
                    }
                });
            }
            tx
        })
        .subscribe()
}

/// Pages the kernel holds for every TCP connection of the box, from `/proc/net/sockstat`.
fn tcp_pages() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/net/sockstat").ok()?;
    let line = stat.lines().find(|l| l.starts_with("TCP:"))?;
    let mut words = line.split_whitespace();
    words.find(|w| *w == "mem")?;
    words.next()?.parse().ok()
}

impl Ask {
    fn h2(&self) -> bool {
        self.key.is_none()
    }
}

/// If `req` asks for a WebSocket, its upgrade. An HTTP/2 one is a GET from here on, as the
/// firewall, the routes and the app see it. A request that only looks like one (no key, or an
/// HTTP/1.0 one) goes on as the plain request it is, as before.
pub(super) fn ask(req: &mut Request<Incoming>) -> Option<Ask> {
    let headers = req.headers();
    if req.method() == Method::CONNECT {
        if req.extensions().get::<hyper::ext::Protocol>().is_none_or(|p| !p.as_str().eq_ignore_ascii_case(websocket::PROTOCOL)) {
            return None;
        }
        *req.method_mut() = Method::GET;
        return Some(Ask { key: None, on_upgrade: hyper::upgrade::on(req), wire: None, standing: None });
    }
    let upgrade = req.method() == Method::GET
        && req.version() == Version::HTTP_11
        && headers.get_all(CONNECTION).iter().any(|v| websocket::names(v.as_bytes(), "upgrade"))
        && headers.get_all(UPGRADE).iter().any(|v| websocket::names(v.as_bytes(), "websocket"));
    let key = headers.get(SEC_WEBSOCKET_KEY).filter(|k| valid_key(k.as_bytes())).cloned();
    match (upgrade, key) {
        (true, Some(key)) => {
            let wire = req.extensions().get::<Wire>().copied();
            let standing = req.extensions().get::<crate::StandingOf>().and_then(|s| s.0.upgrade());
            Some(Ask { key: Some(key), on_upgrade: hyper::upgrade::on(req), wire, standing })
        }
        _ => None,
    }
}

/// RFC 6455: a key is 16 random bytes in base64.
fn valid_key(key: &[u8]) -> bool {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(key).is_ok_and(|bytes| bytes.len() == 16)
}

/// `Sec-WebSocket-Accept` for `key` (RFC 6455 4.2.2).
fn accept(key: &[u8]) -> HeaderValue {
    use base64::Engine;
    let mut input = key.to_vec();
    input.extend_from_slice(websocket::GUID.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
    HeaderValue::from_str(&base64::engine::general_purpose::STANDARD.encode(digest.as_ref())).expect("base64 is a valid header")
}

/// What the router keeps of the app's answer to the upgrade: the app's own headers, never the
/// platform's (`x-forkrail-*`) or one about the connection.
fn app_headers(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers);
    let internal: Vec<HeaderName> = headers.keys().filter(|k| k.as_str().starts_with("x-forkrail-")).cloned().collect();
    for name in internal {
        headers.remove(name);
    }
    for name in [CONTENT_LENGTH, TRANSFER_ENCODING, SEC_WEBSOCKET_ACCEPT] {
        headers.remove(name);
    }
}

/// Open the socket on one of `pool`'s workers, and answer the visitor: its `101` (or `200`), or
/// whatever else the app or the router answered.
pub(super) async fn open(ask: Ask, mut head: UpstreamHead, pool: Arc<Pool>, client_version: Version, proxy: Arc<Proxy>, visitor: std::net::IpAddr, mut log: AccessLog, effects: Effects) -> Response<ResponseBody> {
    // A router that's stopping takes no new socket: the visitor's next try reaches the one taking over.
    if crate::draining() {
        return log.finish_now(service_unavailable(Duration::from_secs(1)), "unavailable");
    }
    // Its seat first, so sockets still opening count too. Pages never need one, and none is given
    // while the box's TCP memory is short.
    let seat = if *pressed().borrow() { Err(NoSeat::Router) } else { Seat::take(visitor) };
    let seat = match seat {
        Ok(seat) => seat,
        Err(NoSeat::Router) => {
            refused(&log.project);
            let mut response = error(StatusCode::SERVICE_UNAVAILABLE, "too many WebSockets open, try again shortly");
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(FULL_RETRY.as_secs()));
            return log.finish_now(response, "too_many_sockets");
        }
        Err(NoSeat::Address) => {
            refused(&log.project);
            let mut response = error(StatusCode::TOO_MANY_REQUESTS, "too many WebSockets open from this address, try again shortly");
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(FULL_RETRY.as_secs()));
            return log.finish_now(response, "too_many_sockets_from_address");
        }
    };
    // As a request's: the route's own maxDuration under the deployment's (300 s unless set, as on
    // Vercel).
    let ceiling = pool.max_duration();
    let limit = effects.max_duration.map_or(ceiling, |own| own.min(ceiling));
    let deadline = tokio::time::Instant::now() + limit;
    let route = head.uri.path().to_owned();
    // The runtime asks the app with a key of its own.
    head.headers.remove(SEC_WEBSOCKET_KEY);
    let mut tried: Vec<String> = Vec::new();
    let (mut response, lease) = loop {
        log.attempts += 1;
        let queued = Instant::now();
        let acquired = tokio::time::timeout_at(deadline, pool.acquire_socket(&route, &tried)).await;
        log.queue += queued.elapsed();
        let lease = match acquired {
            Ok(Ok(lease)) => lease,
            Ok(Err(_)) if crate::budgets::paused(&log.project).is_some() => {
                let response = paused_response(&head.headers, &log.request_id);
                return log.finish_now(response, "paused");
            }
            Ok(Err(Unavailable { crash: Some(crash), .. })) => {
                crash.log(Some(&log.request_id));
                log.worker = Some(crash.worker.clone());
                let response = start_failed_response(&head.headers, &log.request_id);
                return log.finish_now(response, "app_failed");
            }
            Ok(Err(Unavailable { busy: true, retry_after, .. })) => {
                let response = busy_response(&head.headers, &log.request_id, retry_after);
                return log.finish_now(response, "busy");
            }
            Ok(Err(unavailable)) => return log.finish_now(service_unavailable(unavailable.retry_after), "unavailable"),
            Err(_) => return log.finish_now(timed_out(), "timeout"),
        };
        if !lease.worker.sockets_ok {
            // A runtime from before sockets: the upgrade is the plain request it was before.
            drop(lease);
            return as_request(head, pool, client_version, proxy, log, effects).await;
        }
        log.worker = Some(lease.worker.id.clone());
        log.start = Some(lease.start);
        let mut request = head.request(http_body_util::Empty::new().map_err(|never| match never {}).boxed());
        *request.method_mut() = Method::CONNECT;
        request.extensions_mut().insert(hyper::ext::Protocol::from_static(websocket::PROTOCOL));
        // The versions of its Edge Config stores in force, as on any request.
        crate::edge_config::mark(&mut request, pool.project(), lease.worker.edge_config);
        let mut sender = lease.sender();
        let sent = match tokio::time::timeout(HANDSHAKE_TIMEOUT, sender.try_send_request(request)).await {
            Ok(sent) => sent,
            Err(_) => {
                warn!(request = %log.request_id, worker = %lease.worker.id, "the app didn't answer the WebSocket in time");
                return log.finish_now(timed_out(), "timeout");
            }
        };
        lease.answered();
        let mut e = match sent {
            Ok(response) => break (response, lease),
            Err(e) => e,
        };
        if e.take_message().is_some() {
            // Never reached the worker: its tunnel is gone. Another worker may take it.
            tried.push(lease.worker.id.clone());
            pool.remove(&lease.worker.id);
            if log.attempts < MAX_ATTEMPTS {
                continue;
            }
        } else if lease.sender().is_closed() {
            warn!(request = %log.request_id, worker = %lease.worker.id, error = %error_chain(e.error()), "the worker died under a WebSocket");
            pool.worker_died(&lease.worker);
        } else if stream_reset(e.error()).is_none() {
            // Refused here, its tunnel still up: its runtime doesn't take extended CONNECT after
            // all. The plain request it was before.
            debug!(request = %log.request_id, worker = %lease.worker.id, error = %error_chain(e.error()), "the worker can't take a WebSocket");
            drop(lease);
            return as_request(head, pool, client_version, proxy, log, effects).await;
        }
        warn!(request = %log.request_id, worker = %lease.worker.id, error = %error_chain(e.error()), "the worker failed the WebSocket");
        return log.finish_now(error(StatusCode::BAD_GATEWAY, "worker failed"), "worker_failed");
    };
    if response.status() != StatusCode::OK {
        // The app refused the upgrade, or answered it as a page: its answer, as any. The runtime
        // can't send a 2xx on the CONNECT stream (that is the socket opening), so it carries one in
        // a header of its own, always its own.
        if let Some(status) = response.headers_mut().remove(ANSWER_STATUS).and_then(|v| v.to_str().ok()?.parse::<u16>().ok()).and_then(|s| StatusCode::from_u16(s).ok()) {
            *response.status_mut() = status;
        }
        if ask.h2() && response.status().is_success() {
            // Nor can the router, to an HTTP/2 visitor: a 2xx is its socket opening.
            *response.status_mut() = StatusCode::BAD_GATEWAY;
        }
        return relay(response, lease, &pool, deadline, client_version, &proxy, &effects, log).await;
    }
    let tunnel = hyper::upgrade::on(&mut response);
    let (mut parts, _) = response.into_parts();
    let hold = lease.worker.hold_socket();
    // The socket holds the worker now, not a request slot.
    drop(lease);
    match &effects.next {
        Some(next) => super::nextjs::answer_headers(&mut parts.headers, next.handler),
        None => middleware::strip_protocol(&mut parts.headers),
    }
    app_headers(&mut parts.headers);
    // The routes' headers, as on any answer; the status is the socket's.
    effects.apply(&mut StatusCode::SWITCHING_PROTOCOLS.clone(), &mut parts.headers);
    let mut base = (0, 0);
    let status = match &ask.key {
        Some(key) => {
            parts.headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
            parts.headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
            parts.headers.insert(SEC_WEBSOCKET_ACCEPT, accept(key.as_bytes()));
            if let Some(wire) = ask.wire {
                base = edge_base(wire);
                narrow(wire);
            }
            StatusCode::SWITCHING_PROTOCOLS
        }
        None => StatusCode::OK,
    };
    parts.status = status;
    parts.version = client_version;
    parts.headers.insert(REQUEST_ID, HeaderValue::from_str(&log.request_id).expect("hex is a valid header"));
    log.tag(&mut parts.headers);
    // A socket's line says 101 whichever HTTP it came on. CloudFront keeps nothing of it: it
    // depends on its visitor.
    log.status = 101;
    log.ttfb = Some(log.started.elapsed());
    log.bytes_in = Some(0);
    log.edge_veto = Some("socket");
    let ends = closes_at(limit, &hold);
    let h2 = ask.h2();
    let rooms = project_room(&log.project);
    let wire = if h2 { None } else { ask.wire };
    tokio::spawn(carry(ask.on_upgrade, tunnel, h2, wire.map(|wire| (wire, base)), ask.standing, (Counted::new(), hold, seat), rooms, ends, log));
    Response::from_parts(parts, http_body_util::Empty::new().map_err(|never| match never {}).boxed())
}

/// When the router closes a socket opening now: the function's maxDuration from now, or its
/// worker's end, whichever comes first.
fn closes_at(limit: Duration, hold: &SocketHold) -> tokio::time::Instant {
    let now = Instant::now();
    let by_limit = now + limit;
    let at = match hold.worker.ends_at {
        Some(end) => by_limit.min(end.checked_sub(END_MARGIN).unwrap_or(now)),
        None => by_limit,
    };
    tokio::time::Instant::from_std(at.max(now))
}

/// An upgrade for a runtime that doesn't take sockets: the plain request it was before.
async fn as_request(head: UpstreamHead, pool: Arc<Pool>, client_version: Version, proxy: Arc<Proxy>, log: AccessLog, effects: Effects) -> Response<ResponseBody> {
    let body = UpstreamBody::Buffered { bytes: Bytes::new(), _room: None };
    let (client, response) = oneshot::channel();
    tokio::spawn(exchange(head, body, pool, client_version, proxy, log, effects, client));
    response.await.unwrap_or_else(|_| error(StatusCode::BAD_GATEWAY, "worker failed"))
}

/// Counts a socket as open while it lives.
struct Counted;

impl Counted {
    fn new() -> Self {
        OPEN.fetch_add(1, Ordering::Relaxed);
        Counted
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A random moment within `spread`, so a router's sockets don't all close at once.
fn spread(spread: Duration) -> Duration {
    let mut bytes = [0u8; 4];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    spread.mul_f64(f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX))
}

/// The socket's life: bytes both ways until both ends have finished, either fails, or the router
/// closes it. Writes its access log line when it ends. `_standing` goes last, after the connection
/// itself, so its last bytes are counted.
async fn carry(visitor: OnUpgrade, tunnel: OnUpgrade, h2_visitor: bool, edge: Option<(Wire, (u64, u64))>, _standing: Option<Arc<crate::Standing>>, held: (Counted, SocketHold, Seat), project_room: Arc<Room>, closes_at: tokio::time::Instant, mut log: AccessLog) {
    let opened = Instant::now();
    let (wire, base) = edge.map_or((None, (0, 0)), |(wire, base)| (Some(wire), base));
    let (visitor, tunnel) = match tokio::join!(visitor, tunnel) {
        (Ok(visitor), Ok(tunnel)) => (visitor, tunnel),
        (visitor, _) => {
            log.write(if visitor.is_err() { "client_gone" } else { "worker_failed" });
            return;
        }
    };
    let (mut visitor_r, mut visitor_w) = tokio::io::split(hyper_util::rt::TokioIo::new(visitor));
    let (mut tunnel_r, mut tunnel_w) = tokio::io::split(hyper_util::rt::TokioIo::new(tunnel));
    let (mut to_visitor, mut to_app) = Way::pair();
    // The app's side gone because the project was paused: the visitor still gets the 1012 a pause
    // closes sockets with.
    let project = log.project.clone();
    to_visitor.close_at_end(Arc::new(move || crate::budgets::paused(&project).is_some()));
    let (signal, watch) = watch::channel(Signal::default());
    let mut closed_by: Option<&'static str> = None;
    let (down, up) = {
    let activity = Activity::new();
    // The tunnel is an HTTP/2 stream, drained; so is an HTTP/2 visitor's side. What waits counts in
    // the project's room and the router's.
    let rooms = [&*project_room, &**room()];
    let down = pump(&mut tunnel_r, &mut visitor_w, Source::Stream { high_water: VISITOR_HIGH_WATER }, &rooms, &mut to_visitor, watch.clone(), &activity);
    // An HTTP/2 visitor's stream is the visitor's own connection: only the app's pace is kept.
    let from_visitor = if h2_visitor { Source::Stream { high_water: websocket::HIGH_WATER } } else { Source::Plain };
    let up = pump(&mut visitor_r, &mut tunnel_w, from_visitor, &rooms, &mut to_app, watch, &activity);
    tokio::pin!(down, up);
    let mut draining = draining().subscribe();
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_CHECK, PING_CHECK);
    // While the box's TCP memory is short, a socket whose visitor holds much of it ends.
    let mut pressure = pressed();
    let mut under_pressure = *pressure.borrow_and_update();
    let mut look = tokio::time::interval(PRESSURE_EVERY);
    let mut moved_at_look: Option<u64> = None;
    let (mut down_end, mut up_end): (Option<(End, u64)>, Option<(End, u64)>) = (None, None);
    let mut drain_at: Option<tokio::time::Instant> = None;
    let mut cut_at: Option<tokio::time::Instant> = None;
    let close = |why: &'static str, closed_by: &mut Option<&'static str>, cut_at: &mut Option<tokio::time::Instant>| {
        if closed_by.is_none() {
            *closed_by = Some(why);
            signal.send_modify(|s| s.close = true);
            let grace = if crate::draining() { kept::or(CLOSE_GRACE_KEPT, CLOSE_GRACE) } else { CLOSE_GRACE };
            *cut_at = Some(tokio::time::Instant::now() + grace);
        }
    };
    while down_end.is_none() || up_end.is_none() {
        tokio::select! {
            ended = &mut down, if down_end.is_none() => {
                if ended.0 != End::Done {
                    signal.send_modify(|s| s.stop = true);
                } else if cut_at.is_none() {
                    cut_at = Some(tokio::time::Instant::now() + HALF_CLOSED_GRACE);
                }
                down_end = Some(ended);
            }
            ended = &mut up, if up_end.is_none() => {
                if ended.0 != End::Done {
                    signal.send_modify(|s| s.stop = true);
                } else if cut_at.is_none() {
                    cut_at = Some(tokio::time::Instant::now() + HALF_CLOSED_GRACE);
                }
                up_end = Some(ended);
            }
            () = tokio::time::sleep_until(closes_at), if closed_by.is_none() => close("timeout", &mut closed_by, &mut cut_at),
            _ = draining.wait_for(|d| *d), if drain_at.is_none() => drain_at = Some(tokio::time::Instant::now() + spread(kept::or(DRAIN_SPREAD_KEPT, DRAIN_SPREAD))),
            () = async { tokio::time::sleep_until(drain_at.expect("checked")).await }, if drain_at.is_some() && closed_by.is_none() => close("draining", &mut closed_by, &mut cut_at),
            () = async { tokio::time::sleep_until(cut_at.expect("checked")).await }, if cut_at.is_some() => {
                signal.send_modify(|s| s.stop = true);
                cut_at = None;
            }
            changed = pressure.changed(), if wire.is_some() => {
                under_pressure = changed.is_ok() && *pressure.borrow_and_update();
                moved_at_look = None;
            }
            _ = look.tick(), if under_pressure && closed_by.is_none() => {
                if let Some((held, moved)) = wire.and_then(kernel_state) {
                    if held > HELD_WHEN_PRESSED && moved_at_look == Some(moved) {
                        // Stuck while the box is short: no close to wait on, it couldn't be read.
                        closed_by = Some("too_slow");
                        signal.send_modify(|s| s.stop = true);
                    }
                    moved_at_look = Some(moved);
                }
            }
            _ = ping.tick(), if closed_by.is_none() => {
                charge_edge(&mut log, wire, base);
                if crate::budgets::paused(&log.project).is_some() {
                    // Paused (spend protection): nothing of the project runs, its sockets included.
                    close("paused", &mut closed_by, &mut cut_at);
                } else if activity.quiet() >= PING_AFTER {
                    signal.send_modify(|s| s.pings = s.pings.wrapping_add(1));
                }
            }
        }
    }
    (down_end.expect("ended"), up_end.expect("ended"))
    };
    // A paused project's tunnels are shut at once (`tunnel.rs`), before the socket's keeper looks:
    // its visitor got the close a pause ends a socket with all the same (`close_at_end`).
    if closed_by.is_none() && crate::budgets::paused(&log.project).is_some() {
        closed_by = Some("paused");
    }
    drop(held);
    // How long the socket held its worker.
    log.worker_ms.store(opened.elapsed().as_millis() as u64, Ordering::Relaxed);
    log.bytes_out = down.1;
    log.bytes_in = Some(up.1);
    // Both closes went by: whatever the connections did after, it ended as it should.
    // Ended well: a close went one way (the other's answer may not have come back before the
    // connection went), and no side failed before both had closed. A side gone without a close
    // ended abruptly, whether its connection failed or just ended (an edge ends its side to the
    // router plainly, with no TLS close_notify, even for a visitor that dropped).
    let closed_both = to_visitor.sender_closed() && to_app.sender_closed();
    let closed_either = to_visitor.sender_closed() || to_app.sender_closed();
    let outcome = match (closed_by, &down.0, &up.0) {
        (Some(why), _, _) => why,
        (None, End::Behind, _) | (None, _, End::Behind) => "too_slow",
        (None, End::Failed, _) | (None, _, End::Failed) if !closed_both => "closed_abruptly",
        (None, _, _) if !closed_either => "closed_abruptly",
        _ => "ok",
    };
    if outcome == "too_slow"
        && let Some(wire) = wire
    {
        reset(wire);
    }
    debug!(request = %log.request_id, down = ?down.0, up = ?up.0, outcome, "socket ended");
    log.write(outcome);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_router_holds_its_seats_and_every_end_gives_one_back() {
        let table: &'static Mutex<Seated> = Box::leak(Box::default());
        // Each socket from an address of its own here: addresses have their own test.
        let next = std::cell::Cell::new(0u128);
        let seat = || {
            next.set(next.get() + 1);
            Seat::take_of(table, next.get(), 64).ok()
        };
        let mut held: Vec<Seat> = std::iter::from_fn(seat).collect();
        assert_eq!(held.len(), 64);
        assert!(seat().is_none(), "full: nobody gets one");
        // Every way a socket ends gives its seat back.
        drop(held.split_off(54));
        let more: Vec<Seat> = std::iter::from_fn(seat).collect();
        assert_eq!(more.len(), 10);
        drop((held, more));
        let seated = table.lock().unwrap();
        assert_eq!((seated.all, seated.by_address.len()), (0, 0));
    }

    #[test]
    fn one_address_has_no_limit_of_its_own_until_the_router_is_nearly_full() {
        let table: &'static Mutex<Seated> = Box::leak(Box::default());
        let office = crate::shield::key("198.51.100.7".parse().unwrap());
        // An office behind one address: three quarters of the router (48 of 64), far past what one
        // address may hold once it's nearly full (a sixteenth, 4).
        let held: Vec<Seat> = (0..48).map(|_| Seat::take_of(table, office, 64).unwrap()).collect();
        // Now it gets no more.
        assert_eq!(Seat::take_of(table, office, 64).err(), Some(NoSeat::Address));
        // Another address does, and an IPv6 visitor counts by its /64.
        let phone = |ip: &str| crate::shield::key(ip.parse().unwrap());
        let phones: Vec<Seat> = ["2001:db8:1:2::1", "2001:db8:1:2::2", "2001:db8:1:2::3", "2001:db8:1:2::4"].iter().map(|ip| Seat::take_of(table, phone(ip), 64).unwrap()).collect();
        assert_eq!(Seat::take_of(table, phone("2001:db8:1:2:ffff::9"), 64).err(), Some(NoSeat::Address), "the same /64 holds a sixteenth");
        assert!(Seat::take_of(table, phone("2001:db8:1:3::1"), 64).is_ok());
        // Once the router has room again, the office opens more.
        drop(phones);
        drop(held.into_iter().take(10).collect::<Vec<_>>());
        assert!(Seat::take_of(table, office, 64).is_ok());
    }

    #[test]
    fn a_full_router_refuses_every_address() {
        let table: &'static Mutex<Seated> = Box::leak(Box::default());
        let held: Vec<Seat> = (0..16u128).map(|a| Seat::take_of(table, a, 16).unwrap()).collect();
        assert_eq!(Seat::take_of(table, 999, 16).err(), Some(NoSeat::Router));
        drop(held);
        assert!(Seat::take_of(table, 999, 16).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_is_charged_only_for_what_its_connection_carried_after_its_upgrade() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut edge = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut router, _) = listener.accept().unwrap();
        let settle = || std::thread::sleep(Duration::from_millis(100));
        let read = |from: &mut std::net::TcpStream, n: usize| {
            let mut buf = vec![0; n];
            from.read_exact(&mut buf).unwrap();
        };
        // Another project's request and its 300 KB answer, earlier on the edge's connection.
        edge.write_all(&[b'a'; 900]).unwrap();
        read(&mut router, 900);
        router.write_all(&vec![b'p'; 300_000]).unwrap();
        read(&mut edge, 300_000);
        // The upgrade, and its socket's base.
        edge.write_all(&[b'u'; 400]).unwrap();
        read(&mut router, 400);
        settle();
        let wire = Wire(router.as_raw_fd());
        let base = edge_base(wire);
        assert!(base.0 >= 1_300 && base.1 >= 300_000, "{base:?}");
        // The socket's own: 5,000 bytes each way.
        router.write_all(&[b's'; 5_000]).unwrap();
        read(&mut edge, 5_000);
        edge.write_all(&[b'v'; 5_000]).unwrap();
        read(&mut router, 5_000);
        settle();
        assert_eq!(carried_since(wire, base), Some((5_000, 5_000)));
    }

    #[test]
    fn accept_is_rfc_6455s() {
        assert_eq!(accept(b"dGhlIHNhbXBsZSBub25jZQ==").to_str().unwrap(), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert!(valid_key(b"dGhlIHNhbXBsZSBub25jZQ=="));
        assert!(!valid_key(b"short"));
    }

    #[test]
    fn only_the_apps_own_headers_come_back() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("sec-websocket-protocol", "chat"),
            ("set-cookie", "a=1"),
            ("x-forkrail-worker", "w"),
            ("x-forkrail-env", "e"),
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("content-length", "0"),
            ("sec-websocket-accept", "forged"),
        ] {
            headers.append(HeaderName::from_static(name), HeaderValue::from_static(value));
        }
        app_headers(&mut headers);
        let mut names: Vec<&str> = headers.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["sec-websocket-protocol", "set-cookie"]);
    }
}
