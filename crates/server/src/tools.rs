//! What some apps are built with or run on, and most aren't: Node 22, Python 3.12 and 3.14, Go,
//! Rust, Bun, a C compiler. The install leaves them out; each is fetched once, when the first build
//! runs it, and is there for every build and app after that.
//!
//! - A build runs a tool by its name. What it finds is a script (`deploy/server/base.py`) that asks
//!   for the tool here when it isn't there yet (`builds.rs`), waits, and starts it.
//! - Each is a pack beside the release (`deploy/server/tools.py`). Which ones there are, and what
//!   each must be to the byte, came with the release (`tools.json`): a pack that isn't that is
//!   never unpacked.
//! - It's unpacked into a folder named by what's in it, and `<name>` is a link to that: a newer
//!   release's takes its place while boxes that run keep theirs.
//!
//! Boxes read the folders and can't write them (the helper mounts them).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use forkrail_cli::fetch::Http;
use forkrail_common::boxes::{Job, Language, SOCKET, ask};
use forkrail_common::hex;
use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// What the release says of its packs.
#[derive(Deserialize)]
struct Release {
    /// The address they are under, or a folder on this server.
    from: String,
    packs: BTreeMap<String, Pack>,
}

#[derive(Deserialize)]
struct Pack {
    file: String,
    sha256: String,
    bytes: u64,
    /// What it is, for people: `Go 1.27.4`.
    shows: String,
}

impl Pack {
    /// Its folder's name, for pack `name`.
    fn folder(&self, name: &str) -> String {
        format!("{name}-{}", self.sha256.get(..16).unwrap_or(&self.sha256))
    }
}

pub struct Tools {
    folder: PathBuf,
    release: Release,
    /// One is fetched at a time; who waits for the same one finds it there.
    fetching: Mutex<()>,
    /// Those a build has been told of: one line in its log is enough.
    told: std::sync::Mutex<BTreeSet<String>>,
}

