//! Values, their types and columns of them.
//!
//! A column holds a block's values one after another by what they are in memory (`Col`); its
//! `Type` says what they mean and how they print. Times are microseconds since 1970 whatever
//! their precision, so any two compare.

use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    /// Any width of unsigned number, in memory a u64.
    UInt,
    Int,
    Float,
    /// Kept as an f64, printed as the f32 it is.
    Float32,
    Bool,
    Str,
    /// Days since 1970.
    Date,
    /// Digits of a second it prints: 0 for `DateTime`, 3 or 6 for `DateTime64`.
    Time(u8),
    Nullable(Box<Type>),
    Array(Box<Type>),
    Tuple(Vec<Type>),
    /// In memory an array of (key, value).
    Map(Box<Type>, Box<Type>),
    /// `quantilesTDigestState`: a digest, serialized (`sketch.rs`).
    Digest,
    /// `uniqState`, serialized.
    Uniq,
    Interval(Unit),
    /// `NULL` by itself.
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl Type {
    pub fn plain(&self) -> &Type {
        match self {
            Type::Nullable(t) => t,
            t => t,
        }
    }

    pub fn is_nullable(&self) -> bool {
        matches!(self, Type::Nullable(_) | Type::Null)
    }

    pub fn nullable(self) -> Type {
        match self {
            t @ (Type::Nullable(_) | Type::Null | Type::Array(_) | Type::Map(..) | Type::Tuple(_)) => t,
            t => Type::Nullable(Box::new(t)),
        }
    }

    pub fn is_number(&self) -> bool {
        matches!(self.plain(), Type::UInt | Type::Int | Type::Float | Type::Float32 | Type::Bool)
    }

    pub fn is_float(&self) -> bool {
        matches!(self.plain(), Type::Float | Type::Float32)
    }

    /// What a missing value is: a join's other side, an aggregate of no rows.
    pub fn default(&self) -> Val {
        match self {
            Type::UInt | Type::Bool => Val::U(0),
            Type::Int | Type::Date | Type::Time(_) | Type::Interval(_) => Val::I(0),
            Type::Float | Type::Float32 => Val::F(0.0),
            Type::Str | Type::Digest | Type::Uniq => Val::S(Arc::from(&b""[..])),
            Type::Nullable(_) | Type::Null => Val::Null,
            Type::Array(_) | Type::Map(..) => Val::A(Vec::new()),
            Type::Tuple(of) => Val::A(of.iter().map(Type::default).collect()),
        }
    }

    /// The type both can be read as (`if`'s branches, an array's items).
    pub fn common(&self, other: &Type) -> Option<Type> {
        if self == other {
            return Some(self.clone());
        }
        Some(match (self, other) {
            (Type::Null, t) | (t, Type::Null) => t.clone().nullable(),
            (Type::Nullable(a), Type::Nullable(b)) => a.common(b)?.nullable(),
            (Type::Nullable(a), b) | (b, Type::Nullable(a)) => a.common(b)?.nullable(),
            (Type::Array(a), Type::Array(b)) => Type::Array(Box::new(a.common(b)?)),
            (Type::Tuple(a), Type::Tuple(b)) if a.len() == b.len() => Type::Tuple(a.iter().zip(b).map(|(a, b)| a.common(b)).collect::<Option<_>>()?),
            (Type::Time(a), Type::Time(b)) => Type::Time(*a.max(b)),
            (Type::Time(p), Type::Date) | (Type::Date, Type::Time(p)) => Type::Time(*p),
            (a, b) if a.is_number() && b.is_number() => match (a, b) {
                (a, b) if a.is_float() || b.is_float() => Type::Float,
                (Type::Int, _) | (_, Type::Int) => Type::Int,
                _ => Type::UInt,
            },
            _ => return None,
        })
    }

    /// As ClickHouse names it, for messages and `system.columns`.
    pub fn name(&self) -> String {
        match self {
            Type::UInt => "UInt64".into(),
            Type::Int => "Int64".into(),
            Type::Float => "Float64".into(),
            Type::Float32 => "Float32".into(),
            Type::Bool => "Bool".into(),
            Type::Str => "String".into(),
            Type::Date => "Date".into(),
            Type::Time(0) => "DateTime('UTC')".into(),
            Type::Time(p) => format!("DateTime64({p}, 'UTC')"),
            Type::Nullable(t) => format!("Nullable({})", t.name()),
            Type::Array(t) => format!("Array({})", t.name()),
            Type::Tuple(t) => format!("Tuple({})", t.iter().map(Type::name).collect::<Vec<_>>().join(", ")),
            Type::Map(k, v) => format!("Map({}, {})", k.name(), v.name()),
            Type::Digest => "AggregateFunction(quantilesTDigest)".into(),
            Type::Uniq => "AggregateFunction(uniq)".into(),
            Type::Interval(_) => "Interval".into(),
            Type::Null => "Nullable(Nothing)".into(),
        }
    }
}

