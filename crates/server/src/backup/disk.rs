//! Projects' disks in a backup, and the server's Postgres. What's on a disk is read as a tar, by this program run as the disk's
//! own user (`disk-out`, which the helper starts: an app may have put anything there), and cut into
//! pieces where its content says, not at every so many bytes: a file that's added or changed changes
//! the pieces around it and no others, so a night sends only those. A piece is kept as a store's file
//! is, under a name made of its content.
//!
//! SQLite databases are copied with SQLite, as they were at one moment; any other file as it's read.
//! Postgres makes a copy of itself, in a tar too (`pg_basebackup`), which is cut and kept the same way.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::{CString, OsString};
use std::fs::{File, FileTimes};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use forkrail_common::boxes::{Answer, Job, MAX_FRAME, MAX_LINE, SOCKET};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::FILES;
use super::bucket::Bucket;
use super::seal::{Recovery, held};

/// The shortest and the longest piece, and how many bits of the hash say that one ends: half of them
/// are over 1.7 MB.
const LEAST: usize = 1 << 20;
const MOST: usize = 4 << 20;
const BITS: u32 = 20;
/// Pieces sent or fetched at the same time, all of them in memory.
const AT_ONCE: usize = 3;
/// What the server's disk must have left beside the copy of a database.
const KEPT: u64 = 2 << 30;
const SQLITE: &[u8] = b"SQLite format 3\0";
/// Files beside a database that belong to it.
const BESIDE: [&str; 3] = ["-journal", "-wal", "-shm"];

/// What a set has beside the store's files.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Folders {
    pub disks: Vec<Kept>,
    pub postgres: Option<Kept>,
}

impl Folders {
    pub fn all(&self) -> impl Iterator<Item = &Kept> {
        self.disks.iter().chain(&self.postgres)
    }

    /// Their pieces, by the objects' names, with their sizes.
    pub fn pieces(&self) -> impl Iterator<Item = (String, u64)> {
        self.all().flat_map(|k| k.pieces.iter().cloned())
    }
}

/// A disk in a set, or Postgres's data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    pub name: String,
    pub gb: u32,
    /// The tar's size.
    pub bytes: u64,
    /// In order, with the size of what's in each object.
    pub pieces: Vec<(String, u64)>,
}

/// Keep in the bucket what the helper gives for `job`: how it's put together again, and what was
/// sent. `there` is what the bucket has, by the objects' names, with their sizes.
pub async fn keep(bucket: &Bucket, recovery: &Recovery, there: &mut BTreeMap<String, u64>, job: Job) -> Result<(Kept, u64)> {
    let mut helper = Helper::ask(&job).await?;
    let (mut kept, mut sent, mut cut) = (Kept::default(), 0, 0);
    let (mut cutter, mut sending) = (Cutter::default(), tokio::task::JoinSet::new());
    let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
    let mut ended = false;
    while !ended {
        let frame = helper.frame().await?;
        ended = frame.is_empty();
        kept.bytes += frame.len() as u64;
        let mut pieces = cutter.all(&frame);
        if ended {
            pieces.extend(cutter.last());
        }
        for piece in pieces {
            cut += piece.len() as u64;
            let id = recovery.name_of(&piece);
            kept.pieces.push((id.clone(), 0));
            let object = format!("{FILES}{id}");
            if let Some(size) = there.get(&object) {
                sizes.insert(id, held(*size));
            } else if sizes.insert(id.clone(), 0).is_none() {
                while sending.len() >= AT_ONCE {
                    done(&mut sending, &mut sizes, &mut sent).await?;
                }
                let (bucket, recovery) = (bucket.clone(), recovery.clone());
                sending.spawn(async move {
                    let small = tokio::task::spawn_blocking(move || zstd::bulk::compress(&piece, 3)).await??;
                    let size = small.len() as u64;
                    let sent = bucket.put(&object, &recovery, move |out| Ok(out.write_all(&small)?)).await?;
                    anyhow::Ok((id, size, sent))
                });
            }
        }
    }
    helper.answer().await?;
    if cut != kept.bytes {
        bail!("{cut} of {} bytes were cut into pieces", kept.bytes);
    }
    while !sending.is_empty() {
        done(&mut sending, &mut sizes, &mut sent).await?;
    }
    for (id, size) in &mut kept.pieces {
        *size = sizes[id];
        there.insert(format!("{FILES}{id}"), super::seal::sealed(*size));
    }
    Ok((kept, sent))
}

