//! The log store by itself, to try and to compare with ClickHouse (tools/logs/compare.py):
//! `serve FOLDER ADDRESS`, one user `t` with the password `t`.

use forkrail_logs::{Config, Limits, Logs, User, Writes};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (dir, address) = (args.next().expect("a folder"), args.next().expect("an address"));
    let user = User { name: "t".into(), password: "t".into(), reads: true, writes: Writes::All };
    let logs = Logs::open(Config { dir: dir.into(), users: vec![user], limits: Limits { days: 400, ..Limits::default() } }).expect("the store opens");
    let listener = tokio::net::TcpListener::bind(&address).await.expect("the address is free");
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("a signal");
    loop {
        tokio::select! {
            Ok((io, _)) = listener.accept() => {
                tokio::spawn(logs.clone().serve(io));
            }
            _ = stop.recv() => return logs.close(),
        }
    }
}
