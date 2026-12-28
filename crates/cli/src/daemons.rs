//! `daemons` in `vercel.json`: programs a deployment keeps running beside its app, or alone
//! (`forkrail_common::daemons`). Here they're read and their files packaged.
//!
//! On Vercel each is an image built from a Dockerfile (`entrypoint`). Here it's a `command` run in
//! the project as its own build left it, on the system and language its app runs on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use forkrail_common::daemons::{DEFAULT_GRACE_S, Daemon, FOLDER, MAX_DAEMONS, MAX_INSTANCES, MAX_NAME, valid_name};
use serde_json::Value;

use crate::package::{self, Entry, Source};
use crate::vercel::{Language, Spec};

pub const KEY: &str = "daemons";
/// Vercel's most.
const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT: usize = 4096;
const MAX_GRACE_S: u64 = 3600;
/// What a build leaves that no program reads.
const NOT_READ: [&str; 6] = [".next/cache", "node_modules/.cache", ".turbo", ".nx/cache", ".forkrail", "target"];

/// The daemons in a configuration, checked, and what to say of keys that do nothing here. `memory_mb`
/// is what one gets that doesn't say. Only a `server` runs them.
pub fn read(config: Option<&Value>, memory_mb: u32, server: bool) -> Result<(Vec<Daemon>, Vec<String>)> {
    let Some(all) = config.and_then(|c| c.get(KEY)) else { return Ok(Default::default()) };
    let Some(all) = all.as_object() else { bail!("`{KEY}` must be an object: a name and what it runs, for each") };
    if all.is_empty() {
        return Ok(Default::default());
    }
    if !server {
        bail!("`{KEY}`: programs that always run need forkrail on a server of your own. On AWS an app runs on Lambda, which runs it only while it answers requests: use a queue's consumer (`experimentalTriggers`) or `crons` there");
    }
    if all.len() > MAX_DAEMONS {
        bail!("`{KEY}`: a project may have at most {MAX_DAEMONS}");
    }
    let mut warnings = Vec::new();
    let daemons = all.iter().map(|(name, value)| one(name, value, memory_mb, &mut warnings).with_context(|| format!("`{KEY}.{name}`"))).collect::<Result<_>>()?;
    Ok((daemons, warnings))
}

