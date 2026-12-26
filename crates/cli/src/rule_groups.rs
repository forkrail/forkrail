//! The changes to a project's groups of custom firewall rules (forkrail-common `rule_groups`),
//! staged and published like any other change to its firewall:
//!
//! - `groups.insert` {name, description}: a new group, empty;
//! - `groups.update` (id) {name, description}: its name and description;
//! - `groups.remove` (id): the group, its rules staying where they are, in none;
//! - `rules.group` (the rule's id) group id, or null: puts the rule in a group, after the group's last
//!   rule, or takes it out of its group, after the group's last rule. A rule with nowhere to go
//!   (a group with no rules yet, or none left) stays where it is.
//!
//! `rules.update` leaves a rule's group as it is (`firewall.rs`). A child of `firewall`.

use anyhow::{Context, Result, bail};
use forkrail_common::rule_groups::{self, RuleGroup};
use forkrail_common::firewall::Config;
use serde::Deserialize;
use serde_json::Value;

use super::Change;

/// What `groups.insert` and `groups.update` take.
#[derive(Deserialize)]
struct Fields {
    name: String,
    #[serde(default)]
    description: String,
}

/// Apply `change` when it's one of the groups'; None when it's not.
pub fn apply(config: &mut Config, change: &Change) -> Option<Result<String>> {
    matches!(change.action.as_str(), "groups.insert" | "groups.update" | "groups.remove" | "rules.group").then(|| apply_group_change(config, change))
}

/// A group by id, else by name.
fn group_at(config: &Config, id: &str) -> Result<usize> {
    config.groups.iter().position(|g| g.id == id).or_else(|| config.groups.iter().position(|g| g.name == id)).with_context(|| format!("there's no group {id}"))
}

fn fields(change: &Change) -> Result<Fields> {
    let f: Fields = serde_json::from_value(change.value.clone()).with_context(|| format!("{} takes a name and a description", change.action))?;
    Ok(Fields { name: f.name.trim().to_owned(), description: f.description.trim().to_owned() })
}

fn apply_group_change(config: &mut Config, change: &Change) -> Result<String> {
    let id = || change.id.clone().filter(|i| !i.is_empty()).with_context(|| format!("{} needs the id of what it changes", change.action));
    Ok(match change.action.as_str() {
        "groups.insert" => {
            let f = fields(change)?;
            let note = format!("added group {:?}", f.name);
            config.groups.push(RuleGroup { id: rule_groups::new_id(), name: f.name, description: f.description });
            note
        }
        "groups.update" => {
            let at = group_at(config, &id()?)?;
            let f = fields(change)?;
            let group = &mut config.groups[at];
            let note = if group.name == f.name { format!("changed group {:?}", f.name) } else { format!("renamed group {:?} to {:?}", group.name, f.name) };
            group.name = f.name;
            group.description = f.description;
            note
        }
        "groups.remove" => {
            let at = group_at(config, &id()?)?;
            let gone = config.groups.remove(at);
            let mut kept = 0;
            for r in config.rules.iter_mut().filter(|r| r.group.as_deref() == Some(gone.id.as_str())) {
                r.group = None;
                kept += 1;
            }
            format!("removed group {:?}{}", gone.name, match kept {
                0 => String::new(),
                1 => ", its rule kept".to_owned(),
                n => format!(", its {n} rules kept"),
            })
        }
        "rules.group" => {
            let rule_id = id()?;
            let at = config.rules.iter().position(|r| r.id == rule_id).or_else(|| config.rules.iter().position(|r| r.name == rule_id)).with_context(|| format!("there's no rule {rule_id}"))?;
            let to = match &change.value {
                Value::Null => None,
                Value::String(g) if g.is_empty() => None,
                Value::String(g) => Some(config.groups[group_at(config, g)?].id.clone()),
                _ => bail!("rules.group takes a group's id, or null for none"),
            };
            let from = config.rules[at].group.clone();
            let name = |g: &str| config.groups.iter().find(|x| x.id == g).map(|x| x.name.clone()).unwrap_or_else(|| g.to_owned());
            let note = match (&from, &to) {
                (_, Some(g)) => format!("put rule {:?} in group {:?}", config.rules[at].name, name(g)),
                (Some(g), None) => format!("took rule {:?} out of group {:?}", config.rules[at].name, name(g)),
                (None, None) => format!("rule {:?} is in no group", config.rules[at].name),
            };
            if from == to {
                return Ok(note);
            }
            let mut rule = config.rules.remove(at);
            // After the last rule of the group it joins, else of the group it leaves.
            let near = to.as_ref().or(from.as_ref()).and_then(|g| config.rules.iter().rposition(|r| r.group.as_ref() == Some(g)));
            rule.group = to;
            config.rules.insert(near.map_or(at, |i| i + 1).min(config.rules.len()), rule);
            note
        }
        other => bail!("unknown change {other:?}"),
    })
}

