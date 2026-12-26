//! A repository's folders, and the app in them: what the dashboard's import form fills in as the
//! root directory before anything is built, and what its folder picker lists.
//!
//! Vercel's import does the same: it looks for a framework in the top folder and the folders below
//! it (`@vercel/fs-detectors` `getProjectPaths`), fills in the one it finds, and marks each folder
//! of its picker with its framework. The folders come from one listing of the commit's tree, and
//! only the few files detection reads are fetched, not the repository.
//!
//! Which app to fill in, when the top folder isn't one (`suggest`): by the names people give the
//! folder of a site (`apps/web`, `web`, `frontend`), then any other site, then an API.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use hyper::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Api, check_branch, encode_rev, refused};
use crate::package::TempDir;
use crate::state::now_ms;
use crate::vercel::Language;
use crate::{backends, framework};

/// How far below the top an app is looked for: `packages/sites/web`, as a build that finds none at
/// the top does (framework.rs `apps_below`).
const DEPTH: usize = 3;
/// Folders whose files are read at most, the shallowest first.
const MAX_LOOKED_AT: usize = 80;
/// Files read at once.
const READS_AT_ONCE: usize = 16;
/// The largest file read: a manifest or an app's entry is far smaller.
const MAX_READ: u64 = 512 << 10;
/// Files read in one go at most, and their size together: far more than a real repository's, and
/// no more of a made-up one's.
const MAX_FILES: usize = 300;
const MAX_TOGETHER: u64 = 16 << 20;
/// Folders listed at most, the shallowest first.
const MAX_FOLDERS: usize = 5_000;
/// The whole look, which someone is waiting for.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long a commit's folders are kept for the next to ask (a commit never changes).
const KEPT_FOR_MS: u64 = 10 * 60_000;

/// A repository's folders at a branch's newest commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Folders {
    pub branch: String,
    /// The folder with the app to deploy; empty for the repository's top.
    pub root: String,
    /// The folders with an app in them, by their path.
    pub apps: Vec<App>,
    /// Every folder, by its path, but hidden ones and installed dependencies.
    pub folders: Vec<String>,
    /// Whether `folders` is all of them: a huge repository's are cut.
    pub complete: bool,
}

/// A folder made with a framework forkrail knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct App {
    /// Empty for the repository's top.
    pub folder: String,
    /// Vercel's slug for the framework (`vite`), and its name (`Vite`).
    pub framework: &'static str,
    pub name: &'static str,
}

/// GitHub's listing of a commit's files.
#[derive(Deserialize)]
struct Tree {
    #[serde(default)]
    tree: Vec<Entry>,
    /// There were more than GitHub lists at once (100,000 files).
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    /// `blob`, `tree`, or `commit` for a submodule.
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    mode: String,
    sha: String,
    #[serde(default)]
    size: u64,
}

type Kept = HashMap<(u64, String), (u64, Arc<Folders>)>;

fn kept() -> &'static Mutex<Kept> {
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    KEPT.get_or_init(Mutex::default)
}

impl Api {
    /// The folders of the repository `full_name` (`owner/name`) on `branch` (its default if not
    /// given), and the app in them. Whoever asks must have been checked to reach the repository.
    pub async fn folders(&self, full_name: &str, branch: Option<&str>) -> Result<Folders> {
        tokio::time::timeout(PATIENCE, self.look(full_name, branch)).await.map_err(|_| anyhow::anyhow!("GitHub took too long to list {full_name}'s folders"))?
    }

    async fn look(&self, full_name: &str, branch: Option<&str>) -> Result<Folders> {
        let repo = self.find(full_name).await?;
        let branch = branch.map(str::trim).filter(|b| !b.is_empty()).unwrap_or(&repo.default_branch).to_owned();
        check_branch(&branch)?;
        let token = self.token(repo.installation_id).await?;
        let Some(sha) = self.head(&token, repo.id, &branch).await? else { bail!("{full_name} has no branch {branch}") };
        let key = (repo.id, sha.clone());
        let known = kept().lock().expect("folders").get(&key).filter(|(until, _)| *until > now_ms()).map(|(_, f)| f.clone());
        if let Some(found) = known {
            return Ok(Folders { branch, ..(*found).clone() });
        }
        let path = format!("/repositories/{}/git/trees/{sha}?recursive=1", repo.id);
        let tree: Tree = self.call(Method::GET, &path, &token, None).await.with_context(|| format!("listing {full_name}'s files"))?;
        let index = Index::of(&tree.tree);
        let files = TempDir::new("folders")?;
        // The manifests first: they say which folders' own code is worth reading.
        self.read(&token, repo.id, index.manifests(), files.path()).await?;
        self.read(&token, repo.id, index.entries(files.path()), files.path()).await?;
        let apps = index.apps(files.path());
        let (folders, all) = index.folders();
        let found = Folders { branch, root: suggest(&apps, &index, files.path()), apps, folders, complete: all && !tree.truncated };
        let mut kept = kept().lock().expect("folders");
        kept.retain(|_, (until, _)| *until > now_ms());
        kept.insert(key, (now_ms() + KEPT_FOR_MS, Arc::new(found.clone())));
        Ok(found)
    }