fn one(name: &str, value: &Value, memory_mb: u32, warnings: &mut Vec<String>) -> Result<Daemon> {
    if !valid_name(name) {
        bail!("a name is 1 to {MAX_NAME} lowercase letters and digits, with - or _ between them");
    }
    let Some(top) = value.as_object() else { bail!("must be an object with a `command`") };
    for key in top.keys() {
        match key.as_str() {
            "root" | "command" | "instances" | "resources" | "terminationGracePeriodSeconds" | "entrypoint" => {}
            "livenessProbe" => warnings.push(format!("`{KEY}.{name}.livenessProbe` does nothing here yet: a program that ends starts again, one that hangs doesn't")),
            "bindings" => warnings.push(format!("`{KEY}.{name}.bindings` does nothing here: a program reaches the project's app by its address (VERCEL_PROJECT_PRODUCTION_URL)")),
            _ => bail!("`{key}` isn't something a daemon has (`command`, `root`, `instances`, `resources`, `terminationGracePeriodSeconds`)"),
        }
    }
    let command = match top.get("command") {
        Some(Value::Array(parts)) if !parts.is_empty() && parts.len() <= MAX_ARGUMENTS => {
            let parts: Option<Vec<String>> = parts.iter().map(|p| p.as_str().filter(|p| p.len() <= MAX_ARGUMENT && !p.contains('\0')).map(str::to_owned)).collect();
            parts.filter(|p| !p[0].is_empty()).context("`command` is a list of texts: the program, then its arguments")?
        }
        Some(_) => bail!("`command` is a list of texts: the program, then its arguments (`[\"node\", \"worker.js\"]`)"),
        None if top.contains_key("entrypoint") => {
            bail!("images from a Dockerfile (`entrypoint`) aren't built here yet. Say what to run in `command` instead, such as [\"node\", \"worker.js\"]: it runs in the project as its own build left it")
        }
        None => bail!("needs a `command`: the program and its arguments, such as [\"node\", \"worker.js\"]"),
    };
    if top.contains_key("entrypoint") {
        warnings.push(format!("`{KEY}.{name}.entrypoint`: no image is built from it here. `command` runs in the project as its own build left it"));
    }
    let root = match top.get("root") {
        None => String::new(),
        Some(Value::String(root)) => {
            let parts: Vec<&str> = root.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
            if root.starts_with('/') || parts.contains(&"..") || root.contains(['\\', '\0']) {
                bail!("`root` is a folder in the project");
            }
            parts.join("/")
        }
        Some(_) => bail!("`root` is a folder in the project"),
    };
    let instances = match top.get("instances") {
        None => Some(1),
        Some(Value::Number(n)) => n.as_u64(),
        // By Vercel's regions: a server is all of them.
        Some(Value::Object(regions)) => regions.values().map(Value::as_u64).sum(),
        Some(_) => None,
    };
    let instances = instances.and_then(|n| u32::try_from(n).ok()).filter(|n| *n <= MAX_INSTANCES).with_context(|| format!("`instances` is a number up to {MAX_INSTANCES}, or one for each region"))?;
    let memory_mb = match top.get("resources").map(|r| r.pointer("/requests/memory")) {
        None => memory_mb,
        Some(asked) => asked.and_then(megabytes).filter(|mb| (128..=1_048_576).contains(mb)).context("`resources.requests.memory` is a text like \"512Mi\" or \"2Gi\", at least 128Mi")?,
    };
    let grace_s = match top.get("terminationGracePeriodSeconds") {
        None => DEFAULT_GRACE_S,
        Some(s) => s.as_u64().filter(|s| *s <= MAX_GRACE_S).with_context(|| format!("`terminationGracePeriodSeconds` is 0 to {MAX_GRACE_S}"))? as u32,
    };
    Ok(Daemon { name: name.to_owned(), command, root, instances, memory_mb, grace_s })
}

/// `512Mi`, `2Gi`, as Kubernetes writes memory; `512M` and `2G` are taken for the same.
fn megabytes(value: &Value) -> Option<u32> {
    let text = value.as_str()?.trim();
    let digits = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let number: f64 = text[..digits].parse().ok()?;
    let times = match text[digits..].trim_end_matches('i') {
        "M" => 1.0,
        "G" => 1024.0,
        _ => return None,
    };
    let mb = number * times;
    (mb.fract() == 0.0 && mb < f64::from(u32::MAX)).then_some(mb as u32)
}

/// Whether the project has nothing to answer requests with: no preset knows it, and there's no page
/// in it. Its files are its programs' source then, not a site.
pub fn alone(dir: &Path, spec: &Spec) -> bool {
    !spec.daemons.is_empty()
        && spec.backend.is_none()
        && spec.framework.as_ref().is_some_and(|f| f.whole_folder())
        && !dir.join("public").is_dir()
        && !dir.join("index.html").is_file()
}

/// What answers at the address of a project of daemons alone.
pub fn page(project: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><meta name=\"robots\" content=\"noindex\"><title>{project}</title><style>body{{font:16px/1.5 system-ui,sans-serif;margin:15vh 8vw;color-scheme:light dark}}p{{max-width:32em}}</style><h1>{project}</h1><p>This project runs in the background and has no pages.</p></html>\n"
    )
}

/// Whether a project of daemons alone is a Python one, whose requirements are installed as a Python
/// app's are.
pub fn python_alone(dir: &Path, spec: &Spec) -> bool {
    alone(dir, spec) && !dir.join("package.json").is_file() && ["requirements.txt", "pyproject.toml", "uv.lock", "Pipfile"].iter().any(|f| dir.join(f).is_file())
}