/// One value, whatever its type: constants, and what isn't done a column at a time.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Null,
    U(u64),
    I(i64),
    F(f64),
    S(Arc<[u8]>),
    /// An array's items, or a tuple's.
    A(Vec<Val>),
}

impl Val {
    pub fn str(s: &str) -> Val {
        Val::S(Arc::from(s.as_bytes()))
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            Val::S(s) => s,
            _ => b"",
        }
    }

    pub fn f64(&self) -> f64 {
        match self {
            Val::U(v) => *v as f64,
            Val::I(v) => *v as f64,
            Val::F(v) => *v,
            _ => 0.0,
        }
    }

    pub fn i64(&self) -> i64 {
        match self {
            Val::U(v) => *v as i64,
            Val::I(v) => *v,
            Val::F(v) => *v as i64,
            _ => 0,
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Val::U(v) => *v != 0,
            Val::I(v) => *v != 0,
            Val::F(v) => *v != 0.0,
            _ => false,
        }
    }

    pub fn items(&self) -> &[Val] {
        match self {
            Val::A(v) => v,
            _ => &[],
        }
    }

    /// Order among values of one type (or of two that compare). NULL and NaN come last.
    pub fn order(&self, other: &Val) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        match (self, other) {
            (Val::Null, Val::Null) => Equal,
            (Val::Null, _) => Greater,
            (_, Val::Null) => Less,
            (Val::S(a), Val::S(b)) => a.cmp(b),
            (Val::U(a), Val::U(b)) => a.cmp(b),
            (Val::I(a), Val::I(b)) => a.cmp(b),
            (Val::U(a), Val::I(b)) => (*a as i128).cmp(&(*b as i128)),
            (Val::I(a), Val::U(b)) => (*a as i128).cmp(&(*b as i128)),
            (Val::A(a), Val::A(b)) => {
                for (a, b) in a.iter().zip(b) {
                    match a.order(b) {
                        Equal => {}
                        o => return o,
                    }
                }
                a.len().cmp(&b.len())
            }
            (a, b) => order_f64(a.f64(), b.f64()),
        }
    }
}

pub fn order_f64(a: f64, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    a.partial_cmp(&b).unwrap_or_else(|| match (a.is_nan(), b.is_nan()) {
        (true, true) => Equal,
        (true, _) => Greater,
        _ => Less,
    })
}

/// Strings one after another, each by its end.
#[derive(Clone, Debug, Default)]
pub struct Texts {
    pub bytes: Vec<u8>,
    pub ends: Vec<u32>,
}

impl Texts {
    pub fn get(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.bytes[start..self.ends[i] as usize]
    }

    pub fn push(&mut self, s: &[u8]) {
        self.bytes.extend_from_slice(s);
        self.ends.push(self.bytes.len() as u32);
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }
}

#[derive(Clone, Debug)]
pub enum Col {
    U(Vec<u64>),
    I(Vec<i64>),
    F(Vec<f64>),
    S(Arc<Texts>),
    /// Strings by their place in a list: one that repeats is there once, and picking rows moves
    /// numbers only.
    D(Arc<Texts>, Vec<u32>),
    /// Arrays (and maps, of pairs): each one's end in the items.
    A(Vec<u32>, Arc<Col>),
    T(Vec<Arc<Col>>, usize),
    /// Whether each is NULL, and the values (anything where they are).
    N(Vec<bool>, Arc<Col>),
    /// One value (a column of one), as many times.
    C(Arc<Col>, usize),
}

