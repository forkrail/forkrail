//! A package's zip, unpacked for the boxes to run. What's in it was written by a build, which runs
//! code nobody here chose: no name in it leads out of its folder, and it can't fill the disk.

use std::collections::HashSet;
use std::io::{Read, Seek};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// The most a package may be, unpacked. Lambda's own limit is 250 MB.
const MAX_BYTES: u64 = 4 << 30;
const MAX_FILES: usize = 500_000;
const MAX_LINK: u64 = 4096;

/// Unpack `zips`, each over the ones before it, into `folder`, which must be new and nobody else's.
pub fn unzip<Z: Read + Seek>(zips: impl IntoIterator<Item = Z>, folder: &Path) -> Result<(), String> {
    unzip_within(zips, folder, MAX_BYTES)
}

fn unzip_within<Z: Read + Seek>(zips: impl IntoIterator<Item = Z>, folder: &Path, max: u64) -> Result<(), String> {
    let mut unpacking = Unpacking { folder, left: max, links: HashSet::new(), made: HashSet::new() };
    for zip in zips {
        unpacking.add(zip)?;
    }
    for dir in &unpacking.made {
        std::fs::set_permissions(folder.join(dir), std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

struct Unpacking<'a> {
    folder: &'a Path,
    /// Bytes it may still write.
    left: u64,
    links: HashSet<PathBuf>,
    made: HashSet<PathBuf>,
}

impl Unpacking<'_> {
    fn add(&mut self, zip: impl Read + Seek) -> Result<(), String> {
        let Self { folder, left, links, made } = self;
        let mut archive = zip::ZipArchive::new(zip).map_err(|e| format!("the package isn't a zip: {e}"))?;
        if archive.len() > MAX_FILES {
            return Err(format!("the package has {} files: {MAX_FILES} is the most", archive.len()));
        }
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("the package can't be read: {e}"))?;
            let name = entry.name().map_err(|e| format!("the package can't be read: {e}"))?.into_owned();
            let failed = |e: std::io::Error| format!("{name}: {e}");
            let path = Path::new(&name);
            if name.contains(['\0', '\\']) || !path.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) {
                return Err(format!("{name:?} isn't a name a package may have"));
            }
            let path: PathBuf = path.components().filter(|c| matches!(c, Component::Normal(_))).collect();
            if path.as_os_str().is_empty() {
                continue;
            }
            // Nothing is ever written through a link that came in a zip.
            if path.ancestors().any(|a| links.contains(a)) {
                return Err(format!("{name:?} leads through a link"));
            }
            let to = folder.join(&path);
            let dir = if entry.is_dir() { Some(path.as_path()) } else { path.parent() };
            if let Some(dir) = dir.filter(|d| !made.contains(*d)) {
                std::fs::create_dir_all(folder.join(dir)).map_err(failed)?;
                made.extend(dir.ancestors().map(Path::to_owned));
            }
            if entry.is_dir() {
                continue;
            }
            if entry.is_symlink() {
                let mut target = String::new();
                entry.by_ref().take(MAX_LINK).read_to_string(&mut target).map_err(failed)?;
                // Where it leads is only looked up inside a box.
                std::os::unix::fs::symlink(&target, &to).map_err(failed)?;
                links.insert(path);
                continue;
            }
            // One that's there came with a zip before this one.
            match std::fs::remove_file(&to) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
                _ => {}
            }
            let mode = if entry.unix_mode().is_some_and(|m| m & 0o111 != 0) { 0o755 } else { 0o644 };
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&to).map_err(failed)?;
            // What's really in it: the size a zip says can be anything.
            let wrote = std::io::copy(&mut entry.take(*left + 1), &mut file).map_err(failed)?;
            *left = left.checked_sub(wrote).ok_or("the package is too big, unpacked")?;
            // Whatever the umask took off.
            file.set_permissions(std::fs::Permissions::from_mode(mode)).map_err(failed)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    enum Entry<'a> {
        File(&'a str, &'a [u8], u32),
        Link(&'a str, &'a str),
    }

    fn unpacked(test: &str, entries: &[Entry<'_>], max: u64) -> Result<PathBuf, String> {
        all_unpacked(test, &[entries], max)
    }

    fn zipped(entries: &[Entry<'_>]) -> Cursor<Vec<u8>> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for entry in entries {
            match entry {
                Entry::File(name, body, mode) => {
                    zip.start_file(*name, SimpleFileOptions::default().unix_permissions(*mode)).unwrap();
                    zip.write_all(body).unwrap();
                }
                Entry::Link(name, target) => zip.add_symlink(*name, *target, SimpleFileOptions::default()).unwrap(),
            }
        }
        zip.finish().unwrap()
    }

    fn all_unpacked(test: &str, zips: &[&[Entry<'_>]], max: u64) -> Result<PathBuf, String> {
        let folder = std::env::temp_dir().join(format!("forkrail-unzip-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir(&folder).unwrap();
        unzip_within(zips.iter().map(|z| zipped(z)), &folder, max).map(|()| folder)
    }

    #[test]
    fn files_links_and_rights_are_as_they_were() {
        let folder = unpacked("whole", &[Entry::File("a/b/run", b"x", 0o4755), Entry::File("a/data", b"yy", 0o600), Entry::Link("a/link", "../../../etc/passwd")], 3).unwrap();
        let mode = |name: &str| std::fs::symlink_metadata(folder.join(name)).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode("a/b/run"), mode("a/data"), mode("a/b"), mode(".")), (0o755, 0o644, 0o755, 0o755));
        assert_eq!(std::fs::read_link(folder.join("a/link")).unwrap(), Path::new("../../../etc/passwd"));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_later_zip_goes_over_an_earlier_one() {
        let folder = all_unpacked("over", &[&[Entry::File("a", b"one", 0o644), Entry::File("b/c", b"c", 0o644)], &[Entry::File("a", b"two", 0o755)]], 100).unwrap();
        assert_eq!((std::fs::read(folder.join("a")).unwrap(), std::fs::read(folder.join("b/c")).unwrap()), (b"two".to_vec(), b"c".to_vec()));
        std::fs::remove_dir_all(folder).unwrap();
        let through = all_unpacked("over-link", &[&[Entry::Link("a", "/tmp")], &[Entry::File("a/out", b"x", 0o644)]], 100);
        assert!(through.is_err());
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("forkrail-unzip-over-link-{}", std::process::id())));
    }

    #[test]
    fn nothing_is_written_outside_the_folder() {
        for (test, entries) in [
            ("up", &[Entry::File("../out", b"x", 0o644)][..]),
            ("up-inside", &[Entry::File("a/../../out", b"x", 0o644)]),
            ("root", &[Entry::File("/tmp/out", b"x", 0o644)]),
            ("through-a-link", &[Entry::Link("a", "/tmp"), Entry::File("a/out", b"x", 0o644)]),
            ("over-a-link", &[Entry::Link("a", "/tmp/out"), Entry::File("./a", b"x", 0o644)]),
            ("link-through-a-link", &[Entry::Link("a", "/tmp"), Entry::Link("a/out", "x")]),
            ("too-big", &[Entry::File("a", b"xxx", 0o644), Entry::File("b", b"x", 0o644)]),
        ] {
            assert!(unpacked(test, entries, 3).is_err(), "{test}");
            let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("forkrail-unzip-{test}-{}", std::process::id())));
        }
    }
}
