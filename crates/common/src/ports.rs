//! Which port each host has on a server of one's own without a domain for its apps
//! (`Routes::ports`): production at one that stays, from 5001 up, previews from 20000 up, and the
//! dashboard at 4747. A host keeps its port for as long as it's in the table, and a build's is held
//! for it before it's published, so the app can be told its own address while it's built. Files and
//! Edge Config, once there's a store, are at 4748.
//!
//! With a domain, apps are at their names alone, and the dashboard stays at 4747 as well: it's the
//! address its owner has from the first day, GitHub sends people and pushes to it, and it works
//! when the domain's DNS doesn't. So does 4748, which apps may have been told to find their files at.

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

/// Bring `routes`' ports up to its hosts after a change: one for each host that has none, and none
/// for one the change took away (`before` had it).
pub fn keep(before: &Routes, routes: &mut Routes, now: u64) {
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
    for (host, project) in missing {
        give(routes, &project, &host);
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
    if routes.address.is_none() {
        return;
    }
    for host in hosts.iter().filter(|h| private_base(h)) {
        if !routes.ports.contains_key(host) {
            give(routes, project, host);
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

/// The lowest free port of its kind; none when they're all taken.
fn give(routes: &mut Routes, project: &str, host: &str) {
    let free = |port: &u16| !routes.ports.values().any(|p| p == port);
    let port = match label(host) == project {
        true if is_dashboard(host, project) => Some(DASHBOARD).filter(free),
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
        keep(&before, routes, 1000);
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
        hold(&mut routes, "shop", &hosts, 1000);
        let given = routes.ports.clone();
        assert_eq!(given.values().copied().collect::<Vec<_>>(), [20_000, 5001]);
        changed(&mut routes, |r| put(r, "b1", "api", true));
        assert_eq!(routes.ports["shop.forkrail.internal"], 5001);
        assert_eq!(routes.ports["api.forkrail.internal"], 5002);
        changed(&mut routes, |r| put(r, "a1", "shop", true));
        assert!(routes.held_ports.is_empty() && hosts.iter().all(|h| routes.ports[h] == given[h]));
        // One that failed.
        hold(&mut routes, "shop", &["shop-a2.forkrail.internal".into()], 1000);
        let before = routes.clone();
        keep(&before, &mut routes, 1000 + HELD_S);
        assert!(!routes.ports.contains_key("shop-a2.forkrail.internal") && routes.ports.len() == 4);
    }

    #[test]
    fn elsewhere_nothing_has_a_port() {
        let mut routes = Routes::default();
        hold(&mut routes, "shop", &["shop.forkrail.internal".into()], 1);
        changed(&mut routes, |r| put(r, "a1", "shop", true));
        assert!(routes.ports.is_empty() && routes.held_ports.is_empty());
    }
}
