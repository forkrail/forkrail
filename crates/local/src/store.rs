//! Where everything is kept: one SQLite file for what's small and what's asked for by name or
//! order, and a folder for the objects too big for it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{Connection, Transaction};

use crate::lambda::{self, Functions};
use crate::seal::Seal;

/// Objects up to this size are in the database: one write to disk instead of three.
pub const INLINE_MAX: usize = 32 << 10;

/// The database's name, in the store's folder.
pub const FILE: &str = "store.db";

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS objects (
  bucket TEXT NOT NULL, key TEXT NOT NULL,
  etag TEXT NOT NULL, size INTEGER NOT NULL, modified INTEGER NOT NULL, headers TEXT NOT NULL,
  data BLOB, file TEXT,
  PRIMARY KEY (bucket, key)
);
CREATE TABLE IF NOT EXISTS uploads (
  id TEXT PRIMARY KEY, bucket TEXT NOT NULL, key TEXT NOT NULL, headers TEXT NOT NULL, started INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS upload_parts (
  id TEXT NOT NULL, part INTEGER NOT NULL, etag TEXT NOT NULL, md5 BLOB NOT NULL, size INTEGER NOT NULL, file TEXT NOT NULL,
  PRIMARY KEY (id, part)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS tables (
  name TEXT PRIMARY KEY, spec TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS items (
  tbl TEXT NOT NULL, h TEXT NOT NULL, r TEXT NOT NULL, doc TEXT NOT NULL,
  PRIMARY KEY (tbl, h, r)
);
CREATE TABLE IF NOT EXISTS index_items (
  tbl TEXT NOT NULL, idx TEXT NOT NULL, ih TEXT NOT NULL, ir TEXT NOT NULL, h TEXT NOT NULL, r TEXT NOT NULL,
  PRIMARY KEY (tbl, idx, ih, ir, h, r)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS parameters (
  name TEXT PRIMARY KEY, kind TEXT NOT NULL, value BLOB NOT NULL, version INTEGER NOT NULL, modified INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS queues (
  name TEXT PRIMARY KEY, attributes TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS messages (
  queue TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL,
  sent INTEGER NOT NULL, visible INTEGER NOT NULL, receives INTEGER NOT NULL, handle TEXT
);
CREATE TABLE IF NOT EXISTS functions (
  name TEXT NOT NULL, version TEXT NOT NULL, config BLOB NOT NULL, code TEXT NOT NULL, layers TEXT,
  PRIMARY KEY (name, version)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS function_numbers (
  name TEXT PRIMARY KEY, last INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS code (
  folder TEXT PRIMARY KEY, used INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS layers (
  name TEXT NOT NULL, version INTEGER NOT NULL, zip BLOB NOT NULL, created INTEGER NOT NULL,
  PRIMARY KEY (name, version)
);
CREATE TABLE IF NOT EXISTS schedule_groups (
  name TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS schedules (
  grp TEXT NOT NULL, name TEXT NOT NULL, spec TEXT NOT NULL, at INTEGER, due INTEGER,
  PRIMARY KEY (grp, name)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS schedules_due ON schedules (due) WHERE due IS NOT NULL;
CREATE INDEX IF NOT EXISTS messages_visible ON messages (queue, visible);
CREATE INDEX IF NOT EXISTS messages_sent ON messages (queue, sent);
CREATE INDEX IF NOT EXISTS messages_handle ON messages (queue, handle) WHERE handle IS NOT NULL;
CREATE INDEX IF NOT EXISTS index_items_of ON index_items (tbl, h, r);
";

pub struct Store {
    db: Mutex<Connection>,
    files: PathBuf,
    /// Each version's code, unpacked: the folder the helper takes boxes' packages from.
    pub(crate) code: PathBuf,
    pub seal: Arc<Seal>,
    /// Files whose objects are gone, while a backup may still read them (`Hold`).
    held: Mutex<Option<Vec<String>>>,
    /// Someone put a message in a queue, or back in it.
    pub messages: tokio::sync::Notify,
    /// Someone changed a schedule.
    pub schedules: tokio::sync::Notify,
    /// How many times something under `state/` was written, for those who wait for it (`s3::wait`).
    pub(crate) state: tokio::sync::watch::Sender<u64>,
    /// What runs when one of forkrail's own functions is called.
    pub functions: OnceLock<Box<dyn Functions>>,
}

/// What a database holds, in numbers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Contents {
    pub objects: u64,
    pub versions: u64,
    pub secrets: u64,
}

/// While it's there, no file goes (`Store::hold`).
pub struct Hold(Arc<Store>);

impl Drop for Hold {
    fn drop(&mut self) {
        let gone = self.0.held.lock().unwrap().take().unwrap_or_default();
        self.0.remove(gone);
    }
}

impl Store {
    /// Open what's in `dir`, or start it. `code` is where deployments' packages are unpacked.
    pub fn open(dir: &Path, code: &Path) -> Result<Arc<Self>, String> {
        let files = dir.join("files");
        for folder in [&files, code] {
            std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        }
        let path = dir.join(FILE);
        let open = || -> rusqlite::Result<Connection> {
            let db = Connection::open(&path)?;
            // Readers don't wait for a writer, and what was answered is on the disk.
            db.pragma_update(None, "journal_mode", "wal")?;
            db.pragma_update(None, "synchronous", "full")?;
            db.pragma_update(None, "cache_size", -2048)?;
            db.busy_timeout(std::time::Duration::from_secs(5))?;
            db.set_prepared_statement_cache_capacity(64);
            db.execute_batch(TABLES)?;
            Ok(db)
        };
        let db = open().map_err(|e| format!("{}: {e}", path.display()))?;
        // A secret kept without its key can't be read again: that must be said, not covered up.
        let new = !db.prepare("SELECT 1 FROM parameters UNION ALL SELECT 1 FROM functions").and_then(|mut s| s.exists([])).map_err(|e| format!("{}: {e}", path.display()))?;
        let store = Self {
            db: Mutex::new(db),
            files,
            code: code.to_owned(),
            seal: Arc::new(Seal::open(dir, new)?),
            held: Mutex::new(None),
            messages: tokio::sync::Notify::new(),
            schedules: tokio::sync::Notify::new(),
            state: tokio::sync::watch::Sender::new(0),
            functions: OnceLock::new(),
        };
        store.sweep().map_err(|e| format!("{}: {e}", store.files.display()))?;
        Ok(Arc::new(store))
    }

    /// Run `work` as one transaction, away from the threads that serve. What it returns as an error
    /// undoes it.
    pub async fn run<T, E, F>(self: &Arc<Self>, work: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<rusqlite::Error> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            // A panic in one request must not stop every later one: its transaction was undone.
            let mut db = store.db.lock().unwrap_or_else(|e| e.into_inner());
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            let out = work(&tx)?;
            tx.commit()?;
            Ok(out)
        })
        .await
        .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    }

    /// The path of an object's file, by the name the database has for it.
    pub fn file(&self, name: &str) -> PathBuf {
        self.files.join(&name[..2]).join(name)
    }

    /// A name for a new file, which nothing else has.
    pub fn new_name() -> String {
        let mut bytes = [0; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("the system's random numbers");
        crate::sigv4::hex(&bytes)
    }

    /// Remove files that no longer belong to an object, in the background.
    pub fn remove(self: &Arc<Self>, names: Vec<String>) {
        if let Some(held) = &mut *self.held.lock().unwrap() {
            return held.extend(names);
        }
        if !names.is_empty() {
            let store = self.clone();
            tokio::task::spawn_blocking(move || names.iter().for_each(|n| drop(std::fs::remove_file(store.file(n)))));
        }
    }

    /// Remove folders of code that have no version's name, in the background.
    pub fn remove_code(self: &Arc<Self>, names: Vec<String>) {
        if !names.is_empty() {
            let store = self.clone();
            tokio::task::spawn_blocking(move || names.iter().for_each(|n| drop(std::fs::remove_dir_all(store.code.join(n)))));
        }
    }

    /// Keep every file that's here until what's returned is dropped, whatever happens to its object:
    /// None while another keeps them.
    pub fn hold(self: &Arc<Self>) -> Option<Hold> {
        let mut held = self.held.lock().unwrap();
        held.is_none().then(|| *held = Some(Vec::new()))?;
        Some(Hold(self.clone()))
    }

    /// The database as it is now, whole, in a new file at `to`, without the objects that `without`
    /// names by bucket and the start of their key: what can be made again. Nobody waits for it.
    /// Returned are the files its objects have, with their sizes.
    pub fn copy(&self, to: &Path, without: &[(String, &str)]) -> rusqlite::Result<Vec<(String, u64)>> {
        let path = to.to_str().ok_or_else(|| rusqlite::Error::InvalidPath(to.to_owned()))?;
        Connection::open(self.files.with_file_name(FILE))?.execute("VACUUM INTO ?1", [path])?;
        let db = Connection::open(to)?;
        for (bucket, prefix) in without {
            db.execute("DELETE FROM objects WHERE bucket = ?1 AND substr(key, 1, length(?2)) = ?2", [bucket, *prefix])?;
        }
        // Parts of uploads that go on: whoever sends them starts again.
        db.execute_batch("DELETE FROM uploads; DELETE FROM upload_parts;")?;
        let mut files = db.prepare("SELECT file, size FROM objects WHERE file IS NOT NULL ORDER BY file")?;
        files.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    /// What the objects take, together by the first three parts of their keys, and which folder of
    /// code each version has (`(function, folder)`). Nobody waits for it.
    pub fn sizes(&self) -> rusqlite::Result<(Vec<(String, u64)>, Vec<(String, String)>)> {
        let db = Connection::open_with_flags(self.files.with_file_name(FILE), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut sums = std::collections::HashMap::<String, u64>::new();
        let mut objects = db.prepare("SELECT key, size FROM objects")?;
        let mut rows = objects.query([])?;
        while let Some(row) = rows.next()? {
            let (key, size) = (row.get_ref(0)?.as_str()?, row.get::<_, u64>(1)?);
            // As much as says whose it is: `packages/shop/…`, `logs/builds/shop/…`.
            let end = key.match_indices('/').nth(2).or(key.match_indices('/').nth(1)).map_or(key.len(), |(at, _)| at);
            match sums.get_mut(&key[..end]) {
                Some(sum) => *sum += size,
                None => drop(sums.insert(key[..end].to_owned(), size)),
            }
        }
        let mut versions = db.prepare("SELECT DISTINCT name, code FROM functions")?;
        let versions = versions.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok((sums.into_iter().collect(), versions))
    }

    /// Whether the database at `db` is whole and `key` is the key to its secrets: what it has.
    pub fn check(db: &Path, key: &Path) -> Result<Contents, String> {
        let failed = |e: rusqlite::Error| format!("{}: {e}", db.display());
        let seal = Seal::open(key.parent().unwrap_or(Path::new("/")), false)?;
        let db = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(failed)?;
        let said: String = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0)).map_err(failed)?;
        if said != "ok" {
            return Err(format!("the database isn't whole: {said}"));
        }
        let count = |of: &str| db.query_row(&format!("SELECT count(*) FROM {of}"), [], |r| r.get::<_, u64>(0)).map_err(failed);
        let one = db.query_row("SELECT name, version, config FROM functions LIMIT 1", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?)));
        if let Ok((name, version, sealed)) = one
            && seal.open_sealed(&lambda::place(&name), &sealed).is_none()
        {
            return Err(format!("the key doesn't open the settings of {name} (version {version})"));
        }
        Ok(Contents { objects: count("objects")?, versions: count("functions")?, secrets: count("parameters")? })
    }

    /// At the start: files that were being written, or removed, when the server stopped.
    fn sweep(&self) -> Result<(), Box<dyn std::error::Error>> {
        let db = self.db.lock().unwrap();
        let mut known = db.prepare("SELECT 1 FROM objects WHERE file = ?1 UNION ALL SELECT 1 FROM upload_parts WHERE file = ?1")?;
        db.execute_batch("CREATE INDEX IF NOT EXISTS objects_file ON objects (file) WHERE file IS NOT NULL; CREATE INDEX IF NOT EXISTS upload_parts_file ON upload_parts (file);")?;
        for folder in std::fs::read_dir(&self.files)? {
            for file in std::fs::read_dir(folder?.path())? {
                let file = file?;
                if !known.exists([file.file_name().to_string_lossy()])? {
                    std::fs::remove_file(file.path())?;
                }
            }
        }
        for folder in std::fs::read_dir(&self.code)? {
            let folder = folder?;
            if lambda::on_its_way(&folder.file_name().to_string_lossy()) {
                std::fs::remove_dir_all(folder.path())?;
            }
        }
        Ok(())
    }
}