async fn done(sending: &mut tokio::task::JoinSet<Result<(String, u64, u64)>>, sizes: &mut BTreeMap<String, u64>, sent: &mut u64) -> Result<()> {
    if let Some(done) = sending.join_next().await {
        let (id, size, bytes) = done??;
        sizes.insert(id, size);
        *sent += bytes;
    }
    Ok(())
}

/// Give the helper for `job` what was kept: a new disk, or Postgres's data, which waits beside what's
/// in use.
pub async fn bring_back(bucket: &Bucket, recovery: &Recovery, job: Job, kept: Kept) -> Result<()> {
    let mut helper = Helper::ask(&job).await?;
    let mut names = kept.pieces.into_iter();
    let (mut coming, mut came) = (VecDeque::new(), 0);
    loop {
        while coming.len() < AT_ONCE
            && let Some((id, _)) = names.next()
        {
            let (bucket, recovery) = (bucket.clone(), recovery.clone());
            coming.push_back(tokio::spawn(async move {
                bucket
                    .get(&format!("{FILES}{id}"), &recovery, |from| {
                        let mut small = Vec::new();
                        from.read_to_end(&mut small)?;
                        Ok(zstd::bulk::decompress(&small, MOST)?)
                    })
                    .await
            }));
        }
        let Some(next) = coming.pop_front() else { break };
        for frame in next.await??.chunks(MAX_FRAME) {
            helper.send(frame).await?;
            came += frame.len() as u64;
        }
    }
    helper.send(&[]).await?;
    helper.answer().await?;
    if came != kept.bytes {
        bail!("its pieces have {came} bytes instead of {}", kept.bytes);
    }
    Ok(())
}

/// A job for the helper with more to it than a line each way.
struct Helper(BufReader<UnixStream>);

impl Helper {
    async fn ask(job: &Job) -> Result<Self> {
        let mut stream = UnixStream::connect(SOCKET).await.context("the helper")?;
        let mut line = serde_json::to_vec(job)?;
        line.push(b'\n');
        stream.write_all(&line).await?;
        Ok(Self(BufReader::new(stream)))
    }

    /// The next frame; an empty one is the last.
    async fn frame(&mut self) -> Result<Vec<u8>> {
        let size = self.0.read_u32().await.context("the helper stopped")? as usize;
        if size > MAX_FRAME {
            bail!("the helper sent a frame longer than one can be");
        }
        let mut frame = vec![0; size];
        self.0.read_exact(&mut frame).await.context("the helper stopped")?;
        Ok(frame)
    }

    async fn send(&mut self, frame: &[u8]) -> Result<()> {
        self.0.write_u32(frame.len() as u32).await?;
        Ok(self.0.write_all(frame).await?)
    }

    async fn answer(mut self) -> Result<()> {
        let mut line = String::new();
        (&mut self.0).take(MAX_LINE as u64).read_line(&mut line).await?;
        let answer: Answer = serde_json::from_str(&line).context("the helper stopped")?;
        if answer.ok { Ok(()) } else { Err(anyhow!("{}", answer.error)) }
    }
}

