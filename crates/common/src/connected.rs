//! A server of one's own that Forkrail Cloud sends visitors to. Its apps' addresses then lead to
//! Cloud, which passes each request on to this server, or runs it elsewhere when the server has no
//! time for it or doesn't answer. Nothing here does anything until someone connects the server.
//!
//! Cloud proves its requests with a pass: a signature of its own over the server's id and a time a
//! minute or two away. The server knows Cloud's public keys only, so nothing on it could be used to
//! pass for Cloud, here or on another server. In the other direction the server signs with a key it
//! made itself, which never leaves it.
//!
//! The names below are what both sides call things: Cloud's own code reads them from here too.

use serde::{Deserialize, Serialize};

#[cfg(feature = "connected")]
pub use proofs::{command_pass, link_proof, link_proven, load_pass, logs_pass, new_key, pass, read_key};

/// Every header that's between Cloud and a server begins with it. None ever comes from a visitor or
/// goes on to an app.
pub const PREFIX: &str = "x-forkrail-cloud";
/// Cloud's pass (`pass`).
pub const PASS: &str = "x-forkrail-cloud";
/// Which of the server's apps the request is for: a project, whose production it is then, or
/// `project/deployment`.
pub const APP: &str = "x-forkrail-cloud-app";
/// The host the visitor asked for, and the visitor's address.
pub const HOST: &str = "x-forkrail-cloud-host";
pub const CLIENT: &str = "x-forkrail-cloud-client";
/// The visitor's own `Cache-Control` and `Accept-Encoding`, if any: the request's are of the way
/// between Cloud and the server, where nothing is to be kept, and more can be read.
pub const CACHING: &str = "x-forkrail-cloud-cache-control";
pub const ENCODING: &str = "x-forkrail-cloud-accept-encoding";
/// `1`: Cloud can run it elsewhere, so the server says at once when it has no time for it.
pub const MAY_LEAVE: &str = "x-forkrail-cloud-may-leave";
/// `1`: a visitor who has no state here yet (no cookie, no login), whom Cloud may send elsewhere
/// before asking.
pub const NEW: &str = "x-forkrail-cloud-new";
/// The request's id at Cloud. It has the same one here, so that what the app prints for it is found by
/// it from there too.
pub const REQUEST: &str = "x-forkrail-cloud-request";

/// The release that this program is of. It's the CLI's version: the other crates' own stay as they are.
pub fn release() -> &'static str {
    include_str!("../../cli/Cargo.toml").lines().find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"')).unwrap_or("unknown")
}

/// On every answer: how many in a thousand new visitors should go elsewhere from now on.
pub const SHARE: &str = "x-forkrail-cloud-share";
/// On an answer in place of the app's: why the request wasn't run (`busy`, `starting`, `unknown`,
/// `failed`). Whatever it was, it can run elsewhere now.
pub const REFUSED: &str = "x-forkrail-cloud-refused";
/// `1`: the app hasn't answered yet. What follows is a line break now and then for as long as that
/// takes, then one line of JSON (`LateHead`), then the answer's body.
pub const LATE: &str = "x-forkrail-cloud-late";
/// How long the server had the request, in milliseconds: from its first line here until the app's answer
/// began. Of the time Cloud waited, the rest was the way here and back. In a late answer it's in the
/// `LateHead`.
pub const TOOK: &str = "x-forkrail-cloud-took";

/// Where Cloud's page about a server asks how busy it is (`load_pass`), every few seconds while someone
/// looks at it. The router answers, so that nothing has to wake for it.
pub const LOAD: &str = "/api/v1/load";

/// How far ahead a pass may be made: one that somebody got hold of is worth nothing soon.
pub const PASS_FOR_S: u64 = 600;
/// How far apart the two clocks may be.
pub const CLOCK_S: u64 = 60;

/// In the routing table of a connected server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connected {
    /// The server's id at Cloud.
    pub server: String,
    /// Cloud's public keys (Ed25519, hex): a pass made with any of them is Cloud's.
    pub keys: Vec<String>,
    /// The same for what Cloud itself asks of the server's dashboard (a deploy), which its routers,
    /// who send the visitors, can't.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_keys: Vec<String>,
    /// Where the server's live link goes (`wss://…`). None: it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// The name Cloud reaches the server by, which it has a certificate for (`certs/<name>.*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(flatten)]
    pub unknown: crate::unknown::Unknown,
}

/// The first line of a late answer that isn't empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LateHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

#[cfg(feature = "connected")]
mod proofs {
    use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

    use super::{CLOCK_S, Connected, PASS_FOR_S};

    /// What a signature is over: what it's for, whose server, and until when (Unix seconds).
    fn message(what: &str, server: &str, until: u64) -> String {
        format!("forkrail-cloud.{what}.{server}.{until}")
    }

    /// `<until>.<signature>`, with the private `key` (PKCS#8).
    fn sign(key: &Ed25519KeyPair, what: &str, server: &str, until: u64) -> String {
        format!("{until}.{}", crate::hex(key.sign(message(what, server, until).as_bytes()).as_ref()))
    }

    fn verify(keys: &[String], what: &str, server: &str, text: &str, now: u64) -> Option<u64> {
        let (until, signature) = text.split_once('.')?;
        let (until, signature) = (until.parse::<u64>().ok()?, unhex(signature)?);
        if until + CLOCK_S < now || until > now + PASS_FOR_S + CLOCK_S {
            return None;
        }
        let message = message(what, server, until);
        keys.iter().filter_map(|key| unhex(key)).any(|key| UnparsedPublicKey::new(&ED25519, key).verify(message.as_bytes(), &signature).is_ok()).then_some(until)
    }

