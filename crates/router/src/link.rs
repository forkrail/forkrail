//! On a server that's connected to Forkrail Cloud (`connected.rs`): the live link, by which Cloud
//! knows at any moment whether the server is there. It's this server that opens it, at an address of
//! its own (`Connected::link`), so nothing here has to be open for it, and it shows with a key that
//! never left this server that it's this one (`forkrail_common::connected::link_proof`).
//!
//! It's a WebSocket with next to nothing on it: a `ping` from here every `PING_EVERY`, which is
//! answered with `pong`, and Cloud's `ask …` when one of its routers has waited a little too long for
//! an answer, which is answered with `here …` at once. No visitor's request, no setting and no command
//! ever comes this way.
//!
//! When it ends, or Cloud says nothing for a while, it's opened again. Cloud's clock is told with every
//! opening: what Cloud signs has a time in it, and a server's own clock may be wrong.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use bytes::Bytes;
use forkrail_common::connected::{Connected, PASS, link_proof, read_key, release};
use http_body_util::{BodyExt, Empty};
use hyper::header::{CONNECTION, DATE, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION, UPGRADE, USER_AGENT};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::BoxError;

/// How often this server says that it's there, and how long an answer may take.
const PING_EVERY: Duration = Duration::from_secs(15);
const PONG_WITHIN: Duration = Duration::from_secs(10);
/// How long opening it may take.
const OPEN_WITHIN: Duration = Duration::from_secs(10);
/// Until the next try: first this long, then twice as long each time, up to the other.
const AGAIN: Duration = Duration::from_secs(1);
const AGAIN_AT_MOST: Duration = Duration::from_secs(30);
/// A link that held this long was a good one: the next try is soon.
const HELD: Duration = Duration::from_secs(60);
/// A proof is good for one opening.
const PROOF_FOR_S: u64 = 120;
/// Cloud's words are short.
const LONGEST: usize = 4096;
/// Off by less, a clock is right.
const CLOCK_OFF_S: i64 = 2;

/// Keep the link of the server that `connected` says this is, whenever there's one, until the router
/// `stop`s. `key` reads the server's private key.
pub async fn keep<K, F>(mut connected: watch::Receiver<Option<Arc<Connected>>>, clock: Arc<AtomicI64>, key: K, mut stop: watch::Receiver<bool>)
where
    K: Fn() -> F,
    F: Future<Output = Result<String, String>>,
{
    let mut again = AGAIN;
    loop {
        let now = connected.borrow_and_update().clone();
        let Some((now, link)) = now.and_then(|now| Some((now.clone(), now.link.clone()?))) else {
            tokio::select! {
                changed = connected.changed() => match changed {
                    Ok(()) => continue,
                    Err(_) => return,
                },
                _ = stop.wait_for(|stop| *stop) => return,
            }
        };
        let opened = Instant::now();
        let ended = tokio::select! {
            ended = async { hold(&link, &now.server, &key().await?, &clock).await } => ended,
            // It's connected to something else now, or to nothing.
            changed = connected.changed() => match changed {
                Ok(()) => continue,
                Err(_) => return,
            },
            _ = stop.wait_for(|stop| *stop) => return,
        };
        if opened.elapsed() >= HELD {
            again = AGAIN;
        }
        warn!(server = %now.server, why = %ended.err().unwrap_or_default(), again_in = ?again, "the live link to Forkrail Cloud ended");
        tokio::select! {
            () = tokio::time::sleep(again) => {}
            _ = connected.changed() => {}
            _ = stop.wait_for(|stop| *stop) => return,
        }
        again = (again * 2).min(AGAIN_AT_MOST);
    }
}

