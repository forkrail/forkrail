//! A project's default firewall rules (forkrail-common `default_rules`), as the dashboard's
//! Firewall → Rule Settings and `forkrail firewall defaults` show them, and as its members turn
//! them on and off. A change is written into the routing table (`projects.<name>.default_rules`)
//! and applies at once on every router, as attack mode and the DDoS limits do: there's no draft
//! to publish.
//!
//! A project gets them with its first deployment ([`at_first_deployment`], from publish.rs); a
//! project from before them has them off until someone turns them on, so an upgrade never blocks a
//! path that answered yesterday. Until its first deployment a new project shows them as on, as
//! they will be. Turned off, they stay off (`disabled`), with the project's choices kept for when
//! they're turned on again.
//!
//! A child of `firewall`.

use anyhow::{Result, bail};
use forkrail_common::default_rules::{DEFAULT_RULES, DefaultRules, as_rule, log_id};
use forkrail_common::firewall::Config;
use forkrail_common::routes::Routes;
use serde_json::{Value, json};

/// `project`'s choices as they stand: its routing's, or the list as it comes for a `new` project
/// (no deployment yet ready), which gets them with its first deployment; None: never turned on.
fn choices(routes: &Routes, project: &str, new: bool) -> Option<DefaultRules> {
    match routes.projects.get(project).and_then(|r| r.default_rules.clone()) {
        Some(c) => Some(c),
        None if new => Some(DefaultRules::default()),
        None => None,
    }
}

/// `project`'s choices when its default rules are on; None: off.
pub fn effective(routes: &Routes, project: &str, new: bool) -> Option<DefaultRules> {
    choices(routes, project, new).filter(|c| !c.disabled)
}

/// `project`'s default rules: whether they're on, each one, whether it's on, and whether that's
/// as it comes.
pub fn view(routes: &Routes, project: &str, new: bool) -> Value {
    let choices = choices(routes, project, new).unwrap_or_else(|| DefaultRules { disabled: true, ..DefaultRules::default() });
    let on = !choices.disabled;
    let rules: Vec<Value> = DEFAULT_RULES
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "log_id": log_id(r.id),
                "name": r.name,
                "about": r.about,
                "examples": r.examples,
                "pattern": r.pattern,
                "default": r.on,
                "on": on && choices.is_on(r),
            })
        })
        .collect();
    json!({"on": on, "rules": rules, "changed_by": choices.changed_by, "changed_at": choices.changed_at})
}

/// Turn `project`'s default rules on or off: on, with the choices it made before (the list as it
/// comes, the first time); off, none run, its choices kept.
pub fn set_all(routes: &mut Routes, project: &str, on: bool, actor: Option<String>, now: String) -> Result<()> {
    let entry = routes.projects.entry(project.to_owned()).or_default();
    let mut choices = entry.default_rules.clone().unwrap_or_default();
    choices.disabled = !on;
    choices.changed_by = actor;
    choices.changed_at = Some(now);
    entry.default_rules = Some(choices);
    routes.validate().map_err(anyhow::Error::msg)
}

/// Turn rule `id` on or off for `project`, whose default rules must be on (`new`: it has no
/// deployment ready yet, so they are).
pub fn set(routes: &mut Routes, project: &str, id: &str, on: bool, new: bool, actor: Option<String>, now: String) -> Result<()> {
    let Some(mut choices) = effective(routes, project, new) else {
        bail!("{project}'s default rules are off: turn them on first (forkrail firewall defaults on)");
    };
    choices.set(id, on).map_err(anyhow::Error::msg)?;
    choices.changed_by = actor;
    choices.changed_at = Some(now);
    // Who changed them last is kept even when they're back as they come, for the page to say.
    routes.projects.entry(project.to_owned()).or_default().default_rules = Some(choices);
    routes.validate().map_err(anyhow::Error::msg)
}

/// `project`'s first deployment goes into `routes` now (`new`: it had none ready before): with
/// nothing set, it gets the default rules as they come. A choice already there, off included,
/// stays.
pub fn at_first_deployment(routes: &mut Routes, project: &str, new: bool) {
    if !new {
        return;
    }
    let entry = routes.projects.entry(project.to_owned()).or_default();
    if entry.default_rules.is_none() {
        entry.default_rules = Some(DefaultRules::default());
    }
}