    /// Cloud's pass for `server`, good until `until`.
    pub fn pass(key: &Ed25519KeyPair, server: &str, until: u64) -> String {
        sign(key, "visit", server, until)
    }

    /// Cloud's pass for a request of its own to `server`'s dashboard.
    pub fn command_pass(key: &Ed25519KeyPair, server: &str, until: u64) -> String {
        sign(key, "command", server, until)
    }

    /// Cloud's pass for reading the logs of its projects on `server`, and nothing else there.
    pub fn logs_pass(key: &Ed25519KeyPair, server: &str, until: u64) -> String {
        sign(key, "logs", server, until)
    }

    /// Cloud's pass for how busy `server` is (`LOAD`), and nothing else there.
    pub fn load_pass(key: &Ed25519KeyPair, server: &str, until: u64) -> String {
        sign(key, "load", server, until)
    }

    impl Connected {
        /// Until when `pass` is good, if it's Cloud's and for this server.
        pub fn passes(&self, pass: &str, now: u64) -> Option<u64> {
            verify(&self.keys, "visit", &self.server, pass, now)
        }

        /// The same for a `command_pass`.
        pub fn commands(&self, pass: &str, now: u64) -> Option<u64> {
            verify(&self.command_keys, "command", &self.server, pass, now)
        }

        /// The same for a `logs_pass`.
        pub fn reads(&self, pass: &str, now: u64) -> Option<u64> {
            verify(&self.command_keys, "logs", &self.server, pass, now)
        }

        /// The same for a `load_pass`.
        pub fn looks(&self, pass: &str, now: u64) -> Option<u64> {
            verify(&self.command_keys, "load", &self.server, pass, now)
        }
    }

    /// What a server shows Cloud to open its live link, good until `until`.
    pub fn link_proof(key: &Ed25519KeyPair, server: &str, until: u64) -> String {
        sign(key, "link", server, until)
    }

    /// Whether `proof` is by the server with the public `key`.
    pub fn link_proven(key: &str, server: &str, proof: &str, now: u64) -> bool {
        verify(&[key.to_owned()], "link", server, proof, now).is_some()
    }

    /// A new key pair: the private one (PKCS#8, hex) and the public one (hex).
    pub fn new_key() -> (String, String) {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).expect("the system's randomness");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("just made");
        (crate::hex(pkcs8.as_ref()), crate::hex(pair.public_key().as_ref()))
    }

    /// The private key that `new_key` wrote.
    pub fn read_key(text: &str) -> Option<Ed25519KeyPair> {
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(&unhex(text.trim())?).ok()
    }

    fn unhex(s: &str) -> Option<Vec<u8>> {
        if s.is_empty() || !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
    }
}

#[cfg(all(test, feature = "connected"))]
mod tests {
    use super::*;

    #[test]
    fn the_release_is_the_clis_version() {
        assert_eq!(super::release().split('.').filter(|n| n.parse::<u32>().is_ok()).count(), 3, "{}", super::release());
    }

    #[test]
    fn a_pass_is_for_one_server_and_a_while() {
        let (private, public) = new_key();
        let key = read_key(&private).unwrap();
        let connected = Connected { server: "srv1".into(), keys: vec![new_key().1, public.clone()], command_keys: vec![public.clone()], ..Default::default() };
        let now = 1_800_000_000;
        let good = pass(&key, "srv1", now + 120);
        assert_eq!(connected.passes(&good, now), Some(now + 120));
        // Another server's, one that's over, one made for years, one of somebody else's.
        assert_eq!(connected.passes(&pass(&key, "srv2", now + 120), now), None);
        assert_eq!(connected.passes(&good, now + 120 + CLOCK_S + 1), None);
        assert_eq!(connected.passes(&pass(&key, "srv1", now + 86_400), now), None);
        assert_eq!(connected.passes(&pass(&read_key(&new_key().0).unwrap(), "srv1", now + 120), now), None);
        for made_up in ["", "1", ".", &good[..good.len() - 2], &good.replace(&(now + 120).to_string(), &(now + 121).to_string()), "9999999999999999999999.00"] {
            assert_eq!(connected.passes(made_up, now), None, "{made_up}");
        }
        // What opens the link opens nothing else, and the other way round.
        let proof = link_proof(&key, "srv1", now + 60);
        assert!(link_proven(&public, "srv1", &proof, now) && !link_proven(&public, "srv1", &good, now));
        assert_eq!(connected.passes(&proof, now), None);
        // Nor does either pass stand for the other.
        let command = command_pass(&key, "srv1", now + 60);
        assert_eq!((connected.commands(&command, now), connected.passes(&command, now), connected.commands(&good, now)), (Some(now + 60), None, None));
        // One for the logs is no command, and a visitor's key makes none.
        let logs = logs_pass(&key, "srv1", now + 60);
        assert_eq!((connected.reads(&logs, now), connected.commands(&logs, now), connected.passes(&logs, now), connected.reads(&command, now), connected.reads(&good, now)), (Some(now + 60), None, None, None, None));
        assert_eq!(Connected { command_keys: vec![], ..connected.clone() }.reads(&logs, now), None);
        // One for how busy the server is opens neither, and is made with Cloud's own key alone.
        let load = load_pass(&key, "srv1", now + 60);
        assert_eq!((connected.looks(&load, now), connected.reads(&load, now), connected.commands(&load, now), connected.passes(&load, now), connected.looks(&logs, now), connected.looks(&good, now)), (Some(now + 60), None, None, None, None, None));
        assert_eq!(Connected { command_keys: vec![], ..connected.clone() }.looks(&load, now), None);
        // A server that isn't connected takes nobody's word.
        assert_eq!(Connected::default().passes(&good, now), None);
    }
}