/// Open the link and hold it until it ends. Returns why.
async fn hold(link: &str, server: &str, key: &str, clock: &AtomicI64) -> Result<(), String> {
    let mut io = tokio::time::timeout(OPEN_WITHIN, open(link, server, key, clock)).await.map_err(|_| "no answer".to_owned())?.map_err(|e| said(&*e))?;
    info!(server, "the live link to Forkrail Cloud is up");
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Since when an answer is due.
    let mut asked = None::<tokio::time::Instant>;
    let (mut read, mut write) = tokio::io::split(&mut io);
    // A frame that's half here waits for its other half in there, whatever else happens.
    let (words_tx, mut words) = tokio::sync::mpsc::channel(4);
    let reading = async {
        loop {
            let frame = frame(&mut read).await.map_err(|e| e.to_string())?;
            if words_tx.send(frame).await.is_err() {
                return Ok::<(), String>(());
            }
        }
    };
    let working = async {
        loop {
            let late = asked.map_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600), |at| at + PONG_WITHIN);
            let answer = tokio::select! {
                frame = words.recv() => {
                    // Whatever it says, somebody's there.
                    asked = None;
                    match frame {
                        Some(Frame::Text(text)) => match text.strip_prefix("ask ") {
                            Some(which) => encoded(TEXT, format!("here {which}").as_bytes()),
                            None => continue,
                        },
                        Some(Frame::Ping(data)) => encoded(PONG, &data),
                        Some(Frame::Other) => continue,
                        Some(Frame::Close(why)) => return Err(format!("Cloud closed it{why}")),
                        None => return Err("it broke off".to_owned()),
                    }
                }
                _ = ping.tick() => {
                    asked.get_or_insert(tokio::time::Instant::now());
                    encoded(TEXT, b"ping")
                }
                () = tokio::time::sleep_until(late) => return Err("Cloud didn't answer".to_owned()),
            };
            write.write_all(&answer).await.map_err(|e| e.to_string())?;
            write.flush().await.map_err(|e| e.to_string())?;
        }
    };
    tokio::select! {
        ended = reading => ended,
        ended = working => ended,
    }
}

type Io = TokioIo<hyper::upgrade::Upgraded>;

/// An open WebSocket at `link`, as `server`.
async fn open(link: &str, server: &str, key: &str, clock: &AtomicI64) -> Result<Io, BoxError> {
    let key = read_key(key).ok_or("this server's key can't be read")?;
    let uri = link.replacen("ws", "http", 1);
    let client = crate::proxy::http1_client()?;
    // Twice when this server's clock is so wrong that Cloud takes the first for an old one.
    for last in [false, true] {
        let now = unix_now().saturating_add_signed(clock.load(Ordering::Relaxed));
        let mut nonce = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce).map_err(|_| "no randomness")?;
        let nonce = base64::engine::general_purpose::STANDARD.encode(nonce);
        let request = Request::get(&uri)
            .header(CONNECTION, "upgrade")
            .header(UPGRADE, "websocket")
            .header(SEC_WEBSOCKET_VERSION, "13")
            .header(SEC_WEBSOCKET_KEY, &nonce)
            .header(USER_AGENT, format!("forkrail-server/{}", release()))
            .header(PASS, link_proof(&key, server, now + PROOF_FOR_S))
            .body(Empty::<Bytes>::new().map_err(|never| match never {}).boxed())?;
        let response = client.request(request).await?;
        let theirs = response.headers().get(DATE).and_then(|date| httpdate(date.to_str().ok()?));
        let off = theirs.map(|theirs| theirs as i64 - unix_now() as i64);
        let was = clock.load(Ordering::Relaxed);
        if let Some(off) = off.filter(|off| (off - was).abs() > CLOCK_OFF_S) {
            clock.store(if off.abs() > CLOCK_OFF_S { off } else { 0 }, Ordering::Relaxed);
            info!(seconds = off, "this server's clock differs from Forkrail Cloud's");
        }
        match response.status() {
            StatusCode::SWITCHING_PROTOCOLS => return Ok(TokioIo::new(hyper::upgrade::on(response).await?)),
            StatusCode::UNAUTHORIZED if !last && clock.load(Ordering::Relaxed) != was => {}
            status => return Err(format!("Cloud answered {status}").into()),
        }
    }
    unreachable!("the second try is the last")
}

