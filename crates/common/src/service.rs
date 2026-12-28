//! What a program tells systemd about itself.

use std::os::unix::net::UnixDatagram;

/// A socket to systemd, for a service of `Type=notify`. `None` where systemd didn't ask.
pub fn systemd() -> Option<std::io::Result<UnixDatagram>> {
    let path = std::env::var("NOTIFY_SOCKET").ok()?;
    Some((|| {
        let socket = UnixDatagram::unbound()?;
        #[cfg(target_os = "linux")]
        if let Some(name) = path.strip_prefix('@') {
            use std::os::linux::net::SocketAddrExt;
            socket.connect_addr(&std::os::unix::net::SocketAddr::from_abstract_name(name)?)?;
            return Ok(socket);
        }
        socket.connect(&path)?;
        Ok(socket)
    })())
}

/// This program does its work from now on: for a service of `Type=notify`, whose followers systemd
/// then starts. Nothing where systemd didn't ask.
pub fn ready() {
    match systemd().map(|socket| socket?.send(b"READY=1")) {
        None => {}
        Some(Ok(_)) => eprintln!("told systemd it's ready"),
        Some(Err(e)) => eprintln!("telling systemd it's ready failed: {e}"),
    }
}

/// Have the memory that's free given back to the system every minute: the C library keeps what a
/// program needed at its busiest (a deploy's files, say), for good. On a server of 2 GB that's the
/// apps' to have.
pub fn give_memory_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(keep: usize) -> std::ffi::c_int;
        }
        let trim = || loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            // SAFETY: the C library's own function, for any thread at any time.
            unsafe { malloc_trim(0) };
        };
        if let Err(e) = std::thread::Builder::new().name("memory".into()).stack_size(64 << 10).spawn(trim) {
            eprintln!("nothing gives memory back: {e}");
        }
    }
}
