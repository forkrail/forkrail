//! One email to one person through the owner's own SMTP server: always encrypted, from the first
//! byte (port 465) or from STARTTLS on, before anything else is said.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use forkrail_cli::fetch::Http;
use forkrail_cli::state::rfc3339;
use forkrail_common::random_hex;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::words::Written;

const CONNECT: Duration = Duration::from_secs(10);
/// For all of it: a provider that holds an answer back is given up.
const WHOLE: Duration = Duration::from_secs(40);
/// A provider's answer is a few lines.
const LONGEST_LINE: u64 = 4096;

pub struct Server<'a> {
    pub host: &'a str,
    pub port: u16,
    /// Encrypted from the first byte; STARTTLS otherwise.
    pub tls: bool,
    /// A user and a password.
    pub login: Option<(&'a str, &'a str)>,
}

pub struct From<'a> {
    pub address: &'a str,
    pub name: &'a str,
}

/// Send it; its id.
pub async fn send(http: &Http, server: &Server<'_>, from: &From<'_>, to: &str, mail: &Written) -> Result<String> {
    for address in [from.address, to] {
        if !valid(address) {
            bail!("not an email address: {address:?}");
        }
    }
    let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let id = format!("<{}@{}>", random_hex(16), from.address.rsplit_once('@').map_or("forkrail", |(_, domain)| domain));
    let message = message(from, to, mail, &id, at);
    let all = async {
        let tcp = tokio::time::timeout(CONNECT, TcpStream::connect((server.host, server.port))).await;
        let tcp = tcp.map_err(|_| anyhow!("no answer within {} s", CONNECT.as_secs())).and_then(|t| Ok(t?)).with_context(|| format!("connecting to {}:{}", server.host, server.port))?;
        if server.tls {
            let mut talk = Talk(BufReader::new(http.secure(server.host, tcp).await?));
            talk.hear(&[220]).await?;
            return talk.rest(server, from.address, to, &message).await;
        }
        let mut talk = Talk(BufReader::new(tcp));
        talk.hear(&[220]).await?;
        if !talk.hello().await?.iter().any(|can| can.eq_ignore_ascii_case("STARTTLS")) {
            bail!("{} has no STARTTLS on port {}: try TLS on 465", server.host, server.port);
        }
        talk.say("STARTTLS", &[220]).await?;
        // Whatever came before the encryption isn't the server's word.
        if !talk.0.buffer().is_empty() {
            bail!("{} said more than it should before the encryption", server.host);
        }
        Talk(BufReader::new(http.secure(server.host, talk.0.into_inner()).await?)).rest(server, from.address, to, &message).await
    };
    tokio::time::timeout(WHOLE, all).await.map_err(|_| anyhow!("{} took longer than {} s", server.host, WHOLE.as_secs()))??;
    Ok(id)
}