    /// The newest commit of `branch`; `None` if there's no such branch, or nothing in the repository yet.
    async fn head(&self, token: &str, repo_id: u64, branch: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Ref {
            object: Object,
        }
        #[derive(Deserialize)]
        struct Object {
            sha: String,
        }
        match self.call::<Ref>(Method::GET, &format!("/repositories/{repo_id}/git/ref/heads/{}", encode_rev(branch)), token, None).await {
            Ok(r) => Ok(Some(r.object.sha)),
            // 409 for a repository with no commits.
            Err(e) if refused(&e, 404) || refused(&e, 409) => Ok(None),
            Err(e) => Err(e.context("asking GitHub for the branch")),
        }
    }

    /// Fetch `files` into `out`, each at its path there, the first of them if they're too many. One
    /// that isn't fetched is left as the empty file its folder is known to have.
    async fn read(&self, token: &str, repo_id: u64, files: Vec<&Entry>, out: &Path) -> Result<()> {
        #[derive(Deserialize)]
        struct Blob {
            #[serde(default)]
            content: String,
        }
        let (mut count, mut together) = (0, 0);
        let read = |file: &Entry| {
            let (path, to) = (format!("/repositories/{repo_id}/git/blobs/{}", file.sha), out.join(&file.path));
            let mut wanted = file.size <= MAX_READ;
            if wanted {
                (count, together) = (count + 1, together + file.size);
                wanted = count <= MAX_FILES && together <= MAX_TOGETHER;
            }
            async move {
                let blob = if wanted { self.call::<Blob>(Method::GET, &path, token, None).await.ok() } else { None };
                // GitHub wraps its base64 in lines.
                let bytes = blob.and_then(|b| STANDARD.decode(b.content.split_ascii_whitespace().collect::<String>()).ok()).unwrap_or_default();
                if let Some(folder) = to.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                std::fs::write(&to, bytes)
            }
        };
        let mut reads = futures_util::stream::iter(files.into_iter().map(read)).buffer_unordered(READS_AT_ONCE);
        while let Some(done) = reads.next().await {
            done.context("keeping the repository's files")?;
        }
        Ok(())
    }
}

/// Files detection reads, or only looks for (framework.rs, react_router.rs, backends.rs,
/// native.rs), relative to an app's folder. A folder with none of these holds no app.
const MANIFESTS: [&str; 32] = [
    "package.json", "vercel.json", "requirements.txt", "pyproject.toml", "Pipfile", "manage.py", "go.mod", "Cargo.toml",
    "vite.config.js", "vite.config.ts", "react-router.config.js", "react-router.config.ts", "remix.config.js", "remix.config.mjs",
    "config.yaml", "config.toml", "config.json", "_config.yml", "config.rb", ".dojorc", "brunch-config.js",
    "sanity.config.js", "sanity.config.jsx", "sanity.config.ts", "sanity.config.tsx", "sanity.json",
    "server.js", "server.mjs", "server.cjs", "server.ts", "server.mts", "server.cts",
];

/// The repository's files by path, and its folders.
struct Index<'a> {
    files: HashMap<&'a str, &'a Entry>,
    folders: Vec<&'a str>,
}

/// Whether a folder of this path is never an app's, nor worth showing: hidden (`.github`), or
/// dependencies someone committed.
fn passed_over(path: &str) -> bool {
    path.split('/').any(|name| name.starts_with('.') || matches!(name, "node_modules" | "__pycache__" | "venv" | "bower_components"))
}

fn depth(folder: &str) -> usize {
    if folder.is_empty() { 0 } else { folder.split('/').count() }
}

fn join(folder: &str, rel: &str) -> String {
    if folder.is_empty() { rel.to_owned() } else { format!("{folder}/{rel}") }
}