/// What the project's daemons get in the package: the project in `dir` as its build left it, under
/// `FOLDER`, its `node_modules` and what it compiled with it, links as links; and the daemons as
/// they run there. A project in a monorepo brings the packages it shares, which `node_modules` links
/// to, so all of the monorepo. A Python app's package has all of its files already.
pub fn files(dir: &Path, spec: &Spec, out: &Path) -> Result<(BTreeMap<String, Entry>, Vec<Daemon>)> {
    let mut entries = BTreeMap::new();
    let mut daemons = spec.daemons.clone();
    for d in &daemons {
        if !d.root.is_empty() && !dir.join(&d.root).is_dir() {
            bail!("`{KEY}.{}.root`: the project has no folder {}", d.name, d.root);
        }
    }
    if daemons.is_empty() || spec.language == Language::Python {
        return Ok((entries, daemons));
    }
    let real = |path: &Path| path.canonicalize().with_context(|| format!("finding {}", path.display()));
    let (dir, out) = (real(dir)?, real(out)?);
    let root = packages_above(&dir);
    let named = |path: &Path| path.to_string_lossy().replace('\\', "/");
    let within = named(dir.strip_prefix(&root).expect("above it"));
    for d in &mut daemons {
        d.root = [within.as_str(), d.root.as_str()].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("/");
    }
    let out = out.strip_prefix(&root).ok().map(named);
    let walked = package::walk(&root, move |rel, name| package::left_out(name) || Some(rel) == out.as_deref() || not_read(rel))?;
    for entry in walked {
        let path = entry.path();
        let Some(rel) = path.strip_prefix(&root).ok().filter(|r| !r.as_os_str().is_empty()) else { continue };
        let name = format!("{FOLDER}/{}", named(rel));
        let kind = entry.file_type().context("a file has a type")?;
        if kind.is_symlink() {
            let target = std::fs::read_link(path)?;
            // One that leads out of the project leads nowhere on the server.
            if target.is_relative() && path.canonicalize().is_ok_and(|to| to.starts_with(&root)) {
                entries.insert(name, Entry { source: Source::Link(named(&target)), modified: None });
            }
        } else if kind.is_file() {
            entries.insert(name, Entry::file(path));
        }
    }
    Ok((entries, daemons))
}

/// Whether a path is one of `NOT_READ`'s: the project's own, in any of a monorepo's, and not a
/// folder of that name in a package it installed.
fn not_read(rel: &str) -> bool {
    NOT_READ.iter().any(|name| {
        let Some(before) = rel.strip_suffix(name).filter(|b| b.is_empty() || b.ends_with('/')) else { return false };
        !before.split('/').any(|part| part == "node_modules")
    })
}

/// The farthest folder above the project in `dir` with the packages it was installed with, in its
/// repository; `dir` itself when it has them alone.
fn packages_above(dir: &Path) -> PathBuf {
    let given = crate::framework::SOURCE_ROOT.try_with(Clone::clone).ok().and_then(|top| top.canonicalize().ok());
    let Some(top) = given.or_else(|| dir.ancestors().find(|a| a.join(".git").exists()).map(Path::to_path_buf)) else { return dir.to_path_buf() };
    dir.ancestors().take_while(|a| a.starts_with(&top)).filter(|a| a.join("node_modules").is_dir()).last().unwrap_or(dir).to_path_buf()
}

