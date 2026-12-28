//! A block's columns as bytes: each column by itself, made small by what it is (numbers near each
//! other, words that repeat), then compressed. Also the filters that say a block doesn't have a
//! value.

use crate::sketch::{hash, read_varint, varint};
use crate::types::{Col, Texts, Type, Val, order_f64};
use std::collections::HashMap;
use std::sync::Arc;

const SAME: u8 = 0;
/// Distances from the smallest, or from the value before, in as few bytes as they take.
const NEAR: u8 = 1;
const STEPS: u8 = 2;
const WHOLE: u8 = 3;
const FLOATS: u8 = 4;
const HALVES: u8 = 5;
const WORDS: u8 = 6;
const TEXTS: u8 = 7;
const NULLS: u8 = 8;
const NO_NULLS: u8 = 9;
const ARRAYS: u8 = 10;
const TUPLE: u8 = 11;

type R<T> = Result<T, String>;

const LEVEL: i32 = 3;

pub fn pack(c: &Col) -> R<Vec<u8>> {
    let mut raw = Vec::with_capacity(c.weight() / 2 + 16);
    write(c, &mut raw);
    let mut z = zstd::bulk::Compressor::new(LEVEL).map_err(|e| e.to_string())?;
    // A checksum in every piece: a disk's mistake is an error, not a wrong number.
    z.include_checksum(true).map_err(|e| e.to_string())?;
    let mut out = (raw.len() as u32).to_le_bytes().to_vec();
    out.extend(z.compress(&raw).map_err(|e| e.to_string())?);
    Ok(out)
}

/// The largest a block's column can be: a claim past it is damage.
const MAX_RAW: usize = 1 << 30;

pub fn unpack(bytes: &[u8], rows: usize) -> R<Col> {
    let (size, z) = bytes.split_first_chunk::<4>().ok_or("a column is cut short")?;
    let size = u32::from_le_bytes(*size) as usize;
    if size > MAX_RAW {
        return Err("a column is damaged".into());
    }
    let raw = zstd::bulk::decompress(z, size).map_err(|e| format!("a column is damaged: {e}"))?;
    let c = read(&mut raw.as_slice(), rows).ok_or("a column is damaged")?;
    if c.len() != rows {
        return Err("a column hasn't the rows it should".into());
    }
    Ok(c)
}