impl Col {
    pub fn len(&self) -> usize {
        match self {
            Col::U(v) => v.len(),
            Col::I(v) => v.len(),
            Col::F(v) => v.len(),
            Col::S(t) => t.len(),
            Col::D(_, codes) => codes.len(),
            Col::A(ends, _) => ends.len(),
            Col::T(_, n) | Col::C(_, n) => *n,
            Col::N(nulls, _) => nulls.len(),
        }
    }

    pub fn is_const(&self) -> bool {
        matches!(self, Col::C(..))
    }

    pub fn null(&self, i: usize) -> bool {
        match self {
            Col::N(nulls, _) => nulls[i],
            Col::C(c, _) => c.null(0),
            _ => false,
        }
    }

    pub fn f64(&self, i: usize) -> f64 {
        match self {
            Col::U(v) => v[i] as f64,
            Col::I(v) => v[i] as f64,
            Col::F(v) => v[i],
            Col::N(_, c) => c.f64(i),
            Col::C(c, _) => c.f64(0),
            _ => 0.0,
        }
    }

    pub fn i64(&self, i: usize) -> i64 {
        match self {
            Col::U(v) => v[i] as i64,
            Col::I(v) => v[i],
            Col::F(v) => v[i] as i64,
            Col::N(_, c) => c.i64(i),
            Col::C(c, _) => c.i64(0),
            _ => 0,
        }
    }

    pub fn u64(&self, i: usize) -> u64 {
        match self {
            Col::U(v) => v[i],
            Col::F(v) => v[i] as u64,
            c => c.i64(i) as u64,
        }
    }

    pub fn str(&self, i: usize) -> &[u8] {
        match self {
            Col::S(t) => t.get(i),
            Col::D(t, codes) => t.get(codes[i] as usize),
            Col::N(_, c) => c.str(i),
            Col::C(c, _) => c.str(0),
            _ => b"",
        }
    }

    /// Whether a condition holds: not zero, and not NULL.
    pub fn truthy(&self, i: usize) -> bool {
        match self {
            Col::U(v) => v[i] != 0,
            Col::I(v) => v[i] != 0,
            Col::F(v) => v[i] != 0.0,
            Col::N(nulls, c) => !nulls[i] && c.truthy(i),
            Col::C(c, _) => c.truthy(0),
            _ => false,
        }
    }

    pub fn range(ends: &[u32], i: usize) -> std::ops::Range<usize> {
        let start = if i == 0 { 0 } else { ends[i - 1] as usize };
        start..ends[i] as usize
    }

    pub fn get(&self, i: usize) -> Val {
        match self {
            Col::U(v) => Val::U(v[i]),
            Col::I(v) => Val::I(v[i]),
            Col::F(v) => Val::F(v[i]),
            Col::S(_) | Col::D(..) => Val::S(Arc::from(self.str(i))),
            Col::A(ends, items) => Val::A(Col::range(ends, i).map(|j| items.get(j)).collect()),
            Col::T(of, _) => Val::A(of.iter().map(|c| c.get(i)).collect()),
            Col::N(nulls, c) => {
                if nulls[i] {
                    Val::Null
                } else {
                    c.get(i)
                }
            }
            Col::C(c, _) => c.get(0),
        }
    }