/// A path from GitHub as one inside the folder it's written to.
fn safe(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|p| !p.is_empty() && p != "." && p != "..") && !path.contains(['\\', '\0'])
}

impl<'a> Index<'a> {
    fn of(entries: &'a [Entry]) -> Self {
        let entries = entries.iter().filter(|e| safe(&e.path));
        // A symbolic link (mode 120000) is a blob holding its target's path.
        let files = entries.clone().filter(|e| e.kind == "blob" && e.mode != "120000").map(|e| (e.path.as_str(), e)).collect();
        let folders = entries.filter(|e| e.kind == "tree" && !passed_over(&e.path)).map(|e| e.path.as_str()).collect();
        Self { files, folders }
    }

    fn has(&self, folder: &str, rel: &str) -> bool {
        self.files.contains_key(join(folder, rel).as_str())
    }

    /// Whether `folder` has a folder called `name` in it.
    fn has_folder(&self, folder: &str, name: &str) -> bool {
        self.folders.contains(&join(folder, name).as_str())
    }

    /// The folders that may hold an app, the top one first and examples last: those with a file
    /// detection looks for.
    fn candidates(&self) -> Vec<&'a str> {
        let mut found: Vec<&str> = std::iter::once("").chain(self.folders.iter().copied().filter(|f| depth(f) <= DEPTH)).filter(|f| MANIFESTS.iter().any(|m| self.has(f, m))).collect();
        found.sort_by_key(|f| (is_aside(f), depth(f), *f));
        found.truncate(MAX_LOOKED_AT);
        found
    }

    fn manifests(&self) -> Vec<&'a Entry> {
        self.candidates().iter().flat_map(|f| MANIFESTS.iter().filter_map(|m| self.files.get(join(f, m).as_str()).copied())).collect()
    }

    /// The code that says whether a folder is an API: its entry, as backends.rs and native.rs look
    /// for it, where the manifest (in `read`) says there may be one.
    fn entries(&self, read: &Path) -> Vec<&'a Entry> {
        let mut wanted = Vec::new();
        for folder in self.candidates() {
            let dir = read.join(folder);
            if framework::recognize(&dir).is_none() {
                wanted.extend(backends::entry_files(&dir).into_iter().map(|rel| join(folder, &rel)));
            }
            if self.has(folder, "go.mod") {
                wanted.extend(["main.go", "cmd/api/main.go", "cmd/server/main.go"].map(|rel| join(folder, rel)));
            }
            if self.has(folder, "Cargo.toml") {
                wanted.push(join(folder, "src/main.rs"));
            }
        }
        let mut seen = HashSet::new();
        wanted.iter().filter_map(|path| self.files.get(path.as_str()).copied()).filter(|e| seen.insert(e.path.as_str())).collect()
    }

    /// The candidates with an app in them, by their files in `read`. A preset that says only the
    /// language counts in the top folder and in one called what an app is: elsewhere it's more
    /// likely a library or a tool than something to deploy.
    fn apps(&self, read: &Path) -> Vec<App> {
        let mut apps: Vec<App> = self
            .candidates()
            .into_iter()
            .filter_map(|folder| recognize(&read.join(folder)).map(|(framework, name)| App { folder: folder.to_owned(), framework, name }))
            .filter(|app| {
                let (parent, name) = app.folder.rsplit_once('/').unwrap_or(("", &app.folder));
                let named = || called(name, &SERVERS).or(called(name, &SITES)).is_some_and(|(part, _)| !part || !holds_libraries(parent));
                name.is_empty() || !ONLY_A_LANGUAGE.contains(&app.framework) || named()
            })
            .collect();
        apps.sort_by(|a, b| a.folder.cmp(&b.folder));
        apps
    }

    /// Every folder by its path, and whether that's all of them.
    fn folders(&self) -> (Vec<String>, bool) {
        let mut folders = self.folders.clone();
        let all = folders.len() <= MAX_FOLDERS;
        if !all {
            // Cut from the deepest, so none is listed without the folder it's in.
            folders.sort_by_key(|f| (depth(f), *f));
            folders.truncate(MAX_FOLDERS);
        }
        folders.sort_unstable();
        (folders.into_iter().map(str::to_owned).collect(), all)
    }
}