fn width_of(max: u64) -> u8 {
    match max {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

/// Numbers a byte's place at a time: the high bytes, nearly all the same, are together.
fn planes(values: impl Iterator<Item = u64> + Clone, width: u8, to: &mut Vec<u8>) {
    for b in 0..width {
        to.extend(values.clone().map(|v| (v >> (8 * b)) as u8));
    }
}

fn from_planes(from: &mut &[u8], width: u8, n: usize) -> Option<Vec<u64>> {
    if !matches!(width, 1 | 2 | 4 | 8) {
        return None;
    }
    let mut out = vec![0u64; n];
    for b in 0..width {
        let plane = from.split_off(..n)?;
        out.iter_mut().zip(plane).for_each(|(v, p)| *v |= u64::from(*p) << (8 * b));
    }
    Some(out)
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

fn numbers(v: &[i64], to: &mut Vec<u8>) {
    let (Some(min), Some(max)) = (v.iter().min(), v.iter().max()) else {
        to.push(SAME);
        to.extend_from_slice(&0i64.to_le_bytes());
        return;
    };
    if min == max {
        to.push(SAME);
        to.extend_from_slice(&min.to_le_bytes());
        return;
    }
    let near = width_of(max.wrapping_sub(*min) as u64);
    let steps = v.windows(2).map(|w| zigzag(w[1].wrapping_sub(w[0]))).max().unwrap_or(0);
    let step = width_of(steps);
    if step < near {
        to.push(STEPS);
        to.push(step);
        to.extend_from_slice(&v[0].to_le_bytes());
        planes(v.windows(2).map(|w| zigzag(w[1].wrapping_sub(w[0]))), step, to);
    } else {
        to.push(NEAR);
        to.push(near);
        to.extend_from_slice(&min.to_le_bytes());
        planes(v.iter().map(|x| x.wrapping_sub(*min) as u64), near, to);
    }
}

fn read_numbers(from: &mut &[u8], n: usize) -> Option<Vec<i64>> {
    let tag = *from.split_off_first()?;
    let eight = |from: &mut &[u8]| Some(i64::from_le_bytes(from.split_off(..8)?.try_into().ok()?));
    match tag {
        SAME => Some(vec![eight(from)?; n]),
        NEAR => {
            let width = *from.split_off_first()?;
            let min = eight(from)?;
            Some(from_planes(from, width, n)?.into_iter().map(|v| min.wrapping_add(v as i64)).collect())
        }
        STEPS => {
            let width = *from.split_off_first()?;
            let mut at = eight(from)?;
            let steps = from_planes(from, width, n.checked_sub(1)?)?;
            let mut out = Vec::with_capacity(n);
            out.push(at);
            out.extend(steps.into_iter().map(|s| {
                at = at.wrapping_add(unzigzag(s));
                at
            }));
            Some(out)
        }
        _ => None,
    }
}

fn texts(t: &Texts, to: &mut Vec<u8>) {
    let lens: Vec<i64> = (0..t.len()).map(|i| t.get(i).len() as i64).collect();
    numbers(&lens, to);
    to.extend_from_slice(&t.bytes);
}

fn read_texts(from: &mut &[u8], n: usize) -> Option<Texts> {
    let lens = read_numbers(from, n)?;
    let mut end = 0usize;
    let mut ends = Vec::with_capacity(n);
    for l in lens {
        end = end.checked_add(usize::try_from(l).ok()?)?;
        ends.push(u32::try_from(end).ok()?);
    }
    Some(Texts { bytes: from.split_off(..end)?.to_vec(), ends })
}

fn write(c: &Col, to: &mut Vec<u8>) {
    match c {
        Col::U(v) => {
            to.push(b'U');
            numbers(&v.iter().map(|v| *v as i64).collect::<Vec<_>>(), to);
        }
        Col::I(v) => {
            to.push(b'I');
            numbers(v, to);
        }
        Col::F(v) => {
            to.push(b'F');
            if v.iter().all(|f| f.fract() == 0.0 && f.abs() < 9e15 && !(*f == 0.0 && f.is_sign_negative())) {
                to.push(WHOLE);
                numbers(&v.iter().map(|f| *f as i64).collect::<Vec<_>>(), to);
            } else if v.iter().all(|f| f64::from(*f as f32) == *f) {
                to.push(HALVES);
                planes(v.iter().map(|f| u64::from((*f as f32).to_bits())), 4, to);
            } else {
                to.push(FLOATS);
                planes(v.iter().map(|f| f.to_bits()), 8, to);
            }
        }
        Col::S(_) | Col::D(..) => {
            to.push(b'S');
            let n = c.len();
            let mut words = Texts::default();
            let mut at: HashMap<&[u8], i64> = HashMap::new();
            let mut places = Vec::with_capacity(n);
            for i in 0..n {
                let s = c.str(i);
                let next = at.len() as i64;
                places.push(*at.entry(s).or_insert_with(|| {
                    words.push(s);
                    next
                }));
                // Mostly different: as they are.
                if at.len() > 64 && at.len() * 3 > (i + 1) * 2 {
                    break;
                }
            }
            if places.len() == n && at.len() * 2 <= n.max(2) {
                to.push(WORDS);
                varint(to, words.len() as u64);
                texts(&words, to);
                numbers(&places, to);
            } else {
                to.push(TEXTS);
                let mut all = Texts::default();
                (0..n).for_each(|i| all.push(c.str(i)));
                texts(&all, to);
            }
        }
        Col::N(nulls, inner) => {
            to.push(b'N');
            if nulls.iter().any(|n| *n) {
                to.push(NULLS);
                to.extend(nulls.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |b, (i, n)| b | u8::from(*n) << i)));
            } else {
                to.push(NO_NULLS);
            }
            write(inner, to);
        }
        Col::A(ends, items) => {
            to.push(ARRAYS);
            let lens: Vec<i64> = (0..ends.len()).map(|i| Col::range(ends, i).len() as i64).collect();
            numbers(&lens, to);
            write(items, to);
        }
        Col::T(of, _) => {
            to.push(TUPLE);
            to.push(of.len() as u8);
            of.iter().for_each(|c| write(c, to));
        }
        Col::C(one, n) => write(&one.take(&vec![0; *n]), to),
    }
}

fn read(from: &mut &[u8], n: usize) -> Option<Col> {
    Some(match *from.split_off_first()? {
        b'U' => Col::U(read_numbers(from, n)?.into_iter().map(|v| v as u64).collect()),
        b'I' => Col::I(read_numbers(from, n)?),
        b'F' => Col::F(match *from.split_off_first()? {
            WHOLE => read_numbers(from, n)?.into_iter().map(|v| v as f64).collect(),
            HALVES => from_planes(from, 4, n)?.into_iter().map(|v| f64::from(f32::from_bits(v as u32))).collect(),
            FLOATS => from_planes(from, 8, n)?.into_iter().map(f64::from_bits).collect(),
            _ => return None,
        }),
        b'S' => match *from.split_off_first()? {
            WORDS => {
                let words = read_varint(from)? as usize;
                if words > n.max(1) {
                    return None;
                }
                let words = read_texts(from, words)?;
                let places: Vec<u32> = read_numbers(from, n)?.into_iter().map(|v| v as u32).collect();
                if places.iter().any(|p| *p as usize >= words.len()) {
                    return None;
                }
                Col::D(Arc::new(words), places)
            }
            TEXTS => Col::S(Arc::new(read_texts(from, n)?)),
            _ => return None,
        },
        b'N' => {
            let nulls = match *from.split_off_first()? {
                NULLS => {
                    let bits = from.split_off(..n.div_ceil(8))?;
                    (0..n).map(|i| bits[i / 8] >> (i % 8) & 1 == 1).collect()
                }
                NO_NULLS => vec![false; n],
                _ => return None,
            };
            Col::N(nulls, Arc::new(read(from, n)?))
        }
        ARRAYS => {
            let mut end = 0u32;
            let mut ends = Vec::with_capacity(n);
            for l in read_numbers(from, n)? {
                end = end.checked_add(u32::try_from(l).ok()?)?;
                ends.push(end);
            }
            Col::A(ends, Arc::new(read(from, end as usize)?))
        }
        TUPLE => {
            let parts = *from.split_off_first()?;
            Col::T((0..parts).map(|_| read(from, n).map(Arc::new)).collect::<Option<_>>()?, n)
        }
        _ => return None,
    })
}

/// The smallest and largest of a column that has an order worth keeping.
pub fn range(c: &Col, ty: &Type) -> Option<(Val, Val)> {
    if c.len() == 0 || !matches!(ty, Type::UInt | Type::Int | Type::Float | Type::Float32 | Type::Str | Type::Date | Type::Time(_)) {
        return None;
    }
    let (mut low, mut high) = (0, 0);
    let order = |a: usize, b: usize| match c {
        Col::U(v) => v[a].cmp(&v[b]),
        Col::I(v) => v[a].cmp(&v[b]),
        Col::F(v) => order_f64(v[a], v[b]),
        c => c.str(a).cmp(c.str(b)),
    };
    for i in 1..c.len() {
        if order(i, low).is_lt() {
            low = i;
        }
        if order(i, high).is_gt() {
            high = i;
        }
    }
    let (low, high) = (c.get(low), c.get(high));
    // Long strings aren't worth their room.
    (low.bytes().len().max(high.bytes().len()) <= 128).then_some((low, high))
}

/// Ten bits a value, seven looks: one in a hundred answers "maybe" wrongly.
pub fn filter(c: &Col) -> Vec<u8> {
    let mut bits = vec![0u8; (c.len() * 10).div_ceil(8).next_power_of_two().max(8)];
    let mask = bits.len() as u64 * 8 - 1;
    for i in 0..c.len() {
        looks(c.str(i), mask).for_each(|at| bits[(at / 8) as usize] |= 1 << (at % 8));
    }
    bits
}

pub fn may_have(bits: &[u8], v: &[u8]) -> bool {
    bits.is_empty() || looks(v, bits.len() as u64 * 8 - 1).all(|at| bits[(at / 8) as usize] >> (at % 8) & 1 == 1)
}

fn looks(v: &[u8], mask: u64) -> impl Iterator<Item = u64> {
    let h = hash(v);
    let step = (h >> 32) | 1;
    (0..7u64).map(move |i| h.wrapping_add(i.wrapping_mul(step)) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Build;

    #[test]
    fn columns_come_back_as_they_were() {
        let mut all: Vec<Col> = vec![
            Col::U(vec![5; 1000]),
            Col::U(vec![u64::MAX, 0, 7]),
            Col::U(vec![]),
            Col::I((0..5000).map(|i| 1_798_374_601_000_000 + i * 1500 - (i % 7) * 90).collect()),
            Col::I(vec![i64::MIN, i64::MAX, 0]),
            Col::F(vec![1.0, 2.0, -3.0]),
            Col::F(vec![0.5, f64::from(12.3f32), f64::NAN]),
            Col::F(vec![0.1, 0.2, f64::INFINITY, -0.0]),
        ];
        let mut b = Build::new(&Type::Map(Box::new(Type::Str), Box::new(Type::Str)));
        let pair = |k: &str, v: &str| Val::A(vec![Val::str(k), Val::str(v)]);
        b.push(&Val::A(vec![pair("a", "1"), pair("b", "é")]));
        b.push(&Val::A(vec![]));
        b.push(&Val::A(vec![pair("a", "2")]));
        all.push(b.done());
        for n in [0usize, 1, 2, 3000] {
            for ty in [Type::Str, Type::Str.nullable(), Type::UInt.nullable()] {
                let mut b = Build::new(&ty);
                for i in 0..n {
                    b.push(&if ty.is_nullable() && i % 3 == 0 { Val::Null } else if ty.plain() == &Type::UInt { Val::U(i as u64) } else { Val::str(&format!("word {}", i % 1000)) });
                }
                all.push(b.done());
            }
            let mut b = Build::new(&Type::Str);
            (0..n).for_each(|i| b.push(&Val::str(&format!("line {i} {}", "x".repeat(i % 50)))));
            all.push(b.done());
        }
        for c in all {
            let packed = pack(&c).unwrap();
            let back = unpack(&packed, c.len()).unwrap();
            assert_eq!(back.len(), c.len());
            for i in 0..c.len() {
                let (a, b) = (c.get(i), back.get(i));
                assert!(a == b || (a.f64().is_nan() && b.f64().is_nan()), "{a:?} {b:?}");
            }
            // Damage is found, wherever it is.
            for at in [4, packed.len() / 2, packed.len() - 1] {
                let mut bad = packed.clone();
                bad[at] ^= 0x55;
                assert!(unpack(&bad, c.len()).is_err(), "byte {at} of {}", packed.len());
            }
        }
    }

    #[test]
    fn filters_never_say_no_wrongly() {
        let mut b = Build::new(&Type::Str);
        (0..8192).for_each(|i| b.push(&Val::str(&format!("{i:x}"))));
        let bits = filter(&b.done());
        assert!((0..8192).all(|i| may_have(&bits, format!("{i:x}").as_bytes())));
        let wrong = (0..10_000).filter(|i| may_have(&bits, format!("other {i}").as_bytes())).count();
        assert!(wrong < 300, "{wrong} of 10,000");
    }
}
