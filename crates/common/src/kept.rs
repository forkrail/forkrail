//! Listening sockets that outlive the program. On a server the router is one service, and an upgrade
//! stops it before it starts the new one: with its sockets gone in between, visitors were refused
//! for about two seconds. So systemd holds a copy of each (`FileDescriptorStoreMax` in the unit;
//! `FORKRAIL_KEEP_SOCKETS=1`): a visitor who comes in between waits in the socket's queue, and the
//! new router, handed the same sockets, answers. The same after a crash. And the same for the store
//! and the log store, which the router asks for a visitor's file while they restart
//! (`crates/server`).
//!
//! On AWS the new router starts beside the old one instead (`shared_listener`), so nothing is kept.

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tracing::{info, warn};

/// The first socket systemd hands over is this one, and the others follow.
const FIRST: RawFd = 3;

/// Whether this program's sockets are kept: whoever asks waits while it stops, so it stops fast.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("FORKRAIL_KEEP_SOCKETS").is_ok_and(|v| v == "1") && std::env::var_os("NOTIFY_SOCKET").is_some())
}

/// `overlap` where a new program serves beside the one that stops, `kept` where visitors wait for it.
pub fn or(kept: Duration, overlap: Duration) -> Duration {
    if on() { kept } else { overlap }
}

/// The sockets the program before this one listened on, until `take`n.
fn handed() -> &'static Mutex<HashMap<SocketAddr, TcpListener>> {
    static HANDED: OnceLock<Mutex<HashMap<SocketAddr, TcpListener>>> = OnceLock::new();
    HANDED.get_or_init(|| Mutex::new(if on() { from_systemd() } else { HashMap::new() }))
}

fn from_systemd() -> HashMap<SocketAddr, TcpListener> {
    let number = |name: &str| std::env::var(name).ok()?.parse::<i32>().ok();
    if number("LISTEN_PID") != i32::try_from(std::process::id()).ok() {
        return HashMap::new();
    }
    let mut sockets = HashMap::new();
    for fd in FIRST..FIRST + number("LISTEN_FDS").unwrap_or(0) {
        // SAFETY: systemd opened these for this process alone (`LISTEN_PID`), and this runs once.
        let socket = TcpListener::from(unsafe { OwnedFd::from_raw_fd(fd) });
        // SAFETY: a flag of a socket that's open.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        match socket.local_addr() {
            Ok(address) => drop(sockets.insert(address, socket)),
            Err(e) => warn!(fd, error = %e, "a kept socket that isn't one"),
        }
    }
    info!(sockets = sockets.len(), "listening sockets handed over");
    sockets
}

/// The socket kept for this address, if there is one.
pub fn take(address: SocketAddr) -> Option<TcpListener> {
    handed().lock().unwrap().remove(&address)
}

/// Have systemd hold a copy of this socket from now on.
pub fn keep(address: SocketAddr, socket: &impl AsRawFd) {
    if on()
        && let Err(e) = tell(&format!("FDSTORE=1\nFDNAME={}\nFDPOLL=0", name(address)), Some(socket.as_raw_fd()))
    {
        warn!(%address, error = %e, "a socket won't be kept for the next start");
    }
}

/// This address isn't listened on any more: whoever comes is refused, not left waiting.
pub fn forget(address: SocketAddr) {
    if on()
        && let Err(e) = tell(&format!("FDSTOREREMOVE=1\nFDNAME={}", name(address)), None)
    {
        warn!(%address, error = %e, "a socket that isn't used any more is still kept");
    }
}

/// Every socket is taken that will be, of those whose port `is` says: the rest of them were for
/// ports that are gone.
pub fn forget_rest(is: impl Fn(u16) -> bool) {
    let rest: Vec<SocketAddr> = handed().lock().unwrap().extract_if(|address, _| is(address.port())).map(|(address, _)| address).collect();
    for address in rest {
        info!(%address, "nothing is at this address any more");
        forget(address);
    }
}

/// systemd's names have no colons.
fn name(address: SocketAddr) -> String {
    address.to_string().replace(':', "_")
}

/// A message to systemd, with a socket to keep.
fn tell(text: &str, socket: Option<RawFd>) -> std::io::Result<()> {
    let Some(systemd) = crate::service::systemd() else { return Ok(()) };
    let systemd = systemd?;
    let Some(socket) = socket else { return systemd.send(text.as_bytes()).map(drop) };
    let mut text = libc::iovec { iov_base: text.as_ptr().cast_mut().cast(), iov_len: text.len() };
    // Room for the one descriptor and its header, aligned as the header has to be.
    let mut control = [0u64; 8];
    // SAFETY: every pointer is to one of the locals here, and `control` is longer than the space
    // that one descriptor takes. The kernel only reads them.
    let sent = unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut text;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(socket);
        libc::sendmsg(systemd.as_raw_fd(), &message, 0)
    };
    if sent < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_systemd_takes() {
        for (address, wanted) in [("0.0.0.0:443", "0.0.0.0_443"), ("[::1]:80", "[__1]_80")] {
            assert_eq!(name(address.parse().unwrap()), wanted);
        }
    }

    #[test]
    fn nothing_is_kept_unless_asked() {
        assert!(!on());
        assert!(take("0.0.0.0:443".parse().unwrap()).is_none());
        assert_eq!(or(Duration::from_secs(1), Duration::from_secs(20)), Duration::from_secs(20));
    }
}