/// `config`, a project's own, with its default rules after its custom rules: what a test request
/// meets on the routers. Custom rules turned off leave the default rules on.
pub fn with_defaults(routes: &Routes, project: &str, new: bool, mut config: Config) -> Config {
    let Some(choices) = effective(routes, project, new) else { return config };
    let defaults: Vec<_> = DEFAULT_RULES.iter().filter(|r| choices.is_on(r)).map(as_rule).collect();
    if defaults.is_empty() {
        return config;
    }
    if !config.firewall_enabled {
        config.rules.clear();
        config.firewall_enabled = true;
    }
    config.rules.extend(defaults);
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn rule_on(v: &Value, id: &str) -> bool {
        v["rules"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap()["on"].as_bool().unwrap()
    }

    #[test]
    fn a_project_from_before_them_keeps_them_off_until_they_are_turned_on() {
        let mut routes = Routes::default();
        let v = view(&routes, "old", false);
        assert_eq!(v["on"], false);
        assert!(!rule_on(&v, "env_files"), "nothing runs");
        // A rule alone can't be turned on while they're off.
        assert!(set(&mut routes, "old", "env_files", true, false, None, "t".into()).unwrap_err().to_string().contains("turn them on first"));
        // Its next deployment changes nothing.
        at_first_deployment(&mut routes, "old", false);
        assert!(routes.projects.get("old").is_none());
        set_all(&mut routes, "old", true, Some("alice".into()), "2026-12-24T18:00:00Z".into()).unwrap();
        let v = view(&routes, "old", false);
        assert!(v["on"].as_bool().unwrap() && rule_on(&v, "env_files") && !rule_on(&v, "script_files"));
        assert_eq!(v["changed_by"], "alice");
        // Off again: none run, the choices kept for next time.
        set(&mut routes, "old", "script_files", true, false, None, "t".into()).unwrap();
        set_all(&mut routes, "old", false, Some("bob".into()), "t".into()).unwrap();
        let v = view(&routes, "old", false);
        assert!(v["on"] == false && !rule_on(&v, "script_files") && v["changed_by"] == "bob");
        assert!(forkrail_common::default_rules::of_project(routes.projects["old"].default_rules.as_ref()).is_empty());
        set_all(&mut routes, "old", true, None, "t".into()).unwrap();
        assert!(rule_on(&view(&routes, "old", false), "script_files"));
    }

    #[test]
    fn turned_off_before_the_first_deployment_they_stay_off() {
        let mut routes = Routes::default();
        set_all(&mut routes, "quiet", false, Some("carol".into()), "t".into()).unwrap();
        assert_eq!(view(&routes, "quiet", true)["on"], false);
        at_first_deployment(&mut routes, "quiet", true);
        assert_eq!(view(&routes, "quiet", false)["on"], false);
        assert!(effective(&routes, "quiet", false).is_none());
    }

    #[test]
    fn a_new_project_has_them_from_its_first_deployment_and_its_choices_stay() {
        let mut routes = Routes::default();
        // Before its first deployment: shown as they will be.
        assert_eq!(view(&routes, "new", true)["on"], true);
        at_first_deployment(&mut routes, "new", true);
        assert_eq!(routes.projects["new"].default_rules, Some(DefaultRules::default()));
        // A member's change before the first deployment is kept by it.
        let mut routes = Routes::default();
        set(&mut routes, "fresh", "env_files", false, true, Some("bob".into()), "t".into()).unwrap();
        at_first_deployment(&mut routes, "fresh", true);
        assert!(routes.projects["fresh"].default_rules.as_ref().unwrap().off.contains("env_files"));
        // Once deployed, its routing's choices are what it has.
        set(&mut routes, "fresh", "script_files", true, false, None, "t".into()).unwrap();
        let v = view(&routes, "fresh", false);
        assert!(!rule_on(&v, "env_files") && rule_on(&v, "script_files") && rule_on(&v, "version_control"));
        assert!(set(&mut routes, "fresh", "no_such_rule", true, false, None, String::new()).is_err());
        // The table reads back the same.
        let back: Routes = serde_json::from_value(serde_json::to_value(&routes).unwrap()).unwrap();
        assert_eq!(back.projects["fresh"].default_rules, routes.projects["fresh"].default_rules);
    }

    #[test]
    fn a_test_request_meets_the_default_rules_after_the_projects_own() {
        let mut routes = Routes::default();
        set_all(&mut routes, "shop", true, None, "t".into()).unwrap();
        let own: Config = serde_json::from_value(json!({"rules": [{"id": "rule_a", "name": "Old env page", "conditionGroup": [{"conditions": [{"type": "path", "op": "eq", "value": "/.env"}]}], "action": {"mitigate": {"action": "redirect", "redirect": {"location": "/docs", "permanent": false}}}}]})).unwrap();
        let t = |config: &Config, url: &str| crate::firewall::test(config, url, "GET", &BTreeMap::new(), None, None, None, None).unwrap();
        let both = with_defaults(&routes, "shop", false, own.clone());
        assert_eq!(t(&both, "https://shop.example.com/.env")["action"], "redirect");
        let r = t(&both, "https://shop.example.com/.git/config");
        assert_eq!((r["action"].as_str(), r["rule"].as_str(), r["name"].as_str()), (Some("deny"), Some("default_version_control"), Some("Version control folders")));
        // Custom rules off: the default rules still run.
        let mut off = own.clone();
        off.firewall_enabled = false;
        assert_eq!(t(&with_defaults(&routes, "shop", false, off.clone()), "https://shop.example.com/.env")["action"], "deny");
        set(&mut routes, "shop", "version_control", false, false, None, "t".into()).unwrap();
        assert_eq!(t(&with_defaults(&routes, "shop", false, own.clone()), "https://shop.example.com/.git/config")["action"], "allow");
        // A project from before them: its own rules alone, and custom rules off stay off.
        assert_eq!(t(&with_defaults(&routes, "old", false, own), "https://old.example.com/.git/config")["action"], "allow");
        assert!(!with_defaults(&routes, "old", false, off).firewall_enabled);
    }
}
