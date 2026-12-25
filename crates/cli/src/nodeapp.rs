//! A Node backend preset's build (Express, Hono, Fastify, Koa, NestJS, Elysia, H3, or a plain
//! `server.*`), as Vercel's builders do it: the project's dependencies installed with its package
//! manager, its `vercel-build` or `build` script run if it has one, a TypeScript entry compiled,
//! and, for a framework's app, a launcher that serves an app the entry exports rather than
//! listening itself (Vercel takes both; the shim does the serving, shim.mjs).
//!
//! TypeScript is bundled with esbuild (the project's own, else a pinned one through npx), the
//! project's own files into one, its packages left to `node_modules`: CommonJS unless the
//! `package.json` says `"type": "module"`, written beside the entry so `__dirname` is the entry's
//! folder, as it was in the source.
//!
//! The package keeps the npm packages the app runs with (`runtime_packages`), not the whole
//! `node_modules`: what its `dependencies` name and what its code imports, with all they depend
//! on. Build and test tools (TypeScript, a linter, a test runner, an ORM's CLI) stay out, as
//! Vercel's tracing leaves them out and Heroku prunes them: a smaller package is a faster cold
//! start, since Lambda fetches and unpacks all of it before the app starts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::backends::Backend;
use crate::buildlog::{self, BuildLog};
use crate::framework::{self, Install};

/// The esbuild a project without one of its own is compiled with.
pub const ESBUILD: &str = "esbuild@0.28.2";
/// Where the launcher goes in the package's `app/`.
pub const LAUNCHER: &str = ".forkrail/launch.mjs";
/// Lambda's oldest Node, which compiled code must run on.
const TARGET: &str = "node22";

/// What the build made: the entry the runtime starts, relative to `app/`, and the files to add;
/// and the folders of `node_modules` to package (`runtime_packages`), or None for all of it.
#[derive(Debug, Default)]
pub struct Prepared {
    pub entry: String,
    pub files: Vec<(String, PathBuf)>,
    pub packages: Option<BTreeSet<String>>,
}

