//! The router as the DNS server of one name, `_acme-challenge.<base>`, on a server of one's own:
//! with an NS record there that names the server, it answers Let's Encrypt's question itself and
//! gets a certificate for `*.<base>`, whichever provider the domain's DNS is at (`acme.rs`).
//!
//! It listens only while a certificate is asked for, and answers for that name alone: everything
//! else is refused, in an answer no bigger than its question, so it's no use to anyone who wants
//! to send others traffic they didn't ask for.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinSet;

use crate::BoxError;

const NS: u16 = 2;
const SOA: u16 = 6;
const TXT: u16 = 16;
const ANY: u16 = 255;
/// Seconds an answer may be kept: a second challenge for the name must not get the first one's.
const TTL: u32 = 1;
/// How long someone who asks over TCP may take.
const TCP_TIMEOUT: Duration = Duration::from_secs(5);
/// How many may ask over TCP at once.
const TCP_AT_ONCE: usize = 32;

/// What the server says of `name`.
struct Zone {
    /// Lowercase, without a trailing dot.
    name: String,
    /// The name of its server: the base domain, which points here.
    server: String,
    values: Vec<String>,
}

/// Answers until it's dropped.
pub struct Serving {
    _tasks: JoinSet<()>,
}

/// Answer TXT questions for `name` with `values` on `listen` (UDP and TCP).
pub async fn serve(listen: SocketAddr, name: &str, server: &str, values: Vec<String>) -> Result<Serving, BoxError> {
    let zone = Arc::new(Zone { name: name.to_ascii_lowercase(), server: server.to_ascii_lowercase(), values });
    let udp = UdpSocket::bind(listen).await.map_err(|e| format!("answering DNS on {listen}: {e}"))?;
    let tcp = TcpListener::bind(udp.local_addr()?).await.map_err(|e| format!("answering DNS on {listen} (TCP): {e}"))?;
    let mut tasks = JoinSet::new();
    let of_udp = zone.clone();
    tasks.spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, from)) = udp.recv_from(&mut buf).await else { continue };
            if let Some(answer) = answer(&buf[..n], &of_udp) {
                let _ = udp.send_to(&answer, from).await;
            }
        }
    });
    tasks.spawn(async move {
        // Ends with this task, and everyone in it.
        let mut asking = JoinSet::new();
        loop {
            while asking.try_join_next().is_some() {}
            let Ok((mut stream, _)) = tcp.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            if asking.len() >= TCP_AT_ONCE {
                continue;
            }
            let zone = zone.clone();
            asking.spawn(async move {
                let one = async {
                    let len = stream.read_u16().await? as usize;
                    let mut query = vec![0; len.min(1500)];
                    stream.read_exact(&mut query).await?;
                    if let Some(answer) = answer(&query, &zone) {
                        stream.write_all(&[&(answer.len() as u16).to_be_bytes()[..], &answer].concat()).await?;
                        stream.shutdown().await?;
                    }
                    Ok::<_, std::io::Error>(())
                };
                let _ = tokio::time::timeout(TCP_TIMEOUT, one).await;
            });
        }
    });
    Ok(Serving { _tasks: tasks })
}

/// The answer to `query`, or none for what isn't a question.
fn answer(query: &[u8], zone: &Zone) -> Option<Vec<u8>> {
    let header: [u8; 12] = query.get(..12)?.try_into().ok()?;
    // A question, not an answer.
    if header[2] & 0x80 != 0 {
        return None;
    }
    let opcode = header[2] >> 3 & 0xf;
    let one = u16::from_be_bytes([header[4], header[5]]) == 1;
    let question = question(&query[12..]).filter(|_| one && opcode == 0);
    let Some((name, rtype, class, raw)) = question else {
        return Some(head(&header, if opcode == 0 { 1 } else { 4 }, false, 0, 0, 0));
    };
    let inside = name == zone.name || name.strip_suffix(&zone.name).is_some_and(|rest| rest.ends_with('.'));
    if !inside || class != 1 {
        // Refused, and no longer than what was asked.
        let mut out = head(&header, 5, false, 1, 0, 0);
        out.extend_from_slice(raw);
        return Some(out);
    }
    let mut records = Vec::new();
    let mut count = 0;
    if name == zone.name {
        if rtype == TXT || rtype == ANY {
            for value in &zone.values {
                let mut data = Vec::with_capacity(value.len() + 1);
                for part in value.as_bytes().chunks(255) {
                    data.push(part.len() as u8);
                    data.extend_from_slice(part);
                }
                record(&mut records, TXT, &data);
                count += 1;
            }
        }
        if rtype == NS || rtype == ANY {
            record(&mut records, NS, &wire_name(&zone.server));
            count += 1;
        }
        if rtype == SOA || rtype == ANY {
            record(&mut records, SOA, &soa(zone));
            count += 1;
        }
    }
    // Nothing of the kind, or no such name: the zone's SOA says how long that may be kept.
    let authority = u16::from(count == 0);
    let mut out = head(&header, if name == zone.name { 0 } else { 3 }, true, 1, count, authority);
    out.extend_from_slice(raw);
    out.extend_from_slice(&records);
    if count == 0 {
        // Under its own name: the question's may be one below it.
        out.extend_from_slice(&wire_name(&zone.name));
        fields(&mut out, SOA, &soa(zone));
    }
    Some(out)
}