    /// The rows named, in that order.
    pub fn take(&self, rows: &[u32]) -> Col {
        match self {
            Col::U(v) => Col::U(rows.iter().map(|&i| v[i as usize]).collect()),
            Col::I(v) => Col::I(rows.iter().map(|&i| v[i as usize]).collect()),
            Col::F(v) => Col::F(rows.iter().map(|&i| v[i as usize]).collect()),
            Col::S(t) => Col::D(t.clone(), rows.to_vec()),
            Col::D(t, codes) => Col::D(t.clone(), rows.iter().map(|&i| codes[i as usize]).collect()),
            Col::A(ends, items) => {
                let (mut to, mut picked) = (Vec::with_capacity(rows.len()), Vec::new());
                for &i in rows {
                    picked.extend(Col::range(ends, i as usize).map(|j| j as u32));
                    to.push(picked.len() as u32);
                }
                Col::A(to, Arc::new(items.take(&picked)))
            }
            Col::T(of, _) => Col::T(of.iter().map(|c| Arc::new(c.take(rows))).collect(), rows.len()),
            Col::N(nulls, c) => Col::N(rows.iter().map(|&i| nulls[i as usize]).collect(), Arc::new(c.take(rows))),
            Col::C(c, _) => Col::C(c.clone(), rows.len()),
        }
    }

    /// About what it takes in memory.
    pub fn weight(&self) -> usize {
        match self {
            Col::U(v) => v.len() * 8,
            Col::I(v) => v.len() * 8,
            Col::F(v) => v.len() * 8,
            Col::S(t) => t.bytes.len() + t.ends.len() * 4,
            Col::D(t, codes) => t.bytes.len() + t.ends.len() * 4 + codes.len() * 4,
            Col::A(ends, items) => ends.len() * 4 + items.weight(),
            Col::T(of, _) => of.iter().map(|c| c.weight()).sum(),
            Col::N(nulls, c) => nulls.len() + c.weight(),
            Col::C(c, _) => c.weight(),
        }
    }
}

/// A column being made, a value or a piece of a column at a time.
#[derive(Clone, Debug)]
pub enum Build {
    U(Vec<u64>),
    I(Vec<i64>),
    F(Vec<f64>),
    S(Texts),
    A(Vec<u32>, Box<Build>),
    T(Vec<Build>, usize),
    N(Vec<bool>, Box<Build>),
}

impl Build {
    pub fn new(ty: &Type) -> Build {
        match ty {
            Type::UInt | Type::Bool => Build::U(Vec::new()),
            Type::Int | Type::Date | Type::Time(_) | Type::Interval(_) => Build::I(Vec::new()),
            Type::Float | Type::Float32 => Build::F(Vec::new()),
            Type::Str | Type::Digest | Type::Uniq => Build::S(Texts::default()),
            Type::Array(t) => Build::A(Vec::new(), Box::new(Build::new(t))),
            Type::Map(k, v) => Build::A(Vec::new(), Box::new(Build::T(vec![Build::new(k), Build::new(v)], 0))),
            Type::Tuple(of) => Build::T(of.iter().map(Build::new).collect(), 0),
            Type::Nullable(t) => Build::N(Vec::new(), Box::new(Build::new(t))),
            Type::Null => Build::N(Vec::new(), Box::new(Build::U(Vec::new()))),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Build::U(v) => v.len(),
            Build::I(v) => v.len(),
            Build::F(v) => v.len(),
            Build::S(t) => t.len(),
            Build::A(ends, _) => ends.len(),
            Build::T(_, n) => *n,
            Build::N(nulls, _) => nulls.len(),
        }
    }

    /// A value, made the column's kind of number if it's another.
    pub fn push(&mut self, v: &Val) {
        match self {
            Build::U(to) => to.push(match v {
                Val::U(v) => *v,
                Val::F(f) => *f as u64,
                v => v.i64() as u64,
            }),
            Build::I(to) => to.push(v.i64()),
            Build::F(to) => to.push(v.f64()),
            Build::S(to) => to.push(v.bytes()),
            Build::A(ends, items) => {
                for v in v.items() {
                    items.push(v);
                }
                ends.push(items.len() as u32);
            }
            Build::T(of, n) => {
                let given = v.items();
                for (i, b) in of.iter_mut().enumerate() {
                    b.push(given.get(i).unwrap_or(&Val::Null));
                }
                *n += 1;
            }
            Build::N(nulls, b) => {
                nulls.push(*v == Val::Null);
                b.push(v);
            }
        }
    }

