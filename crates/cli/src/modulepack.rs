//! A Node app's module pack: its CommonJS and JSON files, and which file each `require` of theirs
//! leads to, in one compressed file of the package (`FILE`, beside `app/`).
//!
//! To start, a Node app looks for and opens every module it loads: thousands in a NestJS API,
//! hundreds in most others. On Lambda each look and each open is slow in a new environment, as the
//! package's files come from storage when they're first touched, so apps of many files spent up to
//! half their start on it. The runtime's shim answers `require` from the pack instead
//! (crates/runtime/src/shim.mjs, `readModulePack`): the same path and the same text, from one file
//! read a few times.
//!
//! The files are in the package as before, and the pack is only ever a copy: what it hasn't, or an
//! environment where it can't be read, is Node's own way of loading, and an app that doesn't start
//! with it is started without (crates/runtime/src/codecache.rs).
//!
//! It's made with every build, previews too, from the app's folder as it's packaged and without
//! running the app (modulepack.mjs, on the Node the app runs on), while the package is being
//! zipped: the two take about as long, so a build takes no longer. `FORKRAIL_MODULE_PACK=0` in a
//! project's env vars leaves it out.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::buildlog::BuildLog;
use crate::package::{Entry, Source, TempDir};

/// Its name in the package.
pub const FILE: &str = forkrail_common::MODULE_PACK_FILE;
const SCRIPT: &str = include_str!("modulepack.mjs");
/// Turns it off, in a project's env vars.
pub const SETTING: &str = "FORKRAIL_MODULE_PACK";
/// An app that loads fewer files than this has little to gain.
const FEWEST_FILES: usize = 100;
/// The longest it may take, whatever the zip does.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a finished zip waits for it.
const WAIT: Duration = Duration::from_secs(3);

/// The app a pack is made for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// Its entry, relative to `app/`.
    pub entry: String,
    /// The Node major it runs on (`24`).
    pub node: String,
    /// Folders whose scripts it loads by path, which no `require` names: Next.js's compiled pages.
    pub roots: Vec<String>,
    /// The build's `PATH`, whose `node` is the one the app is built with.
    pub path: Option<String>,
}

impl Wanted {
    /// None when the app isn't a Node one, or its project turned packs off in `env`.
    pub fn new(runtime: &str, entry: &str, roots: Vec<String>, env: &BTreeMap<String, String>) -> Option<Self> {
        if !crate::codecache::node_app(runtime, entry) || env.get(SETTING).is_some_and(|v| v.trim() == "0") {
            return None;
        }
        let node = runtime.strip_prefix("nodejs")?.split('.').next()?.to_owned();
        Some(Wanted { entry: entry.to_owned(), node, roots, path: env.get("PATH").cloned() })
    }
}

/// What modulepack.mjs answers.
#[derive(Debug, Default, Deserialize)]
struct Answer {
    #[serde(default)]
    files: usize,
    #[serde(default)]
    packed: u64,
    none: Option<String>,
}

/// A pack that was made, for as long as it's kept.
pub struct Made {
    dir: TempDir,
    files: usize,
    pub bytes: u64,
    took: Duration,
}

impl Made {
    pub fn path(&self) -> PathBuf {
        self.dir.path().join(FILE)
    }

    pub fn describe(&self) -> String {
        format!("module pack: {} files in one ({:.1} MB), made in {:.1} s", self.files, self.bytes as f64 / 1e6, self.took.as_secs_f64())
    }
}

