//! Next's image library in a package: sharp, its libvips (`@img/*`) and, from Next 16.5,
//! `@next/safe-image-optimization`. Next copies it into every standalone build for its own
//! optimizer, 11.5 of the 15 MB of a small app, and Lambda fetches the whole package before the
//! app can start. The router answers `/_next/image` itself (`next_router::images`), so in most
//! deployments nothing ever loads it: `optimizer_asked` and `used_by_app` say who might, and the
//! package goes without it when nobody does, as Next's own builds for Vercel do. What can't be
//! told counts as a use. The copies of `public/`'s and the build's images, which Next's optimizer
//! reads from its own server, are packaged only when it may be asked (`next::collect_with`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use crate::next::{Manifest, Matchers};
use crate::package::{Entry, Source};

/// `1` in the project's env vars keeps the library and the images' copies whatever the app looks
/// like: for code that loads sharp by a name, or reads an image of `public/` by a path, that no
/// trace can see, and for running a package without the router.
pub const SETTING: &str = "FORKRAIL_NEXT_IMAGE_LIBRARY";

/// Whether the build's variables ask for it.
pub fn asked(env: &BTreeMap<String, String>) -> bool {
    env.get(SETTING).is_some_and(|v| v.trim() == "1")
}

/// The path of Next's optimizer, under the base path.
const PATH: &str = "/_next/image";

/// Whether `name`, a path in a package or in a trace, is the library's: in `node_modules/sharp`
/// (or `sharp-<hash>`, Turbopack's link to it), `@img` or `@next/safe-image-optimization*`, in
/// pnpm's store too (`.pnpm/sharp@…`, `.pnpm/@img+…`).
pub fn is_library(name: &str) -> bool {
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        if part != "node_modules" && part != ".pnpm" {
            continue;
        }
        let Some(&package) = parts.peek() else { return false };
        let turbopack = |p: &str| p.strip_prefix("sharp-").is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
        if package == "sharp" || turbopack(package) || package.starts_with("sharp@") || package == "@img" || package.starts_with("@img+") || package.starts_with("@next+safe-image-optimization") {
            return true;
        }
        if package == "@next" {
            parts.next();
            if parts.peek().is_some_and(|p| p.starts_with("safe-image-optimization")) {
                return true;
            }
        }
    }
    false
}

/// What of the app itself may use the library, in the words of the build log; None when nothing.
/// `dist` is the build's dist folder.
pub fn used_by_app(manifest: &Manifest, dist: &Path) -> Result<Option<String>> {
    // A cache handler of the project's is traced with Next's server, which always names sharp.
    if manifest.cache_handler {
        return Ok(Some("the project's own cache handler may use it".to_owned()));
    }
    Ok(traced(&dist.join("server"))?.map(|file| format!("{file} uses it")))
}

/// Why a request may reach Next's own optimizer, which is on in the app's config, rather than the
/// router's; None when none does.
pub(crate) fn optimizer_asked(manifest: &Manifest, dist: &Path, matchers: &Matchers) -> Result<Option<String>> {
    if crate::next_router::images(manifest)?.is_none() {
        return Ok(Some("Next's own optimizer answers the app's images".to_owned()));
    }
    let served = format!("{}{PATH}", manifest.base_path.trim_end_matches('/'));
    if matchers.may_match(&served) || matchers.may_match(PATH) {
        return Ok(Some(format!("the app's middleware runs on {served}, so Next's own optimizer answers it")));
    }
    if let Some(rewrite) = rewrites(manifest.routes.get("rewrites")).find(|to| reaches(to, &served) || reaches(to, PATH)) {
        return Ok(Some(format!("a rewrite to {rewrite} may lead to {served}")));
    }
    if manifest.middleware.is_some() && middleware_names_it(&dist.join("server"))? {
        return Ok(Some(format!("the app's middleware names {PATH}")));
    }
    Ok(None)
}

/// The destinations of `routes-manifest.json`'s rewrites (one list before Next 13, three since).
fn rewrites(rewrites: Option<&Value>) -> impl Iterator<Item = &str> {
    let lists: Vec<&Value> = match rewrites {
        Some(Value::Object(lists)) => lists.values().collect(),
        Some(list) => vec![list],
        None => Vec::new(),
    };
    lists.into_iter().filter_map(Value::as_array).flatten().filter_map(|r| r.get("destination")?.as_str())
}