/// What a build of `dir` would find it's made with, by Vercel's slug and its name, as `vercel::read`
/// decides between a site and a server.
fn recognize(dir: &Path) -> Option<(&'static str, &'static str)> {
    match config(dir).get("framework") {
        Some(Value::String(slug)) => return backends::all().into_iter().find(|(s, _, _)| s == slug).map(|(s, name, _)| (s, name)),
        // "Other".
        Some(Value::Null) => return None,
        _ => {}
    }
    let site = framework::recognize(dir);
    let backend = backends::detect(dir, None).ok().flatten().map(|b| (b.language(), (b.preset.slug, b.preset.name)));
    match (site, backend) {
        // A Python app wins over a static site beside it; no other server does.
        (Some(site), Some((Language::Python, server))) if framework::slugs().iter().any(|(s, _, serves)| *s == site.0 && !serves) => Some(server),
        (Some(site), _) => Some(site),
        (None, server) => server.map(|(_, server)| server),
    }
}

fn config(dir: &Path) -> Value {
    std::fs::read_to_string(dir.join("vercel.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

// ---- Which one ----

/// What people call the folder of the site itself, likeliest first.
const SITES: [&str; 17] =
    ["web", "www", "website", "site", "frontend", "front", "client", "webapp", "app", "landing", "marketing", "dashboard", "portal", "storefront", "store", "shop", "ui"];
/// And of a server.
const SERVERS: [&str; 6] = ["server", "api", "backend", "back", "service", "gateway"];
/// Sites beside the one people come for.
const SECOND: [&str; 4] = ["admin", "backoffice", "internal", "studio"];
const DOCS: [&str; 6] = ["docs", "doc", "documentation", "storybook", "stories", "blog"];
/// Shared code: a framework there builds or tests a library, unless the folder is called what a site is.
const LIBRARIES: [&str; 7] = ["packages", "libs", "lib", "modules", "plugins", "shared", "crates"];
/// Never what a repository is deployed for.
const ASIDE: [&str; 24] = [
    "example", "examples", "demo", "demos", "sample", "samples", "test", "tests", "__tests__", "e2e", "fixture", "fixtures", "testdata", "template", "templates", "starter",
    "starters", "playground", "playgrounds", "benchmark", "benchmarks", "vendor", "third_party", "scripts",
];
/// Presets that say only the language: what's in the folder may be a script.
const ONLY_A_LANGUAGE: [&str; 4] = ["python", "node", "go", "rust"];

/// Whether a folder is one of these or in one, or in one of their apps (`test-apps`, `example-projects`).
fn is_aside(folder: &str) -> bool {
    let apps = |name: &str| name.rsplit_once(['-', '_']).is_some_and(|(what, last)| matches!(last, "app" | "apps" | "project" | "projects" | "site" | "sites") && ASIDE.contains(&what));
    let (parents, _) = folder.rsplit_once('/').unwrap_or_default();
    folder.split('/').any(|name| ASIDE.contains(&name)) || parents.split('/').any(apps)
}

fn holds_libraries(folder: &str) -> bool {
    folder.split('/').any(|name| LIBRARIES.contains(&name))
}

/// How well a folder's name is one of `names`: its place among them, exact (`web`) before a part
/// of it (`acme-web`).
fn called(name: &str, names: &[&str]) -> Option<(bool, usize)> {
    let name = name.to_lowercase();
    let at = |word: &str| names.iter().position(|n| *n == word);
    at(&name).map(|i| (false, i)).or_else(|| name.split(['-', '_', '.']).filter_map(at).min().map(|i| (true, i)))
}

/// Where an app stands among a repository's others, the first to be filled in; `None` for one that
/// never is.
fn standing(app: &App) -> Option<(u8, Reverse<bool>, (bool, usize), usize, &str)> {
    let folder = app.folder.as_str();
    if is_aside(folder) {
        return None;
    }
    let name = folder.rsplit('/').next().unwrap_or(folder);
    let site = called(name, &SITES);
    let shared = holds_libraries(folder);
    let language_only = ONLY_A_LANGUAGE.contains(&app.framework);
    let group = if language_only {
        3
    } else if app.framework == "storybook" || folder.split('/').any(|p| DOCS.contains(&p)) {
        4
    } else if shared && site.is_none_or(|(part, i)| part || SITES[i] == "ui") {
        5
    } else if backends::preset(app.framework).is_some() {
        2
    } else if called(name, &SECOND).is_some() {
        1
    } else {
        0
    };
    // A folder called what a site is, then the others by how deep they are.
    Some((group, Reverse(site.is_some()), site.unwrap_or((true, usize::MAX)), depth(folder), folder))
}

/// The folder to fill in: the top one when it deploys as it is, else the likeliest app below it,
/// else the top one all the same.
fn suggest(apps: &[App], index: &Index<'_>, read: &Path) -> String {
    let below = || apps.iter().filter(|a| !a.folder.is_empty()).filter_map(|a| standing(a).map(|s| (s, a))).min_by(|a, b| a.0.cmp(&b.0)).map(|(_, a)| a.folder.clone());
    if deploys_from_the_top(apps, index, read) { String::new() } else { below().unwrap_or_default() }
}

fn deploys_from_the_top(apps: &[App], index: &Index<'_>, read: &Path) -> bool {
    // Someone set it up to deploy from there.
    let config = config(read);
    if ["builds", "functions", "outputDirectory", "services", "experimentalServices"].iter().any(|k| config.get(k).is_some_and(|v| !v.is_null())) || config.get("framework").is_some_and(Value::is_string) {
        return true;
    }
    let site_itself = index.has("", "index.html") || index.has("", "app.vue") || index.has("", "angular.json") || ["src", "app", "pages"].iter().any(|f| index.has_folder("", f));
    if let Some(top) = apps.iter().find(|a| a.folder.is_empty()) {
        // A workspace's top may list its apps' framework without being one of them.
        return site_itself || backends::preset(top.framework).is_some() || !is_workspace(index, read);
    }
    // Plain files, or functions: `api/` with code in it, and no app of its own there.
    let functions = || {
        !apps.iter().any(|a| a.folder == "api") && index.files.keys().any(|f| f.strip_prefix("api/").is_some_and(|rest| [".js", ".mjs", ".ts", ".tsx", ".py", ".go", ".rs"].iter().any(|ext| rest.ends_with(ext))))
    };
    index.has("", "index.html") || functions()
}

fn is_workspace(index: &Index<'_>, read: &Path) -> bool {
    let package: Value = std::fs::read_to_string(read.join("package.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    package.get("workspaces").is_some() || ["pnpm-workspace.yaml", "turbo.json", "turbo.jsonc", "nx.json", "lerna.json"].iter().any(|f| index.has("", f))
}

/// `forkrail git folders`.
pub async fn print(ctx: &crate::deploy::Ctx, repo: &str, branch: Option<&str>) -> Result<()> {
    let found = Api::connect(ctx).await?.folders(repo, branch).await?;
    if found.apps.is_empty() {
        println!("No app forkrail knows on {} in {repo}: a project deploys its top folder, or the one you give with --root", found.branch);
        return Ok(());
    }
    let shown = |folder: &str| if folder.is_empty() { ".".to_owned() } else { folder.to_owned() };
    let width = found.apps.iter().map(|a| shown(&a.folder).len()).max().unwrap_or(0);
    for app in &found.apps {
        let mark = if app.folder == found.root { "  (what a new project deploys)" } else { "" };
        println!("{:<width$}  {}{mark}", shown(&app.folder), app.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repository of these files, looked through as `Api::folders` does.
    fn look(files: &[(&str, &str)]) -> Folders {
        let mut entries: Vec<Entry> = files.iter().map(|(path, _)| Entry { path: (*path).into(), kind: "blob".into(), mode: "100644".into(), sha: String::new(), size: 1 }).collect();
        let mut folders: Vec<String> = files.iter().flat_map(|(path, _)| path.match_indices('/').map(|(at, _)| path[..at].to_owned())).collect();
        folders.sort();
        folders.dedup();
        entries.extend(folders.into_iter().map(|path| Entry { path, kind: "tree".into(), mode: "040000".into(), sha: String::new(), size: 0 }));
        let index = Index::of(&entries);
        let read = TempDir::new("folders-test").unwrap();
        let write = |wanted: Vec<&Entry>| {
            for e in wanted {
                let to = read.path().join(&e.path);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::write(to, files.iter().find(|(p, _)| *p == e.path).unwrap().1).unwrap();
            }
        };
        write(index.manifests());
        write(index.entries(read.path()));
        let apps = index.apps(read.path());
        let (folders, complete) = index.folders();
        Folders { branch: "main".into(), root: suggest(&apps, &index, read.path()), apps, folders, complete }
    }

    fn root(files: &[(&str, &str)]) -> String {
        look(files).root
    }

    const NEXT: &str = r#"{"dependencies": {"next": "16"}}"#;
    const VITE: &str = r#"{"devDependencies": {"vite": "8"}}"#;
    const EXPRESS: &str = r#"{"dependencies": {"express": "5"}}"#;
    const WORKSPACE: &str = r#"{"workspaces": ["apps/*", "packages/*"]}"#;
    const LIBRARY: &str = r#"{"name": "@check/ui"}"#;

    #[test]
    fn one_app_in_a_workspace_is_filled_in_with_its_framework() {
        // As on Vercel: `apps/web` and Vite, and no mark on the others.
        let f = look(&[("package.json", WORKSPACE), ("apps/web/package.json", VITE), ("apps/web/src/main.ts", ""), ("packages/ui/package.json", LIBRARY), (".github/workflows/ci.yml", "")]);
        assert_eq!(f.root, "apps/web");
        assert_eq!(f.apps, [App { folder: "apps/web".into(), framework: "vite", name: "Vite" }]);
        assert_eq!(f.folders, ["apps", "apps/web", "apps/web/src", "packages", "packages/ui"], "no hidden folders");
        assert!(f.complete);
    }

    #[test]
    fn the_top_folder_when_the_app_is_there() {
        assert_eq!(root(&[("package.json", NEXT), ("app/page.tsx", "")]), "");
        // With an example or its docs below, with a client beside its server, or a workspace of its own.
        assert_eq!(root(&[("package.json", VITE), ("index.html", ""), ("docs/package.json", NEXT)]), "");
        assert_eq!(root(&[("package.json", EXPRESS), ("server.js", "require('express')"), ("client/package.json", VITE)]), "");
        assert_eq!(root(&[("package.json", r#"{"workspaces": ["packages/*"], "dependencies": {"next": "16"}}"#), ("app/page.tsx", ""), ("packages/web/package.json", VITE)]), "");
        // Plain files, functions, and one set up to deploy from there.
        assert_eq!(root(&[("index.html", ""), ("web/package.json", VITE)]), "");
        assert_eq!(root(&[("api/hello.ts", ""), ("web/package.json", VITE)]), "");
        assert_eq!(root(&[("package.json", WORKSPACE), ("vercel.json", r#"{"outputDirectory": "apps/web/.next"}"#), ("apps/web/package.json", NEXT)]), "");
        // Nothing anywhere.
        assert_eq!(root(&[("README.md", ""), ("notes/a.md", "")]), "");
    }

    #[test]
    fn the_usual_names_first() {
        let pick = |folders: &[(&str, &str)]| {
            let files: Vec<(String, &str)> = folders.iter().map(|(folder, package)| (format!("{folder}/package.json"), *package)).collect();
            root(&files.iter().map(|(p, t)| (p.as_str(), *t)).collect::<Vec<_>>())
        };
        assert_eq!(pick(&[("apps/admin", NEXT), ("apps/docs", NEXT), ("apps/web", NEXT)]), "apps/web");
        assert_eq!(pick(&[("apps/admin", NEXT), ("apps/docs", NEXT)]), "apps/admin");
        assert_eq!(pick(&[("dashboard", VITE), ("frontend", VITE)]), "frontend");
        assert_eq!(pick(&[("test-apps/web", NEXT), ("example-projects/web", NEXT)]), "", "apps to test or to show");
        assert_eq!(pick(&[("test-apps/web", NEXT), ("demo-site", NEXT)]), "demo-site");
        assert_eq!(pick(&[("acme-api", NEXT), ("acme-web", NEXT)]), "acme-web");
        // Names that say nothing: the first of the shallowest.
        assert_eq!(pick(&[("sites/a/b", VITE), ("beta", VITE), ("alpha", VITE)]), "alpha");
        // A library built with Vite isn't the app, unless there's nothing else; examples never are.
        assert_eq!(pick(&[("packages/ui", VITE), ("apps/shopfront", VITE)]), "apps/shopfront");
        assert_eq!(pick(&[("packages/ui", VITE), ("packages/web", VITE)]), "packages/web");
        assert_eq!(pick(&[("packages/editor", VITE)]), "packages/editor");
        assert_eq!(pick(&[("examples/web", NEXT), ("test/fixtures/web", NEXT)]), "");
        assert_eq!(pick(&[("docs", NEXT)]), "docs");
    }

    #[test]
    fn a_site_before_its_server() {
        // `web` beside `server`, no workspace.
        let f = look(&[("web/package.json", VITE), ("server/package.json", EXPRESS), ("server/src/index.ts", "import express from 'express'")]);
        assert_eq!(f.root, "web");
        assert_eq!(f.apps.iter().map(|a| (a.folder.as_str(), a.name)).collect::<Vec<_>>(), [("server", "Express"), ("web", "Vite")]);
        // An API alone, in each language; a library beside it isn't the app.
        assert_eq!(root(&[("backend/requirements.txt", "fastapi\n"), ("backend/main.py", "app = FastAPI()\n")]), "backend");
        assert_eq!(root(&[("apps/api/package.json", EXPRESS), ("apps/api/index.js", "require('express')"), ("packages/ui/package.json", VITE)]), "apps/api");
        assert_eq!(root(&[("server/go.mod", "module x\n"), ("server/main.go", "package main\n\nfunc main() {}\n")]), "server");
        // A script that happens to be called server.js is no server to deploy.
        assert_eq!(root(&[("tools/mock/server.js", ""), ("README.md", "")]), "");
        // A language's preset names a server by its folder, not a library or a tool.
        let go = "package main\n\nfunc main() {}\n";
        let f = look(&[("tools/lint/go.mod", "module x\n"), ("tools/lint/main.go", go), ("packages/api-types/go.mod", "module y\n"), ("packages/api-types/main.go", go), ("services/user-api/go.mod", "module z\n"), ("services/user-api/main.go", go)]);
        assert_eq!(f.apps, [App { folder: "services/user-api".into(), framework: "go", name: "Go" }]);
        assert_eq!(f.root, "services/user-api");
        // Listed, but with no code that serves: not an app.
        assert_eq!(look(&[("jobs/requirements.txt", "requests\n"), ("jobs/run.py", "print(1)")]).apps, []);
    }

    #[test]
    fn a_workspace_that_lists_its_apps_framework_at_the_top() {
        let top = r#"{"workspaces": ["apps/*"], "devDependencies": {"next": "16"}}"#;
        assert_eq!(root(&[("package.json", top), ("apps/web/package.json", NEXT), ("apps/web/app/page.tsx", "")]), "apps/web");
        // Nothing below it: the top.
        assert_eq!(root(&[("package.json", top), ("packages/x/index.js", "")]), "");
    }

    #[test]
    fn a_folders_own_config_names_its_framework() {
        let f = look(&[("a/package.json", VITE), ("a/vercel.json", r#"{"framework": null}"#), ("b/package.json", VITE), ("b/vercel.json", r#"{"framework": "astro"}"#)]);
        assert_eq!(f.apps, [App { folder: "b".into(), framework: "astro", name: "Astro" }]);
    }

    #[test]
    fn a_huge_repository_is_cut_from_its_deepest_folders() {
        let paths: Vec<String> = (0..MAX_FOLDERS).map(|i| format!("data/{i}/x.txt")).collect();
        let f = look(&paths.iter().map(|p| (p.as_str(), "")).chain([("web/package.json", VITE)]).collect::<Vec<_>>());
        assert_eq!((f.folders.len(), f.complete, f.root.as_str()), (MAX_FOLDERS, false, "web"));
        assert!(f.folders.contains(&"data".to_owned()) && f.folders.contains(&"web".to_owned()));
    }

    #[test]
    fn paths_stay_inside() {
        assert!(safe("apps/web/package.json") && safe("a b/ü"));
        for path in ["", "../x", "a/../../x", "/etc/passwd", "a//b", "a\\b", "./a"] {
            assert!(!safe(path), "{path}");
        }
    }

    /// A stand-in for GitHub with one repository, `ada/shop`: a commit, its tree and its files,
    /// each by its path as its hash. Counts what's asked.
    async fn serve_github(files: Vec<(&'static str, &'static str)>, asked: Arc<Mutex<Vec<String>>>) -> u16 {
        use serde_json::json;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let path = String::from_utf8_lossy(&head).split_whitespace().nth(1).unwrap_or_default().to_owned();
                asked.lock().unwrap().push(path.clone());
                let hash = |path: &str| path.replace('/', "~");
                let answer = match path.as_str() {
                    "/repos/ada/shop/installation" => Some(json!({"id": 11})),
                    "/app/installations/11/access_tokens" => Some(json!({"token": "tok-11"})),
                    "/repos/ada/shop" => Some(json!({"id": 77, "full_name": "ada/shop", "private": true, "default_branch": "main", "pushed_at": null, "html_url": ""})),
                    "/repositories/77/git/ref/heads/main" => Some(json!({"object": {"sha": "c0ffee"}})),
                    "/repositories/77/git/trees/c0ffee?recursive=1" => {
                        let mut tree: Vec<Value> = files.iter().map(|(p, t)| json!({"path": p, "type": "blob", "mode": "100644", "sha": hash(p), "size": t.len()})).collect();
                        let folders: std::collections::BTreeSet<&str> = files.iter().flat_map(|(p, _)| p.match_indices('/').map(|(at, _)| &p[..at])).collect();
                        tree.extend(folders.into_iter().map(|p| json!({"path": p, "type": "tree", "mode": "040000", "sha": hash(p)})));
                        Some(json!({"tree": tree, "truncated": false}))
                    }
                    p => p.strip_prefix("/repositories/77/git/blobs/").and_then(|sha| files.iter().find(|(p, _)| hash(p) == sha)).map(|(_, text)| {
                        // In lines, as GitHub gives it.
                        let content: Vec<String> = STANDARD.encode(text).as_bytes().chunks(60).map(|c| format!("{}\n", String::from_utf8_lossy(c))).collect();
                        json!({"encoding": "base64", "content": content.concat()})
                    }),
                };
                let (status, body) = answer.map_or(("404 Not Found", json!({"message": "Not Found"})), |a| ("200 OK", a));
                let body = body.to_string();
                let answer = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        port
    }

    #[tokio::test]
    async fn only_the_files_that_say_what_an_app_is_are_fetched() {
        let made = std::process::Command::new("openssl").args(["genrsa", "-traditional", "2048"]).stderr(std::process::Stdio::null()).output();
        let Some(pem) = made.ok().and_then(|out| String::from_utf8(out.stdout).ok()).filter(|pem| pem.contains("BEGIN RSA PRIVATE KEY")) else {
            eprintln!("skipped: no openssl here");
            return;
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let files = vec![
            ("package.json", WORKSPACE),
            ("apps/web/package.json", r#"{"name": "web", "scripts": {"build": "vite build"}, "devDependencies": {"vite": "8", "typescript": "6"}}"#),
            ("apps/web/src/main.ts", "secret()"),
            ("server/package.json", EXPRESS),
            ("server/src/index.js", "const app = require('express')()\napp.listen(3000)"),
            ("server/src/keys.js", "secret()"),
            ("packages/ui/package.json", LIBRARY),
        ];
        let port = serve_github(files, asked.clone()).await;
        let app = serde_json::from_value(serde_json::json!({
            "id": 4242, "slug": "forkrail-test", "name": "forkrail (test)", "client_id": "Iv1.test", "html_url": "https://github.com/apps/forkrail-test",
            "owner": {"id": 1, "login": "ada"}, "callback": "https://dash.example.com/auth/github/callback", "callbacks": [], "webhook": "",
        }))
        .unwrap();
        let api = Api { http: crate::fetch::Http::new().unwrap(), base: format!("http://127.0.0.1:{port}"), app, key: super::super::key_of(&pem).unwrap(), tokens: Mutex::default(), listed: Mutex::default() };

        let found = api.folders("ada/shop", None).await.unwrap();
        assert_eq!((found.branch.as_str(), found.root.as_str(), found.complete), ("main", "apps/web", true));
        assert_eq!(found.apps.iter().map(|a| (a.folder.as_str(), a.name)).collect::<Vec<_>>(), [("apps/web", "Vite"), ("server", "Express")]);
        let mut read: Vec<String> = asked.lock().unwrap().iter().filter_map(|p| p.strip_prefix("/repositories/77/git/blobs/").map(str::to_owned)).collect();
        read.sort();
        assert_eq!(read, ["apps~web~package.json", "package.json", "packages~ui~package.json", "server~package.json", "server~src~index.js"], "manifests, and a server's entry");

        // The same commit again: nothing of it is read twice.
        let before = asked.lock().unwrap().len();
        assert_eq!(api.folders("ada/shop", Some("main")).await.unwrap(), found);
        assert!(asked.lock().unwrap()[before..].iter().all(|p| !p.contains("/trees/") && !p.contains("/blobs/")));
        // No such branch, and a repository the app doesn't reach.
        assert!(format!("{:#}", api.folders("ada/shop", Some("nope")).await.unwrap_err()).contains("ada/shop has no branch nope"));
        assert!(api.folders("grace/notes", None).await.is_err());
    }
}
