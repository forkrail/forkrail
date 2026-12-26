//! A project's own limits on each address (the dashboard's Firewall → DDoS, `forkrail firewall
//! limits --project`), in place of the install's for its hosts (`projects.<name>.shield`). The
//! routers count each address's requests to such a project apart from every other project's (the
//! router's `project_shield.rs`).
//!
//! A project with none of its own has the install's, whatever they become; each limit it leaves
//! unset is the install's too. A busy API raises its own, up to `PROJECT_SHIELD_MAX`; a reset gives
//! it the install's again.
//!
//! A child of `firewall`.

use forkrail_common::routes::{PROJECT_SHIELD_MAX, Routes, SHIELD_DEFAULTS, ShieldLimits};
use serde_json::{Value, json};

/// The install's limits in force: each one it sets, else the routers' own.
pub fn install(routes: &Routes) -> ShieldLimits {
    let set = routes.mitigations.limits.unwrap_or_default();
    ShieldLimits { connections: set.connections.or(SHIELD_DEFAULTS.connections), requests: set.requests.or(SHIELD_DEFAULTS.requests), block_s: set.block_s.or(SHIELD_DEFAULTS.block_s) }
}

fn own(routes: &Routes, project: &str) -> Option<ShieldLimits> {
    routes.projects.get(project).and_then(|r| r.shield).filter(|l| !l.is_empty())
}

/// `project`'s limits in force, each one set: its own, the install's for the rest.
fn in_force(routes: &Routes, project: &str) -> ShieldLimits {
    let base = install(routes);
    match own(routes, project) {
        Some(o) => ShieldLimits { connections: o.connections.or(base.connections), requests: o.requests.or(base.requests), block_s: o.block_s.or(base.block_s) },
        None => base,
    }
}

/// `project`'s limits as its DDoS page shows them: those in force, the install's (`defaults`, which
/// a reset gives), whether it has its own (`custom`), and the most it may set (`max`).
pub fn view(routes: &Routes, project: &str) -> Value {
    let now = in_force(routes, project);
    let d = install(routes);
    json!({
        "connections": now.connections,
        "requests": now.requests,
        "window_s": 10,
        "block_s": now.block_s,
        "defaults": {"connections": d.connections, "requests": d.requests, "block_s": d.block_s},
        "custom": own(routes, project).is_some(),
        "project": project,
        "max": {"connections": PROJECT_SHIELD_MAX.connections, "requests": PROJECT_SHIELD_MAX.requests},
    })
}

/// `project`'s own limits after a change: those given over those it set (none of them after a
/// `reset`). Empty: it has the install's.
pub fn changed(routes: &Routes, project: &str, connections: Option<u32>, requests: Option<u32>, block_s: Option<u32>, reset: bool) -> ShieldLimits {
    let mut limits = if reset { ShieldLimits::default() } else { own(routes, project).unwrap_or_default() };
    limits.connections = connections.or(limits.connections);
    limits.requests = requests.or(limits.requests);
    limits.block_s = block_s.or(limits.block_s);
    limits
}

/// Set `project`'s own limits to `limits` (empty: the install's again).
pub fn set(routes: &mut Routes, project: &str, limits: ShieldLimits) -> anyhow::Result<()> {
    routes.projects.entry(project.to_owned()).or_default().shield = (!limits.is_empty()).then_some(limits);
    if routes.projects.get(project).is_some_and(|r| r.is_empty()) {
        routes.projects.remove(project);
    }
    routes.validate().map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(routes: &mut Routes, connections: Option<u32>, requests: Option<u32>, block_s: Option<u32>, reset: bool) -> anyhow::Result<()> {
        let limits = changed(routes, "api", connections, requests, block_s, reset);
        set(routes, "api", limits)
    }

    #[test]
    fn a_project_has_the_installs_until_it_sets_its_own() {
        let mut routes = Routes::default();
        let v = view(&routes, "api");
        assert_eq!((v["requests"].as_u64(), v["defaults"]["requests"].as_u64(), v["custom"].as_bool(), v["max"]["requests"].as_u64()), (Some(5_000), Some(5_000), Some(false), Some(200_000)));
        // Its requests alone: its connections and block time stay the install's, and follow it.
        put(&mut routes, None, Some(50_000), None, false).unwrap();
        assert_eq!(routes.projects["api"].shield, Some(ShieldLimits { requests: Some(50_000), ..ShieldLimits::default() }));
        routes.mitigations.limits = Some(ShieldLimits { connections: Some(1_024), block_s: Some(120), ..ShieldLimits::default() });
        let v = view(&routes, "api");
        assert_eq!((v["requests"].as_u64(), v["connections"].as_u64(), v["block_s"].as_u64(), v["custom"].as_bool()), (Some(50_000), Some(1_024), Some(120), Some(true)));
        // Another change keeps what it set; past the most a project may set is refused.
        put(&mut routes, Some(512), None, None, false).unwrap();
        assert_eq!(routes.projects["api"].shield, Some(ShieldLimits { connections: Some(512), requests: Some(50_000), block_s: None }));
        assert!(put(&mut routes, None, Some(900_000), None, false).unwrap_err().to_string().contains("at most 200000"));
        // The dashboard sends a reset with every value: those values.
        assert_eq!(changed(&routes, "api", Some(512), Some(900), Some(60), true), ShieldLimits { connections: Some(512), requests: Some(900), block_s: Some(60) });
        // A reset alone: the install's again, and nothing kept.
        put(&mut routes, None, None, None, true).unwrap();
        assert!(routes.projects.get("api").is_none());
        assert_eq!(view(&routes, "api")["custom"], false);
    }
}
