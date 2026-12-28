//! On a server of one's own: what a project's app gets when the server is short of processor time, and
//! what becomes of the visitors it has no time for (`forkrail_common::busy`). Kept in the routing
//! table, and in force within seconds.

use std::time::Duration;

use anyhow::{Context, bail};
use forkrail_common::busy::{Busy, MAX_WAIT_S, Priority, WAIT_S, address};
use forkrail_common::drains::is_public;
use forkrail_common::routes::{Routes, normalize_host};
use hyper::{HeaderMap, Method, StatusCode};
use serde::{Deserialize, Serialize};

use crate::deploy::Ctx;
use crate::state::ROUTES_KEY;

/// What to change; `None` leaves a setting as it is, and `Some(None)` is its default.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Change {
    pub priority: Option<Option<Priority>>,
    /// How long a request waits in line, in seconds: 0 to 60.
    pub wait_s: Option<Option<u32>>,
    /// Another address where the app runs, which visitors go to while it's busy here.
    pub overflow: Option<Option<String>>,
}

/// How long another address may take to answer while it's looked at.
const LOOK: Duration = Duration::from_secs(10);

impl Change {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn check(&self) -> anyhow::Result<()> {
        if let Some(Some(s)) = self.wait_s
            && s > MAX_WAIT_S
        {
            bail!("{s} seconds in line: from 0 to {MAX_WAIT_S}");
        }
        if let Some(Some(text)) = &self.overflow {
            address(text).map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }
}

/// A project's settings as the dashboard, the CLI and the API show them: what's in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub priority: Priority,
    pub wait_s: u32,
    pub overflow: Option<String>,
}

impl From<Busy> for View {
    fn from(busy: Busy) -> Self {
        Self { priority: busy.priority.unwrap_or_default(), wait_s: busy.wait_s(), overflow: busy.address() }
    }
}

pub async fn get(ctx: &Ctx, project: &str) -> anyhow::Result<View> {
    let mut routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    Ok(routes.projects.remove(project).map(|p| p.busy).unwrap_or_default().into())
}

/// Change them. The project must exist.
pub async fn update(ctx: &Ctx, project: &str, change: &Change) -> anyhow::Result<()> {
    crate::deploy::project_record(ctx, project).await?;
    let mut elsewhere = None;
    if let Some(Some(text)) = &change.overflow {
        let there = address(text).map_err(anyhow::Error::msg)?;
        look(ctx, &there).await?;
        elsewhere = Some(there);
    }
    crate::edge::update_routes(ctx, |routes| {
        let mut routes = routes.unwrap_or_default();
        let entry = routes.projects.entry(project.to_owned()).or_default();
        if let Some(priority) = change.priority {
            entry.busy.priority = priority.filter(|p| *p != Priority::default());
        }
        if let Some(wait_s) = change.wait_s {
            entry.busy.wait_s = wait_s.filter(|s| *s != WAIT_S);
        }
        if change.overflow.is_some() {
            entry.busy.overflow = elsewhere.clone();
        }
        // An entry that says nothing is left out of the table.
        if entry.is_empty() {
            routes.projects.remove(project);
        }
        routes.validate().map_err(anyhow::Error::msg)?;
        Ok(routes)
    })
    .await?;
    Ok(())
}