struct Talk<S>(BufReader<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> Talk<S> {
    /// The answer's lines without their numbers, if its number is one of `wanted`.
    async fn hear(&mut self, wanted: &[u16]) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        loop {
            let mut line = Vec::new();
            (&mut self.0).take(LONGEST_LINE).read_until(b'\n', &mut line).await?;
            let line = String::from_utf8_lossy(&line).trim_end().to_owned();
            if line.is_empty() || lines.len() > 100 {
                bail!("the mail server ended the connection");
            }
            let (code, rest) = line.split_at_checked(3).with_context(|| format!("not a mail server's answer: {line:?}"))?;
            let (more, text) = (rest.starts_with('-'), rest.get(1..).unwrap_or_default());
            lines.push(text.to_owned());
            if more {
                continue;
            }
            return match code.parse::<u16>() {
                Ok(code) if wanted.contains(&code) => Ok(lines),
                Ok(code) => Err(anyhow!("the mail server answered {code}: {}", lines.join(" "))),
                Err(_) => Err(anyhow!("not a mail server's answer: {line:?}")),
            };
        }
    }

    async fn say(&mut self, line: &str, wanted: &[u16]) -> Result<Vec<String>> {
        self.0.write_all(format!("{line}\r\n").as_bytes()).await?;
        self.0.flush().await?;
        self.hear(wanted).await
    }

    /// What the server can do.
    async fn hello(&mut self) -> Result<Vec<String>> {
        // A name of ours says nothing that its address doesn't.
        self.say("EHLO forkrail", &[250]).await
    }

    /// Once it's encrypted: sign in, and hand the message over.
    async fn rest(&mut self, server: &Server<'_>, from: &str, to: &str, message: &str) -> Result<()> {
        let can = self.hello().await?;
        if let Some((user, password)) = server.login {
            let ways: Vec<&str> = can.iter().filter_map(|c| c.strip_prefix("AUTH ").or(c.strip_prefix("AUTH="))).flat_map(str::split_whitespace).collect();
            if ways.contains(&"PLAIN") || !ways.contains(&"LOGIN") {
                self.say(&format!("AUTH PLAIN {}", BASE64.encode(format!("\0{user}\0{password}"))), &[235]).await?;
            } else {
                self.say("AUTH LOGIN", &[334]).await?;
                self.say(&BASE64.encode(user), &[334]).await?;
                self.say(&BASE64.encode(password), &[235]).await?;
            }
        }
        self.say(&format!("MAIL FROM:<{from}>"), &[250]).await?;
        self.say(&format!("RCPT TO:<{to}>"), &[250, 251]).await?;
        self.say("DATA", &[354]).await?;
        // The message is base64 but for its headers: no line of it is a dot alone.
        self.0.write_all(message.as_bytes()).await?;
        self.say("\r\n.", &[250]).await?;
        // It has it: whether it says goodbye doesn't matter.
        let _ = self.say("QUIT", &[221]).await;
        Ok(())
    }
}

/// An address that a command and a header can have as it is.
fn valid(address: &str) -> bool {
    let Some((name, domain)) = address.rsplit_once('@') else { return false };
    let plain = |c: char| !c.is_whitespace() && !c.is_control() && !"<>()[]\\,;:\"@".contains(c);
    address.len() <= 254 && !name.is_empty() && domain.contains('.') && address.is_ascii() && name.chars().all(plain) && domain.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
}

/// The whole message, its text and its HTML, with CRLF lines of a length that any server takes.
fn message(from: &From<'_>, to: &str, mail: &Written, id: &str, at: u64) -> String {
    let part = format!("forkrail-{}", random_hex(12));
    let name: String = from.name.chars().filter(|c| !c.is_control()).collect();
    let sender = if name.trim().is_empty() { from.address.to_owned() } else { format!("{} <{}>", encoded(name.trim()), from.address) };
    let mut out = format!("From: {sender}\r\nTo: {to}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: {id}\r\nMIME-Version: 1.0\r\nAuto-Submitted: auto-generated\r\nContent-Type: multipart/alternative; boundary=\"{part}\"\r\n", encoded(&mail.subject), date(at));
    for (kind, text) in [("plain", &mail.text), ("html", &mail.html)] {
        out.push_str(&format!("\r\n--{part}\r\nContent-Type: text/{kind}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"));
        let coded = BASE64.encode(text);
        for line in coded.as_bytes().chunks(76) {
            out.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
            out.push_str("\r\n");
        }
    }
    out.push_str(&format!("\r\n--{part}--"));
    out
}

/// A header's text as RFC 2047 has it, in words of at most 75 characters that break nowhere within
/// a letter; it can hold no line of its own.
fn encoded(text: &str) -> String {
    let mut words: Vec<String> = vec![String::new()];
    for c in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        if words.last().is_some_and(|w| w.len() + c.len_utf8() > 45) {
            words.push(String::new());
        }
        words.last_mut().expect("one word at least").push(c);
    }
    words.iter().map(|w| format!("=?utf-8?B?{}?=", BASE64.encode(w))).collect::<Vec<_>>().join("\r\n ")
}

