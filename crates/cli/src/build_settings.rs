//! A project's Build and Output Settings, as Vercel's project settings hold them: the command that
//! installs its dependencies, the one that builds it, and the folder its build leaves the site in.
//! Each stands in for the configuration file's key of that name (`installCommand`, `buildCommand`,
//! `outputDirectory`) where the file has none, so `vercel.json` (or `vercel.ts`, `vercel.toml`)
//! wins, as on Vercel. Unset, the framework preset's own is used (`npm run build`, `dist`, the
//! install of the lockfile's package manager).
//!
//! The build reads them as the file's keys (`merge`): everything that reads `buildCommand` and the
//! rest from the file (framework.rs, next.rs, nodeapp.rs, nodefns.rs) takes them as they are. A
//! setting that a kind of project has no use for (an output folder for a framework that writes its
//! own Build Output, a build command for a Python API) is left unused and the build log says so,
//! where the same key in the file is refused: the setting is the project's, the file the code's.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::vercel::{Language, Spec};

/// The longest a command or a folder may be, as Vercel's `vercel.json` schema says.
pub const MAX_LEN: usize = 256;

/// The key `merge` lists the keys it put in under: a check of the file's keys passes over them.
/// It stays in the build's copy of the configuration, never in what the deployment records
/// (`file_only`).
pub const FROM_SETTINGS: &str = "$forkrail:fromSettings";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSettings {
    /// Run in place of the framework's build; empty runs nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_command: Option<String>,
    /// Run in place of the package manager's install; empty runs nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,
    /// The folder, inside the project, the build leaves the site in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_directory: Option<String>,
}

/// The settings by the configuration file's key, and the name the dashboard shows each by.
pub const KEYS: [(&str, &str); 3] = [("buildCommand", "Build Command"), ("installCommand", "Install Command"), ("outputDirectory", "Output Directory")];

impl BuildSettings {
    pub fn is_empty(&self) -> bool {
        self.build_command.is_none() && self.install_command.is_none() && self.output_directory.is_none()
    }

    /// The setting kept for a configuration file's key.
    pub fn get(&self, key: &str) -> Option<&str> {
        match key {
            "buildCommand" => self.build_command.as_deref(),
            "installCommand" => self.install_command.as_deref(),
            "outputDirectory" => self.output_directory.as_deref(),
            _ => None,
        }
    }

    /// The settings as `forkrail project` prints them, each beside its label.
    pub fn shown(&self) -> [(&'static str, String); 3] {
        let words = |v: &Option<String>, empty: &str| match v.as_deref() {
            None => "the framework's own".to_owned(),
            Some("") => empty.to_owned(),
            Some(v) => v.to_owned(),
        };
        // An output folder left empty is kept as `.` (`clean`).
        let output = if self.output_directory.as_deref() == Some(".") { "the project's own folder".to_owned() } else { words(&self.output_directory, "the project's own folder") };
        [("build:", words(&self.build_command, "nothing (left empty)")), ("install:", words(&self.install_command, "nothing (left empty)")), ("output:", output)]
    }
}

/// A setting as it is kept: commands as written but for the spaces around them, the folder as the
/// build reads `outputDirectory` (`./dist/` is `dist`, empty is the project itself). Refused: a
/// line break or another control character, more than `MAX_LEN` characters, a folder outside the
/// project.
pub fn clean(key: &str, value: &str) -> Result<String> {
    let name = KEYS.iter().find(|(k, _)| *k == key).map_or(key, |(_, name)| *name);
    let value = value.trim();
    if value.chars().count() > MAX_LEN {
        bail!("{name}: at most {MAX_LEN} characters");
    }
    if value.chars().any(char::is_control) {
        bail!("{name}: one line, without control characters");
    }
    if key == "outputDirectory" {
        return crate::framework::clean_output(value).map_err(|_| anyhow::anyhow!("{name}: a folder inside the project, such as dist or apps/web/build, not {value:?}"));
    }
    Ok(value.to_owned())
}

/// `config` (the configuration file's settings, or None without one) with each setting the file
/// doesn't have, and the keys put in listed under `FROM_SETTINGS`; and whether it was made for the
/// settings alone (there was no file). A configuration that isn't an object is left to be refused.
pub fn merge(config: Option<Value>, settings: &BuildSettings) -> (Option<Value>, bool) {
    if settings.is_empty() {
        return (config, false);
    }
    let made = config.is_none();
    let mut top = match config {
        Some(Value::Object(top)) => top,
        Some(other) => return (Some(other), false),
        None => Map::new(),
    };
    let mut added = Vec::new();
    for (key, _) in KEYS {
        if let Some(value) = settings.get(key)
            && !top.contains_key(key)
        {
            top.insert(key.to_owned(), Value::String(value.to_owned()));
            added.push(Value::String(key.to_owned()));
        }
    }
    if added.is_empty() {
        return (Some(Value::Object(top)), false);
    }
    top.insert(FROM_SETTINGS.to_owned(), Value::Array(added));
    (Some(Value::Object(top)), made)
}

/// Whether `merge` put `key` in, from the project's settings.
pub fn from_settings(top: &Map<String, Value>, key: &str) -> bool {
    top.get(FROM_SETTINGS).and_then(Value::as_array).is_some_and(|keys| keys.iter().any(|k| k == key))
}

/// `key` as the configuration file itself has it: None when it's the project's setting.
pub fn own<'a>(config: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    let top = config?.as_object()?;
    top.get(key).filter(|_| !from_settings(top, key))
}

