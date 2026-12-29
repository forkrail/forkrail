//! Which port each host has on a server of one's own without a domain for its apps
//! (`Routes::ports`): production at one that stays, from 5001 up, previews from 20000 up, and the
//! dashboard at 4747. A host keeps its port for as long as it's in the table, and a build's is held
//! for it before it's published, so the app can be told its own address while it's built. Files and
//! Edge Config, once there's a store, are at 4748.
//!
//! A port that another program on the server listens on is nobody's: SSH may have been moved to one
//! (`taken_by_others`).
//!
//! With a domain, apps are at their names alone, and the dashboard stays at 4747 as well: it's the
//! address its owner has from the first day, GitHub sends people and pushes to it, and it works
//! when the domain's DNS doesn't. So does 4748, which apps may have been told to find their files at.

use std::collections::BTreeSet;

use crate::install::DASHBOARD_PROJECT;
use crate::routes::{Routes, private_base};

pub const DASHBOARD: u16 = 4747;
/// Files' and Edge Config's (`Routes::storage_host`).
pub const STORAGE: u16 = 4748;
/// Production's, without the two in them that browsers refuse to open (SIP's).
fn production() -> impl Iterator<Item = u16> {
    (5001..=5999).filter(|p| ![5060, 5061].contains(p))
}
/// Previews' and every deployment's own.
fn others() -> impl Iterator<Item = u16> {
    20_000..=29_999
}

/// Whether `port` is one of those that production has.
pub fn is_productions(port: u16) -> bool {
    port == DASHBOARD || (5001..=5999).contains(&port)
}

/// Whether `port` is one that a host can have.
pub fn is_a_hosts(port: u16) -> bool {
    [DASHBOARD, STORAGE].contains(&port) || production().chain(others()).any(|p| p == port)
}

/// How long a port is held for a build that hasn't been published.
const HELD_S: u64 = 86_400;

/// The user the router runs as (`deploy/server/setup.sh`), whose own ports are the table's.
const ROUTER: &str = "forkrail";

/// The ports that a program other than the router listens on here, on whatever address: the router
/// takes a port on all of them, and can't have such a one. Were one given to an app, it would never
/// open there; and after the server has started again, the router could be the first to take it, and
/// keep an SSH out that was moved there.
pub fn taken_by_others() -> BTreeSet<u16> {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let accounts = read("/etc/passwd");
    let router = accounts.lines().find_map(|l| l.strip_prefix(ROUTER)?.strip_prefix(':')?.split(':').nth(1)?.parse().ok());
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().flat_map(|path| listening(&read(path), router)).collect()
}

/// The ports listened on in the kernel's list `sockets`, but for `router`'s.
fn listening(sockets: &str, router: Option<u32>) -> Vec<u16> {
    const LISTENS: &str = "0A";
    let port = |line: &str| {
        let mut fields = line.split_whitespace();
        let (local, state) = (fields.nth(1)?, fields.nth(1)?);
        let user: u32 = fields.nth(3)?.parse().ok()?;
        (state == LISTENS && Some(user) != router).then(|| u16::from_str_radix(local.rsplit_once(':')?.1, 16).ok())?
    };
    sockets.lines().skip(1).filter_map(port).collect()
}

/// Bring `routes`' ports up to its hosts after a change: one for each host that has none, and none
/// for one the change took away (`before` had it).
pub fn keep(before: &Routes, routes: &mut Routes, now: u64) {
    keep_but(before, routes, now, taken_by_others);
}

/// `keep`, but for the ports that `taken` says when one is needed.
fn keep_but(before: &Routes, routes: &mut Routes, now: u64, taken: impl Fn() -> BTreeSet<u16>) {
    if routes.address.is_none() {
        routes.ports.clear();
        routes.held_ports.clear();
        return;
    }
    let hosts = &routes.hosts;
    routes.held_ports.retain(|host, until| !hosts.contains_key(host) && *until > now);
    let held = &routes.held_ports;
    if let Some(storage) = routes.storage_host.clone().filter(|host| !host.is_empty()) {
        routes.ports.retain(|_, port| *port != STORAGE);
        routes.ports.insert(storage, STORAGE);
    }
    routes.ports.retain(|host, port| *port == STORAGE || hosts.contains_key(host) || held.contains_key(host) && !before.hosts.contains_key(host));
    let missing: Vec<(String, String)> = routes
        .hosts
        .iter()
        .filter(|(host, _)| !routes.ports.contains_key(*host))
        .filter_map(|(host, id)| Some((host.clone(), routes.deployments.get(id)?.project.clone())))
        .filter(|(host, project)| private_base(host) || is_dashboard(host, project))
        .collect();
    if missing.is_empty() {
        return;
    }
    let taken = taken();
    for (host, project) in missing {
        give(routes, &project, &host, &taken);
    }
}