fn said(error: &(dyn std::error::Error + 'static)) -> String {
    let causes: Vec<String> = std::iter::successors(Some(error), |e| e.source()).map(ToString::to_string).collect();
    causes.join(": ")
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The time in an HTTP date (`Tue, 29 Dec 2026 13:16:05 GMT`), in Unix seconds.
fn httpdate(text: &str) -> Option<u64> {
    let mut parts = text.split_once(", ")?.1.split(' ');
    let day: i64 = parts.next()?.parse().ok()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| Some(*m) == text.split(' ').nth(2))? as i64 + 1;
    let year: i64 = parts.nth(1)?.parse().ok()?;
    let mut time = parts.next()?.splitn(3, ':').map(|n| n.parse::<i64>().ok());
    let (h, m, s) = (time.next()??, time.next()??, time.next()??);
    // Days since 1970 of a day in the proleptic Gregorian calendar, whose years begin in March.
    let y = if month <= 2 { year - 1 } else { year };
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = y * 365 + y / 4 - y / 100 + y / 400 + of_year - 719_468;
    (days * 86_400 + h * 3600 + m * 60 + s).try_into().ok()
}

const TEXT: u8 = 1;
const PONG: u8 = 10;

#[derive(Debug, PartialEq)]
enum Frame {
    Text(String),
    Ping(Vec<u8>),
    /// Why, if it says.
    Close(String),
    Other,
}

/// The next frame (RFC 6455, 5.2). None that Cloud sends is in pieces.
async fn frame(io: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Frame> {
    let mut head = [0u8; 2];
    io.read_exact(&mut head).await?;
    let length = match head[1] & 0x7f {
        126 => usize::from(io.read_u16().await?),
        127 => usize::MAX,
        n => usize::from(n),
    };
    // A server's aren't masked.
    if length > LONGEST || head[1] & 0x80 != 0 {
        return Err(std::io::Error::other("Cloud said something odd"));
    }
    let mut data = vec![0u8; length];
    io.read_exact(&mut data).await?;
    Ok(match head[0] & 0x0f {
        1 => Frame::Text(String::from_utf8_lossy(&data).into_owned()),
        8 => Frame::Close(match data.get(..2) {
            Some(code) => format!(" ({} {})", u16::from_be_bytes([code[0], code[1]]), String::from_utf8_lossy(&data[2..])).replace(" )", ")"),
            None => String::new(),
        }),
        9 => Frame::Ping(data),
        _ => Frame::Other,
    })
}

/// One frame from a client: masked, as it has to be.
fn encoded(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut mask = [0u8; 4];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut mask);
    let mut out = vec![0x80 | kind];
    match data.len() {
        n @ 0..126 => out.push(0x80 | n as u8),
        n => {
            out.push(0x80 | 126);
            out.extend((n.min(LONGEST) as u16).to_be_bytes());
        }
    }
    out.extend(mask);
    out.extend(data.iter().take(LONGEST).zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    out
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use forkrail_common::connected::{link_proven, new_key};
    use hyper::Response;
    use hyper::body::Incoming;
    use tokio::sync::mpsc;

    use super::*;

    #[test]
    fn http_dates() {
        for (text, unix) in [("Thu, 01 Jan 1970 00:00:00 GMT", 0), ("Tue, 29 Feb 2028 23:59:59 GMT", 1_835_481_599), ("Tue, 29 Dec 2026 13:16:05 GMT", 1_798_550_165)] {
            assert_eq!(httpdate(text), Some(unix), "{text}");
        }
        assert_eq!((httpdate("yesterday"), httpdate("Tue, 29 Dez 2026 13:16:05 GMT")), (None, None));
    }

    /// Cloud's end: what's to be said on a link, and what this server says. `ahead` is by how much
    /// its clock is.
    async fn cloud(public: String, ahead: i64) -> (String, mpsc::Receiver<(Vec<u8>, mpsc::Sender<Vec<u8>>)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("ws://{}/", listener.local_addr().unwrap());
        let (heard, hears) = mpsc::channel(16);
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (public, heard) = (public.clone(), heard.clone());
                let service = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                    let (public, heard) = (public.clone(), heard.clone());
                    async move {
                        let now = unix_now().saturating_add_signed(ahead);
                        let date = if ahead == 0 { "Tue".to_owned() } else { format!("Thu, 01 Jan 1970 {:02}:{:02}:{:02} GMT", now % 86_400 / 3600, now % 3600 / 60, now % 60).replace("01 Jan 1970", &day(now)) };
                        let answer = Response::builder().header(DATE, date);
                        let proven = link_proven(&public, "srv1", req.headers()[PASS].to_str().unwrap(), now);
                        if !proven {
                            return Ok::<_, Infallible>(answer.status(401).body(Empty::<Bytes>::new()).unwrap());
                        }
                        let up = hyper::upgrade::on(&mut req);
                        tokio::spawn(async move {
                            let mut io = TokioIo::new(up.await.unwrap());
                            let (says_tx, mut says) = mpsc::channel::<Vec<u8>>(4);
                            let mut buffer = vec![0u8; 512];
                            loop {
                                tokio::select! {
                                    Ok(n) = io.read(&mut buffer) => {
                                        if n == 0 { return }
                                        heard.send((unmasked(&buffer[..n]), says_tx.clone())).await.unwrap();
                                    }
                                    Some(word) = says.recv() => {
                                        if word.is_empty() { return }
                                        io.write_all(&word).await.unwrap();
                                    }
                                }
                            }
                        });
                        Ok(answer.status(101).header(CONNECTION, "upgrade").header(UPGRADE, "websocket").body(Empty::new()).unwrap())
                    }
                });
                tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(tcp), service).with_upgrades());
            }
        });
        (address, hears)
    }

    fn day(unix: u64) -> String {
        // Enough for the test: found by asking the function under test.
        (0..32).flat_map(|d| ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].map(|m| (d, m)))
            .flat_map(|(d, m)| (2025..2040).map(move |y| format!("{d:02} {m} {y}")))
            .find(|day| httpdate(&format!("Thu, {day} 00:00:00 GMT")) == Some(unix / 86_400 * 86_400) && !day.starts_with("00"))
            .unwrap()
    }

    fn unmasked(frame: &[u8]) -> Vec<u8> {
        assert_eq!(frame[1] & 0x80, 0x80, "a client's frames are masked");
        frame[6..].iter().zip(frame[2..6].iter().cycle()).map(|(b, m)| b ^ m).collect()
    }

    fn plain(kind: u8, text: &str) -> Vec<u8> {
        [&[0x80 | kind, text.len() as u8], text.as_bytes()].concat()
    }

    #[tokio::test]
    async fn the_link_is_held_and_opened_again() {
        let (private, public) = new_key();
        let (link, mut hears) = cloud(public, 0).await;
        let clock = Arc::new(AtomicI64::new(0));
        let (says, connected) = watch::channel(None);
        let (stop, stopped) = watch::channel(false);
        let key = private.clone();
        let kept = tokio::spawn(keep(connected, clock.clone(), move || std::future::ready(Ok(key.clone())), stopped));
        says.send_replace(Some(Arc::new(Connected { server: "srv1".into(), link: Some(link.clone()), ..Default::default() })));
        let (word, cloud) = hears.recv().await.unwrap();
        assert_eq!(word, b"ping");
        // In two pieces, with something else before it.
        cloud.send(plain(TEXT, "pong")).await.unwrap();
        let ask = plain(TEXT, "ask 7");
        cloud.send(ask[..3].to_vec()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        cloud.send(ask[3..].to_vec()).await.unwrap();
        assert_eq!(hears.recv().await.unwrap().0, b"here 7");
        // Broken off, it's back a second later.
        cloud.send(Vec::new()).await.unwrap();
        let (word, _) = tokio::time::timeout(Duration::from_secs(5), hears.recv()).await.unwrap().unwrap();
        assert_eq!(word, b"ping");
        stop.send_replace(true);
        kept.await.unwrap();
        // Another server's key opens nothing.
        let refused = hold(&link, "srv1", &new_key().0, &clock).await.unwrap_err();
        assert_eq!(refused, "Cloud answered 401 Unauthorized");
    }

    #[tokio::test]
    async fn a_wrong_clock_is_put_right() {
        let (private, public) = new_key();
        let (link, mut hears) = cloud(public, 7200).await;
        let clock = Arc::new(AtomicI64::new(0));
        let (held, now) = (clock.clone(), link.clone());
        let holding = tokio::spawn(async move { hold(&now, "srv1", &private, &held).await });
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), hears.recv()).await.unwrap().unwrap().0, b"ping");
        assert!((7198..=7202).contains(&clock.load(Ordering::Relaxed)));
        holding.abort();
    }
}