/// Install, build and compile the backend in `dir`; made files go in `work`.
pub fn build(dir: &Path, backend: &Backend, config: Option<&Value>, work: &Path, install: Install, env: &BTreeMap<String, String>, log: &dyn BuildLog) -> Result<Prepared> {
    let package: Option<Value> = std::fs::read_to_string(dir.join("package.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
    let script = |key: &str| config.and_then(|c| c.get(key)).and_then(Value::as_str).map(str::to_owned);
    if let Some(package) = &package {
        install_packages(dir, config, install, env, log)?;
        let manager = framework::package_manager_name(dir);
        let build = script("buildCommand").or_else(|| {
            let scripts = package.get("scripts")?;
            ["vercel-build", "build"].iter().find(|s| scripts.get(**s).is_some()).map(|s| format!("{manager} run {s}"))
        });
        if let Some(command) = build {
            log.step(buildlog::BUILDING);
            shell(dir, &command, env, log)?;
        }
    }
    let mut prepared = Prepared { entry: backend.entry.clone(), files: Vec::new(), packages: None };
    // NestJS needs its own compiler (decorator metadata, which esbuild doesn't write): its build's
    // output, when it left one.
    if backend.preset.slug == "nestjs" && dir.join("dist/main.js").is_file() {
        log.info("NestJS: running dist/main.js, its build's output");
        prepared.entry = "dist/main.js".to_owned();
    } else if backend.typescript() {
        let module = package.as_ref().and_then(|p| p.get("type")).and_then(Value::as_str) == Some("module") || backend.entry.ends_with(".mts");
        let (stem, ext) = backend.entry.rsplit_once('.').expect("a TypeScript entry has an extension");
        let out_rel = format!("{stem}.forkrail.{}", if module { "mjs" } else { "cjs" });
        let _ = ext;
        let out = work.join(&out_rel);
        std::fs::create_dir_all(out.parent().expect("has a folder"))?;
        compile(dir, &backend.entry, &out, module, env, log)?;
        if backend.preset.slug == "nestjs" {
            log.info("warning: NestJS compiled with esbuild has no decorator metadata, so constructor injection may fail; give the project a `build` script (`nest build`) that writes dist/main.js");
        }
        prepared.files.push((out_rel.clone(), out));
        prepared.entry = out_rel;
    }
    let entry = prepared.files.iter().find(|(rel, _)| *rel == prepared.entry).map_or_else(|| dir.join(&prepared.entry), |(_, abs)| abs.clone());
    prepared.packages = runtime_packages(dir, package.as_ref(), &entry, work, env, log);
    // A framework's app may be exported rather than listening: the launcher serves it.
    if backend.preset.slug != "node" {
        prepared.files.push(launcher(work, &prepared.entry)?);
        prepared.entry = LAUNCHER.to_owned();
    }
    Ok(prepared)
}

/// The folders of `node_modules` the app runs with (as `nodefns::package_dirs` gives them): the
/// packages its `package.json` depends on (`dependencies`, `optionalDependencies`, and
/// `peerDependencies` not marked optional), the packages `entry` and the files it reaches import
/// (esbuild's metafile, so one only in `devDependencies` but imported comes too), and what they
/// all depend on. None, to package all of `node_modules`, when that can't be told: no
/// `package.json` or `node_modules`, links in `node_modules` (a workspace's packages, pnpm's
/// store), or an entry esbuild can't read.
pub fn runtime_packages(dir: &Path, package: Option<&Value>, entry: &Path, work: &Path, env: &BTreeMap<String, String>, log: &dyn BuildLog) -> Option<BTreeSet<String>> {
    let package = package?;
    let modules = dir.join("node_modules");
    let top = installed(&modules).ok()?;
    if top.is_empty() {
        return None;
    }
    if top.iter().any(|(_, link)| *link) {
        log.info("node_modules has links (a workspace's packages, or pnpm's): packaging all of it");
        return None;
    }
    let mut names: BTreeSet<String> = BTreeSet::new();
    for key in ["dependencies", "optionalDependencies", "peerDependencies"] {
        for name in package.get(key).and_then(Value::as_object).into_iter().flat_map(|d| d.keys()) {
            let optional = key == "peerDependencies" && package.pointer(&format!("/peerDependenciesMeta/{}/optional", name.replace('~', "~0").replace('/', "~1"))).and_then(Value::as_bool) == Some(true);
            if !optional {
                names.insert(name.clone());
            }
        }
    }
    let meta = work.join("app-meta.json");
    let mut command = esbuild(dir);
    command
        .arg(entry)
        .args(["--bundle", "--platform=node", "--packages=external", "--log-level=error", "--format=esm"])
        .arg(format!("--target={TARGET}"))
        .arg(format!("--outfile={}", work.join("app-trace/out.mjs").display()))
        .arg(format!("--metafile={}", meta.display()))
        .current_dir(dir);
    let imported = buildlog::run(&mut command, "esbuild", env, log).and_then(|()| crate::nodefns::external_packages(&meta));
    match imported {
        Ok(imported) => names.extend(imported),
        Err(e) => {
            log.info(&format!("couldn't read what the app imports ({e:#}): packaging all of node_modules"));
            return None;
        }
    }
    let dirs = crate::nodefns::package_dirs(dir, &names);
    // What stays out, biggest first, for the log.
    let mut left: Vec<(u64, &String)> = top.iter().map(|(name, _)| name).filter(|name| !dirs.contains(&format!("node_modules/{name}"))).map(|name| (folder_size(&modules.join(name)), name)).collect();
    if !left.is_empty() {
        left.sort_by(|a, b| b.cmp(a));
        let total: u64 = left.iter().map(|(size, _)| size).sum();
        let shown: Vec<String> = left.iter().take(8).map(|(size, name)| format!("{name} {:.1} MB", *size as f64 / 1e6)).collect();
        let more = if left.len() > shown.len() { format!(", {} more", left.len() - shown.len()) } else { String::new() };
        log.info(&format!(
            "node_modules: {} packages the app runs with; {} more ({:.0} MB) only its build and tools use, left out: {}{more}. A package the app loads by a name it makes at run time must be in `dependencies`",
            top.len() - left.len(),
            left.len(),
            total as f64 / 1e6,
            shown.join(", ")
        ));
    }
    Some(dirs)
}

/// `1` in the project's env vars keeps every file of the npm packages in the package (`Unread`).
pub const WHOLE_PACKAGES: &str = "FORKRAIL_WHOLE_PACKAGES";

/// The files of npm packages that are there for editors and people, which a running app doesn't
/// read: TypeScript's declarations, source maps and readmes. A third of a NestJS API's package,
/// which Lambda fetches before the app can start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unread {
    /// Whether the declarations are among them: not when the app names TypeScript in its
    /// `dependencies`, since it may compile or check code as it runs, which reads them.
    types: bool,
}

impl Unread {
    /// For the app whose `package.json` this is; None when its variables ask for whole packages.
    pub fn of(package: Option<&Value>, env: &BTreeMap<String, String>) -> Option<Self> {
        if env.get(WHOLE_PACKAGES).is_some_and(|v| v.trim() == "1") {
            return None;
        }
        let dependencies = package.and_then(|p| p.get("dependencies")).and_then(Value::as_object);
        let compiles = dependencies.is_some_and(|d| d.keys().any(|name| name == "typescript" || name.starts_with("ts-") || name.starts_with("@typescript/")));
        Some(Unread { types: !compiles })
    }

    /// Whether `rel`, a file of the project, is one of them. Never one outside `node_modules`, nor
    /// TypeScript's own declarations (`lib.d.ts`), which are its data.
    pub fn has(&self, rel: &str) -> bool {
        let Some(at) = rel.rfind("node_modules/").filter(|at| *at == 0 || rel.as_bytes()[at - 1] == b'/') else { return false };
        let inside = &rel[at + "node_modules/".len()..];
        let name = inside.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
        if [".d.ts", ".d.mts", ".d.cts"].iter().any(|ext| name.ends_with(ext)) {
            return self.types && !inside.starts_with("typescript/");
        }
        if [".js.map", ".mjs.map", ".cjs.map", ".ts.map", ".mts.map", ".cts.map", ".css.map"].iter().any(|ext| name.ends_with(ext)) {
            return true;
        }
        ["readme", "changelog", "history"].iter().any(|doc| name.strip_prefix(doc).is_some_and(|rest| rest.is_empty() || (rest.starts_with(['.', '-', '_']) && (rest.ends_with(".md") || rest.ends_with(".markdown")))))
    }

    /// `files` without them, saying in the log what went.
    pub fn leave_out(&self, files: &mut Vec<crate::package::SourceFile>, kept: impl Fn(&str) -> bool, log: &dyn BuildLog) {
        let (before, mut bytes) = (files.len(), 0u64);
        files.retain(|f| {
            if !self.has(&f.rel) || kept(&f.rel) {
                return true;
            }
            bytes += std::fs::metadata(&f.abs).map_or(0, |m| m.len());
            false
        });
        if files.len() < before {
            log.info(&format!(
                "node_modules: {} files the app doesn't read as it runs ({}source maps and readmes, {:.0} MB) are left out, for a faster start",
                before - files.len(),
                if self.types { "type declarations, " } else { "" },
                bytes as f64 / 1e6
            ));
        }
    }
}

/// The size of the files in `dir` and below, not following links.
fn folder_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => folder_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// The packages at the top of `node_modules` (`name`, `@scope/name`), and whether each is a link.
fn installed(modules: &Path) -> std::io::Result<Vec<(String, bool)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(modules)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let link = entry.file_type()?.is_symlink();
        if name.starts_with('.') {
            continue;
        }
        if name.starts_with('@') && !link {
            for inner in std::fs::read_dir(entry.path())? {
                let inner = inner?;
                out.push((format!("{name}/{}", inner.file_name().to_string_lossy()), inner.file_type()?.is_symlink()));
            }
        } else {
            out.push((name, link));
        }
    }
    out.sort();
    Ok(out)
}