/// The configuration as its file has it, without what `merge` put in: what the deployment records.
pub fn file_only(config: Option<&Value>) -> Option<Value> {
    let Some(Value::Object(top)) = config else { return config.cloned() };
    let Some(added) = top.get(FROM_SETTINGS).and_then(Value::as_array) else { return config.cloned() };
    let mut top = top.clone();
    for key in added.iter().filter_map(Value::as_str) {
        top.remove(key);
    }
    top.remove(FROM_SETTINGS);
    // A file of the settings alone: there was none.
    (!top.is_empty() || added.is_empty()).then_some(Value::Object(top))
}

/// What the build log says of the project's settings, once the project is read with them: for each
/// setting, the one it ran with, the file's that won over it, or that this kind of project has no
/// use for it. A warning is true for the last two.
pub fn notes(settings: &BuildSettings, spec: &Spec) -> Vec<(bool, String)> {
    let top = spec.config.as_ref().and_then(Value::as_object);
    let mut out = Vec::new();
    for (key, name) in KEYS {
        let Some(value) = settings.get(key) else { continue };
        let shown = if value.is_empty() { if key == "outputDirectory" { "the project's own folder".to_owned() } else { "nothing (left empty)".to_owned() } } else { format!("`{value}`") };
        if top.is_some_and(|t| t.contains_key(key) && !from_settings(t, key)) {
            out.push((true, format!("the configuration file's `{key}` wins over the project's {name} setting ({shown}), as on Vercel")));
        } else if !used(key, spec) {
            out.push((true, format!("the project's {name} setting ({shown}) isn't used for {}", spec.describe())));
        } else {
            out.push((false, format!("{name} from the project's settings: {shown}")));
        }
    }
    out
}

/// Whether a project read as `spec` runs the setting `key`: a site's build takes all three; a Node
/// backend its commands; a framework that writes its own Build Output, and a Python, Go or Rust
/// API, no folder of the project's choosing.
fn used(key: &str, spec: &Spec) -> bool {
    let read = spec.config.as_ref().and_then(Value::as_object).is_some_and(|t| t.contains_key(key));
    if !read {
        return false;
    }
    match (&spec.framework, key) {
        (Some(framework), "outputDirectory") => !framework.build_output(),
        (Some(_), _) => true,
        (None, "outputDirectory") => false,
        (None, _) => spec.backend.is_some() && spec.language == Language::Node,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(build: Option<&str>, install: Option<&str>, output: Option<&str>) -> BuildSettings {
        BuildSettings { build_command: build.map(str::to_owned), install_command: install.map(str::to_owned), output_directory: output.map(str::to_owned) }
    }

    #[test]
    fn the_file_wins_and_whats_added_is_listed() {
        let s = settings(Some("vite build"), Some("npm ci"), Some("dist"));
        let (merged, made) = merge(Some(json!({"buildCommand": "npm run build:prod", "cleanUrls": true})), &s);
        assert!(!made);
        let merged = merged.unwrap();
        assert_eq!(merged["buildCommand"], "npm run build:prod");
        assert_eq!(merged["installCommand"], "npm ci");
        assert_eq!(merged["outputDirectory"], "dist");
        assert_eq!(merged[FROM_SETTINGS], json!(["installCommand", "outputDirectory"]));
        let top = merged.as_object().unwrap();
        assert!(from_settings(top, "installCommand") && !from_settings(top, "buildCommand"));
        assert_eq!(own(Some(&merged), "buildCommand"), Some(&json!("npm run build:prod")));
        assert_eq!(own(Some(&merged), "outputDirectory"), None);
        // The deployment records the file as it was.
        assert_eq!(file_only(Some(&merged)), Some(json!({"buildCommand": "npm run build:prod", "cleanUrls": true})));
    }

    #[test]
    fn no_file_makes_one_for_the_settings_alone() {
        let (merged, made) = merge(None, &settings(Some(""), None, None));
        assert!(made);
        let merged = merged.unwrap();
        assert_eq!(merged["buildCommand"], "");
        assert_eq!(file_only(Some(&merged)), None);
        // Nothing set: nothing changes.
        assert_eq!(merge(None, &BuildSettings::default()), (None, false));
        assert_eq!(merge(Some(json!({"a": 1})), &BuildSettings::default()), (Some(json!({"a": 1})), false));
        // The file has every key: nothing added, nothing listed.
        let all = json!({"buildCommand": "a", "installCommand": "b", "outputDirectory": "c"});
        assert_eq!(merge(Some(all.clone()), &settings(Some("x"), Some("y"), Some("z"))), (Some(all.clone()), false));
        assert_eq!(file_only(Some(&all)), Some(all));
        // Not an object: left for the reader to refuse.
        assert_eq!(merge(Some(json!([1])), &settings(Some("x"), None, None)), (Some(json!([1])), false));
    }

    #[test]
    fn values_are_cleaned_and_checked() {
        assert_eq!(clean("buildCommand", "  vite build ").unwrap(), "vite build");
        assert_eq!(clean("buildCommand", "").unwrap(), "");
        assert_eq!(clean("outputDirectory", "./dist/").unwrap(), "dist");
        assert_eq!(clean("outputDirectory", "").unwrap(), ".");
        assert_eq!(clean("outputDirectory", "apps/web/build").unwrap(), "apps/web/build");
        assert!(clean("outputDirectory", "../elsewhere").unwrap_err().to_string().contains("inside the project"));
        assert!(clean("outputDirectory", "/etc").is_err());
        assert!(clean("buildCommand", "npm run build\nrm -rf /").unwrap_err().to_string().contains("one line"));
        assert!(clean("installCommand", &"x".repeat(MAX_LEN + 1)).unwrap_err().to_string().starts_with("Install Command: at most 256"));
        assert!(clean("installCommand", &"x".repeat(MAX_LEN)).is_ok());
    }
}