/// The first question: its name in lowercase, its type and class, and its bytes as they came
/// (resolvers mix the case of a name, and expect it back so).
fn question(asked: &[u8]) -> Option<(String, u16, u16, &[u8])> {
    let mut labels = Vec::new();
    let mut at = 0;
    loop {
        let len = *asked.get(at)? as usize;
        at += 1;
        match len {
            0 => break,
            1..=63 => labels.push(String::from_utf8_lossy(asked.get(at..at + len)?).to_ascii_lowercase()),
            // A pointer has nothing before it to point at.
            _ => return None,
        }
        at += len;
        if at > 255 {
            return None;
        }
    }
    let [t1, t2, c1, c2] = *asked.get(at..at + 4)? else { return None };
    Some((labels.join("."), u16::from_be_bytes([t1, t2]), u16::from_be_bytes([c1, c2]), &asked[..at + 4]))
}

fn head(asked: &[u8; 12], code: u8, ours: bool, questions: u16, answers: u16, authority: u16) -> Vec<u8> {
    // An answer, with the question's opcode and whether it wanted recursion, which isn't offered.
    let flags = 0x80 | asked[2] & 0x79 | if ours { 0x04 } else { 0 };
    let mut out = vec![asked[0], asked[1], flags, code];
    for n in [questions, answers, authority, 0] {
        out.extend_from_slice(&n.to_be_bytes());
    }
    out
}

/// A record of the question's own name, which the message has at byte 12.
fn record(out: &mut Vec<u8>, rtype: u16, data: &[u8]) {
    out.extend_from_slice(&[0xc0, 12]);
    fields(out, rtype, data);
}

fn fields(out: &mut Vec<u8>, rtype: u16, data: &[u8]) {
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&[0, 1]);
    out.extend_from_slice(&TTL.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
}

fn soa(zone: &Zone) -> Vec<u8> {
    let mut data = wire_name(&zone.server);
    data.extend(wire_name(&format!("hostmaster.{}", zone.server)));
    // Serial, refresh, retry, expire, and how long "there's none" may be kept.
    for n in [1, 3600, 600, 86_400, TTL] {
        data.extend_from_slice(&n.to_be_bytes());
    }
    data
}

fn wire_name(name: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len() + 2);
    for label in name.split('.').filter(|l| !l.is_empty() && l.len() <= 63) {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "_acme-challenge.apps.example.com";

    fn zone() -> Zone {
        Zone { name: NAME.into(), server: "apps.example.com".into(), values: vec!["one".into(), "x".repeat(300)] }
    }

    fn asked(name: &str, rtype: u16) -> Vec<u8> {
        let mut query = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        query.extend(wire_name(name));
        query.extend_from_slice(&rtype.to_be_bytes());
        query.extend_from_slice(&[0, 1]);
        query
    }

    /// An answer's code and its counts of questions, answers and authorities.
    fn said(out: &[u8]) -> (u8, [u8; 3]) {
        (out[3] & 0xf, [out[5], out[7], out[9]])
    }

    #[test]
    fn answers_its_name_alone() {
        let out = answer(&asked("_ACME-Challenge.apps.example.com", TXT), &zone()).unwrap();
        assert_eq!(said(&out), (0, [1, 2, 0]));
        assert_eq!((&out[..2], out[2]), (&[0xab, 0xcd][..], 0x85), "its id, an answer, its own, recursion was wanted");
        assert!(out.windows(4).any(|w| w == b"ACME"), "the name comes back as it was written");
        assert_eq!(said(&answer(&asked(NAME, 1), &zone()).unwrap()), (0, [1, 0, 1]), "no address there");
        assert_eq!(said(&answer(&asked(NAME, NS), &zone()).unwrap()), (0, [1, 1, 0]));
        assert_eq!(said(&answer(&asked(&format!("x.{NAME}"), TXT), &zone()).unwrap()), (3, [1, 0, 1]));
        for other in ["apps.example.com", "example.com", "x_acme-challenge.apps.example.com", "."] {
            let query = asked(other, ANY);
            let out = answer(&query, &zone()).unwrap();
            assert_eq!((said(&out), out.len()), ((5, [1, 0, 0]), query.len()), "{other}");
        }
    }

    #[test]
    fn nothing_odd_gets_more_than_it_sent() {
        assert!(answer(b"short", &zone()).is_none());
        let mut reply = asked(NAME, TXT);
        reply[2] |= 0x80;
        assert!(answer(&reply, &zone()).is_none(), "an answer isn't answered");
        for (at, to) in [(5, 2), (12, 0xc0), (12, 200), (2, 0x28)] {
            let mut odd = asked(NAME, TXT);
            odd[at] = to;
            let out = answer(&odd, &zone()).unwrap();
            assert!(out.len() <= odd.len() && out[3] & 0xf != 0, "{at}");
        }
        for cut in 12..asked(NAME, TXT).len() {
            assert!(answer(&asked(NAME, TXT)[..cut], &zone()).is_none_or(|out| out.len() == 12));
        }
    }

    #[tokio::test]
    async fn over_udp_and_tcp_until_dropped() {
        let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let listen = probe.local_addr().unwrap();
        drop(probe);
        let serving = serve(listen, NAME, "apps.example.com", vec!["proof".into()]).await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(&asked(NAME, TXT), listen).await.unwrap();
        let mut buf = [0; 1500];
        let (n, _) = tokio::time::timeout(TCP_TIMEOUT, client.recv_from(&mut buf)).await.unwrap().unwrap();
        assert!(buf[..n].ends_with(b"\x05proof"));
        let mut tcp = tokio::net::TcpStream::connect(listen).await.unwrap();
        let query = asked(NAME, TXT);
        tcp.write_all(&[&(query.len() as u16).to_be_bytes()[..], &query].concat()).await.unwrap();
        let mut whole = Vec::new();
        tcp.read_to_end(&mut whole).await.unwrap();
        assert_eq!(&whole[2..], &buf[..n]);
        drop(serving);
        tokio::task::yield_now().await;
        assert!(tokio::net::TcpStream::connect(listen).await.is_err());
    }
}