/// Write the launcher for `entry` into `work`: the file to add to the package's `app/`, by its
/// name there (`LAUNCHER`, which becomes the entry the runtime starts) and where it was written.
pub fn launcher(work: &Path, entry: &str) -> Result<(String, PathBuf)> {
    let path = work.join(LAUNCHER);
    std::fs::create_dir_all(path.parent().expect("has a folder"))?;
    std::fs::write(&path, launcher_source(entry))?;
    Ok((LAUNCHER.to_owned(), path))
}

/// Install the project's packages with its package manager (flat: `node_modules` as npm lays it
/// out, which the package is made from), as Vercel's Node builders do: always in the builder, only
/// without a `node_modules` in a developer's folder (`Install`). vercel.json's `installCommand`
/// (or the project's install setting) is the command when it has one. Nothing without a
/// `package.json`. True if it installed.
pub fn install_packages(dir: &Path, config: Option<&Value>, install: Install, env: &BTreeMap<String, String>, log: &dyn BuildLog) -> Result<bool> {
    if !dir.join("package.json").is_file() || (install != Install::Always && dir.join("node_modules").is_dir()) {
        return Ok(false);
    }
    log.step(buildlog::INSTALLING);
    let command = config.and_then(|c| c.get("installCommand")).and_then(Value::as_str).map_or_else(|| framework::flat_install_command(dir), str::to_owned);
    framework::run_install(dir, &command, env, log)?;
    Ok(true)
}