/// Whether a rewrite to `destination` can end at `path`: it says so, or what stands before its
/// first parameter leaves it open (`/:path*`).
fn reaches(destination: &str, path: &str) -> bool {
    if !destination.starts_with('/') {
        return false;
    }
    let to = destination.split(['?', '#']).next().unwrap_or_default();
    match to.split_once(':') {
        Some((before, _)) => path.starts_with(before),
        None => to.trim_end_matches('/') == path,
    }
}

/// Whether the built middleware's code names the optimizer's path, which it may rewrite to. A
/// matcher that leaves the path out (`(?!_next/static|_next/image)`) has no slash before it.
fn middleware_names_it(server: &Path) -> Result<bool> {
    let json = |name: &str| -> Option<Value> { serde_json::from_slice(&std::fs::read(server.join(name)).ok()?).ok() };
    let mut files: Vec<PathBuf> = Vec::new();
    // On the Edge runtime: the files its manifest lists, from the dist folder.
    let edge = json("middleware-manifest.json");
    for function in edge.as_ref().and_then(|m| m.get("middleware")?.as_object()).into_iter().flat_map(|m| m.values()) {
        files.extend(function.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(|f| server.join("..").join(f)));
    }
    // On Node: its entry, and the chunks its trace lists beside it.
    let entry = server.join("middleware.js");
    if entry.is_file() {
        files.push(entry);
        let trace = json("middleware.js.nft.json");
        files.extend(trace.as_ref().and_then(|t| t.get("files")?.as_array()).into_iter().flatten().filter_map(Value::as_str).filter(|f| f.ends_with(".js") && !f.starts_with("../")).map(|f| server.join(f)));
    }
    if files.is_empty() {
        return Ok(true);
    }
    for file in files {
        match std::fs::read(&file) {
            Ok(code) if contains(&code, PATH) => return Ok(true),
            Ok(_) => {}
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

/// What in the traces under `server` (Next's list of the files each route, the middleware and the
/// instrumentation need) uses the library: the first route that names it, without `.nft.json`.
///
/// From Next 16 every page of an app with a `next/og` image (`opengraph-image.tsx`) names it too,
/// since `@vercel/og` imports sharp for `renderer: 'sharp'`, which hardly any image asks for: a
/// trace with that package counts only when the app's own files say so.
fn traced(server: &Path) -> Result<Option<String>> {
    let mut names: Vec<String> = Vec::new();
    let mut beside_og: BTreeSet<PathBuf> = BTreeSet::new();
    for (rel, path) in crate::next::scan(server)? {
        let Some(name) = rel.strip_suffix(".nft.json") else { continue };
        let text = std::fs::read(&path)?;
        // Few traces name it: each is parsed only when its text might.
        if !["/sharp", "/@img", "safe-image-optimization"].iter().any(|t| contains(&text, t)) {
            continue;
        }
        let trace: Option<Value> = serde_json::from_slice(&text).ok();
        let Some(files) = trace.as_ref().and_then(|t| t.get("files")?.as_array()) else {
            names.push(name.to_owned());
            continue;
        };
        let files: Vec<&str> = files.iter().filter_map(Value::as_str).collect();
        if !files.iter().any(|f| is_library(f)) {
            continue;
        }
        if !files.iter().any(|f| f.contains("next/dist/compiled/@vercel/og/")) {
            names.push(name.to_owned());
            continue;
        }
        let folder = path.parent().expect("traces are in a folder");
        beside_og.insert(server.join(name));
        beside_og.extend(files.iter().filter(|f| !is_library(f) && !f.contains("node_modules/next/dist/") && [".js", ".cjs", ".mjs"].iter().any(|ext| f.ends_with(ext))).map(|f| folder.join(f)));
    }
    if let Some(name) = names.into_iter().min() {
        return Ok(Some(name));
    }
    Ok(beside_og.iter().any(|file| asks_for_sharp(file)).then(|| "an image of next/og".to_owned()))
}

/// Whether a module loads sharp or has `next/og` draw with it: it names either the package or a
/// `renderer`. One that can't be read might.
fn asks_for_sharp(file: &Path) -> bool {
    if file.is_dir() {
        return false;
    }
    let Ok(code) = std::fs::read(file) else { return true };
    let code = String::from_utf8_lossy(&code);
    // `sharp-<hash>` is what Turbopack calls it.
    let named = ['"', '\'', '`'].iter().any(|q| [*q, '/', '-'].iter().any(|end| code.contains(&format!("{q}sharp{end}"))));
    named || ["renderer:", "renderer,", "renderer}", "renderer=", "renderer\":"].iter().any(|key| code.contains(key))
}

fn contains(text: &[u8], what: &str) -> bool {
    String::from_utf8_lossy(text).contains(what)
}

/// Take the library out of a package's entries. Returns its size on disk, in bytes.
pub fn leave_out(entries: &mut BTreeMap<String, Entry>) -> u64 {
    let mut bytes = 0;
    entries.retain(|name, entry| {
        if !is_library(name) {
            return true;
        }
        if let Source::File(path) = &entry.source {
            bytes += std::fs::metadata(path).map_or(0, |m| m.len());
        }
        false
    });
    bytes
}

/// Leave out sharp's WebAssembly build (9 MB), which it tries only after its own binary
/// for Linux fails to load (sharp's `lib/sharp`), when that binary is there.
pub fn leave_out_wasm(entries: &mut BTreeMap<String, Entry>) {
    let own = format!("@img/sharp-{}/", crate::place::processor().sharp());
    if entries.keys().any(|name| name.contains(&own)) {
        entries.retain(|name, _| !name.contains("@img/sharp-wasm32") && !name.contains("@img+sharp-wasm32@"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::next::Middleware;

    #[test]
    fn what_is_the_librarys() {
        for name in [
            "node_modules/sharp/lib/index.js",
            "apps/web/node_modules/sharp",
            "node_modules/@img/sharp-linux-arm64/lib/sharp.node",
            "node_modules/@img/colour/index.cjs",
            "node_modules/@next/safe-image-optimization-linux-arm64-gnu/package.json",
            "node_modules/.pnpm/sharp@0.34.5/node_modules/detect-libc",
            "node_modules/.pnpm/@img+sharp-libvips-linux-arm64@1.2.4/node_modules/@img/sharp-libvips-linux-arm64/lib/libvips-cpp.so.8",
            "node_modules/.pnpm/@next+safe-image-optimization@16.5.3/node_modules/@next/safe-image-optimization/index.js",
            "node_modules/.pnpm/next@16.5.3_react@19.2.0/node_modules/sharp",
            "node_modules/.pnpm/node_modules/@img/colour",
            "../../../node_modules/sharp/package.json",
            ".next/node_modules/sharp-20c6a5da84e2135f",
        ] {
            assert!(is_library(name), "{name}");
        }
        for name in [
            "node_modules/next/dist/server/image-optimizer.js",
            "node_modules/.pnpm/next@16.5.3_sharp@0.34.5/node_modules/next/package.json",
            "node_modules/@next/env/dist/index.js",
            "node_modules/sharp-phash/index.js",
            "node_modules/@imgix/js-core/index.js",
            "app/sharp/page.js",
            ".next/server/app/@img/page.js",
            "node_modules",
        ] {
            assert!(!is_library(name), "{name}");
        }
    }

    #[test]
    fn what_a_rewrite_reaches() {
        for to in ["/_next/image", "/_next/image/", "/_next/image?url=/a.png&w=64&q=75", "/:path*", "/_next/:path*", "/_next/image:rest"] {
            assert!(reaches(to, "/_next/image"), "{to}");
        }
        for to in ["/", "/blog/:path*", "/_next/static/:path*", "/api/image?url=:url", "https://example.com/_next/image", "https://example.com/:path*"] {
            assert!(!reaches(to, "/_next/image"), "{to}");
        }
    }

    /// A build's dist folder: its traces, by route, and its middleware's code.
    fn dist(traces: &[(&str, &[&str])], middleware: Option<&str>) -> crate::package::TempDir {
        let dir = crate::package::TempDir::new("next-images-test").unwrap();
        let write = |rel: &str, text: &str| {
            let path = dir.path().join("server").join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for (route, files) in traces {
            write(&format!("{route}.nft.json"), &serde_json::json!({ "version": 1, "files": files }).to_string());
        }
        if let Some(code) = middleware {
            write("middleware.js", "require('./chunks/mw.js')");
            write("chunks/mw.js", code);
            write("middleware.js.nft.json", r#"{"version":1,"files":["chunks/mw.js","../../node_modules/next/dist/server/web/adapter.js"]}"#);
        }
        dir
    }

    /// The manifest of an app with Next's default image settings, changed by `with`.
    fn manifest(with: impl FnOnce(&mut Manifest)) -> Manifest {
        let mut manifest: Manifest = serde_json::from_value(serde_json::json!({
            "format": 1, "nextVersion": "16.5.3", "source": "adapter", "buildId": "b1", "basePath": "", "assetPrefix": "",
            "trailingSlash": false, "appDir": "", "distDir": ".next", "entry": ".forkrail/next.mjs",
            "preview": {"id": "0123456789abcdef0123456789abcdef"}, "routes": {}, "functions": [], "prerenders": [], "prerenderFiles": "seed", "staticFiles": [],
            "images": {"loader": "default", "path": "/_next/image", "deviceSizes": [640, 1080], "imageSizes": [32, 64], "qualities": [75], "formats": ["image/webp"], "minimumCacheTTL": 14400, "unoptimized": false}
        }))
        .unwrap();
        with(&mut manifest);
        manifest
    }

    fn middleware(regexp: &str) -> Option<Middleware> {
        serde_json::from_value(serde_json::json!({"runtime": "nodejs", "matchers": [{"regexp": regexp}]})).unwrap()
    }

    fn why(manifest: &Manifest, dist: &Path) -> Option<String> {
        optimizer_asked(manifest, dist, &Matchers::of(manifest.middleware.as_ref())).unwrap().or_else(|| used_by_app(manifest, dist).unwrap())
    }

    #[test]
    fn who_uses_the_library() {
        const PAGE: (&str, &[&str]) = ("app/page.js", &["../../node_modules/next/dist/server/app-render/x.js", "chunks/sharpen.js"]);
        let plain = dist(&[PAGE], None);
        assert_eq!(why(&manifest(|_| {}), plain.path()), None);

        // The app's own code: a route, the instrumentation, the middleware on Node.
        for route in ["app/api/thumb/route.js", "instrumentation.js", "middleware.js"] {
            let own = dist(&[PAGE, (route, &["../../node_modules/sharp/lib/index.js"])], None);
            assert_eq!(why(&manifest(|_| {}), own.path()), Some(format!("{route} uses it")));
            // Whatever the image settings.
            assert!(used_by_app(&manifest(|_| {}), own.path()).unwrap().is_some());
        }
        // A trace that can't be read might name it.
        let broken = dist(&[PAGE], None);
        std::fs::write(broken.path().join("server/app/page.js.nft.json"), "{\"files\": [\"../node_modules/sharp/").unwrap();
        assert!(why(&manifest(|_| {}), broken.path()).is_some());

        // An image of next/og: `@vercel/og` names sharp, and only `renderer: 'sharp'` loads it.
        const OG: [&str; 3] = ["../../../node_modules/next/dist/compiled/@vercel/og/index.node.js", "../../../node_modules/sharp/lib/index.js", "../chunks/og.js"];
        let og = dist(&[PAGE, ("app/opengraph-image/route.js", &OG)], None);
        let code = |name: &str, text: &str| {
            let path = og.path().join("server").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        assert!(why(&manifest(|_| {}), og.path()).is_some(), "a file that isn't there might ask for it");
        code("app/opengraph-image/route.js", "require('../../chunks/og.js')");
        code("chunks/og.js", "new ImageResponse(e,{width:600,fonts:sharpen})");
        // As a trace of `app/opengraph-image/route.js` has it: from its own folder.
        let from = |chunk: &str| std::fs::write(og.path().join("server/app/opengraph-image/route.js.nft.json"), serde_json::json!({"files": [OG[0], OG[1], chunk]}).to_string()).unwrap();
        from("../../chunks/og.js");
        assert_eq!(why(&manifest(|_| {}), og.path()), None);
        for asks in ["new ImageResponse(e,{renderer:t})", "import(`sharp`)", "e.x(\"sharp-20c6a5da84e2135f\")", "require('sharp/lib/index.js')"] {
            code("chunks/og.js", asks);
            assert_eq!(why(&manifest(|_| {}), og.path()).as_deref(), Some("an image of next/og uses it"), "{asks}");
        }

        // Next's optimizer is off: no request of the middleware's or a rewrite's matters.
        let everywhere = manifest(|m| m.middleware = middleware("^/.*$"));
        assert_eq!(used_by_app(&everywhere, plain.path()).unwrap(), None);

        // Image settings the router doesn't take: a path of the app's own.
        let path = |path: &str| manifest(|m| m.images.as_mut().unwrap()["path"] = path.into());
        assert!(why(&path("/pictures"), plain.path()).is_some() && why(&path("/_next/image/"), plain.path()).is_some());
        assert!(why(&manifest(|m| m.images = None), plain.path()).is_some());

        // The middleware runs on the image path, under the base path or as Next names it.
        assert!(why(&everywhere, plain.path()).unwrap().contains("middleware runs on /_next/image"));
        let based = |regexp: &str| {
            manifest(|m| {
                m.base_path = "/shop".to_owned();
                m.images.as_mut().unwrap()["path"] = "/shop/_next/image".into();
                m.middleware = middleware(regexp);
            })
        };
        assert!(why(&based("^/shop/_next/.*$"), plain.path()).unwrap().contains("/shop/_next/image"));
        // It doesn't, and its code only leaves the path out of its matcher.
        let lookahead = "^(?:/((?!_next/static|_next/image|favicon.ico).*))$";
        let guard = dist(&[PAGE], Some("exports.config={matcher:['/((?!_next/static|_next/image|favicon.ico).*)']}"));
        assert_eq!(why(&manifest(|m| m.middleware = middleware(lookahead)), guard.path()), None);
        // It doesn't, but it may rewrite to it.
        let rewriter = dist(&[PAGE], Some("NextResponse.rewrite(new URL(`/_next/image?url=${u}&w=640&q=75`,r.url))"));
        assert!(why(&manifest(|m| m.middleware = middleware("^/img/.*$")), rewriter.path()).unwrap().contains("middleware names"));
        // On the Edge runtime the manifest lists its files; one that isn't there might name it.
        let edge = dist(&[PAGE], None);
        let listed = |file: &str| std::fs::write(edge.path().join("server/middleware-manifest.json"), serde_json::json!({"middleware": {"/": {"files": [file]}}}).to_string()).unwrap();
        std::fs::write(edge.path().join("server/edge.js"), "Response.redirect('/')").unwrap();
        listed("server/edge.js");
        assert_eq!(why(&manifest(|m| m.middleware = middleware("^/img/.*$")), edge.path()), None);
        listed("server/gone.js");
        assert!(why(&manifest(|m| m.middleware = middleware("^/img/.*$")), edge.path()).is_some());
        // No file of the middleware's was found.
        assert!(why(&manifest(|m| m.middleware = middleware("^/img/.*$")), plain.path()).is_some());

        // A rewrite of next.config's that ends at the optimizer, in either shape of the list.
        let to = |rewrites: Value| manifest(|m| m.routes = serde_json::json!({ "rewrites": rewrites }));
        assert!(why(&to(serde_json::json!({"beforeFiles": [], "afterFiles": [{"source": "/img", "destination": "/_next/image"}], "fallback": []})), plain.path()).is_some());
        assert!(why(&to(serde_json::json!([{"source": "/en/:path*", "destination": "/:path*"}])), plain.path()).is_some());
        assert_eq!(why(&to(serde_json::json!({"beforeFiles": [{"source": "/a", "destination": "/b/:x"}], "afterFiles": [], "fallback": [{"source": "/:p*", "destination": "https://old.example.com/:p*"}]})), plain.path()), None);

        // The project's own cache handler.
        assert!(why(&manifest(|m| m.cache_handler = true), plain.path()).is_some());
    }

    #[test]
    fn leaving_it_out() {
        let dir = crate::package::TempDir::new("next-images-out").unwrap();
        let file = dir.path().join("x");
        std::fs::write(&file, [0; 10]).unwrap();
        let mut entries: BTreeMap<String, Entry> = ["node_modules/sharp/lib/index.js", "node_modules/@img/sharp-linux-arm64/lib/sharp.node", "node_modules/@img/sharp-wasm32/lib/x.wasm", "node_modules/semver/index.js", "server.js"]
            .into_iter()
            .map(|name| (name.to_owned(), Entry::file(&file)))
            .collect();
        entries.insert("node_modules/.pnpm/next@16.5.3/node_modules/sharp".to_owned(), Entry { source: Source::Link("../../sharp@0.34.5/node_modules/sharp".to_owned()), modified: None });
        let mut kept = entries.clone();
        leave_out_wasm(&mut kept);
        assert_eq!(kept.len(), entries.len() - 1);
        assert!(!kept.contains_key("node_modules/@img/sharp-wasm32/lib/x.wasm"));
        assert_eq!(leave_out(&mut entries), 30);
        assert_eq!(entries.keys().map(String::as_str).collect::<Vec<_>>(), ["node_modules/semver/index.js", "server.js"]);
        // Without Linux's binary the WebAssembly build is what sharp runs on.
        kept.remove("node_modules/@img/sharp-linux-arm64/lib/sharp.node");
        kept.insert("node_modules/@img/sharp-wasm32/lib/x.wasm".to_owned(), Entry::file(&file));
        leave_out_wasm(&mut kept);
        assert!(kept.contains_key("node_modules/@img/sharp-wasm32/lib/x.wasm"));
    }
}
