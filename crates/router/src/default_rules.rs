//! The default firewall rules (forkrail-common `default_rules`) in the router.
//!
//! A project has them once its routing says so (`projects.<name>.default_rules`, from its first
//! deployment or when someone turns them on): the rules on by default, or the ones its members
//! chose. A project from before them has none until then. They run after the install's
//! configuration and the project's own (`firewall.rs`), as Vercel runs its managed rulesets after
//! custom rules: a project's deny or redirect answers first, and a project's bypass (a rule's or
//! an IP block's) skips them. A rate-limit question from an app's own function never meets them.
//! They only deny, with no hold on the address: a visitor whose browser extension looks for
//! `/.git/HEAD` gets a 403 for that request alone, never a blocked site.
//!
//! Each distinct set of rules is compiled once and shared by every project that has it: most
//! projects have the list's own.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use forkrail_common::default_rules::{config, of_project};
use forkrail_common::firewall::{Firewall, NoLimits, Request, Verdict};
use forkrail_common::routes::Routes;
use tracing::warn;

use crate::firewall::Judged;

/// The rules in force for each project that has them on, by id; part of `firewall::Refs`.
pub type Choices = BTreeMap<String, Vec<&'static str>>;

/// The projects in `routes` that have them on, and their rules. A project with every rule off
/// has none.
pub fn choices(routes: &Routes) -> Choices {
    routes.projects.iter().filter_map(|(p, r)| r.default_rules.as_ref().map(|c| (p.clone(), of_project(Some(c))))).filter(|(_, ids)| !ids.is_empty()).collect()
}

/// The rules compiled: each project's that has them (a set shared by every project with it).
#[derive(Default, Clone)]
pub struct Defaults {
    projects: HashMap<String, Option<Arc<Firewall>>>,
    /// Each set compiled, by its ids.
    compiled: HashMap<Vec<&'static str>, Option<Arc<Firewall>>>,
}

fn build(ids: &[&'static str]) -> Option<Arc<Firewall>> {
    if ids.is_empty() {
        return None;
    }
    match Firewall::new(&config(ids)) {
        Ok(f) => Some(Arc::new(f)),
        Err(e) => {
            warn!(error = %e, "the default firewall rules don't compile; none run");
            None
        }
    }
}

impl Defaults {
    /// The rules for `choices`, with the sets `previous` compiled kept.
    pub fn compile(choices: &Choices, previous: &Defaults) -> Defaults {
        let mut next = Defaults::default();
        let mut get = |ids: Vec<&'static str>| -> Option<Arc<Firewall>> {
            let f = match next.compiled.get(&ids).or_else(|| previous.compiled.get(&ids)) {
                Some(f) => f.clone(),
                None => build(&ids),
            };
            next.compiled.insert(ids, f.clone());
            f
        };
        let projects = choices.iter().map(|(p, ids)| (p.clone(), get(ids.clone()))).collect();
        next.projects = projects;
        next
    }

    /// The rules for `project`: none for one that has them off, or a host no project has.
    pub fn of(&self, project: &str) -> Option<&Arc<Firewall>> {
        if project.is_empty() {
            return None;
        }
        self.projects.get(project).and_then(Option::as_ref)
    }
}

