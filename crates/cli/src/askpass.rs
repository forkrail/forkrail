//! What `ssh` and `sudo` ask (a password, a key's passphrase, whether a server is the right one), shown
//! on the setup page in place of a terminal. Both run a program of one's own for that (`SSH_ASKPASS`,
//! `SUDO_ASKPASS`) and read the answer from it: here it's this program again, which passes the question to
//! the page it was started for ([`crate::install::page`]) and waits.
//!
//! Nothing is kept: an answer goes from the page to whoever asked.

use std::io::{Read, Write};
use std::net::TcpStream;

use tokio::process::Command;

/// Where the page listens, as `127.0.0.1:PORT`: with this in its environment, this program asks there.
const AT_ENV: &str = "FORKRAIL_ASKPASS_AT";
const KEY_ENV: &str = "FORKRAIL_ASKPASS_KEY";
/// The header the key goes in, and the path.
pub const KEY_HEADER: &str = "x-forkrail-ask";
pub const PATH: &str = "/ask";
/// What kind of question it is, as OpenSSH says it: `confirm` for yes or no, `none` for something that's
/// only shown (touch your security key).
pub const KIND_HEADER: &str = "x-forkrail-kind";

/// Who answers: a page, by its address and the key for this alone.
#[derive(Clone, Debug)]
pub struct Asker {
    pub at: String,
    pub key: String,
}

impl Asker {
    /// Have what `command` runs ask the page.
    pub fn answers(&self, command: &mut Command) {
        let Ok(this) = std::env::current_exe() else { return };
        command.env(AT_ENV, &self.at).env(KEY_ENV, &self.key).env("SSH_ASKPASS", &this).env("SUDO_ASKPASS", &this).env("SSH_ASKPASS_REQUIRE", "force");
        // An older OpenSSH asks a program only when there's a display.
        if std::env::var_os("DISPLAY").is_none() {
            command.env("DISPLAY", ":0");
        }
    }
}

/// Run as `ssh`'s or `sudo`'s askpass program: ask, print the answer, and say how to end. None when
/// this is an ordinary run.
pub fn asked() -> Option<i32> {
    let at = std::env::var(AT_ENV).ok()?;
    let key = std::env::var(KEY_ENV).ok()?;
    let kind = std::env::var("SSH_ASKPASS_PROMPT").unwrap_or_default();
    let question = std::env::args().nth(1).unwrap_or_default();
    Some(match ask(&at, &key, &kind, &question) {
        Some(answer) if kind == "confirm" => i32::from(!answer.eq_ignore_ascii_case("yes")),
        Some(answer) => i32::from(writeln!(std::io::stdout(), "{answer}").is_err()),
        None => 1,
    })
}

fn ask(at: &str, key: &str, kind: &str, question: &str) -> Option<String> {
    let mut stream = TcpStream::connect(at).ok()?;
    let kind = if matches!(kind, "confirm" | "none") { kind } else { "" };
    write!(stream, "POST {PATH} HTTP/1.1\r\nhost: {at}\r\n{KEY_HEADER}: {key}\r\n{KIND_HEADER}: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{question}", question.len()).ok()?;
    let mut said = Vec::new();
    stream.read_to_end(&mut said).ok()?;
    let said = String::from_utf8(said).ok()?;
    let (head, answer) = said.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.1 200").then(|| answer.to_owned())
}
