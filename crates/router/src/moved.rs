//! A server whose apps move to another one (`forkrail server move`, crates/cli/src/server_move.rs).
//!
//! While the last changes are copied (`MOVING` is locked by whoever moves them), the old one's
//! router runs nothing and answers nobody: its visitors wait in the queues of the kept sockets
//! (`kept.rs`). If the move fails, or whoever does it is gone, it goes on as before.
//!
//! Once the new server answers, the old one's router passes on whoever still comes to it, until the
//! domains' DNS points to the new one (`FORKRAIL_MOVED_TO`). That's below HTTPS, so there's nothing
//! here to read, and a line before what a visitor says tells who they are (the PROXY protocol's
//! first version). The new server takes that line from the old one's address alone, and for as long
//! as DNS may take (`FORKRAIL_MOVED_FROM`).

use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use forkrail_common::kept;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, watch};
use tracing::{debug, info, warn};

use crate::{BoxError, public_listeners};

/// Locked while a move copies its last changes.
pub const MOVING: &str = "/run/forkrail/moving";
/// The new server is on another network, and may be busy starting apps.
const CONNECT: Duration = Duration::from_secs(10);
/// The line comes with the connection.
const LINE: Duration = Duration::from_secs(5);
/// Nothing that TLS or HTTP begins with.
const LINE_START: &[u8] = b"PROXY ";
/// The longest that version 1's line can be.
const LINE_MAX: usize = 107;
/// Connections passed on at once: two descriptors each, of the 65,536 there are.
const AT_ONCE: usize = 24_000;
/// Told to stop, a connection ends once it has been answered and nothing has come for this long: what's
/// passed on can't be read, but an answer under way shows. And all of them after the second.
const ANSWERED: Duration = Duration::from_millis(500);
const LAST_ANSWERS: Duration = Duration::from_secs(5);

/// Whether someone moves this server's apps right now.
fn moving() -> bool {
    let Ok(file) = std::fs::File::open(MOVING) else { return false };
    // SAFETY: a lock on a file that's open. It's taken only where nobody else has it, and gone with
    // the file.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

/// Run as the router of a server whose apps move, or have moved: false where they don't.
pub async fn instead() -> Result<bool, BoxError> {
    let mut terminate = signal(SignalKind::terminate())?;
    if moving() {
        info!("this server's apps are being moved: visitors wait");
        forkrail_common::service::ready();
        loop {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = terminate.recv() => return Ok(true),
            }
            if !moving() {
                // systemd starts it again, with every socket: as it was, or to pass visitors on.
                info!("the move is over");
                return Ok(true);
            }
        }
    }
    let Ok(to) = std::env::var("FORKRAIL_MOVED_TO") else { return Ok(false) };
    let to: IpAddr = to.trim().parse().map_err(|e| format!("FORKRAIL_MOVED_TO {to}: {e}"))?;
    let room = Arc::new(Semaphore::new(AT_ONCE));
    let (stop, stopping) = watch::channel(false);
    for listen in ["FORKRAIL_TLS_LISTEN", "FORKRAIL_REDIRECT_LISTEN"].iter().filter_map(|name| std::env::var(name).ok()) {
        for listener in public_listeners(&listen)? {
            let port = listener.local_addr()?.port();
            tokio::spawn(pass_on(listener, SocketAddr::new(to, port), room.clone(), stopping.clone()));
        }
    }
    // The ports of its own address are the new server's own now: whoever asks here is refused.
    kept::forget_rest(|_| true);
    info!(%to, "this server's apps have moved: visitors are passed on");
    forkrail_common::service::ready();
    let _ = terminate.recv().await;
    // Whoever comes from here on waits in the kept sockets for the router that follows.
    stop.send_replace(true);
    let _ = tokio::time::timeout(LAST_ANSWERS, room.acquire_many(AT_ONCE as u32)).await;
    Ok(true)
}