/// What the default rules do with a request to `project`: a deny, or nothing.
pub fn judge(defaults: &Defaults, project: &str, req: &Request) -> Option<Judged> {
    let Verdict { decision, rule } = defaults.of(project)?.check(req, &NoLimits);
    decision.ends().then_some(Judged { decision, rule, held: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::{Firewalls, Refs};
    use forkrail_common::firewall::{Config, Decision};
    use serde_json::json;

    fn firewall(value: serde_json::Value) -> Firewall {
        let mut c: Config = serde_json::from_value(value).unwrap();
        c.assign_ids();
        Firewall::new(&c).unwrap()
    }

    fn req<'a>(path: &'a str, headers: &'a hyper::HeaderMap, api: bool) -> Request<'a> {
        Request {
            method: "GET",
            host: "app.example.com",
            raw_path: path,
            target_path: None,
            query: None,
            headers,
            ip: "192.0.2.9".parse().unwrap(),
            protocol: "HTTP/1.1",
            scheme: "https",
            environment: "production",
            region: "us-east-1",
            continent: None,
            country: None,
            country_region: None,
            city: None,
            asn: None,
            ja4: None,
            rate_limit_api: api.then_some(forkrail_common::firewall::ApiCheck { id: "rl", key: "k" }),
            challenge_passed: false,
        }
    }

    fn judge_path(f: &Firewalls, project: &str, path: &str) -> (&'static str, Option<String>) {
        let headers = hyper::HeaderMap::new();
        let j = f.judge(project, &req(path, &headers, false), true);
        (j.decision.name(), j.rule)
    }

    fn routes(value: serde_json::Value) -> Routes {
        serde_json::from_value(value).unwrap()
    }

    /// Every project in `names` with the list as it comes (`default_rules: {}`).
    fn listed(names: &[&str]) -> Refs {
        let projects: serde_json::Map<String, serde_json::Value> = names.iter().map(|n| (n.to_string(), json!({"default_rules": {}}))).collect();
        Refs { defaults: choices(&routes(json!({ "projects": projects }))), ..Refs::default() }
    }

    #[test]
    fn a_project_has_the_list_once_its_routing_says_so_and_its_choices_are_its_own() {
        let table = routes(json!({"projects": {
            "shop": {"default_rules": {}},
            "quiet": {"default_rules": {"off": ["env_files"]}},
            "api": {"default_rules": {"on": ["script_files"]}},
            "none": {"default_rules": {"off": ["version_control", "env_files", "credentials", "server_config", "backup_copies", "backup_archives", "debug_pages", "path_traversal", "metadata_probes"]}},
            "same": {"default_rules": {"changed_by": "someone"}},
            "old": {"firewall": null},
        }}));
        let choices = choices(&table);
        assert!(!choices.contains_key("none") && !choices.contains_key("old"), "every rule off, and a project from before them: nothing");
        assert_eq!(choices["same"], choices["shop"], "as the list");
        let f = Firewalls::new();
        f.set_defaults(&Refs { defaults: choices, ..Refs::default() });
        assert!(f.active("shop"));
        assert_eq!(judge_path(&f, "shop", "/.env"), ("deny", Some("default_env_files".to_owned())));
        assert_eq!(judge_path(&f, "shop", "/.git/config").1.as_deref(), Some("default_version_control"));
        assert_eq!(judge_path(&f, "shop", "/about").0, "");
        assert_eq!(judge_path(&f, "shop", "/index.php").0, "", "opt-in");
        // A project from before them, and one with no entry at all: what it answered before.
        for project in ["old", "unlisted"] {
            assert!(!f.active(project), "{project}");
            assert_eq!(judge_path(&f, project, "/.env").0, "", "{project}");
        }
        // Its own choices.
        assert_eq!(judge_path(&f, "quiet", "/.env").0, "");
        assert_eq!(judge_path(&f, "quiet", "/.git/config").0, "deny");
        assert_eq!(judge_path(&f, "api", "/index.php").1.as_deref(), Some("default_script_files"));
        assert_eq!(judge_path(&f, "none", "/.env").0, "");
        assert!(!f.active("none"), "all off: nothing to judge");
        // A host no project has.
        assert_eq!(judge_path(&f, "", "/.env").0, "");
    }

    #[test]
    fn they_run_after_the_projects_own_rules_and_its_bypass_skips_them() {
        let f = Firewalls::new();
        f.set_defaults(&listed(&["redirecting", "trusting", "logging", "shop"]));
        f.set(
            None,
            vec![
                ("redirecting", firewall(json!({"rules": [{"name": "old env page", "conditionGroup": [{"conditions": [{"type": "path", "op": "eq", "value": "/.env"}]}], "action": {"mitigate": {"action": "redirect", "redirect": {"location": "/docs/env", "permanent": false}}}}]}))),
                ("trusting", firewall(json!({"rules": [{"name": "our scanner", "conditionGroup": [{"conditions": [{"type": "header", "key": "x-scanner", "op": "ex"}]}], "action": {"mitigate": {"action": "bypass"}}}]}))),
                ("logging", firewall(json!({"rules": [{"name": "everything", "conditionGroup": [{"conditions": [{"type": "path", "op": "pre", "value": "/"}]}], "action": {"mitigate": {"action": "log"}}}]}))),
            ],
        );
        assert_eq!(judge_path(&f, "redirecting", "/.env").0, "redirect", "the project's own rule answers first");
        assert_eq!(judge_path(&f, "logging", "/.env").0, "deny", "a log doesn't stop them");
        let mut headers = hyper::HeaderMap::new();
        assert_eq!(f.judge("trusting", &req("/.env", &headers, false), true).decision, Decision::Deny { persist: None });
        headers.insert("x-scanner", "1".parse().unwrap());
        assert_eq!(f.judge("trusting", &req("/.env", &headers, false), true).decision, Decision::Bypass, "its bypass skips them");
        // An app's rate-limit question never meets them, and a deny holds no address.
        let plain = hyper::HeaderMap::new();
        assert_eq!(f.judge("shop", &req("/.env", &plain, true), true).decision, Decision::Allow);
        assert_eq!(judge_path(&f, "shop", "/.env").0, "deny");
        assert_eq!(judge_path(&f, "shop", "/about").0, "", "the same address isn't held");
    }

    /// What CloudFront may keep (`Firewalls::tells_visitors_apart`): the default rules alone treat
    /// every visitor of a URL alike, but a project's bypass that only some visitors get lets them
    /// past the default rules, and the others are denied: a kept answer to the first would reach
    /// the others.
    #[test]
    fn a_bypass_some_visitors_get_past_them_tells_visitors_apart_where_they_deny() {
        let f = Firewalls::new();
        f.set_defaults(&listed(&["trusting", "office", "open_api", "logging", "redirecting", "shop"]));
        let bypass = |conditions: serde_json::Value| json!({"rules": [{"name": "ours", "conditionGroup": [{"conditions": conditions}], "action": {"mitigate": {"action": "bypass"}}}]});
        f.set(
            None,
            vec![
                ("trusting", firewall(bypass(json!([{"type": "header", "key": "x-scanner", "op": "ex"}])))),
                ("office", firewall(json!({"firewallEnabled": false, "ips": [{"hostname": "*", "ip": "198.51.100.7", "action": "bypass"}]}))),
                ("open_api", firewall(bypass(json!([{"type": "path", "op": "pre", "value": "/api/"}])))),
                ("logging", firewall(json!({"rules": [{"name": "all", "conditionGroup": [{"conditions": [{"type": "path", "op": "pre", "value": "/"}]}], "action": {"mitigate": {"action": "log"}}}]}))),
                ("redirecting", firewall(json!({"rules": [{"name": "env page", "conditionGroup": [{"conditions": [{"type": "path", "op": "eq", "value": "/.env"}]}], "action": {"mitigate": {"action": "redirect", "redirect": {"location": "/docs/env", "permanent": false}}}}]}))),
            ],
        );
        let headers = hyper::HeaderMap::new();
        let apart = |project: &str, path: &str| f.tells_visitors_apart(project, &req(path, &headers, false));
        // The default rules alone, or after a project's rules that let every visitor on: by path.
        for project in ["shop", "logging"] {
            assert!(!apart(project, "/.env"), "{project}: every visitor is denied");
            assert!(!apart(project, "/about"), "{project}");
        }
        // A bypass by header, and one by address (with the project's rules off): where the
        // default rules deny, the visitors let past them and the others are told apart.
        for project in ["trusting", "office"] {
            assert!(apart(project, "/.env"), "{project}");
            assert!(apart(project, "/app/.git/config"), "{project}");
            assert!(!apart(project, "/about"), "{project}: the default rules deny nobody here");
            assert!(!apart(project, "/assets/app.js"), "{project}");
        }
        // A bypass every visitor of the URL gets skips them for all alike; elsewhere they deny all.
        assert!(!apart("open_api", "/api/.env"));
        assert!(!apart("open_api", "/.env"));
        // The project's own rule answers every visitor first.
        assert!(!apart("redirecting", "/.env"));
        // A project that turned the rule off: nothing denies, nothing to tell apart.
        let table = routes(json!({"projects": {"trusting": {"default_rules": {"off": ["env_files"]}}}}));
        f.set_defaults(&Refs { defaults: choices(&table), ..Refs::default() });
        assert!(!apart("trusting", "/.env"));
        assert!(apart("trusting", "/.git/config"));
    }

    #[test]
    fn a_set_is_compiled_once_and_kept_across_tables() {
        let mut choices = Choices::new();
        choices.insert("a".into(), vec!["env_files"]);
        choices.insert("b".into(), vec!["env_files"]);
        let first = Defaults::compile(&choices, &Defaults::default());
        assert!(Arc::ptr_eq(first.of("a").unwrap(), first.of("b").unwrap()));
        let second = Defaults::compile(&choices, &first);
        assert!(Arc::ptr_eq(first.of("a").unwrap(), second.of("a").unwrap()));
        assert!(first.of("other").is_none(), "a project without them");
        assert_eq!(second.compiled.len(), 1, "the one set");
    }
}
