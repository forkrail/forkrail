//! A static site's opt-in build toolchain. No Lambda runtime is selected here, and a project
//! can name a version but never where to get it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use semver::Version;
use serde_json::Value;

use crate::buildlog::BuildLog;
use crate::vercel::Spec;

pub(crate) struct Pin {
    pub node: Version,
    npm: Option<Version>,
}

pub(crate) fn pin(dir: &Path, spec: &Spec) -> Result<Option<Pin>> {
    if !spec.framework.as_ref().is_some_and(|f| f.build.is_some()) {
        return Ok(None);
    }
    let bytes = match std::fs::read(dir.join("package.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("reading package.json"),
    };
    let package: Value = serde_json::from_slice(&bytes).context("package.json isn't valid JSON")?;
    let Some(version) = package.pointer("/forkrail/buildNode") else { return Ok(None) };
    if !spec.static_only() {
        bail!("package.json's forkrail.buildNode is for static sites only");
    }
    let node = version.as_str().and_then(|v| Version::parse(v).ok()).filter(|v| v.major == 27)
        .context("package.json's forkrail.buildNode must be an exact Node 27 version, including any prerelease suffix")?;
    let npm = package.get("packageManager").and_then(Value::as_str).and_then(|p| p.strip_prefix("npm@"))
        .map(|version| {
            // Corepack may follow the version with an integrity hash.
            let version = version.split_once("+sha").map_or(version, |(v, _)| v);
            Version::parse(version).ok().filter(|v| v.major == 12).context("forkrail.buildNode needs npm 12: pin an exact npm@12 version in packageManager or omit it")
        }).transpose()?;
    Ok(Some(Pin { node, npm }))
}

impl Pin {
    /// Prefer the operator's separate installation. A missing tool there must never resolve to
    /// a different one later on PATH. With no override, check the machine's own tools.
    pub fn select(&self, bin: Option<&OsStr>, env: &mut BTreeMap<String, String>, log: &dyn BuildLog) -> Result<()> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let bin = bin.map(Path::new);
        let path = if let Some(bin) = bin {
            if !bin.is_absolute() {
                bail!("FORKRAIL_NODE_27 must be an absolute path to the folder containing node and npm");
            }
            std::env::join_paths(std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path)))?
        } else {
            path
        };
        let probe = |tool: &str| -> Result<Version> {
            let program = bin.map_or_else(|| tool.into(), |b| b.join(tool));
            let output = Command::new(program).arg("--version").env_clear().env("PATH", &path).output()
                .with_context(|| format!("Node {} requested but {tool} is unavailable: check FORKRAIL_NODE_27", self.node))?;
            if !output.status.success() {
                bail!("Node {} requested but {tool} --version failed ({}): check FORKRAIL_NODE_27", self.node, output.status);
            }
            let text = std::str::from_utf8(&output.stdout)?.trim();
            Version::parse(text.strip_prefix('v').unwrap_or(text)).with_context(|| format!("{tool} --version didn't return a version"))
        };
        let node = probe("node")?;
        if node != self.node {
            bail!("Node {} requested but found {node}: set FORKRAIL_NODE_27 to the matching bin folder", self.node);
        }
        let npm = probe("npm")?;
        if let Some(want) = &self.npm && *want != npm {
            bail!("npm {want} requested but Node {node} has npm {npm}");
        }
        if npm.major != 12 || (self.npm.is_none() && !npm.pre.is_empty()) {
            bail!("Node {node} needs npm 12 for this build but found npm {npm}");
        }
        env.insert("PATH".into(), path.into_string().map_err(|_| anyhow::anyhow!("the build PATH isn't UTF-8"))?);
        log.info(&format!("building with Node {node}, npm {npm}"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildlog::Terminal;
    use crate::package::TempDir;
    use crate::{cache, vercel};

    fn site(dir: &Path, opts: Value) -> Spec {
        let mut package = serde_json::json!({
            "scripts": {"build": "vite build"}, "dependencies": {"vite":"7"},
            "engines": {"node": ">=27.0.0-alpha.0 <28", "npm": "12.x"}
        });
        package.as_object_mut().unwrap().extend(opts.as_object().unwrap().clone());
        std::fs::write(dir.join("package.json"), package.to_string()).unwrap();
        vercel::read(dir).unwrap()
    }

    #[test]
    fn only_an_explicit_exact_pin_selects_a_static_toolchain() {
        let tmp = TempDir::new("build-node").unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join(".nvmrc"), "27.0.0-alpha.1\n").unwrap();
        let spec = site(dir, serde_json::json!({}));
        assert!(spec.static_only() && spec.version.is_none());
        assert!(pin(dir, &spec).unwrap().is_none());
        for bad in ["null", "27", r#""27.x""#, r#""^27.0.0""#, r#""27.0.0-alpha.01""#, r#""26.0.0""#] {
            let spec = site(dir, serde_json::json!({"forkrail": {"buildNode": serde_json::from_str::<Value>(bad).unwrap()}}));
            assert!(pin(dir, &spec).is_err(), "{bad}");
        }
        for bad in ["npm@11.0.0", "npm@12.x", "npm@latest"] {
            let spec = site(dir, serde_json::json!({"forkrail": {"buildNode": "27.0.0-alpha.1"}, "packageManager": bad}));
            assert!(pin(dir, &spec).is_err(), "{bad}");
        }
        // The very same engine range is still checked for a site with a function.
        std::fs::create_dir(dir.join("api")).unwrap();
        std::fs::write(dir.join("api/hello.js"), "export default () => {}").unwrap();
        assert!(vercel::read(dir).unwrap_err().to_string().contains("engines.node"));
    }

    #[test]
    fn native_modules_are_kept_apart_by_the_full_pin() {
        let tmp = TempDir::new("cache-node").unwrap();
        let dir = tmp.path();
        site(dir, serde_json::json!({}));
        let default = cache::plan(dir).unwrap();
        let pinned = |version| {
            site(dir, serde_json::json!({"forkrail": {"buildNode": version}}));
            cache::plan(dir).unwrap()
        };
        let first = pinned("27.0.0-alpha.1");
        let second = pinned("27.0.0-alpha.2");
        let archive = first.manifest("builder", vec![]);
        assert!(first.accepts(&archive, "builder").is_ok());
        assert!(second.accepts(&archive, "builder").is_err());
        assert!(default.accepts(&archive, "builder").is_err());
        assert!(first.accepts(&default.manifest("builder", vec![]), "builder").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_selected_pair_runs_both_commands_and_an_unavailable_pin_never_falls_back() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("pin-node").unwrap();
        let dir = tmp.path();
        let bin = dir.join("tools with spaces");
        std::fs::create_dir(&bin).unwrap();
        let tool = |name: &str, version: &str| {
            let file = bin.join(name);
            std::fs::write(&file, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let commands = serde_json::json!({
            "installCommand": "node --version > install && npm --version >> install",
            "buildCommand": "mkdir dist && node --version > dist/index.html && npm --version >> dist/index.html"
        });
        std::fs::write(dir.join("vercel.json"), commands.to_string()).unwrap();
        let spec = site(dir, serde_json::json!({"forkrail": {"buildNode": "27.0.0-alpha.1.2"}, "packageManager": "npm@12.1.0"}));
        let pin = pin(dir, &spec).unwrap().unwrap();
        let mut env = BTreeMap::new();
        let mut select = || pin.select(Some(bin.as_os_str()), &mut env, &Terminal);
        assert!(select().unwrap_err().to_string().contains("node is unavailable"));
        for wrong in ["v27.0.0-alpha.1.1", "v27.0.0", "v24.0.0"] {
            tool("node", wrong);
            assert!(select().unwrap_err().to_string().contains("27.0.0-alpha.1.2 requested"));
        }
        tool("node", "v27.0.0-alpha.1.2");
        assert!(select().unwrap_err().to_string().contains("npm is unavailable"));
        for wrong in ["11.0.0", "12.1.1", "12.1.0-beta.1"] {
            tool("npm", wrong);
            assert!(select().unwrap_err().to_string().contains("npm 12.1.0 requested"));
        }
        tool("npm", "12.1.0");
        select().unwrap();
        spec.framework.unwrap().build(dir, crate::framework::Install::Always, &env, &Terminal).unwrap();
        for file in ["install", "dist/index.html"] {
            assert_eq!(std::fs::read_to_string(dir.join(file)).unwrap(), "v27.0.0-alpha.1.2\n12.1.0\n");
        }
    }
}
