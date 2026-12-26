//! Groups of a project's custom firewall rules, like folders, so a long list reads as a few rows on
//! Firewall → Rule Settings.
//!
//! A group is a name (and a few words) in the configuration's `groups`; a rule names its group in
//! `group`. The routers ignore both: rules still run in the list's order. So that the order a team
//! reads is the order that runs, a group's rules always sit side by side in the list, where its
//! first rule is ([`tidy`], before every version is staged); a rule joins a group after its last
//! rule, and moving a group moves its rules together (the dashboard's `src/lib/rule-groups.ts`).
//! The changes that make, rename and remove groups and put a rule in one are the CLI's
//! `crates/cli/src/rule_groups.rs`, staged and published like any other change.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::firewall::Config;

/// At most this many groups in a project's firewall.
pub const MAX_GROUPS: usize = 50;
/// A group's name, at most this many characters.
pub const MAX_NAME: usize = 64;
/// A group's description, at most this many characters.
pub const MAX_ABOUT: usize = 256;

/// One group of custom rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleGroup {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// A new group's id.
pub fn new_id() -> String {
    format!("group_{}", crate::random_hex(6))
}

/// Give every group without an id one.
pub fn assign_ids(groups: &mut [RuleGroup]) {
    for g in groups {
        if g.id.is_empty() {
            g.id = new_id();
        }
    }
}

/// Put each group's rules side by side, in their order, where the group's first rule is, and take
/// out of their group the rules that name one that isn't there. Nothing else moves.
pub fn tidy(config: &mut Config) {
    let known: HashSet<&str> = config.groups.iter().map(|g| g.id.as_str()).collect();
    let mut dangling = Vec::new();
    for (i, r) in config.rules.iter().enumerate() {
        if r.group.as_deref().is_some_and(|g| !known.contains(g)) {
            dangling.push(i);
        }
    }
    for i in dangling {
        config.rules[i].group = None;
    }
    let mut placed = HashSet::new();
    let mut order = Vec::with_capacity(config.rules.len());
    for (i, r) in config.rules.iter().enumerate() {
        match &r.group {
            None => order.push(i),
            Some(g) if placed.insert(g.clone()) => order.extend(config.rules.iter().enumerate().filter(|(_, x)| x.group.as_ref() == Some(g)).map(|(j, _)| j)),
            Some(_) => {}
        }
    }
    if order.iter().enumerate().all(|(at, &i)| at == i) {
        return;
    }
    let mut rules: Vec<_> = std::mem::take(&mut config.rules).into_iter().map(Some).collect();
    config.rules = order.into_iter().filter_map(|i| rules[i].take()).collect();
}

/// Whether the groups are well formed: a few, each with its own id and a name.
pub fn validate(config: &Config) -> Result<(), String> {
    if config.groups.len() > MAX_GROUPS {
        return Err(format!("at most {MAX_GROUPS} groups of rules"));
    }
    let mut ids = HashSet::new();
    for g in &config.groups {
        if g.id.is_empty() || g.id.len() > 64 {
            return Err("a group of rules needs an id of at most 64 characters".into());
        }
        if !ids.insert(g.id.as_str()) {
            return Err(format!("two groups of rules have the id {}", g.id));
        }
        let name = g.name.trim();
        if name.is_empty() {
            return Err("a group of rules needs a name".into());
        }
        if name.chars().count() > MAX_NAME {
            return Err(format!("a group's name is at most {MAX_NAME} characters"));
        }
        if g.description.chars().count() > MAX_ABOUT {
            return Err(format!("a group's description is at most {MAX_ABOUT} characters"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(rules: &[(&str, Option<&str>)], groups: &[&str]) -> Config {
        let rules: Vec<_> = rules
            .iter()
            .map(|(id, g)| serde_json::json!({"id": id, "name": id, "conditionGroup": [{"conditions": [{"type": "path", "op": "eq", "value": format!("/{id}")}]}], "action": {"mitigate": {"action": "deny"}}, "group": g}))
            .collect();
        let groups: Vec<_> = groups.iter().map(|g| serde_json::json!({"id": g, "name": g.to_uppercase()})).collect();
        serde_json::from_value(serde_json::json!({"rules": rules, "groups": groups})).unwrap()
    }

    fn ids(c: &Config) -> Vec<&str> {
        c.rules.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn a_groups_rules_sit_together_where_its_first_one_is() {
        let mut c = config(&[("a", None), ("b", Some("g")), ("c", None), ("d", Some("g")), ("e", Some("h")), ("f", Some("g"))], &["g", "h"]);
        tidy(&mut c);
        assert_eq!(ids(&c), ["a", "b", "d", "f", "c", "e"]);
        // Already tidy: nothing moves.
        let before = c.clone();
        tidy(&mut c);
        assert_eq!(c, before);
    }

    #[test]
    fn a_rule_naming_a_missing_group_is_in_none() {
        let mut c = config(&[("a", Some("gone")), ("b", Some("g"))], &["g"]);
        tidy(&mut c);
        assert_eq!(c.rules[0].group, None);
        assert_eq!(c.rules[1].group.as_deref(), Some("g"));
    }

    #[test]
    fn groups_are_checked() {
        let mut c = config(&[], &["g"]);
        assert!(validate(&c).is_ok());
        c.groups.push(c.groups[0].clone());
        assert!(validate(&c).unwrap_err().contains("two groups"));
        c.groups.pop();
        c.groups[0].name = "  ".into();
        assert!(validate(&c).is_err());
        c.groups[0].name = "x".repeat(MAX_NAME + 1);
        assert!(validate(&c).is_err());
        c.groups = (0..=MAX_GROUPS).map(|i| RuleGroup { id: format!("g{i}"), name: "n".into(), description: String::new() }).collect();
        assert!(validate(&c).is_err());
    }

    #[test]
    fn the_routers_read_a_configuration_with_groups_as_before() {
        let c = config(&[("a", Some("g")), ("b", None)], &["g"]);
        assert!(c.validate().is_ok());
        // A configuration without groups has neither field, and keeps having neither.
        let plain = config(&[("a", None)], &[]);
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("groups").is_none() && json["rules"][0].get("group").is_none());
    }
}
