//! A Node app's module pack: one file of the package with the app's modules and where each
//! `require` leads, so that a cold start doesn't look for and open thousands of files. The build
//! makes it (the CLI's modulepack.rs), and module-pack.cjs answers `require` from it.
//!
//! That's loaded before anything else in the app's process: what a project preloads itself with
//! `NODE_OPTIONS` (tracing, TypeScript) may change how modules load, and has to find the pack's
//! part in place, as it would find Node's own. So it goes first in `NODE_OPTIONS`, and takes
//! itself out of it before the app can read it.
//!
//! It's a copy of files the package has, so an app can always start without it, and one that ends
//! before it listens is started again that way at once: whatever ended it, the pack isn't the
//! reason a second time. `FORKRAIL_MODULE_PACK=0` in the project's env vars leaves it unread.

use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use forkrail_common::MODULE_PACK_FILE;

/// What answers `require` from it.
const READER_JS: &str = include_str!("module-pack.cjs");
/// Where that finds it.
const FILE_ENV: &str = "FORKRAIL_MODULE_PACK_FILE";
/// An app that took longer than this to fail isn't started again at once: two such starts don't
/// fit in the time Lambda gives a new environment.
const SOON: Duration = Duration::from_secs(4);

/// The app was given the pack as it last started.
static GIVEN: AtomicBool = AtomicBool::new(false);
/// It didn't start with it: it's started without from then on.
static WITHOUT: AtomicBool = AtomicBool::new(false);
/// And worth starting again now.
static AGAIN: AtomicBool = AtomicBool::new(false);

/// The env vars the app in `app` (the package's `app/`) starts with when its package has a pack.
/// `scratch` is the runtime's own folder.
pub fn node_env(app: &Path, scratch: &Path) -> std::io::Result<Vec<(&'static str, String)>> {
    let setting = crate::userenv::var("FORKRAIL_MODULE_PACK");
    let pack = pack_of(app, setting.as_deref()).filter(|_| !WITHOUT.load(Ordering::Relaxed));
    GIVEN.store(pack.is_some(), Ordering::Relaxed);
    let Some(pack) = pack else { return Ok(Vec::new()) };
    let reader = scratch.join("module-pack.cjs");
    std::fs::write(&reader, READER_JS)?;
    // As Node will name it, so that it knows itself in NODE_OPTIONS.
    let options = options_with(&reader.canonicalize()?, crate::userenv::var("NODE_OPTIONS").as_deref());
    Ok(vec![(FILE_ENV, pack.to_string_lossy().into_owned()), ("NODE_OPTIONS", options)])
}

/// The pack beside `app`, unless the project's `setting` says not to read it.
fn pack_of(app: &Path, setting: Option<&str>) -> Option<PathBuf> {
    if setting.is_some_and(|s| s.trim() == "0") {
        return None;
    }
    Some(app.parent()?.join(MODULE_PACK_FILE)).filter(|pack| pack.is_file())
}

/// The project's `NODE_OPTIONS` with `reader` loaded before all they load. The reader looks for
/// this beginning, to take it off again.
fn options_with(reader: &Path, own: Option<&str>) -> String {
    format!("--require={} {}", reader.display(), own.unwrap_or("")).trim_end().to_owned()
}

/// The app didn't start, and ended after `took` with `status` (None when it's still running).
pub fn failed_to_start(status: Option<ExitStatus>, took: Duration) {
    if GIVEN.load(Ordering::Relaxed) && ended_by_itself(status) {
        WITHOUT.store(true, Ordering::Relaxed);
        AGAIN.store(took < SOON, Ordering::Relaxed);
    }
}

/// Not still running, and not killed from outside (out of memory).
fn ended_by_itself(status: Option<ExitStatus>) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.is_some_and(|status| !matches!(status.signal(), Some(libc::SIGKILL | libc::SIGTERM)))
}

/// Whether to start the app again now, once.
pub fn again() -> bool {
    AGAIN.swap(false, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn given_when_the_package_has_one() {
        let task = std::env::temp_dir().join(format!("forkrail-pack-{}", forkrail_common::random_hex(6)));
        let app = task.join("app");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(pack_of(&app, None), None);
        let pack = task.join("modules.pack");
        std::fs::write(&pack, "x").unwrap();
        assert_eq!(pack_of(&app, None), Some(pack.clone()));
        assert_eq!(pack_of(&app, Some("1")), Some(pack));
        assert_eq!(pack_of(&app, Some(" 0")), None);
        std::fs::remove_dir_all(&task).unwrap();
    }

    #[test]
    fn its_reader_is_loaded_before_the_project_s_preloads() {
        let reader = Path::new("/tmp/forkrail-1/module-pack.cjs");
        assert_eq!(options_with(reader, None), "--require=/tmp/forkrail-1/module-pack.cjs");
        assert_eq!(options_with(reader, Some("--require dd-trace/init")), "--require=/tmp/forkrail-1/module-pack.cjs --require dd-trace/init");
    }

    #[test]
    fn what_ends_an_app_by_itself() {
        for (raw, own) in [(0, true), (1 << 8, true), (libc::SIGSEGV, true), (libc::SIGKILL, false), (libc::SIGTERM, false)] {
            assert_eq!(ended_by_itself(Some(ExitStatus::from_raw(raw))), own, "{raw}");
        }
        assert!(!ended_by_itself(None));
    }
}