/// `Sun, 27 Dec 2026 23:45:00 +0000`.
fn date(at: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let iso = rfc3339(at);
    let month: usize = iso[5..7].parse().unwrap_or(1);
    format!("{}, {} {} {} {} +0000", DAYS[(at / 86_400 % 7) as usize], &iso[8..10], MONTHS[month - 1], &iso[..4], &iso[11..19])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    #[test]
    fn headers_hold_one_line_each() {
        assert_eq!(encoded("Deployment failed: shop"), "=?utf-8?B?RGVwbG95bWVudCBmYWlsZWQ6IHNob3A=?=");
        let long = encoded(&"añ\nb ".repeat(40));
        assert!(long.split("\r\n ").all(|w| w.len() <= 75 && w.starts_with("=?utf-8?B?") && w.ends_with("?=")), "{long}");
        assert_eq!(date(1_798_415_100), "Sun, 27 Dec 2026 23:45:00 +0000");
        for bad in ["", "a", "a@b", "a@b.c\r\nBcc: d@e.f", "a b@c.de", "<a@b.cd>", "a@b@c.de"] {
            assert!(!valid(bad), "{bad:?}");
        }
        assert!(valid("ada+forkrail@example.co.uk"));
    }

    #[test]
    fn a_message_has_both_its_parts() {
        let mail = Written { subject: "Hi".into(), text: "é ".repeat(100), html: "<p>.</p>".into() };
        let whole = message(&From { address: "a@example.com", name: "Our \"server\"\r\nBcc: x@y.zz" }, "b@example.com", &mail, "<1@example.com>", 0);
        let (headers, body) = whole.split_once("\r\n\r\n").unwrap();
        assert!(!headers.contains("Bcc") && headers.contains("\r\nTo: b@example.com\r\n") && headers.contains("Date: Thu, 01 Jan 1970 00:00:00 +0000"), "{headers}");
        assert!(whole.split("\r\n").all(|l| l.len() <= 78 || l.starts_with("Content-Type") || l.starts_with("Message-ID")) && !whole.split("\r\n").any(|l| l == "."), "{whole}");
        assert_eq!(body.matches("Content-Transfer-Encoding: base64").count(), 2);
    }

    /// Say `script`'s answers one after another, and give back what was heard.
    async fn play(mut end: DuplexStream, script: &[&str]) -> String {
        let mut heard = String::new();
        for answer in script {
            end.write_all(format!("{answer}\r\n").as_bytes()).await.unwrap();
            let mut chunk = vec![0; 64 << 10];
            // The message and the dot after it may come apart.
            loop {
                let n = end.read(&mut chunk).await.unwrap();
                heard.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if n == 0 || !answer.starts_with("354") || heard.ends_with("\r\n.\r\n") {
                    break;
                }
            }
        }
        heard
    }

    #[tokio::test]
    async fn it_signs_in_and_hands_the_message_over() {
        let server = Server { host: "smtp.example.com", port: 465, tls: true, login: Some(("ada", "s3cret")) };
        let (ours, theirs) = tokio::io::duplex(64 << 10);
        let heard = tokio::spawn(play(theirs, &["220 hi", "250-smtp.example.com\r\n250 AUTH LOGIN PLAIN", "235 ok", "250 ok", "250 ok", "354 go", "250 queued", "221 bye"]));
        let mut talk = Talk(BufReader::new(ours));
        talk.hear(&[220]).await.unwrap();
        talk.rest(&server, "a@example.com", "b@example.com", "Subject: x\r\n\r\nbody").await.unwrap();
        drop(talk);
        assert_eq!(heard.await.unwrap(), "EHLO forkrail\r\nAUTH PLAIN AGFkYQBzM2NyZXQ=\r\nMAIL FROM:<a@example.com>\r\nRCPT TO:<b@example.com>\r\nDATA\r\nSubject: x\r\n\r\nbody\r\n.\r\nQUIT\r\n");
    }

    #[tokio::test]
    async fn a_refusal_is_said_in_the_servers_words() {
        let (ours, theirs) = tokio::io::duplex(64 << 10);
        let heard = tokio::spawn(play(theirs, &["250 AUTH LOGIN", "334 VXNlcm5hbWU6", "334 UGFzc3dvcmQ6", "535-5.7.8 Wrong\r\n535 password"]));
        let server = Server { host: "smtp.example.com", port: 587, tls: false, login: Some(("ada", "no")) };
        let wrong = Talk(BufReader::new(ours)).rest(&server, "a@example.com", "b@example.com", "").await.unwrap_err();
        assert_eq!(wrong.to_string(), "the mail server answered 535: 5.7.8 Wrong password");
        assert!(heard.await.unwrap().starts_with("EHLO forkrail\r\nAUTH LOGIN\r\nYWRh\r\nbm8=\r\n"));
    }
}