/// To each rule the draft moves between groups, in `diff`'s list from `a` to `b`, the groups it
/// leaves and joins by name: `"group": {"from": .., "to": ..}`, null for none.
pub fn annotate(a: &Config, b: &Config, changes: &mut [Value]) {
    let name = |c: &Config, g: &Option<String>| g.as_ref().map(|id| c.groups.iter().find(|x| &x.id == id).map_or_else(|| id.clone(), |x| x.name.clone()));
    for change in changes.iter_mut().filter(|c| c["kind"] == "rule" && c["change"] == "changed") {
        let id = change["id"].as_str().unwrap_or_default();
        let (Some(before), Some(after)) = (a.rules.iter().find(|r| r.id == id), b.rules.iter().find(|r| r.id == id)) else { continue };
        if before.group != after.group {
            change["group"] = serde_json::json!({"from": name(a, &before.group), "to": name(b, &after.group)});
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{apply as apply_any, diff};
    use super::*;
    use serde_json::json;

    fn rule(name: &str) -> Value {
        json!({"name": name, "conditionGroup": [{"conditions": [{"type": "path", "op": "eq", "value": format!("/{name}")}]}], "action": {"mitigate": {"action": "deny"}}})
    }

    fn change(action: &str, id: Option<&str>, value: Value) -> Change {
        Change { action: action.into(), id: id.map(str::to_owned), value }
    }

    /// A configuration as staging leaves it: ids given, groups side by side.
    fn staged(mut c: Config) -> Config {
        rule_groups::tidy(&mut c);
        c.assign_ids();
        c.validate().unwrap();
        c
    }

    fn names(c: &Config) -> Vec<(String, Option<String>)> {
        c.rules.iter().map(|r| (r.name.clone(), r.group.as_ref().map(|g| c.groups.iter().find(|x| &x.id == g).unwrap().name.clone()))).collect()
    }

    fn base() -> Config {
        let mut c = Config::default();
        for n in ["a", "b", "c", "d"] {
            apply_any(&mut c, change("rules.insert", None, rule(n))).unwrap();
        }
        apply_any(&mut c, change("groups.insert", None, json!({"name": " Bots ", "description": "Crawlers we don't want"}))).unwrap();
        staged(c)
    }

    #[test]
    fn a_group_is_made_renamed_and_removed_with_its_rules_kept() {
        let mut c = base();
        assert_eq!(c.groups.len(), 1);
        assert_eq!(c.groups[0].name, "Bots");
        assert!(c.groups[0].id.starts_with("group_"));
        let id = c.groups[0].id.clone();
        apply_any(&mut c, change("rules.group", Some("b"), json!(id))).unwrap();
        let note = apply_any(&mut c, change("groups.update", Some(&id), json!({"name": "Scrapers"}))).unwrap();
        assert!(note.contains("renamed group \"Bots\" to \"Scrapers\""), "{note}");
        assert_eq!(c.groups[0].description, "");
        let note = apply_any(&mut c, change("groups.remove", Some("Scrapers"), Value::Null)).unwrap();
        assert!(note.ends_with(", its rule kept"), "{note}");
        let c = staged(c);
        assert!(c.groups.is_empty());
        assert_eq!(c.rules.len(), 4);
        assert!(c.rules.iter().all(|r| r.group.is_none()));
    }

    #[test]
    fn a_rule_joins_after_the_groups_last_rule_and_leaves_after_it_too() {
        let mut c = base();
        let g = c.groups[0].id.clone();
        // The group's first rule stays where it is.
        apply_any(&mut c, change("rules.group", Some("b"), json!(g))).unwrap();
        // The next joins after it, from below and from above.
        apply_any(&mut c, change("rules.group", Some("d"), json!(g))).unwrap();
        apply_any(&mut c, change("rules.group", Some("a"), json!(g))).unwrap();
        let c1 = staged(c);
        let bots = Some("Bots".to_owned());
        assert_eq!(names(&c1), [("b".into(), bots.clone()), ("d".into(), bots.clone()), ("a".into(), bots.clone()), ("c".into(), None)]);
        // Out again: after what's left of the group.
        let mut c = c1.clone();
        apply_any(&mut c, change("rules.group", Some("b"), Value::Null)).unwrap();
        let c2 = staged(c);
        assert_eq!(names(&c2), [("d".into(), bots.clone()), ("a".into(), bots), ("b".into(), None), ("c".into(), None)]);
        // Nothing to do, and nonsense.
        let mut c = c2.clone();
        apply_any(&mut c, change("rules.group", Some("c"), Value::Null)).unwrap();
        assert_eq!(c, c2);
        assert!(apply_any(&mut c, change("rules.group", Some("c"), json!("nope"))).is_err());
        assert!(apply_any(&mut c, change("rules.group", Some("c"), json!(3))).is_err());
        assert!(apply_any(&mut c, change("rules.group", Some("zz"), json!(g))).is_err());
        assert!(apply_any(&mut c, change("groups.insert", None, json!({"name": ""}))).is_ok());
        assert!(staged_err(c).contains("needs a name"));
    }

    fn staged_err(mut c: Config) -> String {
        rule_groups::tidy(&mut c);
        c.assign_ids();
        c.validate().unwrap_err()
    }

    #[test]
    fn editing_a_rule_keeps_its_group_and_a_new_rule_can_start_in_one() {
        let mut c = base();
        let g = c.groups[0].id.clone();
        apply_any(&mut c, change("rules.group", Some("b"), json!(g))).unwrap();
        let mut edited = rule("b");
        edited["description"] = json!("now with words");
        apply_any(&mut c, change("rules.update", Some("b"), edited)).unwrap();
        assert_eq!(c.rules[1].group.as_deref(), Some(g.as_str()));
        assert_eq!(c.rules[1].description, "now with words");
        let mut new = rule("e");
        new["group"] = json!(g);
        apply_any(&mut c, change("rules.insert", None, new)).unwrap();
        let c = staged(c);
        let bots = Some("Bots".to_owned());
        assert_eq!(names(&c), [("a".into(), None), ("b".into(), bots.clone()), ("e".into(), bots), ("c".into(), None), ("d".into(), None)]);
    }

    #[test]
    fn moving_a_group_is_moving_its_rules_and_the_draft_names_groups() {
        // The dashboard moves a group with one rules.priority per rule: here, above "a".
        let mut c = base();
        let g = c.groups[0].id.clone();
        apply_any(&mut c, change("rules.group", Some("c"), json!(g))).unwrap();
        apply_any(&mut c, change("rules.group", Some("d"), json!(g))).unwrap();
        let live = staged(c);
        let mut c = live.clone();
        apply_any(&mut c, change("rules.priority", Some("c"), json!(0))).unwrap();
        apply_any(&mut c, change("rules.priority", Some("d"), json!(1))).unwrap();
        apply_any(&mut c, change("groups.update", Some(&g), json!({"name": "Bots", "description": "Moved up"}))).unwrap();
        let draft = staged(c);
        assert_eq!(draft.rules.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["c", "d", "a", "b"]);
        let changes = diff(&live, &draft);
        let kinds: Vec<(String, String)> = changes.as_array().unwrap().iter().map(|c| (c["kind"].as_str().unwrap().to_owned(), c["change"].as_str().unwrap().to_owned())).collect();
        assert!(kinds.contains(&("group".into(), "changed".into())), "{kinds:?}");
        assert!(kinds.contains(&("rule".into(), "moved".into())), "{kinds:?}");
        // A rule put in a group says which.
        let mut c = draft.clone();
        apply_any(&mut c, change("rules.group", Some("a"), json!(g))).unwrap();
        let moved = staged(c);
        let changes = diff(&draft, &moved);
        let a = changes.as_array().unwrap().iter().find(|c| c["label"] == "a" && c["change"] == "changed").expect("a changed");
        assert_eq!(a["group"], json!({"from": null, "to": "Bots"}));
    }
}
