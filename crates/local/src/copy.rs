//! Copying an app's own SQLite database while the app uses it, for a backup of its project's disk.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

/// Pages at a time, between which a database that isn't in WAL mode can be written.
const PAGES: i32 = 2000;
/// A write there begins the copy anew. After this it's done in one go, and writes wait for it.
const POLITE: Duration = Duration::from_secs(20);
const LONGEST: Duration = Duration::from_secs(60);

/// Copy the database `from` to the new file `to`, page by page, as all of it was at one moment.
pub fn copy_database(from: &Path, to: &Path) -> rusqlite::Result<()> {
    let source = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    source.busy_timeout(Duration::from_secs(5))?;
    let wal = source.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))? == "wal";
    let mut copy = Connection::open(to)?;
    copy.execute_batch("PRAGMA synchronous = OFF")?;
    let (backup, began) = (Backup::new(&source, &mut copy)?, Instant::now());
    loop {
        match backup.step(if wal || began.elapsed() > POLITE { -1 } else { PAGES })? {
            StepResult::Done => return Ok(()),
            StepResult::More => std::thread::sleep(Duration::from_millis(1)),
            _ if began.elapsed() > LONGEST => return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None)),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_is_copied_whole_while_it_is_written() {
        for mode in ["wal", "delete"] {
            let dir = std::env::temp_dir().join(format!("forkrail-copy-{mode}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            let (from, to) = (dir.join("app.db"), dir.join("copy.db"));
            let db = Connection::open(&from).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db.query_row(&format!("PRAGMA journal_mode = {mode}"), [], |_| Ok(())).unwrap();
            db.execute_batch("CREATE TABLE a (n INTEGER); CREATE TABLE b (n INTEGER); INSERT INTO a VALUES (0); INSERT INTO b VALUES (0)").unwrap();
            let writer = std::thread::spawn(move || {
                for _ in 0..200 {
                    db.execute_batch("BEGIN; UPDATE a SET n = n + 1; UPDATE b SET n = n + 1; COMMIT").unwrap();
                }
                db
            });
            copy_database(&from, &to).unwrap();
            let copy = Connection::open(&to).unwrap();
            let same: bool = copy.query_row("SELECT (SELECT n FROM a) = (SELECT n FROM b)", [], |r| r.get(0)).unwrap();
            assert!(same, "{mode}");
            drop(writer.join().unwrap());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