/// The launcher: imports the entry, then has the shim serve what it exports if nothing listened.
fn launcher_source(entry: &str) -> String {
    let target = serde_json::to_string(&format!("../{entry}")).expect("a string");
    format!(
        "// Written by forkrail: runs the app's entry, then serves the app it exports if it didn't listen.\n\
         const module = await import(new URL({target}, import.meta.url).href);\n\
         const serve = globalThis[Symbol.for('forkrail.serve')];\n\
         if (typeof serve === 'function') serve(module, {target});\n"
    )
}

/// The oldest esbuild of a project's own that's used: it has `--packages=external` (0.17).
const OWN_ESBUILD_SINCE: (u64, u64) = (0, 17);

/// esbuild: the project's own when it's new enough (`OWN_ESBUILD_SINCE`; an old one comes with
/// old tools such as `@vercel/node` 2), else the pinned one through npx.
pub fn esbuild(dir: &Path) -> Command {
    let own = dir.join("node_modules/.bin/esbuild");
    let version = std::fs::read_to_string(dir.join("node_modules/esbuild/package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|p| p.get("version").and_then(Value::as_str).map(str::to_owned))
        .and_then(|v| {
            let mut parts = v.split('.').map(|p| p.parse::<u64>().ok());
            Some((parts.next()??, parts.next()??))
        });
    if own.is_file() && version.is_some_and(|v| v >= OWN_ESBUILD_SINCE) {
        Command::new(own)
    } else {
        let mut c = Command::new("npx");
        c.args(["--yes", ESBUILD]);
        c
    }
}

/// Bundle a TypeScript entry with esbuild.
fn compile(dir: &Path, entry: &str, out: &Path, module: bool, env: &BTreeMap<String, String>, log: &dyn BuildLog) -> Result<()> {
    let mut command = esbuild(dir);
    command
        .arg(entry)
        .args(["--bundle", "--platform=node", "--packages=external", "--log-level=warning", "--sourcemap=inline"])
        .arg(format!("--target={TARGET}"))
        .arg(format!("--format={}", if module { "esm" } else { "cjs" }))
        .arg(format!("--outfile={}", out.display()))
        .current_dir(dir);
    log.info(&format!("compiling {entry} with esbuild ({})", if module { "ES module" } else { "CommonJS" }));
    buildlog::run(&mut command, "esbuild", env, log).context("compiling TypeScript")
}

fn shell(dir: &Path, command: &str, env: &BTreeMap<String, String>, log: &dyn BuildLog) -> Result<()> {
    log.info(command);
    buildlog::run(Command::new("sh").arg("-c").arg(command).current_dir(dir), &format!("`{command}`"), env, log)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_running_app_does_not_read_of_its_packages() {
        let env = |vars: &[(&str, &str)]| -> BTreeMap<String, String> { vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect() };
        let package = |dependencies: Value| serde_json::json!({ "dependencies": dependencies });
        let unread = Unread::of(Some(&package(serde_json::json!({"express": "4"}))), &env(&[])).unwrap();
        for rel in [
            "node_modules/rxjs/dist/types/index.d.ts",
            "node_modules/rxjs/dist/cjs/index.js.map",
            "node_modules/@nestjs/common/index.d.ts",
            "node_modules/a/node_modules/b/index.d.cts",
            "apps/api/node_modules/a/index.d.mts.map",
            "node_modules/swagger-ui-dist/swagger-ui.css.map",
            "node_modules/a/README.md",
            "node_modules/a/readme",
            "node_modules/a/lib/Readme.markdown",
            "node_modules/a/README-zh_CN.md",
            "node_modules/a/CHANGELOG.md",
        ] {
            assert!(unread.has(rel), "{rel}");
        }
        for rel in [
            "src/types.d.ts",
            "dist/main.js.map",
            "README.md",
            "my_node_modules/a/README.md",
            "node_modules/typescript/lib/lib.es5.d.ts",
            "node_modules/a/index.js",
            "node_modules/a/index.ts",
            "node_modules/a/d.ts",
            "node_modules/a/LICENSE.md",
            "node_modules/a/NOTICE",
            "node_modules/a/content/guide.md",
            "node_modules/a/world.map",
            "node_modules/a/readme.js",
            "node_modules/readme/index.js",
            "node_modules/a/history/index.js",
            "node_modules/a/history.json",
        ] {
            assert!(!unread.has(rel), "{rel}");
        }
        // An app that may compile TypeScript as it runs keeps the declarations.
        for name in ["typescript", "ts-node", "ts-morph", "@typescript/vfs"] {
            let compiles = Unread::of(Some(&package(serde_json::json!({ name: "1" }))), &env(&[])).unwrap();
            assert!(!compiles.has("node_modules/a/index.d.ts") && compiles.has("node_modules/a/index.js.map"), "{name}");
        }
        assert!(Unread::of(None, &env(&[])).unwrap().has("node_modules/a/index.d.ts"));
        assert_eq!(Unread::of(None, &env(&[(WHOLE_PACKAGES, "1")])), None);
        // What `includeFiles` names stays.
        let mut files: Vec<crate::package::SourceFile> = ["node_modules/a/README.md", "node_modules/b/README.md", "server.js"].iter().map(|rel| crate::package::SourceFile { rel: (*rel).to_owned(), abs: PathBuf::from(rel) }).collect();
        unread.leave_out(&mut files, |rel| rel.starts_with("node_modules/b/"), &crate::buildlog::Terminal);
        assert_eq!(files.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(), ["node_modules/b/README.md", "server.js"]);
    }

    #[test]
    fn top_level_packages_and_links() {
        let dir = crate::package::TempDir::new("nodeapp-test").unwrap();
        let modules = dir.path().join("node_modules");
        for folder in ["express", "@prisma/client", "@types/node", ".bin", ".prisma/client"] {
            std::fs::create_dir_all(modules.join(folder)).unwrap();
        }
        std::fs::write(modules.join("express/index.js"), "x".repeat(1000)).unwrap();
        std::fs::write(modules.join(".package-lock.json"), "{}").unwrap();
        let names: Vec<(String, bool)> = installed(&modules).unwrap();
        assert_eq!(names, [("@prisma/client".to_owned(), false), ("@types/node".to_owned(), false), ("express".to_owned(), false)]);
        assert_eq!(folder_size(&modules.join("express")), 1000);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("packages/ui"), modules.join("ui")).unwrap();
            assert!(installed(&modules).unwrap().contains(&("ui".to_owned(), true)));
            // A workspace's links: all of node_modules goes, as before.
            let package = serde_json::json!({"dependencies": {"express": "5"}});
            assert_eq!(runtime_packages(dir.path(), Some(&package), &dir.path().join("index.js"), dir.path(), &BTreeMap::new(), &buildlog::Terminal), None);
        }
    }

    #[test]
    fn packages_are_installed_in_the_builder_always_and_in_a_folder_only_without_them() {
        let dir = crate::package::TempDir::new("nodeapp-install").unwrap();
        let root = dir.path();
        let env = BTreeMap::new();
        let log = crate::buildlog::Terminal;
        let config = serde_json::json!({ "installCommand": "mkdir -p node_modules/dep && echo installed >> marks" });
        // Nothing to install without a package.json.
        assert!(!install_packages(root, Some(&config), Install::Always, &env, &log).unwrap());
        std::fs::write(root.join("package.json"), r#"{"dependencies": {"dep": "1"}}"#).unwrap();
        // A push brings no node_modules: installed, with vercel.json's installCommand.
        assert!(install_packages(root, Some(&config), Install::IfMissing, &env, &log).unwrap());
        assert!(root.join("node_modules/dep").is_dir());
        // A developer's folder that has them keeps them as they are; the builder installs again.
        assert!(!install_packages(root, Some(&config), Install::IfMissing, &env, &log).unwrap());
        assert!(install_packages(root, Some(&config), Install::Always, &env, &log).unwrap());
        assert_eq!(std::fs::read_to_string(root.join("marks")).unwrap(), "installed\ninstalled\n");
        // A failing install fails the build, as on Vercel.
        let failing = serde_json::json!({ "installCommand": "exit 3" });
        assert!(install_packages(root, Some(&failing), Install::Always, &env, &log).is_err());
    }

    #[test]
    fn the_launcher_imports_the_entry_beside_it() {
        let source = launcher_source("src/index.forkrail.cjs");
        assert!(source.contains("import(new URL(\"../src/index.forkrail.cjs\", import.meta.url).href)"), "{source}");
        assert!(source.contains("Symbol.for('forkrail.serve')"));
    }
}