/// Random numbers, the same for ever: other ones would cut elsewhere, and send every disk again.
const GEAR: [u64; 256] = {
    let (mut gear, mut state, mut i) = ([0; 256], 0u64, 0);
    while i < 256 {
        // SplitMix64.
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (state ^ state >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        gear[i] = z ^ z >> 31;
        i += 1;
    }
    gear
};

/// Cuts what comes into pieces. Whether one ends at a byte depends on the 64 before it alone.
#[derive(Default)]
struct Cutter {
    piece: Vec<u8>,
    hash: u64,
}

impl Cutter {
    /// The pieces that end in `data`. What's left of it belongs to the next.
    fn all(&mut self, mut data: &[u8]) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| self.cut(&mut data)).collect()
    }

    /// What's left at the end.
    fn last(&mut self) -> Option<Vec<u8>> {
        Some(std::mem::take(&mut self.piece)).filter(|last| !last.is_empty())
    }

    /// The next piece, if it ends in `data`, of which it leaves the rest.
    fn cut(&mut self, data: &mut &[u8]) -> Option<Vec<u8>> {
        let had = self.piece.len();
        for (i, byte) in data.iter().enumerate() {
            self.hash = (self.hash << 1).wrapping_add(GEAR[usize::from(*byte)]);
            let len = had + i + 1;
            if len == MOST || len >= LEAST && self.hash >> (64 - BITS) == 0 {
                let (end, rest) = data.split_at(i + 1);
                self.piece.extend_from_slice(end);
                (*data, self.hash) = (rest, 0);
                return Some(std::mem::take(&mut self.piece));
            }
        }
        self.piece.extend_from_slice(data);
        *data = &[];
        None
    }
}

/// `forkrail-server disk-out`: all that's in the folder `from`, in the order of its names.
pub fn write_out(from: &Path, out: impl Write) -> Result<()> {
    let mut tar = tar::Builder::new(io::BufWriter::with_capacity(MAX_FRAME, out));
    folder(&mut tar, from, Path::new(""))?;
    Ok(tar.into_inner()?.flush()?)
}

/// An app goes on while it's read: what's gone by the time it's looked at isn't there.
fn there<T>(found: io::Result<T>, path: &Path) -> Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

fn folder<W: Write>(tar: &mut tar::Builder<W>, root: &Path, at: &Path) -> Result<()> {
    let path = root.join(at);
    let Some(entries) = there(std::fs::read_dir(&path), &path)? else { return Ok(()) };
    let mut names: Vec<OsString> = entries.map(|e| Ok(e?.file_name())).collect::<io::Result<_>>().with_context(|| path.display().to_string())?;
    names.sort();
    // Databases that SQLite copied, which come before what belongs to them.
    let mut copied = HashSet::new();
    for name in names {
        let (at, path) = (at.join(&name), path.join(&name));
        let Some(about) = there(path.symlink_metadata(), &path)? else { continue };
        let kind = about.file_type();
        if kind.is_file() && belongs(&name).is_some_and(|database| copied.contains(database)) {
            continue;
        }
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&about);
        // All of it is one user's, whose number is another on another server.
        header.set_uid(0);
        header.set_gid(0);
        if kind.is_dir() {
            header.set_size(0);
            tar.append_data(&mut header, &at, io::empty())?;
            folder(tar, root, &at)?;
        } else if kind.is_symlink() {
            let Some(to) = there(path.read_link(), &path)? else { continue };
            header.set_size(0);
            tar.append_link(&mut header, &at, to)?;
        } else if kind.is_file() {
            let Some(mut file) = there(File::open(&path), &path)? else { continue };
            let mut copy = None;
            if is_database(&mut file)? {
                // Closed first: closing it later would let go of SQLite's own locks on it.
                drop(file);
                copy = copy_of(&path).inspect_err(|e| eprintln!("{} is kept as it's read, since SQLite couldn't copy it: {e:#}", at.display())).ok();
                if copy.is_some() {
                    copied.insert(name.as_bytes().to_vec());
                }
                file = match &copy {
                    Some(copy) => File::open(copy)?,
                    None => match there(File::open(&path), &path)? {
                        Some(file) => file,
                        None => continue,
                    },
                };
            }
            let size = file.metadata()?.len();
            header.set_size(size);
            // As long as was said, whatever the app does to it meanwhile.
            tar.append_data(&mut header, &at, file.take(size).chain(io::repeat(0)).take(size)).with_context(|| path.display().to_string())?;
            if let Some(copy) = copy {
                std::fs::remove_file(copy)?;
            }
        }
        // Sockets and pipes are made by who uses them.
    }
    Ok(())
}

/// The database that a file belongs to, by their names.
fn belongs(name: &OsString) -> Option<&[u8]> {
    BESIDE.iter().find_map(|end| name.as_bytes().strip_suffix(end.as_bytes()))
}

fn is_database(file: &mut File) -> Result<bool> {
    let mut head = Vec::new();
    Read::by_ref(file).take(SQLITE.len() as u64).read_to_end(&mut head)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(head == SQLITE)
}