/// Where the app's files are, as they're packaged.
pub enum App<'a> {
    /// A folder that holds them.
    Folder(&'a Path),
    /// Entries still apart, by their path in `app/`.
    Entries(&'a BTreeMap<String, Entry>),
}

/// Make the pack of `app`. None when there's nothing to gain; `zipped` says when the package waits
/// for it alone.
pub fn make(app: &App, wanted: &Wanted, zipped: &dyn Fn() -> Option<Instant>) -> Result<Option<Made>> {
    let started = Instant::now();
    let dir = TempDir::new("module-pack")?;
    let staged;
    let folder = match app {
        App::Folder(folder) => *folder,
        App::Entries(entries) => {
            staged = dir.path().join("app");
            stage(entries, &staged)?;
            &staged
        }
    };
    let script = dir.path().join("modulepack.mjs");
    std::fs::write(&script, SCRIPT)?;
    let settings = serde_json::json!({ "entry": wanted.entry, "node": wanted.node, "roots": wanted.roots, "fewest": FEWEST_FILES });
    let mut child = Command::new(crate::next::find_node(wanted.path.as_deref()))
        .args(["--no-warnings", "--experimental-import-meta-resolve"])
        .arg(&script)
        .arg(folder)
        .arg(dir.path().join(FILE))
        .arg(settings.to_string())
        .current_dir(dir.path())
        // Nothing of the project's runs in it.
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running node")?;
    // Its answer is one short line, so the pipe never fills.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > TIMEOUT || zipped().is_some_and(|since| since.elapsed() > WAIT) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("it took over {:.0} s", started.elapsed().as_secs_f64());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut answer = String::new();
    child.stdout.take().expect("piped").read_to_string(&mut answer)?;
    if !status.success() {
        bail!("its script ended with {status}");
    }
    let answer: Answer = serde_json::from_str(&answer).context("its script's answer isn't JSON")?;
    if answer.none.is_some() {
        return Ok(None);
    }
    Ok(Some(Made { dir, files: answer.files, bytes: answer.packed, took: started.elapsed() }))
}

/// `make`, for a build: what goes wrong is said in its log and leaves the package without a pack.
pub fn make_for(app: &App, wanted: &Wanted, zipped: &dyn Fn() -> Option<Instant>, log: &dyn BuildLog) -> Option<Made> {
    make(app, wanted, zipped).unwrap_or_else(|e| {
        log.info(&format!("no module pack, so the app loads its files one by one: {e:#}"));
        None
    })
}

/// Lay `entries` out in `to` as Lambda unpacks them: links as links, and each file as a second name
/// of the one on disk, or a copy where the disk is another.
fn stage(entries: &BTreeMap<String, Entry>, to: &Path) -> Result<()> {
    let mut made = std::collections::HashSet::new();
    for (name, entry) in entries {
        let path = to.join(name);
        let parent = path.parent().expect("entries have a parent");
        if made.insert(parent.to_path_buf()) {
            std::fs::create_dir_all(parent)?;
        }
        match &entry.source {
            Source::Link(target) => link(target, &path)?,
            Source::File(file) => {
                let file = if file.is_symlink() { file.canonicalize()? } else { file.clone() };
                if std::fs::hard_link(&file, &path).is_err() {
                    std::fs::copy(&file, &path).with_context(|| format!("copying {name}"))?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link(target: &str, path: &Path) -> Result<()> {
    Ok(std::os::unix::fs::symlink(target, path)?)
}

#[cfg(not(unix))]
fn link(_: &str, _: &Path) -> Result<()> {
    bail!("links aren't laid out on this system")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildlog::Terminal;

    /// The Node here, as the version an app would run on.
    fn node() -> String {
        let out = Command::new("node").args(["-p", "process.versions.node.split('.')[0]"]).output().expect("these tests need Node");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn wanted(entry: &str) -> Wanted {
        Wanted { entry: entry.into(), node: node(), roots: Vec::new(), path: None }
    }

    /// An app of `modules` CommonJS files.
    fn app(dir: &Path, modules: usize) {
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        let requires: String = (0..modules).map(|i| format!("require('./lib/m{i}');\n")).collect();
        std::fs::write(dir.join("server.js"), requires).unwrap();
        for i in 0..modules {
            std::fs::write(dir.join(format!("lib/m{i}.js")), format!("exports.n = {i};")).unwrap();
        }
    }

    #[test]
    fn made_for_node_apps_unless_the_project_says_no() {
        let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<BTreeMap<_, _>>();
        let made = Wanted::new("nodejs24.x", ".forkrail/launch.mjs", vec![".next/server".into()], &env(&[("PATH", "/opt/node24:/bin")])).unwrap();
        assert_eq!((made.node.as_str(), made.path.as_deref()), ("24", Some("/opt/node24:/bin")));
        assert!(Wanted::new("nodejs22.x", "server.js", Vec::new(), &env(&[(SETTING, "1")])).is_some());
        assert_eq!(Wanted::new("nodejs24.x", "server.js", Vec::new(), &env(&[(SETTING, " 0 ")])), None);
        assert_eq!(Wanted::new("python3.13", "app.py", Vec::new(), &env(&[])), None);
        assert_eq!(Wanted::new("provided.al2023", "server", Vec::new(), &env(&[])), None);
    }

    #[test]
    fn a_folder_and_entries_give_the_same_pack() {
        let dir = TempDir::new("pack-test").unwrap();
        let root = dir.path().join("app");
        app(&root, FEWEST_FILES);
        let never = || None;
        let one = make(&App::Folder(&root), &wanted("server.js"), &never).unwrap().expect("enough files");
        assert_eq!(one.files, FEWEST_FILES + 1);
        assert_eq!(one.bytes, std::fs::metadata(one.path()).unwrap().len());
        let mut entries: BTreeMap<String, Entry> = (0..FEWEST_FILES).map(|i| (format!("lib/m{i}.js"), Entry::file(root.join(format!("lib/m{i}.js"))))).collect();
        entries.insert("server.js".into(), Entry::file(root.join("server.js")));
        let other = make(&App::Entries(&entries), &wanted("server.js"), &never).unwrap().unwrap();
        assert_eq!(std::fs::read(one.path()).unwrap(), std::fs::read(other.path()).unwrap());
        // Its files are the project's own, still there.
        assert!(root.join("lib/m0.js").is_file());
        // Too few files, and an entry that isn't there.
        app(&root, 5);
        assert!(make(&App::Folder(&root), &wanted("server.js"), &never).unwrap().is_none());
        assert!(make(&App::Folder(&root), &wanted("gone.js"), &never).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_zip_waits_only_so_long_and_a_failure_is_only_said() {
        let dir = TempDir::new("pack-slow").unwrap();
        let root = dir.path().join("app");
        app(&root, 3);
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = |text: &str| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(bin.join("node"), text).unwrap();
            std::fs::set_permissions(bin.join("node"), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let wanted = Wanted { path: Some(bin.display().to_string()), ..wanted("server.js") };
        script("#!/bin/sh\nexec sleep 60\n");
        let started = Instant::now();
        let zipped = started.checked_sub(WAIT).unwrap();
        assert!(make(&App::Folder(&root), &wanted, &|| Some(zipped)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        script("#!/bin/sh\nexit 3\n");
        assert!(make_for(&App::Folder(&root), &wanted, &|| None, &Terminal).is_none());
    }
}
