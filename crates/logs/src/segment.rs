//! Rows on disk: a file of blocks in the table's order, each column of a block by itself, and at
//! its end where everything is. Never changed once written.

use crate::pack::{filter, may_have, pack, range, unpack};
use crate::schema::Table;
use crate::sketch::{read_varint, varint};
use crate::sql::type_named;
use crate::types::{Block, Build, Col, Type, Val, constant};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

pub const BLOCK: usize = 8192;
const MAGIC: &[u8; 8] = b"frklogs1";

type R<T> = Result<T, String>;

/// Columns that get their smallest and largest value kept for each block: times, and what the
/// table is ordered by.
pub fn ranged(t: &Table, col: usize) -> bool {
    t.order.contains(&col) || matches!(t.cols[col].ty, Type::Time(_))
}

#[derive(Debug, Default)]
struct BlockAt {
    rows: usize,
    start: u64,
    /// Each column's length in the file, then each filter's.
    lens: Vec<u32>,
    ranges: Vec<Option<(Val, Val)>>,
}

#[derive(Debug)]
pub struct Segment {
    pub id: u64,
    file: File,
    pub rows: u64,
    pub bytes: u64,
    blocks: Vec<BlockAt>,
    /// Its columns, by the table's: a segment from before a column was added hasn't it.
    place: Vec<Option<usize>>,
    table: Arc<Table>,
    n_cols: usize,
    /// Which of its columns have ranges and which have filters, in the order they're kept.
    ranged: Vec<usize>,
    filtered: Vec<usize>,
}

pub struct Writer {
    out: BufWriter<File>,
    at: u64,
    rows: u64,
    blocks: Vec<BlockAt>,
    table: Arc<Table>,
    ranged: Vec<usize>,
    filtered: Vec<usize>,
}

impl Writer {
    pub fn new(path: &Path, table: &Arc<Table>) -> R<Writer> {
        let mut out = BufWriter::with_capacity(1 << 18, File::create(path).map_err(|e| format!("{}: {e}", path.display()))?);
        out.write_all(MAGIC).map_err(|e| e.to_string())?;
        let all = || 0..table.cols.len();
        Ok(Writer {
            out,
            at: MAGIC.len() as u64,
            rows: 0,
            blocks: Vec::new(),
            ranged: all().filter(|c| ranged(table, *c)).collect(),
            filtered: all().filter(|c| table.cols[*c].looked_for).collect(),
            table: table.clone(),
        })
    }

    pub fn block(&mut self, b: &Block) -> R<()> {
        let mut at = BlockAt { rows: b.rows, start: self.at, ..BlockAt::default() };
        let mut put = |bytes: &[u8], at: &mut BlockAt| -> R<()> {
            self.out.write_all(bytes).map_err(|e| e.to_string())?;
            at.lens.push(bytes.len() as u32);
            self.at += bytes.len() as u64;
            Ok(())
        };
        for c in &b.cols {
            put(&pack(c)?, &mut at)?;
        }
        for c in &self.filtered {
            put(&filter(&b.cols[*c]), &mut at)?;
        }
        at.ranges = self.ranged.iter().map(|c| range(&b.cols[*c], &self.table.cols[*c].ty)).collect();
        self.rows += b.rows as u64;
        self.blocks.push(at);
        Ok(())
    }

    /// The end of the file: its columns, and each block's place and ranges.
    pub fn finish(mut self) -> R<()> {
        let mut end = Vec::new();
        let text = |s: &str, to: &mut Vec<u8>| {
            varint(to, s.len() as u64);
            to.extend_from_slice(s.as_bytes());
        };
        varint(&mut end, self.table.cols.len() as u64);
        for (i, c) in self.table.cols.iter().enumerate() {
            text(&c.name, &mut end);
            text(&c.ty.name(), &mut end);
            end.push(u8::from(self.ranged.contains(&i)) | u8::from(self.filtered.contains(&i)) << 1);
        }
        varint(&mut end, self.blocks.len() as u64);
        for b in &self.blocks {
            varint(&mut end, b.rows as u64);
            varint(&mut end, b.start);
            b.lens.iter().for_each(|l| varint(&mut end, u64::from(*l)));
            for r in &b.ranges {
                match r {
                    None => end.push(0),
                    Some((low, high)) => [low, high].iter().for_each(|v| match v {
                        Val::U(v) => {
                            end.push(1);
                            end.extend_from_slice(&v.to_le_bytes());
                        }
                        Val::I(v) => {
                            end.push(2);
                            end.extend_from_slice(&v.to_le_bytes());
                        }
                        Val::F(v) => {
                            end.push(3);
                            end.extend_from_slice(&v.to_le_bytes());
                        }
                        v => {
                            end.push(4);
                            varint(&mut end, v.bytes().len() as u64);
                            end.extend_from_slice(v.bytes());
                        }
                    }),
                }
            }
        }
        let mut z = zstd::bulk::Compressor::new(3).map_err(|e| e.to_string())?;
        z.include_checksum(true).map_err(|e| e.to_string())?;
        let packed = z.compress(&end).map_err(|e| e.to_string())?;
        let write = |out: &mut BufWriter<File>| -> std::io::Result<()> {
            out.write_all(&packed)?;
            out.write_all(&(packed.len() as u32).to_le_bytes())?;
            out.write_all(&(end.len() as u32).to_le_bytes())?;
            out.write_all(MAGIC)?;
            out.flush()?;
            out.get_ref().sync_all()
        };
        write(&mut self.out).map_err(|e| e.to_string())
    }
}

