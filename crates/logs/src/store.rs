//! Tables kept in a folder.
//!
//! Rows that arrive go into memory and, as they came, into a file (`wal-N`), so a stop loses
//! none. Every few minutes, or sooner when there are many, what's in memory is written as
//! segments in each table's order, and the file started anew. Segments of about the same size
//! are made one in the background. `MANIFEST` says which segments there are and which file comes
//! after them; it's replaced whole, so there's always one that's true.
//!
//! Rollups aren't in that file: reading it again makes them again.

use crate::insert;
use crate::plan::{self, Ctx, Made, ordered};
use crate::schema::{Engine, Schema, Table, View};
use crate::segment::{BLOCK, Chunk, Piece, Segment, Writer, gather};
use crate::sketch::{Digest, Uniq, hash};
use crate::types::{Block, Build, Col, DAY, Type, Unit, Val, civil, key_of};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

type R<T> = Result<T, String>;

/// Written to disk once this much has arrived, or after this long.
const FLUSH_BYTES: u64 = 8 << 20;
const FLUSH_AFTER: Duration = Duration::from_secs(10 * 60);
/// As many segments of about one size become one.
const MERGE: usize = 6;
/// Batches remembered so that one sent twice counts once, for each table.
const REMEMBERED: usize = 1000;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How long tables without a time of their own in the schema keep rows (rollups: 13 months).
    pub days: i64,
    /// The most all of it takes on disk: the oldest rows go first.
    pub bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { days: 30, bytes: 5 << 30 }
    }
}

/// Why rows weren't taken.
#[derive(Debug)]
pub enum Refused {
    /// They're wrong, and will be the next time too.
    Rows(String),
    /// The server can't now.
    Later(String),
}

struct Kept {
    table: Arc<Table>,
    tail: Vec<Arc<Chunk>>,
    /// Being written to disk; still read from here until it is.
    leaving: Vec<Arc<Chunk>>,
    segments: Vec<Arc<Segment>>,
    seen: (VecDeque<u64>, HashSet<u64>),
}

struct Wal {
    file: File,
    bytes: u64,
    since: Instant,
}

pub struct Store {
    dir: PathBuf,
    limits: Limits,
    tables: RwLock<HashMap<String, Kept>>,
    order: Vec<Arc<Table>>,
    views: Vec<View>,
    /// Held while rows go in, so the file and memory have them in one order.
    wal: Mutex<Wal>,
    /// Held while segments are written or made one.
    disk: Mutex<()>,
    next: AtomicU64,
}

pub struct Snapshot {
    pub table: Arc<Table>,
    segments: Vec<Arc<Segment>>,
    chunks: Vec<Arc<Chunk>>,
}

impl Snapshot {
    pub fn pieces(&self) -> Vec<Piece> {
        let disk = self.segments.iter().flat_map(|s| (0..s.blocks()).map(move |b| Piece::Disk(s.clone(), b)));
        disk.chain(self.chunks.iter().cloned().map(Piece::Chunk)).collect()
    }
}

/// What a view sees: the rows that just came, and no other table.
struct Arrived<'a>(&'a Store, &'a str, Arc<Chunk>);

impl plan::Tables for Arrived<'_> {
    fn snapshot(&self, table: &str) -> Option<Snapshot> {
        let t = self.0.order.iter().find(|t| t.name == table && table == self.1)?;
        Some(Snapshot { table: t.clone(), segments: Vec::new(), chunks: vec![self.2.clone()] })
    }
    fn all(&self) -> Vec<(Arc<Table>, u64, u64)> {
        Vec::new()
    }
    fn disk(&self) -> (u64, u64) {
        (0, 0)
    }
}

impl plan::Tables for Store {
    fn snapshot(&self, table: &str) -> Option<Snapshot> {
        let tables = self.tables.read().unwrap();
        let k = tables.get(table)?;
        Some(Snapshot { table: k.table.clone(), segments: k.segments.clone(), chunks: k.leaving.iter().chain(&k.tail).cloned().collect() })
    }

    fn all(&self) -> Vec<(Arc<Table>, u64, u64)> {
        let tables = self.tables.read().unwrap();
        self.order
            .iter()
            .map(|t| {
                let k = &tables[&t.name];
                let (mut rows, mut bytes) = (k.segments.iter().map(|s| s.rows).sum(), k.segments.iter().map(|s| s.bytes).sum());
                for c in k.tail.iter().chain(&k.leaving) {
                    rows += c.block.rows as u64;
                    bytes += c.block.cols.iter().map(|c| c.weight() as u64).sum::<u64>();
                }
                (t.clone(), rows, bytes)
            })
            .collect()
    }