impl Tools {
    /// As the release's `list` says, kept in `folder`; from `from` when it's set, in place of where
    /// the release has them.
    pub fn open(folder: &Path, list: &Path, from: Option<String>) -> Result<Self> {
        let mut release: Release = match std::fs::read(list) {
            Ok(text) => serde_json::from_slice(&text).with_context(|| format!("reading {}", list.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!(list = %list.display(), "without the release's list, nothing but Node 24 and Python 3.13 builds");
                Release { from: String::new(), packs: BTreeMap::new() }
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", list.display())),
        };
        release.from = from.unwrap_or(release.from);
        Ok(Self { folder: folder.to_owned(), release, fetching: Mutex::new(()), told: std::sync::Mutex::default() })
    }

    /// Bring what this server has to what the release says and to what its functions' `runtimes`
    /// need, and take away what nothing uses. Whether all of it is there.
    pub async fn renew(&self, runtimes: &BTreeSet<String>) -> bool {
        let mut all = true;
        for name in self.release.packs.keys() {
            if std::fs::symlink_metadata(self.folder.join(name)).is_ok()
                && let Err(e) = self.need(name).await
            {
                warn!(tool = name, error = %e, "the older one stays");
                all = false;
            }
        }
        for runtime in runtimes {
            if let Err(e) = self.need_runtime(runtime).await {
                warn!(runtime, error = %e, "functions that need it can't start");
                all = false;
            }
        }
        if let Err(e) = self.tidy().await {
            warn!(error = %format!("{e:#}"), "taking away the tools that nothing uses");
        }
        all
    }

    /// Have tool `name` on this server: at once when it is, else once it's fetched. Or why not, for
    /// who asked.
    pub async fn need(&self, name: &str) -> Result<(), String> {
        let pack = self.release.packs.get(name).ok_or_else(|| format!("this server's forkrail has no {name}"))?;
        if self.has(name, pack) {
            return Ok(());
        }
        let _one = self.fetching.lock().await;
        if self.has(name, pack) {
            return Ok(());
        }
        let started = Instant::now();
        info!(tool = name, mb = pack.bytes >> 20, "fetching what a build asked for");
        // Whatever a fetch that was cut short left.
        let work = self.folder.join(".new");
        let _ = std::fs::remove_dir_all(&work);
        let done = self.fetch(name, pack, &work).await;
        let _ = std::fs::remove_dir_all(&work);
        self.told.lock().unwrap().remove(name);
        done.map_err(|e| {
            warn!(tool = name, error = %format!("{e:#}"), "fetching what a build asked for");
            format!("{} couldn't be fetched: {e:#}", pack.shows)
        })?;
        info!(tool = name, seconds = started.elapsed().as_secs(), "it's there for every build from now on");
        Ok(())
    }

    /// What tool `name` is called, and its download's size in MB, when it has to be fetched first
    /// and nobody has been told so.
    pub fn missing(&self, name: &str) -> Option<(&str, u64)> {
        let pack = self.release.packs.get(name).filter(|pack| !self.has(name, pack))?;
        self.told.lock().unwrap().insert(name.to_owned()).then(|| (pack.shows.as_str(), pack.bytes.div_ceil(1 << 20)))
    }

    /// Have what a deployment's Lambda `runtime` runs on.
    pub async fn need_runtime(&self, runtime: &str) -> Result<(), String> {
        let language = Language::of_runtime(runtime).ok_or_else(|| format!("a server has no {runtime}"))?;
        match language.folder() {
            Some(name) if !language.in_base() => self.need(name).await,
            _ => Ok(()),
        }
    }

    fn has(&self, name: &str, pack: &Pack) -> bool {
        std::fs::read_link(self.folder.join(name)).is_ok_and(|to| to.as_os_str() == pack.folder(name).as_str())
    }

    async fn fetch(&self, name: &str, pack: &Pack, work: &Path) -> Result<()> {
        std::fs::create_dir_all(work).with_context(|| format!("making {}", work.display()))?;
        let from = self.release.from.trim_end_matches('/');
        let file = if from.starts_with('/') {
            Path::new(from).join(&pack.file)
        } else {
            let file = work.join("pack");
            Http::new()?.download(&format!("{from}/{}", pack.file), &[], &file, pack.bytes).await?;
            file
        };
        let (wanted, to, unpacked) = (pack.sha256.clone(), work.join("unpacked"), self.folder.join(pack.folder(name)));
        tokio::task::spawn_blocking(move || {
            unpack(&file, &wanted, &to)?;
            // From a time when it was fetched and not linked to.
            let _ = std::fs::remove_dir_all(&unpacked);
            std::fs::rename(&to, &unpacked).with_context(|| format!("making {}", unpacked.display()))
        })
        .await??;
        // In one step, so that a box never finds none.
        let link = work.join("link");
        std::os::unix::fs::symlink(pack.folder(name), &link)?;
        std::fs::rename(&link, self.folder.join(name))?;
        Ok(())
    }

    /// Remove the folders no link leads to, once the server has started anew since they were
    /// replaced: until then a box may run from one.
    async fn tidy(&self) -> Result<()> {
        let booted = std::fs::read_to_string("/proc/stat")?.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok()).map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)).context("no boot time")?;
        for folder in unused(&self.folder, booted)? {
            // Postgres's has folders of root's in it (`Job::RemoveTool`).
            if let Err(e) = std::fs::remove_dir_all(&folder) {
                let name = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
                ask(SOCKET.as_ref(), &Job::RemoveTool { folder: name }).await.map_err(|why| anyhow!("removing {}: {e}; the helper: {why}", folder.display()))?;
            }
        }
        Ok(())
    }
}

/// The folders in `dir` that are no tool's now, and whose tool's link is older than `booted`.
fn unused(dir: &Path, booted: SystemTime) -> Result<Vec<PathBuf>> {
    let mut unused = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.file_name();
        let Some((tool, _)) = file.to_str().and_then(|n| n.rsplit_once('-')).filter(|_| entry.file_type().is_ok_and(|t| t.is_dir())) else { continue };
        let link = dir.join(tool);
        let kept = match std::fs::read_link(&link) {
            Ok(to) => to.as_os_str() == file || std::fs::symlink_metadata(&link)?.modified()? >= booted,
            Err(_) => false,
        };
        if !kept {
            unused.push(entry.path());
        }
    }
    Ok(unused)
}

