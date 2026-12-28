//! A project's own limits on each address (the dashboard's Firewall → DDoS, `forkrail firewall
//! limits --project`), in place of the install's for that project's hosts.
//!
//! The system mitigations' limits are the install's, one set for every project (`shield.rs`). A
//! project may set its own (`projects.<name>.shield`, within forkrail-common
//! `routes::PROJECT_SHIELD_MAX`), so a busy API can take more from one address than a site needs.
//! Then:
//!
//! - **Requests:** each address's requests to the project count apart from its requests to every
//!   other project, against the project's own limit. Past it, the address is blocked from the
//!   project alone (429 on its requests there) for the project's own block time; it doesn't count
//!   toward the install's limit, nor does the install's block it on this project's requests.
//! - **Connections:** a connection names no host until its first request, so at accept an address
//!   may hold as many as the most any project allows. Each request then holds the address to its
//!   project's own number, or the install's: past it, 429 and the connection closed.
//!
//! A table where no project sets limits is the shield as it always was.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use forkrail_common::routes::ShieldLimits;
use tracing::info;

use crate::shield::{Policy, Settings, WINDOW_S};

const SHARDS: usize = 16;
/// Address and project pairs tracked at once.
const MAX_TRACKED: usize = 200_000;

/// One address's requests to one project.
#[derive(Debug, Default, Clone, Copy)]
struct Counter {
    window: u64,
    count: u32,
    blocked_until: u64,
    /// Requests refused while blocked, and for holding more connections than the project allows,
    /// since the last report.
    dropped: u32,
    refused: u32,
}

impl Counter {
    fn idle(&self, now: u64) -> bool {
        self.blocked_until <= now && self.window + 1 < now / WINDOW_S && self.dropped == 0 && self.refused == 0
    }
}

/// Each address's requests to each project with limits of its own.
pub struct Counts {
    shards: Box<[Mutex<HashMap<(u128, String), Counter>>]>,
}

impl Default for Counts {
    fn default() -> Self {
        Self { shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect() }
    }
}

impl Counts {
    fn shard(&self, key: u128) -> &Mutex<HashMap<(u128, String), Counter>> {
        &self.shards[((key as u64) ^ ((key >> 64) as u64)).wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize >> 4 & (SHARDS - 1)]
    }

    /// Count a request from `key` to `project`, against `settings`; how long it's blocked for, if it is.
    fn request(&self, key: u128, project: &str, settings: Settings, now: u64) -> Option<Duration> {
        let mut map = self.shard(key).lock().unwrap();
        let id = (key, project.to_owned());
        if !map.contains_key(&id) && map.len() >= MAX_TRACKED / SHARDS {
            map.retain(|_, c| !c.idle(now));
            if map.len() >= MAX_TRACKED / SHARDS {
                return None;
            }
        }
        let c = map.entry(id).or_default();
        let window = now / WINDOW_S;
        if c.window != window {
            c.window = window;
            c.count = 0;
        }
        c.count = c.count.saturating_add(1);
        if c.blocked_until > now {
            c.dropped = c.dropped.saturating_add(1);
            // Renewed while it keeps sending at the rate that blocked it.
            if c.count == settings.requests {
                c.blocked_until = now + settings.block_for.as_secs();
            }
            return Some(Duration::from_secs(c.blocked_until - now));
        }
        if c.count <= settings.requests {
            return None;
        }
        c.blocked_until = now + settings.block_for.as_secs();
        c.dropped = c.dropped.saturating_add(1);
        info!(kind = "block", project, ip = %crate::shield::from_key(key), requests = c.count, window_s = WINDOW_S, block_s = settings.block_for.as_secs(), "mitigation");
        Some(settings.block_for)
    }

    /// Count a request refused because its address holds more connections than `project` allows.
    fn over_connections(&self, key: u128, project: &str, now: u64) {
        let mut map = self.shard(key).lock().unwrap();
        let id = (key, project.to_owned());
        if !map.contains_key(&id) && map.len() >= MAX_TRACKED / SHARDS {
            map.retain(|_, c| !c.idle(now));
            if map.len() >= MAX_TRACKED / SHARDS {
                return;
            }
        }
        let c = map.entry(id).or_default();
        c.refused = c.refused.saturating_add(1);
    }

    /// Drop finished state; with `report`, log what each address had refused on each project.
    pub fn sweep(&self, now: u64, report: bool) {
        for shard in self.shards.iter() {
            let mut map = shard.lock().unwrap();
            if report {
                for ((key, project), c) in map.iter_mut().filter(|(_, c)| c.dropped > 0 || c.refused > 0) {
                    info!(
                        kind = if c.blocked_until > now { "blocked" } else if c.dropped == 0 { "connections" } else { "ended" },
                        project = %project,
                        ip = %crate::shield::from_key(*key),
                        requests = c.dropped,
                        connections = c.refused,
                        blocked_s = c.blocked_until.saturating_sub(now),
                        "mitigation"
                    );
                    c.dropped = 0;
                    c.refused = 0;
                }
            }
            map.retain(|_, c| !c.idle(now));
        }
    }
}