fn read_val(from: &mut &[u8]) -> Option<Option<Val>> {
    let tag = *from.split_off_first()?;
    let mut eight = || from.split_off(..8)?.try_into().ok();
    Some(match tag {
        0 => None,
        1 => Some(Val::U(u64::from_le_bytes(eight()?))),
        2 => Some(Val::I(i64::from_le_bytes(eight()?))),
        3 => Some(Val::F(f64::from_le_bytes(eight()?))),
        4 => {
            let n = read_varint(from)? as usize;
            Some(Val::S(Arc::from(from.split_off(..n)?)))
        }
        _ => return None,
    })
}

impl Segment {
    pub fn open(path: &Path, id: u64, table: &Arc<Table>) -> R<Segment> {
        let bad = |why: &str| format!("{}: {why}", path.display());
        let file = File::open(path).map_err(|e| bad(&e.to_string()))?;
        let bytes = file.metadata().map_err(|e| bad(&e.to_string()))?.len();
        let mut tail = [0u8; 16];
        let at = bytes.checked_sub(16).ok_or_else(|| bad("too short"))?;
        file.read_exact_at(&mut tail, at).map_err(|e| bad(&e.to_string()))?;
        if &tail[8..] != MAGIC {
            return Err(bad("not a whole file of rows"));
        }
        let size = |i: usize| u32::from_le_bytes(tail[i..i + 4].try_into().expect("four bytes")) as usize;
        let mut packed = vec![0u8; size(0)];
        let start = at.checked_sub(packed.len() as u64).ok_or_else(|| bad("damaged"))?;
        file.read_exact_at(&mut packed, start).map_err(|e| bad(&e.to_string()))?;
        let end = zstd::bulk::decompress(&packed, size(4)).map_err(|e| bad(&e.to_string()))?;
        Self::read_end(&end, id, table, file, bytes).ok_or_else(|| bad("damaged"))
    }

    fn read_end(mut end: &[u8], id: u64, table: &Arc<Table>, file: File, bytes: u64) -> Option<Segment> {
        let from = &mut end;
        let text = |from: &mut &[u8]| -> Option<String> {
            let n = read_varint(from)? as usize;
            String::from_utf8(from.split_off(..n)?.to_vec()).ok()
        };
        let n_cols = read_varint(from)? as usize;
        let mut place = vec![None; table.cols.len()];
        let (mut ranged, mut filtered) = (Vec::new(), Vec::new());
        for i in 0..n_cols {
            let (name, ty) = (text(from)?, text(from)?);
            let flags = *from.split_off_first()?;
            if flags & 1 != 0 {
                ranged.push(i);
            }
            if flags & 2 != 0 {
                filtered.push(i);
            }
            // One whose type has changed since is as good as gone.
            if let Some(c) = table.col(&name)
                && same_kind(&ty, &table.cols[c].ty)
            {
                place[c] = Some(i);
            }
        }
        let mut blocks = Vec::new();
        for _ in 0..read_varint(from)? {
            let mut b = BlockAt { rows: read_varint(from)? as usize, start: read_varint(from)?, ..BlockAt::default() };
            for _ in 0..n_cols + filtered.len() {
                b.lens.push(read_varint(from)? as u32);
            }
            for _ in &ranged {
                b.ranges.push(match read_val(from)? {
                    None => None,
                    Some(low) => Some((low, read_val(from)??)),
                });
            }
            blocks.push(b);
        }
        Some(Segment { id, file, rows: blocks.iter().map(|b| b.rows as u64).sum(), bytes, blocks, place, table: table.clone(), n_cols, ranged, filtered })
    }

    pub fn blocks(&self) -> usize {
        self.blocks.len()
    }

    pub fn rows_of(&self, block: usize) -> usize {
        self.blocks[block].rows
    }