/// Ask another address for its first page, before visitors are sent there: whether it answers, and
/// nothing that the router would refuse or that only leads back here.
async fn look(ctx: &Ctx, there: &str) -> anyhow::Result<()> {
    let uri: hyper::Uri = there.parse().context("not an address")?;
    let host = uri.host().context("not an address")?;
    let routes = ctx.store.get_value::<Routes>(ROUTES_KEY).await?.unwrap_or_default();
    let base = ctx.store.settings().await?.base_domain;
    let ours = |host: &str| host == base || host.strip_suffix(&base).is_some_and(|rest| rest.ends_with('.')) || routes.lookup(host).is_some() || routes.domain(host).is_some();
    let name = host.trim_matches(['[', ']']);
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("http") { 80 } else { 443 });
    let found: Vec<_> = tokio::time::timeout(LOOK, tokio::net::lookup_host((name, port))).await.ok().and_then(Result::ok).into_iter().flatten().collect();
    let Some(first) = found.first() else { bail!("{host} doesn't exist in DNS") };
    if ours(host) || found.iter().any(|a| crate::doctor::address() == Some(a.ip()) || is_here(a.ip())) {
        bail!("{there} is this server: the app has to run at another one too");
    }
    if found.iter().any(|a| !is_public(a.ip())) {
        bail!("{host} isn't on the public internet, and visitors are only sent to an address that is");
    }
    let http = crate::fetch::Http::new()?;
    // A name that points somewhere else a moment later isn't asked there.
    let asked = tokio::time::timeout(LOOK, http.once_at(Some(*first), Method::GET, &format!("{there}/"), None, &[("accept", "text/html,*/*")])).await;
    let response = asked.map_err(|_| anyhow::anyhow!("{there} didn't answer within {} seconds", LOOK.as_secs()))?.with_context(|| format!("{there} doesn't answer"))?;
    match problem(there, response.status(), response.headers(), ours) {
        Some(problem) => bail!(problem),
        None => Ok(()),
    }
}

/// Whether an address is one of this computer's: what it sends there leaves from the same one.
/// Nothing is sent.
fn is_here(ip: std::net::IpAddr) -> bool {
    let any: std::net::IpAddr = if ip.is_ipv4() { std::net::Ipv4Addr::UNSPECIFIED.into() } else { std::net::Ipv6Addr::UNSPECIFIED.into() };
    let from = || {
        let socket = std::net::UdpSocket::bind((any, 0))?;
        socket.connect((ip, 9))?;
        socket.local_addr()
    };
    from().is_ok_and(|from| from.ip() == ip)
}

/// Why visitors can't be sent `there`, by what its first page answers.
fn problem(there: &str, status: StatusCode, headers: &HeaderMap, ours: impl Fn(&str) -> bool) -> Option<String> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let to = text("location").filter(|_| status.is_redirection()).and_then(|to| to.parse::<hyper::Uri>().ok());
    let to_host = to.as_ref().and_then(|to| to.host()).map(normalize_host);
    let error = text("x-forkrail-error").or(text("x-vercel-error"));
    if error == Some("DEPLOYMENT_PROTECTED") || to_host.as_deref() == Some("vercel.com") || headers.get_all("set-cookie").iter().any(|c| c.as_bytes().starts_with(b"_vercel_sso_nonce")) {
        return Some(format!("{there} asks visitors to sign in: turn off its deployment protection, or use the address of its production"));
    }
    if let Some(error) = error {
        return Some(format!("{there} answers {} {error}: is the app deployed there?", status.as_u16()));
    }
    if status.is_server_error() {
        return Some(format!("{there} answers {}: try again once the app runs there", status.as_u16()));
    }
    let (to, to_host) = (to?, to_host?);
    if ours(&to_host) {
        return Some(format!("{there} sends its visitors on to {to_host}, which is this server"));
    }
    // The same page at another name, such as www.
    let here = there.split_once("://").map(|(_, host)| normalize_host(host));
    let elsewhere = here.is_some_and(|here| here != to_host) && matches!(to.path(), "" | "/");
    let site = |to: &hyper::Uri| format!("{}://{}", to.scheme_str().unwrap_or("https"), to.authority().map_or("", |a| a.as_str()));
    (elsewhere || to.scheme_str() != there.split_once("://").map(|(s, _)| s)).then(|| format!("{there} sends its visitors on to {}: use that address", site(&to)))
}

pub fn parse_priority(text: &str) -> Result<Priority, String> {
    match text.to_ascii_lowercase().as_str() {
        "high" => Ok(Priority::High),
        "normal" | "default" => Ok(Priority::Normal),
        "low" => Ok(Priority::Low),
        _ => Err(format!("{text:?}: high, normal or low")),
    }
}

/// An address, or none for `off`.
pub fn parse_overflow(text: &str) -> Result<Option<String>, String> {
    match text.to_ascii_lowercase().as_str() {
        "off" | "none" | "default" => Ok(None),
        text => address(text).map(Some),
    }
}