    fn disk(&self) -> (u64, u64) {
        disk_of(&self.dir)
    }
}

fn disk_of(dir: &Path) -> (u64, u64) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return (0, 0) };
    // SAFETY: a zeroed statvfs is valid, and the call fills it.
    let mut found: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` ends in a zero byte and `found` lives through the call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut found) } != 0 {
        return (0, 0);
    }
    (found.f_bavail as u64 * found.f_frsize as u64, found.f_blocks as u64 * found.f_frsize as u64)
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
}

static NO_PARAMS: std::sync::LazyLock<HashMap<String, String>> = std::sync::LazyLock::new(HashMap::new);

impl Store {
    pub fn open(dir: &Path, schema: Schema, limits: Limits) -> R<Store> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let order: Vec<Arc<Table>> = schema.tables.into_iter().map(Arc::new).collect();
        let mut tables: HashMap<String, Kept> =
            order.iter().map(|t| (t.name.clone(), Kept { table: t.clone(), tail: Vec::new(), leaving: Vec::new(), segments: Vec::new(), seen: Default::default() })).collect();
        let (mut next, mut wal) = (1, 0);
        let mut there = HashSet::new();
        match std::fs::read(dir.join("MANIFEST")) {
            Ok(text) => {
                let m: serde_json::Value = serde_json::from_slice(&text).map_err(|e| format!("MANIFEST: {e}"))?;
                next = m["next"].as_u64().ok_or("MANIFEST has no `next`")?;
                wal = m["wal"].as_u64().ok_or("MANIFEST has no `wal`")?;
                for s in m["segments"].as_array().into_iter().flatten() {
                    let (Some(name), Some(id)) = (s["table"].as_str(), s["id"].as_u64()) else { continue };
                    there.insert(id);
                    let Some(k) = tables.get_mut(name) else { continue };
                    // One that can't be read is left where it is, and the rest is served.
                    match Segment::open(&dir.join(format!("{id}.seg")), id, &k.table) {
                        Ok(s) => k.segments.push(Arc::new(s)),
                        Err(e) => warn!(table = name, error = %e, "a file of rows can't be read: left out"),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("MANIFEST: {e}")),
        }
        let mut wals = Vec::new();
        for f in std::fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_prefix("wal-").and_then(|n| n.parse::<u64>().ok()) {
                if n >= wal { wals.push(n) } else { drop(std::fs::remove_file(f.path())) }
            } else if name.strip_suffix(".seg").and_then(|n| n.parse::<u64>().ok()).is_some_and(|id| !there.contains(&id)) {
                // Written, but the server stopped before it counted.
                let _ = std::fs::remove_file(f.path());
            }
        }
        wals.sort_unstable();
        let number = wals.last().copied().unwrap_or(wal) + 1;
        next = next.max(number + 1);
        let file = File::create(dir.join(format!("wal-{number}"))).map_err(|e| e.to_string())?;
        let store = Store {
            dir: dir.to_owned(),
            limits,
            tables: RwLock::new(tables),
            order,
            views: schema.views,
            wal: Mutex::new(Wal { file, bytes: 0, since: Instant::now() }),
            disk: Mutex::new(()),
            next: AtomicU64::new(next),
        };
        let mut rows = 0;
        for n in &wals {
            rows += store.again(&dir.join(format!("wal-{n}")))?;
        }
        if rows > 0 {
            info!(rows, "rows that weren't on disk yet are back");
        }
        if !wals.is_empty() {
            store.flush()?;
        }
        Ok(store)
    }

    /// Put in the rows of a file of arrivals, up to where it's whole.
    fn again(&self, path: &Path) -> R<u64> {
        let mut bytes = Vec::new();
        File::open(path).and_then(|mut f| f.read_to_end(&mut bytes)).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut from = bytes.as_slice();
        let mut rows = 0;
        while let Some(head) = from.split_off(..16) {
            let number = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().expect("four bytes")) as usize;
            let (name, body) = (number(0), number(4));
            let sum = u64::from_le_bytes(head[8..].try_into().expect("eight bytes"));
            let Some(record) = from.split_off(..name + body) else { break };
            if hash(record) != sum {
                break;
            }
            let table = String::from_utf8_lossy(&record[..name]).into_owned();
            match self.rows_of(&table, &record[name..]) {
                Ok(chunks) => {
                    self.remember(&table, &record[name..]);
                    rows += self.hold(chunks);
                }
                Err(e) => warn!(table, error = %e, "rows from before can't be read any more"),
            }
        }
        Ok(rows)
    }

    /// Take rows, a JSON object each. Answers how many; none if the same came before.
    pub fn insert(&self, table: &str, body: &[u8]) -> Result<u64, Refused> {
        if !self.order.iter().any(|t| t.name == table) {
            return Err(Refused::Rows(format!("Table forkrail.{table} does not exist")));
        }
        let mut wal = self.wal.lock().unwrap();
        if self.remember(table, body) {
            return Ok(0);
        }
        let forget = |e: String| {
            let mut tables = self.tables.write().unwrap();
            let seen = &mut tables.get_mut(table).expect("a table that's there").seen;
            seen.1.remove(&hash(body));
            seen.0.pop_back();
            e
        };
        let chunks = self.rows_of(table, body).map_err(|e| Refused::Rows(forget(e)))?;
        let mut record = Vec::with_capacity(16 + table.len() + body.len());
        record.extend_from_slice(&(table.len() as u32).to_le_bytes());
        record.extend_from_slice(&(body.len() as u32).to_le_bytes());
        record.extend_from_slice(&[0; 8]);
        record.extend_from_slice(table.as_bytes());
        record.extend_from_slice(body);
        let sum = hash(&record[16..]);
        record[8..16].copy_from_slice(&sum.to_le_bytes());
        // At its place, so what a full disk cut short is written over by the next.
        wal.file.write_all_at(&record, wal.bytes).map_err(|e| Refused::Later(forget(format!("writing rows: {e}"))))?;
        if wal.bytes == 0 {
            wal.since = Instant::now();
        }
        wal.bytes += record.len() as u64;
        Ok(self.hold(chunks))
    }

    /// Whether these very rows came before; from now on they have.
    fn remember(&self, table: &str, body: &[u8]) -> bool {
        let mut tables = self.tables.write().unwrap();
        let Some(k) = tables.get_mut(table) else { return false };
        let h = hash(body);
        if !k.seen.1.insert(h) {
            return true;
        }
        k.seen.0.push_back(h);
        if k.seen.0.len() > REMEMBERED
            && let Some(old) = k.seen.0.pop_front()
        {
            k.seen.1.remove(&old);
        }
        false
    }

    /// Rows as they arrived, and what the rollups make of them, for each table.
    fn rows_of(&self, table: &str, body: &[u8]) -> R<Vec<(Arc<Table>, Chunk)>> {
        let t = self.order.iter().find(|t| t.name == table).ok_or_else(|| format!("Table forkrail.{table} does not exist"))?;
        let ctx = Ctx { tables: &Arrived(self, "", Arc::new(Chunk::new(t, Block { cols: t.cols.iter().map(|c| Arc::new(Build::new(&c.ty).done())).collect(), rows: 0 }))), params: &NO_PARAMS, now: now(), until: Instant::now() + Duration::from_secs(60) };
        let block = insert::read(&ctx, t, body)?;
        if block.rows == 0 {
            return Ok(Vec::new());
        }
        let chunk = Arc::new(Chunk::new(t, block));
        let mut out = vec![(t.clone(), (*chunk).clone())];
        for v in self.views.iter().filter(|v| v.from == table) {
            let ctx = Ctx { tables: &Arrived(self, table, chunk.clone()), ..ctx };
            let rows = plan::run(&ctx, &v.query, &[]).map_err(|e| format!("{}: {e}", v.name))?;
            if rows.block.rows == 0 {
                continue;
            }
            let to = self.order.iter().find(|t| t.name == v.to).ok_or_else(|| format!("{} fills a table that isn't there", v.name))?;
            let cols = to
                .cols
                .iter()
                .map(|c| match rows.names.iter().position(|n| *n == c.name) {
                    Some(i) => {
                        let made = crate::funcs::convert(&rows.block.cols[i], &rows.types[i], &c.ty).map_err(|e| format!("{}: {}: {e}", v.name, c.name))?;
                        let mut b = Build::new(&c.ty);
                        b.extend(&made);
                        Ok(Arc::new(b.done()))
                    }
                    None => {
                        let mut b = Build::new(&c.ty);
                        (0..rows.block.rows).for_each(|_| b.push(&c.ty.default()));
                        Ok(Arc::new(b.done()))
                    }
                })
                .collect::<R<Vec<_>>>()?;
            out.push((to.clone(), Chunk::new(to, Block { cols, rows: rows.block.rows })));
        }
        Ok(out)
    }

    fn hold(&self, chunks: Vec<(Arc<Table>, Chunk)>) -> u64 {
        let first = chunks.first().map_or(0, |(_, c)| c.block.rows as u64);
        let mut tables = self.tables.write().unwrap();
        for (t, mut chunk) in chunks {
            let k = tables.get_mut(&t.name).expect("every table is kept");
            // Small ones join the one before, twice as large or less: few pieces, and each row is
            // copied only a few times.
            while let Some(last) = k.tail.last()
                && last.block.rows <= chunk.block.rows * 2
                && last.block.rows + chunk.block.rows <= BLOCK
            {
                let types: Vec<Type> = t.cols.iter().map(|c| c.ty.clone()).collect();
                chunk = Chunk::new(&t, Block::concat(&types, &[last.block.clone(), chunk.block]));
                k.tail.pop();
            }
            k.tail.push(Arc::new(chunk));
        }
        first
    }

    fn new_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Everything in memory, to disk.
    pub fn flush(&self) -> R<()> {
        let _disk = self.disk.lock().unwrap();
        let (before, mut leaving) = {
            let mut wal = self.wal.lock().unwrap();
            let number = self.new_id();
            let file = File::create(self.dir.join(format!("wal-{number}"))).map_err(|e| format!("a new file for rows: {e}"))?;
            let mut tables = self.tables.write().unwrap();
            *wal = Wal { file, bytes: 0, since: Instant::now() };
            let mut leaving = Vec::new();
            for k in tables.values_mut() {
                // What failed to leave the last time goes with this.
                k.leaving.append(&mut k.tail);
                if !k.leaving.is_empty() {
                    leaving.push((k.table.clone(), k.leaving.clone()));
                }
            }
            (number, leaving)
        };
        leaving.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        let mut made = Vec::new();
        for (t, chunks) in &leaving {
            made.push((t.name.clone(), chunks.len(), self.write(t, chunks)?));
        }
        let mut tables = self.tables.write().unwrap();
        for (name, n, segments) in made {
            let k = tables.get_mut(&name).expect("every table is kept");
            k.leaving.drain(..n);
            k.segments.extend(segments);
        }
        self.manifest(&tables, before)?;
        drop(tables);
        // The files whose rows are in segments now.
        for f in std::fs::read_dir(&self.dir).map_err(|e| e.to_string())?.flatten() {
            if f.file_name().to_string_lossy().strip_prefix("wal-").and_then(|n| n.parse::<u64>().ok()).is_some_and(|n| n < before) {
                let _ = std::fs::remove_file(f.path());
            }
        }
        Ok(())
    }

    fn manifest(&self, tables: &HashMap<String, Kept>, wal: u64) -> R<()> {
        let segments: Vec<serde_json::Value> = tables.iter().flat_map(|(name, k)| k.segments.iter().map(move |s| serde_json::json!({"table": name, "id": s.id}))).collect();
        let text = serde_json::json!({"version": 1, "next": self.next.load(Ordering::Relaxed), "wal": wal, "segments": segments}).to_string();
        let (to, part) = (self.dir.join("MANIFEST"), self.dir.join("MANIFEST.new"));
        let write = || -> std::io::Result<()> {
            let mut f = File::create(&part)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&part, &to)?;
            File::open(&self.dir)?.sync_all()
        };
        write().map_err(|e| format!("MANIFEST: {e}"))
    }

    /// Rows of memory in the table's order, a segment for each span of time.
    fn write(&self, t: &Arc<Table>, chunks: &[Arc<Chunk>]) -> R<Vec<Arc<Segment>>> {
        let types: Vec<Type> = t.cols.iter().map(|c| c.ty.clone()).collect();
        let blocks: Vec<Block> = chunks.iter().map(|c| c.block.clone()).collect();
        let all = Block::concat(&types, &blocks);
        let keys: Vec<Arc<Col>> = t.order.iter().map(|c| all.cols[*c].clone()).collect();
        let up = vec![false; keys.len()];
        let mut spans: HashMap<i64, Vec<u32>> = HashMap::new();
        for i in 0..all.rows {
            spans.entry(t.time.map_or(0, |c| span(t, all.cols[c].i64(i)))).or_default().push(i as u32);
        }
        let mut out = Vec::new();
        let mut spans: Vec<(i64, Vec<u32>)> = spans.into_iter().collect();
        spans.sort_unstable_by_key(|s| s.0);
        for (_, mut rows) in spans {
            rows.sort_by(|a, b| ordered(&keys, &up, *a as usize, &keys, *b as usize));
            let id = self.new_id();
            let path = self.dir.join(format!("{id}.seg"));
            let mut w = Writer::new(&path, t)?;
            for part in rows.chunks(BLOCK) {
                w.block(&whole(t, &fold(t, all.take(part))))?;
            }
            w.finish()?;
            out.push(Arc::new(Segment::open(&path, id, t)?));
        }
        Ok(out)
    }

    /// What there's to do now and then: rows to disk, segments made one, old rows gone. Answers
    /// whether it did anything.
    pub fn tend(&self) -> bool {
        let due = {
            let wal = self.wal.lock().unwrap();
            wal.bytes >= FLUSH_BYTES || (wal.bytes > 0 && wal.since.elapsed() >= FLUSH_AFTER)
        };
        let mut did = false;
        for (what, result) in [("writing rows to disk", if due { self.flush().map(|()| true) } else { Ok(false) }), ("leaving old rows out", self.expire()), ("making files of rows one", self.merge())] {
            match result {
                Ok(d) => did |= d,
                Err(e) => warn!(error = %e, "{what} failed"),
            }
        }
        did
    }

    fn cutoff(&self, t: &Table, at: i64) -> Option<i64> {
        t.time?;
        Some(match t.keeps {
            Some((n, unit)) => crate::types::shift(at, -n, unit),
            None if t.engine == Engine::Adding => crate::types::shift(at, -13, Unit::Month),
            None => at - self.limits.days * DAY,
        })
    }

    fn expire(&self) -> R<bool> {
        let at = now();
        let mut gone: Vec<(String, u64)> = Vec::new();
        {
            let tables = self.tables.read().unwrap();
            for (name, k) in tables.iter() {
                let Some(cutoff) = self.cutoff(&k.table, at) else { continue };
                gone.extend(k.segments.iter().filter(|s| s.times().is_some_and(|t| t.1 < cutoff)).map(|s| (name.clone(), s.id)));
            }
            // Past the room it may take, or on a disk that's nearly full: the oldest rows of the
            // tables that have the most, not the totals made of them.
            let mut total: u64 = tables.values().flat_map(|k| &k.segments).map(|s| s.bytes).sum();
            let (free, size) = disk_of(&self.dir);
            let tight = size > 0 && free < size / 50;
            let most = if tight { total / 2 } else { self.limits.bytes };
            if total > most {
                let mut oldest: Vec<(i64, &String, &Arc<Segment>)> =
                    tables.iter().filter(|(_, k)| k.table.engine == Engine::Plain && k.table.name != "usage").flat_map(|(n, k)| k.segments.iter().filter_map(move |s| Some((s.times()?.1, n, s)))).collect();
                oldest.sort_by_key(|o| o.0);
                // What came today only for a disk that's nearly full, or when it's twice too much by
                // itself: apps need the room more.
                let most_today = if tight { most } else { 2 * most };
                for (until, name, s) in oldest {
                    let keep = if until < at - DAY { most } else { most_today };
                    if total <= keep {
                        break;
                    }
                    total -= s.bytes;
                    info!(table = name, rows = s.rows, until = crate::types::print_time(until, 0), "old rows left out: the logs take as much disk as they may");
                    gone.push((name.clone(), s.id));
                }
            }
        }
        if gone.is_empty() {
            return Ok(false);
        }
        let _disk = self.disk.lock().unwrap();
        self.swap(&gone, None)?;
        Ok(true)
    }

    /// Segments out, and maybe one in: in memory, in the manifest, then the files.
    fn swap(&self, gone: &[(String, u64)], made: Option<(String, Arc<Segment>)>) -> R<()> {
        // The number stays what the last flush wrote: rows after it are still only in the file.
        let wal = {
            let text = std::fs::read(self.dir.join("MANIFEST")).map_err(|e| format!("MANIFEST: {e}"))?;
            serde_json::from_slice::<serde_json::Value>(&text).ok().and_then(|m| m["wal"].as_u64()).ok_or("MANIFEST has no `wal`")?
        };
        let mut tables = self.tables.write().unwrap();
        for (name, id) in gone {
            tables.get_mut(name).expect("every table is kept").segments.retain(|s| s.id != *id);
        }
        if let Some((name, s)) = made {
            tables.get_mut(&name).expect("every table is kept").segments.push(s);
        }
        self.manifest(&tables, wal)?;
        drop(tables);
        for (_, id) in gone {
            let _ = std::fs::remove_file(self.dir.join(format!("{id}.seg")));
        }
        Ok(())
    }

    /// The first segments worth making one: of a table, a span of time and about one size.
    fn merge(&self) -> R<bool> {
        let found = {
            let tables = self.tables.read().unwrap();
            let mut alike: HashMap<(&String, i64, u32), Vec<Arc<Segment>>> = HashMap::new();
            for (name, k) in tables.iter() {
                for s in &k.segments {
                    let at = s.times().map_or(0, |t| span(&k.table, t.0));
                    alike.entry((name, at, (s.rows / 1024 + 1).ilog(MERGE as u64))).or_default().push(s.clone());
                }
            }
            alike.into_iter().filter(|(_, s)| s.len() >= MERGE).min_by_key(|(_, s)| s.iter().map(|s| s.rows).sum::<u64>()).map(|((name, ..), s)| (tables[name].table.clone(), s))
        };
        let Some((t, segments)) = found else { return Ok(false) };
        let _disk = self.disk.lock().unwrap();
        let made = self.one_of(&t, &segments)?;
        let gone: Vec<(String, u64)> = segments.iter().map(|s| (t.name.clone(), s.id)).collect();
        self.swap(&gone, made.map(|m| (t.name.clone(), m)))?;
        Ok(true)
    }

    /// One segment with the rows of several, block by block.
    fn one_of(&self, t: &Arc<Table>, segments: &[Arc<Segment>]) -> R<Option<Arc<Segment>>> {
        struct At {
            segment: Arc<Segment>,
            next: usize,
            block: Arc<Block>,
            keys: Vec<Arc<Col>>,
            row: usize,
        }
        let load = |s: &Arc<Segment>, b: usize| -> R<(Arc<Block>, Vec<Arc<Col>>)> {
            let block = Arc::new(s.whole(b)?);
            let keys = t.order.iter().map(|c| block.cols[*c].clone()).collect();
            Ok((block, keys))
        };
        let mut all = Vec::new();
        for s in segments.iter().filter(|s| s.blocks() > 0) {
            let (block, keys) = load(s, 0)?;
            all.push(At { segment: s.clone(), next: 1, block, keys, row: 0 });
        }
        let cutoff = self.cutoff(t, now());
        let up = vec![false; t.order.len()];
        let id = self.new_id();
        let path = self.dir.join(format!("{id}.seg"));
        let mut w = Writer::new(&path, t)?;
        let mut picked: Vec<(Arc<Block>, u32)> = Vec::with_capacity(BLOCK);
        let mut written = 0;
        let mut worked = Instant::now();
        let mut out = |picked: &mut Vec<(Arc<Block>, u32)>, w: &mut Writer| -> R<()> {
            if picked.is_empty() {
                return Ok(());
            }
            let cols = t.cols.iter().enumerate().map(|(c, of)| Arc::new(gather(&of.ty, picked, c))).collect();
            let block = fold(t, Block { cols, rows: picked.len() });
            written += block.rows;
            w.block(&whole(t, &block))?;
            picked.clear();
            // Half the time at rest: nobody waits for this, and apps want the processor.
            std::thread::sleep(worked.elapsed().min(Duration::from_millis(200)));
            worked = Instant::now();
            Ok(())
        };
        while !all.is_empty() {
            let mut first = 0;
            for i in 1..all.len() {
                // The older segment's row first among equal ones, so the last stays the last.
                if ordered(&all[i].keys, &up, all[i].row, &all[first].keys, all[first].row).is_lt() {
                    first = i;
                }
            }
            let at = &mut all[first];
            if cutoff.is_none_or(|c| t.time.is_none_or(|col| at.block.cols[col].i64(at.row) >= c)) {
                picked.push((at.block.clone(), at.row as u32));
            }
            at.row += 1;
            if at.row == at.block.rows {
                if at.next < at.segment.blocks() {
                    (at.block, at.keys) = load(&at.segment, at.next)?;
                    at.next += 1;
                    at.row = 0;
                } else {
                    all.remove(first);
                }
            }
            if picked.len() == BLOCK {
                out(&mut picked, &mut w)?;
            }
        }
        out(&mut picked, &mut w)?;
        w.finish()?;
        if written == 0 {
            let _ = std::fs::remove_file(&path);
            return Ok(None);
        }
        Segment::open(&path, id, t).map(|s| Some(Arc::new(s)))
    }
}

/// The span of time whose rows share segments: a day where rows are many and not kept long, else
/// a month.
fn span(t: &Table, us: i64) -> i64 {
    let day = us.div_euclid(DAY);
    if t.engine == Engine::Plain {
        return day;
    }
    if t.engine == Engine::Last {
        return 0;
    }
    let (y, m, _) = civil(day);
    y * 12 + i64::from(m)
}

/// Columns without lists shared with others and constants, as they're written.
fn whole(t: &Table, b: &Block) -> Block {
    let cols = b
        .cols
        .iter()
        .zip(&t.cols)
        .map(|(c, of)| match &**c {
            Col::C(..) => {
                let mut to = Build::new(&of.ty);
                to.extend(c);
                Arc::new(to.done())
            }
            _ => c.clone(),
        })
        .collect();
    Block { cols, rows: b.rows }
}

/// Rows with the same key beside each other as one: added up, or the last of them.
fn fold(t: &Table, b: Block) -> Block {
    if t.engine == Engine::Plain || b.rows < 2 {
        return b;
    }
    let mut starts: Vec<u32> = vec![0];
    let (mut before, mut key) = (Vec::new(), Vec::new());
    t.order.iter().for_each(|c| key_of(&b.cols[*c], 0, &mut before));
    for i in 1..b.rows {
        key.clear();
        t.order.iter().for_each(|c| key_of(&b.cols[*c], i, &mut key));
        if key != before {
            starts.push(i as u32);
            std::mem::swap(&mut key, &mut before);
        }
    }
    if starts.len() == b.rows {
        return b;
    }
    let end = |g: usize| starts.get(g + 1).map_or(b.rows, |e| *e as usize);
    if t.engine == Engine::Last {
        return b.take(&(0..starts.len()).map(|g| end(g) as u32 - 1).collect::<Vec<_>>());
    }
    let cols = b
        .cols
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if t.order.contains(&i) {
                return Arc::new(c.take(&starts));
            }
            let groups = starts.iter().enumerate().map(|(g, s)| *s as usize..end(g));
            Arc::new(match &t.cols[i].ty {
                Type::UInt => Col::U(groups.map(|r| r.fold(0u64, |n, i| n.wrapping_add(c.u64(i)))).collect()),
                Type::Int => Col::I(groups.map(|r| r.fold(0i64, |n, i| n.wrapping_add(c.i64(i)))).collect()),
                Type::Float | Type::Float32 => Col::F(groups.map(|r| r.map(|i| c.f64(i)).sum()).collect()),
                ty @ (Type::Digest | Type::Uniq) => {
                    let mut to = Build::new(ty);
                    for r in groups {
                        if r.len() == 1 {
                            to.push_from(c, r.start);
                        } else if *ty == Type::Digest {
                            let mut all = Digest::default();
                            r.for_each(|i| all.merge(&Digest::read(c.str(i))));
                            to.push(&Val::S(Arc::from(all.write())));
                        } else {
                            let mut all = Uniq::default();
                            r.for_each(|i| all.merge(&Uniq::read(c.str(i))));
                            to.push(&Val::S(Arc::from(all.write())));
                        }
                    }
                    to.done()
                }
                // Nothing to add: one of them.
                _ => c.take(&starts),
            })
        })
        .collect();
    Block { cols, rows: starts.len() }
}

/// What a table works out for its rows by itself, for `insert.rs`.
pub fn made_of(ctx: &Ctx, t: &Table) -> R<Vec<(usize, Made)>> {
    let names: Vec<String> = t.cols.iter().map(|c| c.name.clone()).collect();
    let types: Vec<Type> = t.cols.iter().map(|c| c.ty.clone()).collect();
    t.cols
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.default.as_ref().map(|d| (i, d, c)))
        .map(|(i, d, c)| Made::new(ctx, d, &names, &types, &c.ty).map(|m| (i, m)).map_err(|e| format!("{}.{}: {e}", t.name, c.name)))
        .collect()
}