/// Where `host`, the storage host of `routes`, is reached: the server's address and its port, where
/// it's a name that only means something inside.
pub fn storage_at(routes: &Routes, host: &str) -> String {
    match &routes.address {
        Some(address) if private_base(host) => format!("{address}:{STORAGE}"),
        _ => host.to_owned(),
    }
}

/// Hold a port for each of `hosts`, a build's of `project`, until it's published.
pub fn hold(routes: &mut Routes, project: &str, hosts: &[String], now: u64) {
    hold_but(routes, project, hosts, now, &taken_by_others());
}

fn hold_but(routes: &mut Routes, project: &str, hosts: &[String], now: u64, taken: &BTreeSet<u16>) {
    if routes.address.is_none() {
        return;
    }
    for host in hosts.iter().filter(|h| private_base(h)) {
        if !routes.ports.contains_key(host) {
            give(routes, project, host, taken);
        }
        if !routes.hosts.contains_key(host) {
            routes.held_ports.insert(host.clone(), now + HELD_S);
        }
    }
}

/// Whether `host`, one of `project`'s, is where the dashboard is.
fn is_dashboard(host: &str, project: &str) -> bool {
    project == DASHBOARD_PROJECT && label(host) == project
}

fn label(host: &str) -> &str {
    host.split('.').next().unwrap_or_default()
}