async fn pass_on(listener: TcpListener, to: SocketAddr, room: Arc<Semaphore>, mut stop: watch::Receiver<bool>) {
    loop {
        let accepted = async {
            let place = room.clone().acquire_owned().await;
            (place, listener.accept().await)
        };
        let (place, accepted) = tokio::select! {
            accepted = accepted => accepted,
            _ = stop.wait_for(|stop| *stop) => return,
        };
        let Ok(place) = place else { return };
        match accepted {
            Ok((visitor, peer)) => {
                let stop = stop.clone();
                tokio::spawn(async move {
                    if let Err(e) = pass(visitor, peer, to, stop).await {
                        debug!(%peer, %to, error = %e, "a visitor wasn't passed on");
                    }
                    drop(place);
                });
            }
            Err(e) => {
                warn!(error = %e, "accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn pass(visitor: TcpStream, peer: SocketAddr, to: SocketAddr, mut stop: watch::Receiver<bool>) -> std::io::Result<()> {
    let here = visitor.local_addr()?;
    let mut there = tokio::time::timeout(CONNECT, TcpStream::connect(to)).await.map_err(|_| std::io::Error::other("no answer"))??;
    for stream in [&visitor, &there] {
        stream.set_nodelay(true)?;
        // One whose other end is gone without a word isn't kept for ever.
        socket2::SockRef::from(stream).set_tcp_keepalive(&socket2::TcpKeepalive::new().with_time(Duration::from_secs(120)))?;
    }
    there.write_all(line(peer, here).as_bytes()).await?;
    let ((asks, hears), (answers, asked)) = (visitor.into_split(), there.into_split());
    // When something last came, and whether that was of an answer.
    let last = Mutex::new((Instant::now(), false));
    let answered = async {
        let _ = stop.wait_for(|stop| *stop).await.map(drop);
        loop {
            let (at, answer) = *last.lock().unwrap();
            if answer && at.elapsed() >= ANSWERED {
                return;
            }
            tokio::time::sleep(ANSWERED / 5).await;
        }
    };
    let both = async { tokio::try_join!(copy(asks, asked, &last, false), copy(answers, hears, &last, true)).map(drop) };
    tokio::select! {
        ended = both => ended,
        () = answered => Ok(()),
    }
}

/// All that comes `from` one of them `to` the other, and its end.
async fn copy(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, last: &Mutex<(Instant, bool)>, answer: bool) -> std::io::Result<()> {
    let mut piece = vec![0; 8 << 10];
    loop {
        let read = from.read(&mut piece).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        *last.lock().unwrap() = (Instant::now(), answer);
        to.write_all(&piece[..read]).await?;
    }
}

fn line(peer: SocketAddr, here: SocketAddr) -> String {
    let (from, to) = (peer.ip().to_canonical(), here.ip().to_canonical());
    let kind = if from.is_ipv4() && to.is_ipv4() { "TCP4" } else { "TCP6" };
    format!("PROXY {kind} {from} {to} {} {}\r\n", peer.port(), here.port())
}

/// The addresses that this server's apps moved here from, while their word counts.
struct From {
    addresses: Vec<IpAddr>,
    /// In seconds.
    until: u64,
}

fn parse(from: &str, until: &str) -> Option<From> {
    Some(From { addresses: from.split(',').map(|a| a.trim().parse()).collect::<Result<_, _>>().ok()?, until: until.trim().parse().ok()? })
}

/// Whether whoever connects from `ip` passes visitors on.
pub fn passes_on(ip: IpAddr) -> bool {
    static FROM: OnceLock<Option<From>> = OnceLock::new();
    let from = FROM.get_or_init(|| parse(&std::env::var("FORKRAIL_MOVED_FROM").ok()?, &std::env::var("FORKRAIL_MOVED_FROM_UNTIL").ok()?));
    from.as_ref().is_some_and(|from| from.addresses.contains(&ip.to_canonical()) && SystemTime::now().duration_since(UNIX_EPOCH).is_ok_and(|now| now.as_secs() < from.until))
}

/// Read who a connection is of that was passed on, and hand it over as theirs.
pub async fn hand_over(mut tcp: TcpStream, peer: SocketAddr, to: mpsc::Sender<(TcpStream, SocketAddr)>) {
    match tokio::time::timeout(LINE, visitor(&mut tcp, peer)).await {
        Ok(Ok(visitor)) => drop(to.send((tcp, visitor)).await),
        Ok(Err(e)) => debug!(%peer, error = %e, "a connection from the server before doesn't say who it's of"),
        Err(_) => debug!(%peer, "a connection from the server before says nothing"),
    }
}

async fn visitor(tcp: &mut TcpStream, peer: SocketAddr) -> std::io::Result<SocketAddr> {
    // What the server before asks for itself has no line: the move's own look at every project.
    let mut first = [0; LINE_START.len()];
    loop {
        match tcp.peek(&mut first).await? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            there if first[..there] != LINE_START[..there] => return Ok(peer),
            there if there == first.len() => break,
            _ => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    let mut line = Vec::with_capacity(LINE_MAX);
    // To the byte: what follows is TLS's.
    while !line.ends_with(b"\r\n") {
        if line.len() == LINE_MAX {
            return Err(std::io::Error::other("no line"));
        }
        line.push(tcp.read_u8().await?);
    }
    read(&line).ok_or_else(|| std::io::Error::other("another line"))
}

fn read(line: &[u8]) -> Option<SocketAddr> {
    let mut words = std::str::from_utf8(line).ok()?.strip_suffix("\r\n")?.split(' ');
    if words.next()? != "PROXY" || !matches!(words.next()?, "TCP4" | "TCP6") {
        return None;
    }
    let (from, _) = (words.next()?.parse::<IpAddr>().ok()?, words.next()?.parse::<IpAddr>().ok()?);
    let port = words.next()?.parse().ok()?;
    words.next()?.parse::<u16>().ok()?;
    words.next().is_none().then(|| SocketAddr::new(from, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visitor_is_who_the_line_says() {
        for (peer, here) in [("198.51.100.4:51000", "203.0.113.7:443"), ("[2001:db8::1]:9", "[2001:db8::2]:80"), ("[::ffff:198.51.100.4]:1", "203.0.113.7:443")] {
            let peer: SocketAddr = peer.parse().unwrap();
            let line = line(peer, here.parse().unwrap());
            assert!(line.len() <= LINE_MAX, "{line}");
            assert_eq!(read(line.as_bytes()), Some(SocketAddr::new(peer.ip().to_canonical(), peer.port())), "{line}");
        }
        for other in ["GET / HTTP/1.1\r\n", "PROXY UNKNOWN\r\n", "PROXY TCP4 1.2.3.4 1.2.3.4 1 2 3\r\n", "PROXY TCP4 1.2.3.4 1.2.3.4 1\r\n", "PROXY TCP4 1.2.3 1.2.3.4 1 2\r\n", "PROXY TCP4 1.2.3.4 1.2.3.4 1 99999\r\n"] {
            assert_eq!(read(other.as_bytes()), None, "{other}");
        }
    }

    #[test]
    fn nobody_passes_on_unless_said() {
        assert!(!passes_on("203.0.113.7".parse().unwrap()));
        assert!(parse("203.0.113.7,10.0.0.2", "1798000000").is_some_and(|f| f.addresses.len() == 2));
        assert!(parse("example.com", "1798000000").is_none() && parse("203.0.113.7", "").is_none());
    }

    #[tokio::test]
    async fn a_connection_is_passed_on_whole() {
        let old = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (at, to) = (old.local_addr().unwrap(), new.local_addr().unwrap());
        let (_going, stop) = watch::channel(false);
        tokio::spawn(pass_on(old, to, Arc::new(Semaphore::new(1)), stop));
        for _ in 0..2 {
            let mut client = TcpStream::connect(at).await.unwrap();
            client.write_all(b"hello").await.unwrap();
            let (tcp, peer) = new.accept().await.unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            hand_over(tcp, peer, tx).await;
            let (mut tcp, visitor) = rx.recv().await.unwrap();
            assert_eq!(visitor, client.local_addr().unwrap());
            let mut said = [0; 5];
            tcp.read_exact(&mut said).await.unwrap();
            assert_eq!(&said, b"hello");
            tcp.write_all(b"and back").await.unwrap();
            drop(tcp);
            let mut back = String::new();
            client.read_to_string(&mut back).await.unwrap();
            assert_eq!(back, "and back");
        }
    }

    #[tokio::test]
    async fn one_that_stops_waits_for_answers() {
        let old = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (at, to) = (old.local_addr().unwrap(), new.local_addr().unwrap());
        let (going, stop) = watch::channel(false);
        let room = Arc::new(Semaphore::new(2));
        tokio::spawn(pass_on(old, to, room.clone(), stop));
        let mut asked = TcpStream::connect(at).await.unwrap();
        asked.write_all(b"hello").await.unwrap();
        let (mut tcp, _) = new.accept().await.unwrap();
        let mut said = Vec::new();
        while !said.ends_with(b"\r\nhello") {
            said.push(tcp.read_u8().await.unwrap());
        }
        let since = Instant::now();
        going.send_replace(true);
        // An answer that takes longer than a connection may be quiet for once it's answered.
        tokio::time::sleep(ANSWERED * 2).await;
        tcp.write_all(b"and ").await.unwrap();
        tokio::time::sleep(ANSWERED / 2).await;
        tcp.write_all(b"back").await.unwrap();
        let mut back = String::new();
        asked.read_to_string(&mut back).await.unwrap();
        assert_eq!(back, "and back");
        assert!(since.elapsed() >= ANSWERED * 3, "{:?}", since.elapsed());
        let _all = tokio::time::timeout(ANSWERED, room.acquire_many(2)).await.expect("nothing is left").unwrap();
    }

    #[tokio::test]
    async fn one_without_a_line_is_the_servers_own() {
        let new = TcpListener::bind("127.0.0.1:0").await.unwrap();
        for said in ["GET / HTTP/1.1\r\n", "POST / HTTP/1.1\r\n", "\u{16}\u{3}\u{1}"] {
            let mut client = TcpStream::connect(new.local_addr().unwrap()).await.unwrap();
            client.write_all(said.as_bytes()).await.unwrap();
            let (tcp, peer) = new.accept().await.unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            hand_over(tcp, peer, tx).await;
            let (mut tcp, visitor) = rx.recv().await.unwrap();
            assert_eq!(visitor, peer);
            let mut read = vec![0; said.len()];
            tcp.read_exact(&mut read).await.unwrap();
            assert_eq!(read, said.as_bytes(), "all of it is still there");
        }
    }
}