    /// Row `i` of a column of the same type.
    pub fn push_from(&mut self, c: &Col, i: usize) {
        match (&mut *self, c) {
            (Build::U(to), c) => to.push(c.u64(i)),
            (Build::I(to), c) => to.push(c.i64(i)),
            (Build::F(to), c) => to.push(c.f64(i)),
            (Build::S(to), c) => to.push(c.str(i)),
            (b, Col::C(c, _)) => b.push_from(c, 0),
            (Build::A(ends, items), Col::A(from, of)) => {
                for j in Col::range(from, i) {
                    items.push_from(of, j);
                }
                ends.push(items.len() as u32);
            }
            (Build::T(to, n), Col::T(of, _)) => {
                for (b, c) in to.iter_mut().zip(of) {
                    b.push_from(c, i);
                }
                *n += 1;
            }
            (Build::N(nulls, b), c) => {
                nulls.push(c.null(i));
                match c {
                    Col::N(_, c) => b.push_from(c, i),
                    c => b.push_from(c, i),
                }
            }
            (b, c) => b.push(&c.get(i)),
        }
    }

    pub fn extend(&mut self, c: &Col) {
        match (&mut *self, c) {
            (Build::U(to), Col::U(from)) => to.extend_from_slice(from),
            (Build::I(to), Col::I(from)) => to.extend_from_slice(from),
            (Build::F(to), Col::F(from)) => to.extend_from_slice(from),
            (b, c) => {
                for i in 0..c.len() {
                    b.push_from(c, i);
                }
            }
        }
    }

    pub fn done(self) -> Col {
        match self {
            Build::U(v) => Col::U(v),
            Build::I(v) => Col::I(v),
            Build::F(v) => Col::F(v),
            Build::S(t) => Col::S(Arc::new(t)),
            Build::A(ends, items) => Col::A(ends, Arc::new(items.done())),
            Build::T(of, n) => Col::T(of.into_iter().map(|b| Arc::new(b.done())).collect(), n),
            Build::N(nulls, b) => Col::N(nulls, Arc::new(b.done())),
        }
    }
}

/// `n` times one value of a type.
pub fn constant(ty: &Type, v: &Val, n: usize) -> Col {
    let mut b = Build::new(ty);
    b.push(v);
    Col::C(Arc::new(b.done()), n)
}

/// Rows, as columns of the same length.
#[derive(Clone, Debug, Default)]
pub struct Block {
    pub cols: Vec<Arc<Col>>,
    pub rows: usize,
}

impl Block {
    pub fn take(&self, rows: &[u32]) -> Block {
        Block { cols: self.cols.iter().map(|c| Arc::new(c.take(rows))).collect(), rows: rows.len() }
    }

    /// Blocks of the same types after one another.
    pub fn concat(types: &[Type], blocks: &[Block]) -> Block {
        if let [one] = blocks {
            return one.clone();
        }
        let mut to: Vec<Build> = types.iter().map(Build::new).collect();
        let mut rows = 0;
        for block in blocks {
            rows += block.rows;
            for (b, c) in to.iter_mut().zip(&block.cols) {
                b.extend(c);
            }
        }
        Block { cols: to.into_iter().map(|b| Arc::new(b.done())).collect(), rows }
    }
}

/// A row's value as bytes that are equal when the values are (`GROUP BY`, `IN`, `DISTINCT`).
/// Whole numbers of either sign come out the same if they're equal.
pub fn key_of(c: &Col, i: usize, to: &mut Vec<u8>) {
    match c {
        Col::U(v) => to.extend_from_slice(&v[i].to_le_bytes()),
        Col::I(v) => to.extend_from_slice(&v[i].to_le_bytes()),
        // -0 is 0, and a whole number is that number.
        Col::F(v) => match v[i] {
            f if f.fract() == 0.0 && f.abs() < 9e15 => to.extend_from_slice(&(f as i64).to_le_bytes()),
            f => {
                to.extend_from_slice(&f.to_bits().to_le_bytes());
                to.push(1);
            }
        },
        Col::S(_) | Col::D(..) => {
            let s = c.str(i);
            to.extend_from_slice(&(s.len() as u32).to_le_bytes());
            to.extend_from_slice(s);
        }
        Col::A(ends, items) => {
            let of = Col::range(ends, i);
            to.extend_from_slice(&(of.len() as u32).to_le_bytes());
            for j in of {
                key_of(items, j, to);
            }
        }
        Col::T(of, _) => of.iter().for_each(|c| key_of(c, i, to)),
        Col::N(nulls, c) => {
            if nulls[i] {
                to.push(0xff);
            } else {
                key_of(c, i, to);
            }
        }
        Col::C(c, _) => key_of(c, 0, to),
    }
}