    pub fn range(&self, block: usize, col: usize) -> Option<(Val, Val)> {
        let at = self.ranged.iter().position(|c| Some(*c) == self.place[col])?;
        self.blocks[block].ranges[at].clone()
    }

    fn piece(&self, block: usize, at: usize) -> R<Vec<u8>> {
        let b = &self.blocks[block];
        let start = b.start + b.lens[..at].iter().map(|l| u64::from(*l)).sum::<u64>();
        let mut bytes = vec![0u8; b.lens[at] as usize];
        self.file.read_exact_at(&mut bytes, start).map_err(|e| format!("reading rows: {e}"))?;
        Ok(bytes)
    }

    pub fn may_have(&self, block: usize, col: usize, v: &Val) -> bool {
        match self.filtered.iter().position(|c| Some(*c) == self.place[col]) {
            // What can't be read isn't ruled out: reading the block says why.
            Some(at) => self.piece(block, self.n_cols + at).is_ok_and(|bits| may_have(&bits, v.bytes())) || matches!(v, Val::Null),
            None => true,
        }
    }

    pub fn load(&self, block: usize, col: usize) -> R<Col> {
        let rows = self.blocks[block].rows;
        match self.place[col] {
            Some(at) => unpack(&self.piece(block, at)?, rows),
            None => {
                let ty = &self.table.cols[col].ty;
                Ok(constant(ty, &ty.default(), rows))
            }
        }
    }

    pub fn whole(&self, block: usize) -> R<Block> {
        let cols = (0..self.table.cols.len()).map(|c| self.load(block, c).map(Arc::new)).collect::<R<_>>()?;
        Ok(Block { cols, rows: self.blocks[block].rows })
    }

    /// The times its rows are between.
    pub fn times(&self) -> Option<(i64, i64)> {
        let col = self.table.time?;
        let all: Vec<(Val, Val)> = (0..self.blocks.len()).filter_map(|b| self.range(b, col)).collect();
        Some((all.iter().map(|r| r.0.i64()).min()?, all.iter().map(|r| r.1.i64()).max()?))
    }
}

fn same_kind(kept: &str, ty: &Type) -> bool {
    kept == ty.name() || matches!((type_named(kept), ty), (Ok(Type::Time(_)), Type::Time(_)) | (Ok(Type::Float | Type::Float32), Type::Float | Type::Float32))
        || (kept.starts_with("AggregateFunction(quantilesTDigest") && *ty == Type::Digest)
        || (kept.starts_with("AggregateFunction(uniq") && *ty == Type::Uniq)
}

/// One of the pieces a table is read in.
pub enum Piece {
    Disk(Arc<Segment>, usize),
    /// Rows not yet on disk, with the ranges worked out as they came.
    Chunk(Arc<Chunk>),
    Memory(Arc<Block>),
}

#[derive(Clone, Debug)]
pub struct Chunk {
    pub block: Block,
    ranges: Vec<Option<(Val, Val)>>,
}

impl Chunk {
    pub fn new(t: &Table, block: Block) -> Chunk {
        let ranges = (0..t.cols.len()).map(|c| if ranged(t, c) { range(&block.cols[c], &t.cols[c].ty) } else { None }).collect();
        Chunk { block, ranges }
    }
}

impl Piece {
    pub fn rows(&self) -> usize {
        match self {
            Piece::Disk(s, b) => s.rows_of(*b),
            Piece::Chunk(c) => c.block.rows,
            Piece::Memory(b) => b.rows,
        }
    }

    pub fn range(&self, col: usize) -> Option<(Val, Val)> {
        match self {
            Piece::Disk(s, b) => s.range(*b, col),
            Piece::Chunk(c) => c.ranges[col].clone(),
            Piece::Memory(_) => None,
        }
    }

    pub fn may_have(&self, col: usize, v: &Val) -> bool {
        match self {
            Piece::Disk(s, b) => s.may_have(*b, col, v),
            _ => true,
        }
    }

    pub fn load(&self, wanted: &BTreeSet<usize>, to: &mut [Option<Arc<Col>>]) -> R<()> {
        for &c in wanted {
            to[c] = Some(match self {
                Piece::Disk(s, b) => Arc::new(s.load(*b, c)?),
                Piece::Chunk(k) => k.block.cols[c].clone(),
                Piece::Memory(b) => b.cols[c].clone(),
            });
        }
        Ok(())
    }
}

/// A column's rows, picked from many blocks.
pub fn gather(ty: &Type, rows: &[(Arc<Block>, u32)], col: usize) -> Col {
    let mut b = Build::new(ty);
    rows.iter().for_each(|(block, i)| b.push_from(&block.cols[col], *i as usize));
    b.done()
}