/// The connections an address may hold at accept: the install's, or the most any project allows.
pub fn accept_limit(policy: &Policy, base: Settings) -> u32 {
    policy.project_limits.values().map(|l| base.with(l).connections).fold(base.connections, u32::max)
}

/// A project's limits in force: its own over the install's (`base`).
pub fn of(limits: &ShieldLimits, base: Settings) -> Settings {
    base.with(limits)
}

/// The request's verdict where a project's own limits decide it, or None for the install's way:
/// `Some(Some(d))` refused for `d`, `Some(None)` let through. `conns` is the address's open
/// connections; `project` finds the request's project (asked only when some project sets limits).
pub fn request(counts: &Counts, policy: &Policy, base: Settings, key: u128, conns: u32, project: impl FnOnce() -> Option<String>, now: u64) -> Option<Option<Duration>> {
    if policy.project_limits.is_empty() {
        return None;
    }
    let found = project();
    let Some(own) = found.as_deref().and_then(|p| policy.project_limits.get(p)) else {
        // A project of the install's limits, on a connection let in for another's: its number.
        return (conns > base.connections).then(|| {
            counts.over_connections(key, found.as_deref().unwrap_or_default(), now);
            Some(Duration::from_secs(1))
        });
    };
    let settings = of(own, base);
    if conns > settings.connections {
        counts.over_connections(key, found.as_deref().unwrap_or_default(), now);
        return Some(Some(Duration::from_secs(1)));
    }
    Some(counts.request(key, found.as_deref().unwrap_or_default(), settings, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shield::Shield;
    use std::net::IpAddr;
    use std::sync::Arc;

    const T: u64 = 1_800_000_000;

    fn policy(value: serde_json::Value) -> Arc<Policy> {
        Arc::new(Policy::from_routes(&serde_json::from_value(value).unwrap()))
    }

    #[test]
    fn a_project_with_its_own_limits_counts_apart_and_blocks_only_itself() {
        let s = Arc::new(Shield::new(Settings { requests: 10, connections: 4, block_for: Duration::from_secs(600), ..Default::default() }));
        s.set_policy(policy(serde_json::json!({"projects": {"api": {"shield": {"requests": 100, "connections": 8, "block_s": 60}}}})));
        let ip: IpAddr = "192.0.2.50".parse().unwrap();
        // 100 to the API pass, past the install's 10, and leave the address's count on other projects alone.
        for _ in 0..100 {
            assert_eq!(s.request_test(ip, "api.example.com", Some("api"), T), None);
        }
        assert_eq!(s.request_test(ip, "site.example.com", Some("site"), T), None, "the site's own count starts at 1");
        // The 101st to the API: blocked from the API alone, for its own block time.
        assert_eq!(s.request_test(ip, "api.example.com", Some("api"), T), Some(Duration::from_secs(60)));
        assert_eq!(s.request_test(ip, "site.example.com", Some("site"), T + 1), None, "the other project still answers");
        assert!(s.admit_test(ip, T + 1).is_ok(), "no block at accept: that would close the other projects too");
        assert_eq!(s.request_test(ip, "api.example.com", Some("api"), T + 61), None, "its block ends");
    }

    #[test]
    fn connections_go_as_high_as_a_project_allows_and_each_request_is_held_to_its_own() {
        let s = Arc::new(Shield::new(Settings { requests: 1000, connections: 2, block_for: Duration::from_secs(600), ..Default::default() }));
        s.set_policy(policy(serde_json::json!({"projects": {"api": {"shield": {"connections": 4}}}})));
        let ip: IpAddr = "192.0.2.51".parse().unwrap();
        let held: Vec<_> = (0..4).map(|_| s.admit_test(ip, T).unwrap()).collect();
        assert!(s.admit_test(ip, T).is_err(), "past the most any project allows");
        assert_eq!(s.request_test(ip, "api.example.com", Some("api"), T), None, "4 open: the API allows 4");
        assert_eq!(s.request_test(ip, "site.example.com", Some("site"), T), Some(Duration::from_secs(1)), "the site is held to the install's 2");
        // Counted for the report, by project, and gone with it.
        let refused = |s: &Shield, project: &str| s.projects.shard(crate::shield::key(ip)).lock().unwrap().get(&(crate::shield::key(ip), project.to_owned())).map(|c| c.refused);
        assert_eq!((refused(&s, "site"), refused(&s, "api")), (Some(1), Some(0)));
        s.projects.sweep(T + 60, false);
        assert_eq!(refused(&s, "site"), Some(1), "kept until it's reported");
        s.projects.sweep(T + 60, true);
        assert_eq!(refused(&s, "site"), None);
        drop(held);
        assert_eq!(s.request_test(ip, "site.example.com", Some("site"), T), None);
        // No project with limits: the shield as it was.
        let plain = Arc::new(Shield::new(Settings { requests: 1000, connections: 2, block_for: Duration::from_secs(600), ..Default::default() }));
        let _a = plain.admit_test(ip, T).unwrap();
        let _b = plain.admit_test(ip, T).unwrap();
        assert!(plain.admit_test(ip, T).is_err());
    }
}