/// A copy of the database at `path`, on the server's disk.
fn copy_of(path: &Path) -> Result<PathBuf> {
    let copy = std::env::temp_dir().join(format!("forkrail-copy-{}.db", std::process::id()));
    let beside = |path: &Path| BESIDE.map(|end| PathBuf::from(OsString::from_vec([path.as_os_str().as_bytes(), end.as_bytes()].concat())));
    let clear = || beside(&copy).iter().chain([&copy]).for_each(|f| drop(std::fs::remove_file(f)));
    clear();
    let size: u64 = beside(path).iter().map(PathBuf::as_path).chain([path]).filter_map(|f| Some(f.metadata().ok()?.len())).sum();
    if free(&std::env::temp_dir())? < size + KEPT {
        bail!("the server's disk has no room for a copy");
    }
    let made = forkrail_local::copy_database(path, &copy);
    if made.is_err() {
        clear();
    }
    made?;
    Ok(copy)
}

fn free(folder: &Path) -> Result<u64> {
    let path = CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: all zeros is a valid `statvfs`, and it and the path outlive the call.
    let (got, stat) = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &raw mut stat), stat)
    };
    if got != 0 {
        return Err(io::Error::last_os_error()).with_context(|| folder.display().to_string());
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// `forkrail-server disk-in`: such a tar into the empty folder `to`.
pub fn read_in(from: impl Read, to: &Path) -> Result<()> {
    let mut tar = tar::Archive::new(from);
    let mut folders = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let at = entry.path()?.into_owned();
        // Postgres writes some as `./pg_wal/…`.
        let at: PathBuf = at.components().filter(|c| *c != Component::CurDir).collect();
        if !at.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("{} isn't in the disk", at.display());
        }
        if at.as_os_str().is_empty() {
            continue;
        }
        let path = to.join(&at);
        let (mode, time) = (entry.header().mode()? & 0o777, UNIX_EPOCH + Duration::from_secs(entry.header().mtime()?));
        let made = match entry.header().entry_type() {
            tar::EntryType::Directory => {
                // Its own come last: one that may not be written couldn't be filled.
                folders.push((path.clone(), mode, time));
                std::fs::create_dir(&path)
            }
            tar::EntryType::Symlink => match entry.link_name()? {
                Some(name) => std::os::unix::fs::symlink(name, &path).and_then(|()| link_time(&path, entry.header().mtime()?)),
                None => Ok(()),
            },
            tar::EntryType::Regular => file(&mut entry, &path, mode, time),
            _ => Ok(()),
        };
        made.with_context(|| at.display().to_string())?;
    }
    for (path, mode, time) in folders.into_iter().rev() {
        let folder = File::open(&path)?;
        folder.set_times(FileTimes::new().set_modified(time))?;
        folder.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Set when a link itself was made, not what it leads to.
fn link_time(link: &Path, secs: u64) -> io::Result<()> {
    let link = CString::new(link.as_os_str().as_bytes())?;
    let time = libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: 0 };
    // SAFETY: both pointers are to values that outlive the call, the path's ending in a zero byte.
    match unsafe { libc::utimensat(libc::AT_FDCWD, link.as_ptr(), [time, time].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn file(from: &mut impl Read, path: &Path, mode: u32, time: std::time::SystemTime) -> io::Result<()> {
    let mut to = File::create_new(path)?;
    let (mut size, mut block) = (0, vec![0; 64 << 10]);
    loop {
        let read = from.read(&mut block)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        // Holes stay holes: some databases are files far larger than what's in them.
        if block[..read].iter().all(|b| *b == 0) {
            to.seek(SeekFrom::Current(read as i64))?;
        } else {
            to.write_all(&block[..read])?;
        }
    }
    to.set_len(size)?;
    to.set_times(FileTimes::new().set_modified(time))?;
    to.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(content: &[u8]) -> Vec<Vec<u8>> {
        let (mut cutter, mut pieces) = (Cutter::default(), Vec::new());
        for frame in content.chunks(100_000) {
            pieces.extend(cutter.all(frame));
        }
        pieces.extend(cutter.last());
        pieces
    }

    fn noise(len: usize, mut seed: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (seed >> 33) as u8
            })
            .collect()
    }

    #[test]
    fn a_change_changes_the_pieces_around_it() {
        let content = noise(24 << 20, 7);
        let before = pieces(&content);
        assert!(before.concat() == content && (6..=24).contains(&before.len()), "{}", before.len());
        assert!(before[..before.len() - 1].iter().all(|p| (LEAST..=MOST).contains(&p.len())));
        // Some bytes more near the start.
        let mut longer = content.clone();
        longer.splice(3_000_000..3_000_000, noise(5000, 9));
        let after = pieces(&longer);
        let new = after.iter().filter(|p| !before.contains(p)).count();
        assert!(after.concat() == longer && new <= 3, "{new} of {}", after.len());
    }

    #[test]
    fn names_as_postgres_writes_them() {
        let dir = std::env::temp_dir().join(format!("forkrail-pg-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tar_of = |names: &[&str]| {
            let mut tar = tar::Builder::new(Vec::new());
            for name in names {
                let mut header = tar::Header::new_ustar();
                header.as_ustar_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
                header.set_entry_type(if name.ends_with('/') { tar::EntryType::Directory } else { tar::EntryType::Regular });
                header.set_mode(0o700);
                header.set_size(0);
                header.set_cksum();
                tar.append(&header, io::empty()).unwrap();
            }
            tar.into_inner().unwrap()
        };
        read_in(&tar_of(&["./", "pg_wal/", "./pg_wal/summaries/", "PG_VERSION"])[..], &dir).unwrap();
        assert!(dir.join("pg_wal/summaries").is_dir() && dir.join("PG_VERSION").is_file());
        for outside in ["../x", "/x", "a/../../x"] {
            assert!(read_in(&tar_of(&[outside])[..], &dir).is_err(), "{outside}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_was_on_a_disk_is_on_it_again() {
        let dir = std::env::temp_dir().join(format!("forkrail-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (from, to) = (dir.join("from"), dir.join("to"));
        std::fs::create_dir_all(from.join("uploads/2026")).unwrap();
        std::fs::create_dir(&to).unwrap();
        let long = "a-name-that-is-long-enough-to-need-more-room-than-a-tars-header-has-".repeat(3);
        std::fs::write(from.join("uploads/2026").join(&long), "a picture").unwrap();
        std::fs::write(from.join(std::ffi::OsStr::from_bytes(b"not\xfftext")), "").unwrap();
        std::fs::write(from.join("notes-wal"), "no database's").unwrap();
        std::fs::set_permissions(from.join("notes-wal"), std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink("uploads/2026", from.join("latest")).unwrap();
        link_time(&from.join("latest"), 1_700_000_000).unwrap();
        // One with a hole in it.
        File::create(from.join("sparse")).unwrap().set_len(50 << 20).unwrap();
        // A folder that may not be written.
        std::fs::set_permissions(from.join("uploads/2026"), std::fs::Permissions::from_mode(0o555)).unwrap();

        let mut tar = Vec::new();
        write_out(&from, &mut tar).unwrap();
        read_in(&tar[..], &to).unwrap();
        assert_eq!(std::fs::read(to.join("uploads/2026").join(&long)).unwrap(), b"a picture");
        assert!(to.join(std::ffi::OsStr::from_bytes(b"not\xfftext")).exists());
        assert_eq!(to.join("notes-wal").metadata().unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(to.join("latest").read_link().unwrap(), Path::new("uploads/2026"));
        let sparse = to.join("sparse").metadata().unwrap();
        assert_eq!((sparse.len(), std::os::unix::fs::MetadataExt::blocks(&sparse)), (50 << 20, 0));
        assert_eq!(to.join("uploads/2026").metadata().unwrap().permissions().mode() & 0o777, 0o555);
        assert_eq!(to.join("notes-wal").metadata().unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs(), from.join("notes-wal").metadata().unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs());
        // The same again is the same tar.
        let mut again = Vec::new();
        write_out(&to, &mut again).unwrap();
        assert!(again == tar);
        for path in [&from, &to] {
            std::fs::set_permissions(path.join("uploads/2026"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
