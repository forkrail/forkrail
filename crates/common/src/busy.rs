//! What a server of one's own does with more visitors than it can take. An app first gets more
//! copies; then its requests wait in line for a while, or go to another address where the same app
//! runs too, when its project names one ("overflow"); and what's left hears that the site is busy.
//!
//! The settings are the project's, in the routing table.

use serde::{Deserialize, Serialize};

/// How long a request waits in line unless its project says so, and at most.
pub const WAIT_S: u32 = 10;
pub const MAX_WAIT_S: u32 = 60;
/// Where a request's line in the log says that it ran: in an app on the server, or at the project's
/// other address.
pub const HERE: &str = "server";
pub const ELSEWHERE: &str = "overflow";

/// A project's settings, in the routing table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Busy {
    /// Its production's say when the server is short of processor time. Previews always have the
    /// least.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// How long a request waits in line, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_s: Option<u32>,
    /// Where else the app runs (`address`): requests that it has no time for here go there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow: Option<String>,
    #[serde(flatten)]
    pub unknown: crate::unknown::Unknown,
}

impl Busy {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn wait_s(&self) -> u32 {
        self.wait_s.unwrap_or(WAIT_S).min(MAX_WAIT_S)
    }

    /// The other address, if what's there is one.
    pub fn address(&self) -> Option<String> {
        address(self.overflow.as_deref()?).ok()
    }
}

/// `text` as another address of an app is kept: `https://host`, with a port that isn't the scheme's.
/// It stands for the whole site, so it has no path.
pub fn address(text: &str) -> Result<String, String> {
    let text = text.trim().to_ascii_lowercase();
    let (scheme, rest) = text.split_once("://").unwrap_or(("https", &text));
    let usual = match scheme {
        "https" => ":443",
        "http" => ":80",
        _ => return Err(format!("{text:?}: an address that starts with https://")),
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.contains(['/', '?', '#', '@']) {
        return Err(format!("{text:?}: only the site's address, such as https://shop.example.com, without a path"));
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, Some(port)),
        _ => (rest, None),
    };
    let ipv6 = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).is_some_and(|h| h.parse::<std::net::Ipv6Addr>().is_ok());
    let named = host.len() <= 253 && host.contains('.') && host.split('.').all(|l| (1..=63).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)));
    if !(ipv6 || named) || port.is_some_and(|p| p.parse::<u16>().map_or(true, |p| p == 0)) {
        return Err(format!("{text:?}: a site's address, such as https://shop.example.com"));
    }
    Ok(format!("{scheme}://{}", rest.strip_suffix(usual).unwrap_or(rest)))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    /// systemd's `CPUWeight` of its boxes: what share of a processor each gets when several want it.
    pub fn weight(self) -> u32 {
        match self {
            Self::High => 400,
            Self::Normal => 100,
            Self::Low => 25,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_say_only_what_was_chosen() {
        assert_eq!(serde_json::to_string(&Busy::default()).unwrap(), "{}");
        let said = r#"{"priority":"high","overflow":"https://shop.example.com","later":1}"#;
        let some: Busy = serde_json::from_str(said).unwrap();
        assert_eq!((some.priority, some.wait_s(), some.address().as_deref()), (Some(Priority::High), 10, Some("https://shop.example.com")));
        assert_eq!(serde_json::to_string(&some).unwrap(), said);
        assert_eq!(Busy { wait_s: Some(600), ..Busy::default() }.wait_s(), 60);
        assert_eq!(Busy { overflow: Some("busy".into()), ..Busy::default() }.address(), None);
    }

    #[test]
    fn another_address_is_a_site() {
        for (said, kept) in [
            ("https://shop.example.com/", "https://shop.example.com"),
            ("Shop.Example.com", "https://shop.example.com"),
            ("http://203.0.113.7:8080", "http://203.0.113.7:8080"),
            ("https://shop.example.com:443", "https://shop.example.com"),
            ("http://[2001:db8::1]:80/", "http://[2001:db8::1]"),
            ("https://[2001:db8::1]", "https://[2001:db8::1]"),
        ] {
            assert_eq!(address(said).as_deref(), Ok(kept));
        }
        for no in ["", "busy", "localhost:3000", "ftp://a.com", "https://a.com/shop", "https://a.com?x", "https://me:pw@a.com", "https://a..com", "https://a.com:0", "https://a.com:99999", "https://a b.com", "https://[::x]"] {
            assert!(address(no).is_err(), "{no}");
        }
    }
}