/// The lowest free port of its kind, and none of those `taken`; none when there's no such.
fn give(routes: &mut Routes, project: &str, host: &str, taken: &BTreeSet<u16>) {
    let unused = |port: &u16| !routes.ports.values().any(|p| p == port);
    let free = |port: &u16| !taken.contains(port) && unused(port);
    let port = match label(host) == project {
        // Its address is known, whoever has the port now.
        true if is_dashboard(host, project) => Some(DASHBOARD).filter(unused),
        true => production().find(free),
        false => others().find(free),
    };
    if let Some(port) = port {
        routes.ports.insert(host.to_owned(), port);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::Deployment;

    fn put(routes: &mut Routes, id: &str, project: &str, live: bool) {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({"project": project, "function": "f", "qualifier": "1"})).unwrap();
        routes.deployments.insert(id.into(), deployment);
        routes.hosts.insert(format!("{project}-{id}.forkrail.internal"), id.into());
        if live {
            routes.hosts.insert(format!("{project}.forkrail.internal"), id.into());
        }
    }

    fn changed(routes: &mut Routes, change: impl FnOnce(&mut Routes)) {
        let before = routes.clone();
        change(routes);
        keep_but(&before, routes, 1000, BTreeSet::new);
    }

    #[test]
    fn a_host_keeps_its_port_while_its_there() {
        let mut routes = Routes { address: Some("203.0.113.7".into()), ..Default::default() };
        changed(&mut routes, |r| put(r, "a1", "shop", true));
        changed(&mut routes, |r| put(r, "b1", "api", true));
        changed(&mut routes, |r| put(r, "d1", DASHBOARD_PROJECT, true));
        changed(&mut routes, |r| {
            r.hosts.insert("shop.example.com".into(), "a1".into());
        });
        let port = |r: &Routes, h: &str| r.ports.get(&format!("{h}.forkrail.internal")).copied();
        assert_eq!((port(&routes, "shop"), port(&routes, "api"), port(&routes, "forkrail-web")), (Some(5001), Some(5002), Some(4747)));
        assert_eq!((port(&routes, "shop-a1"), port(&routes, "api-b1")), (Some(20_000), Some(20_001)));
        assert!(!routes.ports.contains_key("shop.example.com"), "a domain has port 443");
        // The first store names the storage host, which has a port of its own, whatever comes and goes.
        changed(&mut routes, |r| r.storage_host = Some("storage.forkrail.internal".into()));
        assert_eq!(port(&routes, "storage"), Some(STORAGE));
        assert_eq!(storage_at(&routes, "storage.forkrail.internal"), format!("{}:4748", routes.address.as_deref().unwrap()));
        // A new deployment takes production over, and the old one goes.
        changed(&mut routes, |r| put(r, "a2", "shop", true));
        changed(&mut routes, |r| {
            r.hosts.remove("shop-a1.forkrail.internal");
            r.deployments.remove("a1");
        });
        assert_eq!(port(&routes, "storage"), Some(STORAGE));
        assert_eq!((port(&routes, "shop"), port(&routes, "shop-a1"), port(&routes, "shop-a2")), (Some(5001), None, Some(20_003)));
        changed(&mut routes, |r| put(r, "c1", "docs", false));
        assert_eq!(port(&routes, "docs-c1"), Some(20_000), "the lowest that's free");
        // With a domain for its apps, only the dashboard and the storage host have one.
        changed(&mut routes, |r| {
            r.hosts = std::mem::take(&mut r.hosts).into_iter().map(|(host, id)| (host.replace("forkrail.internal", "apps.example.com"), id)).collect();
            r.storage_host = Some("storage.apps.example.com".into());
        });
        let there = [("forkrail-web.apps.example.com", DASHBOARD), ("storage.apps.example.com", STORAGE)];
        assert_eq!(routes.ports.iter().map(|(host, port)| (host.as_str(), *port)).collect::<Vec<_>>(), there);
        assert_eq!(storage_at(&routes, "storage.apps.example.com"), "storage.apps.example.com");
        changed(&mut routes, |r| {
            put(r, "a3", "shop", false);
            r.hosts = std::mem::take(&mut r.hosts).into_iter().map(|(host, id)| (host.replace("forkrail.internal", "apps.example.com"), id)).collect();
        });
        assert_eq!(routes.ports.len(), 2);
        // Elsewhere there are none.
        changed(&mut routes, |r| r.address = None);
        assert!(routes.ports.is_empty());
    }

    #[test]
    fn a_builds_ports_are_held_for_a_day() {
        let mut routes = Routes { address: Some("203.0.113.7".into()), ..Default::default() };
        let hosts = ["shop-a1.forkrail.internal".to_owned(), "shop.forkrail.internal".to_owned()];
        hold_but(&mut routes, "shop", &hosts, 1000, &BTreeSet::new());
        let given = routes.ports.clone();
        assert_eq!(given.values().copied().collect::<Vec<_>>(), [20_000, 5001]);
        changed(&mut routes, |r| put(r, "b1", "api", true));
        assert_eq!(routes.ports["shop.forkrail.internal"], 5001);
        assert_eq!(routes.ports["api.forkrail.internal"], 5002);
        changed(&mut routes, |r| put(r, "a1", "shop", true));
        assert!(routes.held_ports.is_empty() && hosts.iter().all(|h| routes.ports[h] == given[h]));
        // One that failed.
        hold_but(&mut routes, "shop", &["shop-a2.forkrail.internal".into()], 1000, &BTreeSet::new());
        let before = routes.clone();
        keep_but(&before, &mut routes, 1000 + HELD_S, BTreeSet::new);
        assert!(!routes.ports.contains_key("shop-a2.forkrail.internal") && routes.ports.len() == 4);
    }

    #[test]
    fn a_port_that_another_program_has_is_left_to_it() {
        let taken = || BTreeSet::from([5001, 20_000, 20_001, DASHBOARD]);
        let mut routes = Routes { address: Some("203.0.113.7".into()), ..Default::default() };
        hold_but(&mut routes, "shop", &["shop-a1.forkrail.internal".into(), "shop.forkrail.internal".into()], 1000, &taken());
        assert_eq!(routes.ports.values().copied().collect::<Vec<_>>(), [20_002, 5002]);
        let before = routes.clone();
        put(&mut routes, "a1", "shop", true);
        put(&mut routes, "b1", "api", true);
        put(&mut routes, "d1", DASHBOARD_PROJECT, true);
        keep_but(&before, &mut routes, 1000, taken);
        let port = |h: &str| routes.ports[&format!("{h}.forkrail.internal")];
        assert_eq!((port("shop"), port("shop-a1"), port("api"), port("api-b1"), port(DASHBOARD_PROJECT)), (5002, 20_002, 5003, 20_003, DASHBOARD));
        // What a host has it keeps: its address is known.
        let before = routes.clone();
        keep_but(&before, &mut routes, 1000, || (5001..=5999).collect());
        assert_eq!(routes.ports, before.ports);
    }

    #[test]
    fn the_kernels_list_says_who_listens() {
        // An SSH at 20022, the router (user 998) at 5001, a database for the server alone, and a visitor.
        let sockets = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:4E36 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 21094 1 0000000000000000 100 0 0 10 0
   1: 00000000:1389 00000000:0000 0A 00000000:00000000 00:00000000 00000000   998        0 21095 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1538 00000000:0000 0A 00000000:00000000 00:00000000 00000000   105        0 21096 1 0000000000000000 100 0 0 10 0
   3: 0A00000A:4E37 0B00000A:C350 01 00000000:00000000 02:000A0000 00000000     0        0 21097 2 0000000000000000 20 4 30 10 -1
";
        assert_eq!(listening(sockets, Some(998)), [20_022, 5432]);
        assert_eq!(listening(sockets, None), [20_022, 5001, 5432]);
        let six = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:4E36 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 21098 1 0000000000000000 100 0 0 10 0
";
        assert_eq!(listening(six, Some(998)), [20_022]);
        assert_eq!(listening("", None), Vec::<u16>::new());
    }

    #[test]
    fn elsewhere_nothing_has_a_port() {
        let mut routes = Routes::default();
        hold_but(&mut routes, "shop", &["shop.forkrail.internal".into()], 1, &BTreeSet::new());
        changed(&mut routes, |r| put(r, "a1", "shop", true));
        assert!(routes.ports.is_empty() && routes.held_ports.is_empty());
    }
}