/// Unpack `file` into `to` if it's the one `wanted`: read once for its hash, so nothing of another
/// is ever unpacked, and once for what's in it.
fn unpack(file: &Path, wanted: &str, to: &Path) -> Result<()> {
    let open = || std::fs::File::open(file).with_context(|| format!("opening {}", file.display()));
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let (mut from, mut buffer) = (open()?, vec![0; 256 << 10]);
    loop {
        match std::io::Read::read(&mut from, &mut buffer)? {
            0 => break,
            n => hash.update(&buffer[..n]),
        }
    }
    let found = hex(hash.finish().as_ref());
    if found != wanted {
        bail!("it isn't what this release was made with (SHA-256 {found})");
    }
    std::fs::create_dir_all(to)?;
    let mut archive = tar::Archive::new(flate2::bufread::GzDecoder::new(std::io::BufReader::with_capacity(256 << 10, open()?)));
    archive.set_preserve_mtime(false);
    archive.unpack(to).context("unpacking")?;
    // The boxes' users are others than ours, who makes folders for itself.
    std::fs::set_permissions(to, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pack with a program and a link in it, and the list that names it.
    fn release(dir: &Path, text: &str) -> String {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, kind, mode) in [("bin", tar::EntryType::Directory, 0o755), ("bin/go", tar::EntryType::Regular, 0o755)] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(mode);
            let data = if kind == tar::EntryType::Regular { text.as_bytes() } else { b"" };
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, path, data).unwrap();
        }
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        let sha = hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref());
        std::fs::create_dir_all(dir.join("packs")).unwrap();
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        std::fs::write(dir.join("packs/go.tar.gz"), &bytes).unwrap();
        let list = serde_json::json!({"from": dir.join("packs"), "packs": {"go": {"file": "go.tar.gz", "sha256": sha, "bytes": bytes.len(), "shows": "Go 1"}}});
        std::fs::write(dir.join("tools.json"), list.to_string()).unwrap();
        sha
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forkrail-tools-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_tool_is_fetched_once_and_a_newer_one_takes_its_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("once");
        let open = || Tools::open(&dir.join("tools"), &dir.join("tools.json"), None).unwrap();
        let first = release(&dir, "one");
        let tools = open();
        assert_eq!(tools.missing("go"), Some(("Go 1", 1)));
        // Two builds that ask at once.
        let (a, b) = tokio::join!(tools.need("go"), tools.need("go"));
        assert_eq!((a, b), (Ok(()), Ok(())));
        assert_eq!(tools.missing("go"), None);
        let program = dir.join("tools/go/bin/go");
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "one");
        // Every user can read and run it, whatever our own new files are.
        for path in [dir.join("tools/go/"), dir.join("tools/go/bin"), program.clone()] {
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o755, "{}", path.display());
        }
        std::fs::remove_file(dir.join("packs/go.tar.gz")).unwrap();
        assert_eq!(tools.need("go").await, Ok(()), "it's here");

        // The next release's: a server that has it gets the new one, and the old one stays until
        // the server has started again.
        let second = release(&dir, "two");
        let tools = open();
        assert!(tools.renew(&BTreeSet::from(["nodejs24.x".to_owned()])).await);
        assert!(!tools.renew(&BTreeSet::from(["nodejs22.x".to_owned()])).await, "this release has none");
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "two");
        let old = dir.join(format!("tools/go-{}", &first[..16]));
        assert!(old.is_dir() && dir.join(format!("tools/go-{}", &second[..16])).is_dir());
        assert_eq!(unused(&dir.join("tools"), SystemTime::UNIX_EPOCH).unwrap(), Vec::<PathBuf>::new());
        assert_eq!(unused(&dir.join("tools"), SystemTime::now() + Duration::from_secs(60)).unwrap(), [old]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn only_what_the_release_names_is_unpacked() {
        let dir = scratch("only");
        release(&dir, "one");
        let mut bytes = std::fs::read(dir.join("packs/go.tar.gz")).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(dir.join("packs/go.tar.gz"), bytes).unwrap();
        let tools = Tools::open(&dir.join("tools"), &dir.join("tools.json"), None).unwrap();
        assert!(tools.need("go").await.unwrap_err().starts_with("Go 1 couldn't be fetched: it isn't what this release was made with"));
        assert!(std::fs::read_dir(dir.join("tools")).unwrap().next().is_none(), "nothing of it stays");
        assert_eq!(tools.need("../../etc").await, Err("this server's forkrail has no ../../etc".into()));
        // A server from before there was a list.
        let none = Tools::open(&dir.join("tools"), &dir.join("no.json"), None).unwrap();
        assert!(none.need("go").await.is_err());
        assert_eq!(none.need_runtime("nodejs24.x").await, Ok(()));
        assert!(none.need_runtime("nodejs22.x").await.is_err() && none.need_runtime("ruby3.4").await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