/// For the build's log: `worker: node worker.js, 2 at once`.
pub fn describe(d: &Daemon) -> String {
    let more = if d.instances == 1 { String::new() } else { format!(", {} at once", d.instances) };
    let place = if d.root.is_empty() { String::new() } else { format!(" in {}", d.root) };
    format!("{}: {}{place}{more}", d.name, d.command.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Result<Daemon> {
        one("worker", &value, 640, &mut Vec::new())
    }

    #[test]
    fn reads_vercels_keys() {
        let d = parse(json!({"root": "./jobs/", "entrypoint": "Dockerfile", "command": ["node", "worker.js"], "instances": {"iad1": 2, "fra1": 1}, "resources": {"requests": {"memory": "2Gi"}}, "terminationGracePeriodSeconds": 60})).unwrap();
        assert_eq!(d, Daemon { name: "worker".into(), command: vec!["node".into(), "worker.js".into()], root: "jobs".into(), instances: 3, memory_mb: 2048, grace_s: 60 });
        let least = parse(json!({"command": ["./bot"]})).unwrap();
        assert_eq!((least.instances, least.memory_mb, least.grace_s, least.root.as_str()), (1, 640, 30, ""));
        assert_eq!(parse(json!({"command": ["./bot"], "instances": 0})).unwrap().instances, 0);
    }

    #[test]
    fn only_a_server_runs_them() {
        let config = json!({"daemons": {"worker": {"command": ["node", "worker.js"]}}});
        assert!(format!("{:#}", read(Some(&config), 640, false).unwrap_err()).contains("a server of your own"));
        assert_eq!(read(Some(&config), 640, true).unwrap().0.len(), 1);
        assert!(read(Some(&json!({})), 640, false).unwrap().0.is_empty());
    }

    #[test]
    fn says_what_is_wrong() {
        for (value, why) in [
            (json!({"root": "a", "entrypoint": "Dockerfile", "instances": {"iad1": 1}}), "Dockerfile"),
            (json!({}), "needs a `command`"),
            (json!({"command": "node worker.js"}), "list of texts"),
            (json!({"command": []}), "list of texts"),
            (json!({"command": ["node"], "root": "../x"}), "folder in the project"),
            (json!({"command": ["node"], "root": "/x"}), "folder in the project"),
            (json!({"command": ["node"], "instances": 101}), "up to 100"),
            (json!({"command": ["node"], "resources": {"requests": {"memory": "64Mi"}}}), "128Mi"),
            (json!({"command": ["node"], "resources": {}}), "128Mi"),
            (json!({"command": ["node"], "runtime": "x"}), "isn't something"),
        ] {
            let e = parse(value.clone()).unwrap_err().to_string();
            assert!(e.contains(why), "{value}: {e}");
        }
        assert!(one("Bad Name", &json!({"command": ["x"]}), 640, &mut Vec::new()).is_err());
    }

    fn write(root: &Path, files: &[&str]) {
        for rel in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, *rel).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_monorepos_packages_come_with_it() {
        let repo = package::TempDir::new("daemons").unwrap();
        let top = repo.path();
        write(top, &[".git/HEAD", "package.json", ".env", "node_modules/.pnpm/ms@2/node_modules/ms/index.js", "node_modules/.pnpm/ms@2/node_modules/ms/target/a.js", "packages/shared/index.js", "apps/bot/package.json", "apps/bot/src/bot.js", "apps/bot/target/debug", "apps/bot/.next/cache/x", "apps/bot/out/build.json"]);
        std::fs::write(top.join("apps/bot/.vercelignore"), "node_modules\n").unwrap();
        std::fs::create_dir_all(top.join("apps/bot/node_modules")).unwrap();
        std::os::unix::fs::symlink("../../../node_modules/.pnpm/ms@2/node_modules/ms", top.join("apps/bot/node_modules/ms")).unwrap();
        std::os::unix::fs::symlink("../../../packages/shared", top.join("apps/bot/node_modules/shared")).unwrap();
        std::os::unix::fs::symlink("/etc", top.join("apps/bot/etc")).unwrap();
        let mut spec = crate::vercel::parse(r#"{"functions": {"api/main.py": {}}}"#, |_| true).unwrap();
        spec.language = Language::Node;
        spec.daemons = vec![Daemon { root: "src".into(), ..parse(json!({"command": ["node", "bot.js"]})).unwrap() }];
        let dir = top.join("apps/bot");
        let (entries, daemons) = files(&dir, &spec, &dir.join("out")).unwrap();
        assert_eq!(daemons[0].root, "apps/bot/src");
        assert_eq!(
            entries.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "daemons/apps/bot/node_modules/ms",
                "daemons/apps/bot/node_modules/shared",
                "daemons/apps/bot/package.json",
                "daemons/apps/bot/src/bot.js",
                "daemons/node_modules/.pnpm/ms@2/node_modules/ms/index.js",
                "daemons/node_modules/.pnpm/ms@2/node_modules/ms/target/a.js",
                "daemons/package.json",
                "daemons/packages/shared/index.js",
            ]
        );
        assert_eq!(entries["daemons/apps/bot/node_modules/shared"].source, Source::Link("../../../packages/shared".into()));
        spec.daemons[0].root = "nowhere".into();
        assert!(files(&dir, &spec, &dir.join("out")).unwrap_err().to_string().contains("no folder nowhere"));
    }
}