impl View {
    /// A line for each, as `forkrail project` shows them.
    pub fn lines(&self) -> String {
        let priority = match self.priority {
            Priority::High => "high: production goes before other apps when the processor is short",
            Priority::Normal => "normal",
            Priority::Low => "low: production comes after other apps when the processor is short",
        };
        let wait = match self.wait_s {
            0 => "none: visitors it has no time for hear at once that it's busy".to_owned(),
            s => format!("up to {s} s, once it has no time for more visitors"),
        };
        let overflow = match &self.overflow {
            Some(there) => format!("to {there}, for visitors it has no time for"),
            None => "off".to_owned(),
        };
        format!("priority:     {priority}\nwait in line: {wait}\noverflow:     {overflow}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_what_is_in_force() {
        let view = View::from(Busy::default());
        assert_eq!(serde_json::to_value(&view).unwrap(), serde_json::json!({"priority": "normal", "wait_s": 10, "overflow": null}));
        assert_eq!(view.lines(), "priority:     normal\nwait in line: up to 10 s, once it has no time for more visitors\noverflow:     off");
        assert!(Change { wait_s: Some(Some(61)), ..Change::default() }.check().is_err() && Change { wait_s: Some(Some(0)), ..Change::default() }.check().is_ok());
        assert!(parse_overflow("maybe").is_err() && parse_priority("High") == Ok(Priority::High));
        assert_eq!((parse_overflow("off"), parse_overflow("Shop.Example.com/")), (Ok(None), Ok(Some("https://shop.example.com".into()))));
        assert!(Change { overflow: Some(Some("busy".into())), ..Change::default() }.check().is_err());
        let sent = View::from(Busy { overflow: Some("https://shop.example.com".into()), ..Busy::default() });
        assert!(sent.lines().ends_with("overflow:     to https://shop.example.com, for visitors it has no time for"));
    }

    #[test]
    fn knows_this_computers_own_addresses() {
        for (address, here) in [("127.0.0.1", true), ("192.0.2.1", false), ("2001:db8::1", false)] {
            assert_eq!(is_here(address.parse().unwrap()), here, "{address}");
        }
    }

    #[test]
    fn another_address_has_to_answer_for_the_app() {
        let says = |status: u16, headers: &[(&'static str, &str)]| {
            let headers = headers.iter().map(|(name, value)| (hyper::header::HeaderName::from_static(name), value.parse().unwrap())).collect();
            problem("https://shop.example.com", StatusCode::from_u16(status).unwrap(), &headers, |host| host == "shop.here.com").unwrap_or_default()
        };
        // An API may have nothing at `/`, and an app its first page somewhere else or behind its own sign-in.
        for (status, headers) in [(200, vec![]), (404, vec![]), (401, vec![]), (307, vec![("location", "/en")]), (302, vec![("location", "https://shop.example.com/en")]), (302, vec![("location", "https://login.example.org/authorize?x=1")])] {
            assert_eq!(says(status, &headers), "", "{status} {headers:?}");
        }
        for (status, headers, why) in [
            (502, vec![], "answers 502"),
            (404, vec![("x-vercel-error", "DEPLOYMENT_NOT_FOUND")], "answers 404 DEPLOYMENT_NOT_FOUND"),
            (302, vec![("location", "https://vercel.com/sso-api?url=x")], "asks visitors to sign in"),
            (401, vec![("x-forkrail-error", "DEPLOYMENT_PROTECTED")], "asks visitors to sign in"),
            (308, vec![("location", "https://shop.here.com/")], "which is this server"),
            (308, vec![("location", "https://www.shop.example.com/")], "on to https://www.shop.example.com: use that address"),
        ] {
            assert!(says(status, &headers).contains(why), "{status} {headers:?}: {}", says(status, &headers));
        }
        assert!(problem("http://shop.example.com", StatusCode::PERMANENT_REDIRECT, &[(hyper::header::LOCATION, "https://shop.example.com/".parse().unwrap())].into_iter().collect(), |_| false).unwrap().ends_with("https://shop.example.com: use that address"));
    }
}