/// Civil dates from days since 1970 and back (Howard Hinnant's algorithms).
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = ((doy - (153 * mp + 2) / 5 + 1) as u32, if mp < 10 { mp + 3 } else { mp - 9 } as u32);
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub const SECOND: i64 = 1_000_000;
pub const DAY: i64 = 86_400 * SECOND;

pub fn print_date(day: i64) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn print_time(us: i64, digits: u8) -> String {
    let (day, of) = (us.div_euclid(DAY), us.rem_euclid(DAY));
    let s = of / SECOND;
    let mut text = format!("{} {:02}:{:02}:{:02}", print_date(day), s / 3600, s / 60 % 60, s % 60);
    if digits > 0 {
        let part = of % SECOND / 10i64.pow(6 - u32::from(digits.min(6)));
        text += &format!(".{part:0width$}", width = usize::from(digits.min(6)));
    }
    text
}

/// A time as text in the forms that arrive: `2026-12-27`, with `T` or a space `12:30:01.123456`,
/// `Z` or an offset; or seconds (or milliseconds, microseconds, by their size) since 1970.
pub fn parse_time(text: &str) -> Option<i64> {
    let b = text.trim().as_bytes();
    if !b.is_empty() && b.iter().all(|c| c.is_ascii_digit() || *c == b'.') && !(b.len() >= 5 && b[4] == b'-') {
        let (whole, rest) = text.trim().split_once('.').unwrap_or((text.trim(), ""));
        let whole: i64 = whole.parse().ok()?;
        // By its digits: what's past the last one kept is cut off, not rounded.
        let part = |digits: usize| rest.bytes().chain(std::iter::repeat(b'0')).take(digits).try_fold(0, |n, c| c.is_ascii_digit().then(|| n * 10 + i64::from(c - b'0')));
        return match whole {
            s if s < 100_000_000_000 => Some(s * SECOND + part(6)?),
            ms if ms < 100_000_000_000_000 => Some(ms * 1000 + part(3)?),
            us => Some(us),
        };
    }
    let num = |from: usize, len: usize| -> Option<i64> { b.get(from..from + len)?.iter().try_fold(0i64, |n, c| c.is_ascii_digit().then(|| n * 10 + i64::from(c - b'0'))) };
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let (month, day) = (num(5, 2)?, num(8, 2)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut us = days(num(0, 4)?, month as u32, day as u32) * DAY;
    let mut at = 10;
    if matches!(b.get(at), Some(b'T' | b' ')) {
        us += (num(11, 2)? * 3600 + num(14, 2)? * 60) * SECOND;
        at = 16;
        if b.get(at) == Some(&b':') {
            us += num(17, 2)? * SECOND;
            at = 19;
        }
        if b.get(at) == Some(&b'.') {
            at += 1;
            let mut unit = 100_000;
            while let Some(c) = b.get(at).filter(|c| c.is_ascii_digit()) {
                us += i64::from(c - b'0') * unit;
                unit /= 10;
                at += 1;
            }
        }
        match b.get(at) {
            Some(sign @ (b'+' | b'-')) => {
                let off = (num(at + 1, 2)? * 60 + num(at + 4, 2).or_else(|| num(at + 3, 2)).unwrap_or(0)) * 60 * SECOND;
                us += if *sign == b'+' { -off } else { off };
                at = b.len();
            }
            Some(b'Z') => at += 1,
            _ => {}
        }
    }
    (at == b.len()).then_some(us)
}

/// `time` moved by `n` units of the calendar.
pub fn shift(us: i64, n: i64, unit: Unit) -> i64 {
    let months = |n: i64| {
        let (day, of) = (us.div_euclid(DAY), us.rem_euclid(DAY));
        let (y, m, d) = civil(day);
        let total = y * 12 + i64::from(m) - 1 + n;
        let (y, m) = (total.div_euclid(12), total.rem_euclid(12) as u32 + 1);
        let last = days(if m == 12 { y + 1 } else { y }, m % 12 + 1, 1) - days(y, m, 1);
        (days(y, m, 1) + i64::from(d).min(last) - 1) * DAY + of
    };
    match unit {
        Unit::Second => us + n * SECOND,
        Unit::Minute => us + n * 60 * SECOND,
        Unit::Hour => us + n * 3600 * SECOND,
        Unit::Day => us + n * DAY,
        Unit::Week => us + n * 7 * DAY,
        Unit::Month => months(n),
        Unit::Quarter => months(3 * n),
        Unit::Year => months(12 * n),
    }
}

/// The start of the `n` units `us` is in, counted from 1970 (weeks from its first Monday).
pub fn floor_to(us: i64, n: i64, unit: Unit) -> i64 {
    let n = n.max(1);
    let by = |size: i64, from: i64| (us - from).div_euclid(size * n) * size * n + from;
    match unit {
        Unit::Second => by(SECOND, 0),
        Unit::Minute => by(60 * SECOND, 0),
        Unit::Hour => by(3600 * SECOND, 0),
        Unit::Day => by(DAY, 0),
        Unit::Week => by(7 * DAY, 4 * DAY),
        Unit::Month | Unit::Quarter | Unit::Year => {
            let n = n * match unit {
                Unit::Month => 1,
                Unit::Quarter => 3,
                _ => 12,
            };
            let (y, m, _) = civil(us.div_euclid(DAY));
            // Months are counted from the year 0, as years and quarters are.
            let total = (y * 12 + i64::from(m) - 1).div_euclid(n) * n;
            days(total.div_euclid(12), total.rem_euclid(12) as u32 + 1, 1) * DAY
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_and_print() {
        for (text, printed) in [
            ("2026-12-27T12:30:01.123456Z", "2026-12-27 12:30:01.123456"),
            ("2026-12-27 12:30:01", "2026-12-27 12:30:01.000000"),
            ("2026-12-27T12:30:01.5+02:00", "2026-12-27 10:30:01.500000"),
            ("2026-12-27", "2026-12-27 00:00:00.000000"),
            ("1798374601", "2026-12-27 12:30:01.000000"),
            ("1798374601123", "2026-12-27 12:30:01.123000"),
        ] {
            assert_eq!(print_time(parse_time(text).unwrap(), 6), printed, "{text}");
        }
        for bad in ["", "yesterday", "2026-13-01", "2026-12-27x"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
        for day in [-719_000, -1, 0, 59, 60, 11_016, 20_814, 47_541] {
            let (y, m, d) = civil(day);
            assert_eq!(days(y, m, d), day);
        }
    }

    #[test]
    fn calendar_arithmetic() {
        let at = |t: &str| parse_time(t).unwrap();
        assert_eq!(shift(at("2026-03-31 10:00:00"), -1, Unit::Month), at("2026-02-28 10:00:00"));
        assert_eq!(shift(at("2024-02-29"), 1, Unit::Year), at("2025-02-28"));
        assert_eq!(floor_to(at("2026-12-27 12:34:56"), 5, Unit::Minute), at("2026-12-27 12:30:00"));
        assert_eq!(floor_to(at("2026-12-27 12:34:56"), 1, Unit::Week), at("2026-12-21"));
        assert_eq!(floor_to(at("2026-12-27 12:34:56"), 1, Unit::Quarter), at("2026-10-01"));
        assert_eq!(floor_to(at("2026-12-27 12:34:56"), 6, Unit::Hour), at("2026-12-27 12:00:00"));
    }
}
