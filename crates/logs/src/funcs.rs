//! The functions of single rows: what each answers with, and how it's worked out for a column.
//!
//! A function gets its arguments as columns of one length. NULLs are taken off before it runs and
//! put back after (its answer is NULL where any argument is), unless it says it takes them itself.

use crate::sql::type_named;
use crate::types::{Build, Col, DAY, SECOND, Texts, Type, Unit, Val, constant, floor_to, order_f64, parse_time, print_date, print_time, shift};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

pub struct Args<'a> {
    pub cols: &'a [Arc<Col>],
    pub types: &'a [Type],
    pub out: &'a Type,
    pub n: usize,
}

type Out = Result<Col, String>;

#[derive(Clone, Copy)]
pub struct Fun {
    pub run: fn(&Args) -> Out,
    /// Whether it takes NULLs itself.
    pub nulls: bool,
}

impl std::fmt::Debug for Fun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a function")
    }
}

const fn plain(run: fn(&Args) -> Out) -> Fun {
    Fun { run, nulls: false }
}

const fn own(run: fn(&Args) -> Out) -> Fun {
    Fun { run, nulls: true }
}

impl Args<'_> {
    fn str(&self, arg: usize, i: usize) -> &[u8] {
        self.cols[arg].str(i)
    }

    /// The type an argument has once its NULLs are off.
    fn ty(&self, arg: usize) -> &Type {
        self.types[arg].plain()
    }

    fn u(&self, f: impl Fn(usize) -> u64) -> Out {
        Ok(Col::U((0..self.n).map(f).collect()))
    }

    fn bool(&self, f: impl Fn(usize) -> bool) -> Out {
        Ok(Col::U((0..self.n).map(|i| u64::from(f(i))).collect()))
    }

    fn i(&self, f: impl Fn(usize) -> i64) -> Out {
        Ok(Col::I((0..self.n).map(f).collect()))
    }

    fn f(&self, f: impl Fn(usize) -> f64) -> Out {
        Ok(Col::F((0..self.n).map(f).collect()))
    }

    fn text(&self, f: impl Fn(usize, &mut Vec<u8>)) -> Out {
        let mut t = Texts::default();
        for i in 0..self.n {
            f(i, &mut t.bytes);
            t.ends.push(t.bytes.len() as u32);
        }
        Ok(Col::S(Arc::new(t)))
    }

    /// An argument that has to be the same for every row.
    fn fixed(&self, arg: usize, what: &str) -> Result<Val, String> {
        match &*self.cols[arg] {
            Col::C(c, _) => Ok(c.get(0)),
            c if self.n == 1 => Ok(c.get(0)),
            _ => Err(format!("{what} has to be a constant")),
        }
    }
}

/// What `name` is for arguments of these types: how it runs and what it answers with.
pub fn find(name: &str, t: &[Type], fixed: &[Option<Val>]) -> Result<(Fun, Type), String> {
    let count = |min: usize, max: usize| if (min..=max).contains(&t.len()) { Ok(()) } else { Err(format!("{name} takes {min} to {max} arguments, not {}", t.len())) };
    let nullable = |ty: Type| if t.iter().any(Type::is_nullable) { ty.nullable() } else { ty };
    let common = |of: &[Type]| -> Result<Type, String> {
        let mut all = of.first().cloned().unwrap_or(Type::Null);
        for t in &of[1.min(of.len())..] {
            all = all.common(t).ok_or_else(|| format!("{name}: {} and {} have nothing in common", all.name(), t.name()))?;
        }
        Ok(all)
    };
    let digits = |arg: usize| fixed.get(arg).and_then(Option::as_ref).map_or(3, |v| v.i64().clamp(0, 6) as u8);
    Ok(match name {
        "plus" | "minus" => {
            count(2, 2)?;
            let (a, b) = (t[0].plain(), t[1].plain());
            match (a, b) {
                (Type::Interval(_), Type::Time(_) | Type::Date) if name == "plus" => (plain(|a| moved(a, 1, 0)), nullable(after_shift(b, a))),
                (Type::Time(_) | Type::Date, Type::Interval(_)) => (if name == "plus" { plain(|a| moved(a, 0, 1)) } else { plain(|a| moved(a, 0, -1)) }, nullable(after_shift(a, b))),
                (Type::Time(_), Type::Time(_)) if name == "minus" => (plain(|a| a.i(|i| (a.cols[0].i64(i) - a.cols[1].i64(i)) / SECOND)), nullable(Type::Int)),
                (Type::Date, Type::Date) if name == "minus" => (plain(|a| a.i(|i| a.cols[0].i64(i) - a.cols[1].i64(i))), nullable(Type::Int)),
                (Type::Time(_) | Type::Date, n) if n.is_number() => (if name == "plus" { plain(|a| later(a, 1)) } else { plain(|a| later(a, -1)) }, nullable(a.clone())),
                (a, b) if a.is_number() && b.is_number() => {
                    let out = match a.common(b).expect("both are numbers") {
                        Type::Float32 => Type::Float,
                        Type::UInt | Type::Bool if name == "minus" => Type::Int,
                        Type::Bool => Type::UInt,
                        t => t,
                    };
                    (if name == "plus" { plain(|a| math(a, i64::wrapping_add, |x, y| x + y)) } else { plain(|a| math(a, i64::wrapping_sub, |x, y| x - y)) }, nullable(out))
                }
                _ => return Err(format!("{name} of {} and {}", a.name(), b.name())),
            }
        }
        "multiply" => {
            numbers(name, t, 2)?;
            let out = match t[0].plain().common(t[1].plain()).expect("both are numbers") {
                Type::Float32 => Type::Float,
                Type::Bool => Type::UInt,
                t => t,
            };
            (plain(|a| math(a, i64::wrapping_mul, |x, y| x * y)), nullable(out))
        }
        "divide" => {
            numbers(name, t, 2)?;
            (plain(|a| a.f(|i| a.cols[0].f64(i) / a.cols[1].f64(i))), nullable(Type::Float))
        }
        "intDiv" | "modulo" => {
            numbers(name, t, 2)?;
            let out = if t.iter().all(|t| matches!(t.plain(), Type::UInt | Type::Bool)) { Type::UInt } else { Type::Int };
            (if name == "intDiv" { plain(|a| whole(a, i64::wrapping_div, |x, y| x / y)) } else { plain(|a| whole(a, i64::wrapping_rem, |x, y| x % y)) }, nullable(out))
        }
        "negate" => {
            numbers(name, t, 1)?;
            if t[0].is_float() { (plain(|a| a.f(|i| -a.cols[0].f64(i))), nullable(Type::Float)) } else { (plain(|a| a.i(|i| a.cols[0].i64(i).wrapping_neg())), nullable(Type::Int)) }
        }
        "equals" | "notEquals" | "less" | "lessOrEquals" | "greater" | "greaterOrEquals" => {
            count(2, 2)?;
            comparable(&t[0], &t[1])?;
            let run: fn(&Args) -> Out = match name {
                "equals" => |a| compare(a, |o| o.is_eq()),
                "notEquals" => |a| compare(a, |o| o.is_ne()),
                "less" => |a| compare(a, |o| o.is_lt()),
                "lessOrEquals" => |a| compare(a, |o| o.is_le()),
                "greater" => |a| compare(a, |o| o.is_gt()),
                _ => |a| compare(a, |o| o.is_ge()),
            };
            (plain(run), nullable(Type::UInt))
        }
        "and" | "or" => {
            count(1, usize::MAX)?;
            (if name == "and" { own(|a| logic(a, false)) } else { own(|a| logic(a, true)) }, nullable(Type::UInt))
        }
        "not" => {
            count(1, 1)?;
            (plain(|a| a.bool(|i| !a.cols[0].truthy(i))), nullable(Type::UInt))
        }
        "isNull" | "isNotNull" => {
            count(1, 1)?;
            (if name == "isNull" { own(|a| a.bool(|i| a.cols[0].null(i))) } else { own(|a| a.bool(|i| !a.cols[0].null(i))) }, Type::UInt)
        }
        "if" => {
            count(3, 3)?;
            (own(choose), common(&t[1..])?)
        }
        "multiIf" => {
            if t.len() < 3 || t.len() % 2 == 0 {
                return Err("multiIf takes conditions with their values, and one value more".into());
            }
            let values: Vec<Type> = t.iter().enumerate().filter(|(i, _)| i % 2 == 1 || *i == t.len() - 1).map(|(_, t)| t.clone()).collect();
            (own(choose), common(&values)?)
        }
        "ifNull" | "coalesce" => {
            count(1, usize::MAX)?;
            let mut out = common(t)?;
            if t.iter().any(|t| !t.is_nullable()) {
                out = out.plain().clone();
            }
            (own(first_there), out)
        }
        "assumeNotNull" => {
            count(1, 1)?;
            (own(|a| convert(&a.cols[0], &a.types[0], a.out)), t[0].plain().clone())
        }
        "ifNotFinite" => {
            numbers(name, t, 2)?;
            (plain(|a| a.f(|i| Some(a.cols[0].f64(i)).filter(|v| v.is_finite()).unwrap_or_else(|| a.cols[1].f64(i)))), nullable(Type::Float))
        }
        "isNaN" | "isFinite" => {
            numbers(name, t, 1)?;
            (if name == "isNaN" { plain(|a| a.bool(|i| a.cols[0].f64(i).is_nan())) } else { plain(|a| a.bool(|i| a.cols[0].f64(i).is_finite())) }, nullable(Type::UInt))
        }
        "greatest" | "least" => {
            count(1, usize::MAX)?;
            (if name == "greatest" { plain(|a| extreme(a, std::cmp::Ordering::Greater)) } else { plain(|a| extreme(a, std::cmp::Ordering::Less)) }, common(t)?)
        }
        "round" | "floor" | "ceil" => {
            count(1, 2)?;
            numbers(name, &t[..1], 1)?;
            let run: fn(&Args) -> Out = match name {
                "round" => |a| rounded(a, f64::round_ties_even),
                "floor" => |a| rounded(a, f64::floor),
                _ => |a| rounded(a, f64::ceil),
            };
            (plain(run), nullable(if t[0].is_float() { Type::Float } else { t[0].plain().clone() }))
        }
        "abs" => {
            numbers(name, t, 1)?;
            if t[0].is_float() { (plain(|a| a.f(|i| a.cols[0].f64(i).abs())), nullable(Type::Float)) } else { (plain(|a| a.u(|i| a.cols[0].i64(i).unsigned_abs())), nullable(Type::UInt)) }
        }

        "toString" => {
            count(1, 1)?;
            (plain(|a| convert(&a.cols[0], a.ty(0), &Type::Str)), nullable(Type::Str))
        }
        "CAST" => {
            count(2, 2)?;
            let ty = fixed[1].as_ref().map(|v| String::from_utf8_lossy(v.bytes()).into_owned()).unwrap_or_default();
            let ty = type_named(&ty)?;
            (own(|a| convert(&a.cols[0], &a.types[0], a.out)), if t[0].is_nullable() { ty.nullable() } else { ty })
        }
        "toUInt8" | "toUInt16" | "toUInt32" | "toUInt64" | "toInt8" | "toInt16" | "toInt32" | "toInt64" | "toFloat64" | "toFloat32" | "toBool" => {
            count(1, 1)?;
            let out = type_named(&name[2..])?;
            let run: fn(&Args) -> Out = match name {
                "toUInt8" => |a| narrow(a, 8),
                "toUInt16" => |a| narrow(a, 16),
                "toUInt32" => |a| narrow(a, 32),
                _ => |a| convert(&a.cols[0], a.ty(0), a.out.plain()),
            };
            (plain(run), nullable(out))
        }
        "toDate" => {
            count(1, 2)?;
            (plain(|a| convert(&a.cols[0], a.ty(0), &Type::Date)), nullable(Type::Date))
        }
        "toDateTime" => {
            count(1, 2)?;
            (plain(|a| to_time(a, 0)), nullable(Type::Time(0)))
        }
        "toDateTime64" => {
            count(1, 3)?;
            (plain(|a| to_time(a, 6)), nullable(Type::Time(digits(1))))
        }
        "fromUnixTimestamp" | "fromUnixTimestamp64Second" => {
            count(1, 2)?;
            (plain(|a| a.i(|i| a.cols[0].i64(i).saturating_mul(SECOND))), nullable(Type::Time(0)))
        }
        "fromUnixTimestamp64Milli" => {
            count(1, 2)?;
            (plain(|a| a.i(|i| a.cols[0].i64(i).saturating_mul(1000))), nullable(Type::Time(3)))
        }
        "fromUnixTimestamp64Micro" => {
            count(1, 2)?;
            (plain(|a| a.i(|i| a.cols[0].i64(i))), nullable(Type::Time(6)))
        }
        "toUnixTimestamp" => {
            count(1, 2)?;
            (plain(|a| {
                let t = convert(&a.cols[0], a.ty(0), &Type::Time(6))?;
                a.u(|i| t.i64(i).div_euclid(SECOND).max(0) as u64)
            }), nullable(Type::UInt))
        }
        "toUnixTimestamp64Milli" | "toUnixTimestamp64Micro" => {
            count(1, 1)?;
            times(name, &t[0])?;
            (if name == "toUnixTimestamp64Milli" { plain(|a| a.i(|i| a.cols[0].i64(i).div_euclid(1000))) } else { plain(|a| a.i(|i| a.cols[0].i64(i))) }, nullable(Type::Int))
        }
        "toStartOfSecond" | "toStartOfMinute" | "toStartOfFiveMinutes" | "toStartOfFifteenMinutes" | "toStartOfHour" | "toStartOfDay" => {
            count(1, 2)?;
            times(name, &t[0])?;
            let run: fn(&Args) -> Out = match name {
                "toStartOfSecond" => |a| start_of(a, 1, Unit::Second),
                "toStartOfMinute" => |a| start_of(a, 1, Unit::Minute),
                "toStartOfFiveMinutes" => |a| start_of(a, 5, Unit::Minute),
                "toStartOfFifteenMinutes" => |a| start_of(a, 15, Unit::Minute),
                "toStartOfHour" => |a| start_of(a, 1, Unit::Hour),
                _ => |a| start_of(a, 1, Unit::Day),
            };
            (plain(run), nullable(Type::Time(0)))
        }
        "toMonday" | "toStartOfMonth" | "toStartOfQuarter" | "toStartOfYear" => {
            count(1, 2)?;
            times(name, &t[0])?;
            let run: fn(&Args) -> Out = match name {
                "toMonday" => |a| start_day(a, Unit::Week),
                "toStartOfMonth" => |a| start_day(a, Unit::Month),
                "toStartOfQuarter" => |a| start_day(a, Unit::Quarter),
                _ => |a| start_day(a, Unit::Year),
            };
            (plain(run), nullable(Type::Date))
        }
        "toStartOfInterval" => {
            count(2, 3)?;
            times(name, &t[0])?;
            let Type::Interval(unit) = t[1] else { return Err("toStartOfInterval takes an INTERVAL".into()) };
            let run: fn(&Args) -> Out = |a| {
                let Type::Interval(unit) = a.types[1] else { unreachable!("looked at above") };
                let n = a.fixed(1, "an interval")?.i64();
                let c = convert(&a.cols[0], a.ty(0), &Type::Time(6))?;
                let day = *a.out.plain() == Type::Date;
                a.i(|i| {
                    let from = floor_to(c.i64(i), n, unit);
                    if day { from.div_euclid(DAY) } else { from }
                })
            };
            (plain(run), nullable(if matches!(unit, Unit::Week | Unit::Month | Unit::Quarter | Unit::Year) { Type::Date } else { Type::Time(0) }))
        }
        "interval" => {
            count(2, 2)?;
            (plain(|a| a.i(|i| a.cols[0].i64(i))), t[1].clone())
        }
        "dateDiff" => {
            count(3, 4)?;
            (plain(|a| {
                let unit = a.fixed(0, "dateDiff's unit")?;
                let unit = String::from_utf8_lossy(unit.bytes()).to_ascii_lowercase();
                let (from, to) = (convert(&a.cols[1], a.ty(1), &Type::Time(6))?, convert(&a.cols[2], a.ty(2), &Type::Time(6))?);
                let size = match unit.trim_end_matches('s') {
                    "microsecond" => 1,
                    "millisecond" => 1000,
                    "second" => SECOND,
                    "minute" => 60 * SECOND,
                    "hour" => 3600 * SECOND,
                    "day" => DAY,
                    _ => return Err(format!("dateDiff in {unit}s isn't here")),
                };
                a.i(|i| to.i64(i).div_euclid(size) - from.i64(i).div_euclid(size))
            }), nullable(Type::Int))
        }

        "length" => {
            count(1, 1)?;
            (plain(|a| match &*a.cols[0] {
                Col::A(ends, _) => a.u(|i| Col::range(ends, i).len() as u64),
                c => a.u(|i| c.str(i).len() as u64),
            }), nullable(Type::UInt))
        }
        "empty" | "notEmpty" => {
            strings(name, t, 1)?;
            (if name == "empty" { plain(|a| a.bool(|i| a.str(0, i).is_empty())) } else { plain(|a| a.bool(|i| !a.str(0, i).is_empty())) }, nullable(Type::UInt))
        }
        "startsWith" | "endsWith" => {
            strings(name, t, 2)?;
            (if name == "startsWith" { plain(|a| a.bool(|i| a.str(0, i).starts_with(a.str(1, i)))) } else { plain(|a| a.bool(|i| a.str(0, i).ends_with(a.str(1, i)))) }, nullable(Type::UInt))
        }
        "position" | "positionCaseInsensitive" | "positionCaseInsensitiveUTF8" => {
            strings(name, t, 2)?;
            (if name == "position" { plain(|a| place(a, false)) } else { plain(|a| place(a, true)) }, nullable(Type::UInt))
        }
        "lower" | "upper" => {
            strings(name, t, 1)?;
            (if name == "lower" { plain(|a| a.text(|i, to| to.extend(a.str(0, i).iter().map(u8::to_ascii_lowercase)))) } else { plain(|a| a.text(|i, to| to.extend(a.str(0, i).iter().map(u8::to_ascii_uppercase)))) }, nullable(Type::Str))
        }
        "substring" | "substr" => {
            count(2, 3)?;
            (plain(|a| a.text(|i, to| {
                let s = a.str(0, i);
                let (from, len) = piece(a.cols[1].i64(i), a.cols.get(2).map(|c| c.i64(i)), s.len());
                to.extend_from_slice(&s[from..from + len]);
            })), nullable(Type::Str))
        }
        "substringUTF8" => {
            count(2, 3)?;
            (plain(|a| a.text(|i, to| {
                let s = String::from_utf8_lossy(a.str(0, i));
                let (from, len) = piece(a.cols[1].i64(i), a.cols.get(2).map(|c| c.i64(i)), s.chars().count());
                to.extend(s.chars().skip(from).take(len).collect::<String>().into_bytes());
            })), nullable(Type::Str))
        }
        "concat" => {
            count(1, usize::MAX)?;
            (plain(|a| {
                let parts = a.cols.iter().zip(a.types).map(|(c, t)| convert(c, t.plain(), &Type::Str)).collect::<Result<Vec<_>, _>>()?;
                a.text(|i, to| parts.iter().for_each(|p| to.extend_from_slice(p.str(i))))
            }), nullable(Type::Str))
        }
        "replaceAll" | "replace" => {
            strings(name, t, 3)?;
            (plain(|a| a.text(|i, to| {
                let (mut s, what, with) = (a.str(0, i), a.str(1, i), a.str(2, i));
                while let Some(at) = find_bytes(s, what).filter(|_| !what.is_empty()) {
                    to.extend_from_slice(&s[..at]);
                    to.extend_from_slice(with);
                    s = &s[at + what.len()..];
                }
                to.extend_from_slice(s);
            })), nullable(Type::Str))
        }
        "like" | "ilike" => {
            strings(name, t, 2)?;
            (if name == "like" { plain(|a| a.bool(|i| like(a.str(0, i), a.str(1, i), false))) } else { plain(|a| a.bool(|i| like(a.str(0, i), a.str(1, i), true))) }, nullable(Type::UInt))
        }
        "match" => {
            strings(name, t, 2)?;
            (plain(|a| {
                let pattern = a.fixed(1, "a pattern")?;
                let re = regex(&String::from_utf8_lossy(pattern.bytes()))?;
                a.bool(|i| re.is_match(a.str(0, i)))
            }), nullable(Type::UInt))
        }
        "splitByChar" => {
            strings(name, t, 2)?;
            (plain(|a| {
                let (mut ends, mut items) = (Vec::with_capacity(a.n), Texts::default());
                for i in 0..a.n {
                    let sep = *a.str(0, i).first().ok_or("splitByChar needs a character")?;
                    a.str(1, i).split(|c| *c == sep).for_each(|p| items.push(p));
                    ends.push(items.len() as u32);
                }
                Ok(Col::A(ends, Arc::new(Col::S(Arc::new(items)))))
            }), Type::Array(Box::new(Type::Str)))
        }
        "cityHash64" | "sipHash64" | "xxHash64" => {
            count(1, usize::MAX)?;
            // Not that hash, which nobody compares with another's: one that stays the same here.
            (own(|a| a.u(|i| {
                let mut key = Vec::new();
                a.cols.iter().for_each(|c| crate::types::key_of(c, i, &mut key));
                crate::sketch::hash(&key)
            })), Type::UInt)
        }
        "JSONExtractString" | "JSONExtractUInt" | "JSONExtractInt" | "JSONExtractFloat" | "JSONExtractBool" => {
            count(2, 2)?;
            let run: fn(&Args) -> Out = match name {
                "JSONExtractString" => |a| a.text(|i, to| if let Some(serde_json::Value::String(s)) = json_at(a, i) { to.extend_from_slice(s.as_bytes()) }),
                "JSONExtractUInt" => |a| a.u(|i| json_at(a, i).and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64))).unwrap_or(0)),
                "JSONExtractInt" => |a| a.i(|i| json_at(a, i).and_then(|v| v.as_i64()).unwrap_or(0)),
                "JSONExtractFloat" => |a| a.f(|i| json_at(a, i).and_then(|v| v.as_f64()).unwrap_or(0.0)),
                _ => |a| a.bool(|i| json_at(a, i).and_then(|v| v.as_bool()).unwrap_or(false)),
            };
            let out = match name {
                "JSONExtractString" => Type::Str,
                "JSONExtractInt" => Type::Int,
                "JSONExtractFloat" => Type::Float,
                "JSONExtractBool" => Type::Bool,
                _ => Type::UInt,
            };
            (plain(run), nullable(out))
        }

        "array" => {
            let of = common(t)?;
            (own(|a| {
                let Type::Array(of) = a.out else { unreachable!("an array's type") };
                let mut b = Build::new(of);
                let cols = a.cols.iter().zip(a.types).map(|(c, t)| convert(c, t, of)).collect::<Result<Vec<_>, _>>()?;
                for i in 0..a.n {
                    cols.iter().for_each(|c| b.push_from(c, i));
                }
                Ok(Col::A((1..=a.n).map(|i| (i * cols.len()) as u32).collect(), Arc::new(b.done())))
            }), Type::Array(Box::new(of)))
        }
        "tuple" => (own(|a| Ok(Col::T(a.cols.to_vec(), a.n))), Type::Tuple(t.to_vec())),
        "tupleElement" => {
            count(2, 2)?;
            let Type::Tuple(of) = &t[0] else { return Err(format!("{} has no parts", t[0].name())) };
            let i = fixed[1].as_ref().map_or(0, Val::i64);
            let ty = usize::try_from(i - 1).ok().and_then(|i| of.get(i)).ok_or("a tuple has no such part")?;
            (own(|a| {
                let i = a.fixed(1, "a tuple's part")?.i64() as usize - 1;
                Ok(match &*a.cols[0] {
                    Col::T(of, _) => (*of[i]).clone(),
                    Col::C(c, n) => match &**c {
                        Col::T(of, _) => Col::C(of[i].clone(), *n),
                        _ => return Err("not a tuple".into()),
                    },
                    _ => return Err("not a tuple".into()),
                })
            }), ty.clone())
        }
        "arrayElement" => {
            count(2, 2)?;
            match &t[0] {
                Type::Array(of) => (own(|a| {
                    let mut b = Build::new(a.out);
                    let default = a.out.default();
                    for i in 0..a.n {
                        with_array(&a.cols[0], i, |items, of| match a.cols[1].i64(i) {
                            at if at > 0 && at as usize <= of.len() => b.push_from(items, of.start + at as usize - 1),
                            at if at < 0 && at.unsigned_abs() as usize <= of.len() => b.push_from(items, of.end - at.unsigned_abs() as usize),
                            _ => b.push(&default),
                        });
                    }
                    Ok(b.done())
                }), (**of).clone()),
                Type::Map(_, v) => (own(|a| {
                    let mut b = Build::new(a.out);
                    let default = a.out.default();
                    for i in 0..a.n {
                        with_array(&a.cols[0], i, |items, mut of| match items {
                            Col::T(kv, _) => match of.find(|&j| kv[0].str(j) == a.cols[1].str(i)) {
                                Some(j) => b.push_from(&kv[1], j),
                                None => b.push(&default),
                            },
                            _ => b.push(&default),
                        });
                    }
                    Ok(b.done())
                }), (**v).clone()),
                other => return Err(format!("{} has no items", other.name())),
            }
        }
        "mapKeys" | "mapValues" => {
            count(1, 1)?;
            let Type::Map(k, v) = &t[0] else { return Err(format!("{name} takes a map")) };
            let run: fn(&Args) -> Out = if name == "mapKeys" { |a| map_side(a, 0) } else { |a| map_side(a, 1) };
            (own(run), Type::Array(if name == "mapKeys" { k.clone() } else { v.clone() }))
        }
        "mapContains" => {
            count(2, 2)?;
            (own(|a| {
                let mut out = Vec::with_capacity(a.n);
                for i in 0..a.n {
                    with_array(&a.cols[0], i, |items, mut of| out.push(u64::from(matches!(items, Col::T(kv, _) if of.any(|j| kv[0].str(j) == a.cols[1].str(i))))));
                }
                Ok(Col::U(out))
            }), Type::UInt)
        }
        "has" => {
            count(2, 2)?;
            (own(|a| {
                let mut out = Vec::with_capacity(a.n);
                for i in 0..a.n {
                    let what = a.cols[1].get(i);
                    with_array(&a.cols[0], i, |items, mut of| out.push(u64::from(of.any(|j| items.get(j).order(&what).is_eq()))));
                }
                Ok(Col::U(out))
            }), Type::UInt)
        }
        "arraySlice" => {
            count(2, 3)?;
            let Type::Array(_) = &t[0] else { return Err("arraySlice takes an array".into()) };
            (own(|a| {
                let Type::Array(of) = a.out else { unreachable!("an array's type") };
                let (mut ends, mut b) = (Vec::with_capacity(a.n), Build::new(of));
                for i in 0..a.n {
                    with_array(&a.cols[0], i, |items, of| {
                        let (from, len) = piece(a.cols[1].i64(i), a.cols.get(2).map(|c| c.i64(i)), of.len());
                        (of.start + from..of.start + from + len).for_each(|j| b.push_from(items, j));
                    });
                    ends.push(b.len() as u32);
                }
                Ok(Col::A(ends, Arc::new(b.done())))
            }), t[0].clone())
        }
        "arrayStringConcat" => {
            count(1, 2)?;
            (own(|a| a.text(|i, to| {
                with_array(&a.cols[0], i, |items, of| {
                    for (k, j) in of.enumerate() {
                        if k > 0 && let Some(sep) = a.cols.get(1) {
                            to.extend_from_slice(sep.str(i));
                        }
                        to.extend_from_slice(items.str(j));
                    }
                });
            })), Type::Str)
        }
        "transform" => {
            count(3, 4)?;
            let Type::Array(to) = &t[2] else { return Err("transform takes two arrays".into()) };
            let out = match t.get(3) {
                Some(d) => to.common(d).ok_or("transform's values and default have nothing in common")?,
                None => t[0].clone(),
            };
            (own(|a| {
                let (from, to) = (a.fixed(1, "transform's list")?, a.fixed(2, "transform's list")?);
                let key = |c: &Col, i: usize| {
                    let mut k = Vec::new();
                    crate::types::key_of(c, i, &mut k);
                    k
                };
                let mut at: HashMap<Vec<u8>, &Val> = HashMap::new();
                let Type::Array(of) = &a.types[1] else { return Err("transform takes two arrays".into()) };
                for (f, t) in from.items().iter().zip(to.items()) {
                    at.entry(key(&constant(of, f, 1), 0)).or_insert(t);
                }
                let mut b = Build::new(a.out);
                for i in 0..a.n {
                    match at.get(&key(&a.cols[0], i)) {
                        Some(v) => b.push(v),
                        None => b.push(&a.cols.get(3).unwrap_or(&a.cols[0]).get(i)),
                    }
                }
                Ok(b.done())
            }), out)
        }
        _ => return Err(format!("Unknown function {name}")),
    })
}

fn numbers(name: &str, t: &[Type], n: usize) -> Result<(), String> {
    if t.len() != n || !t.iter().all(Type::is_number) {
        return Err(format!("{name} takes {n} number(s), not ({})", t.iter().map(Type::name).collect::<Vec<_>>().join(", ")));
    }
    Ok(())
}

fn strings(name: &str, t: &[Type], n: usize) -> Result<(), String> {
    if t.len() != n || !t.iter().all(|t| *t.plain() == Type::Str) {
        return Err(format!("{name} takes {n} string(s), not ({})", t.iter().map(Type::name).collect::<Vec<_>>().join(", ")));
    }
    Ok(())
}

fn times(name: &str, t: &Type) -> Result<(), String> {
    if matches!(t.plain(), Type::Time(_) | Type::Date) { Ok(()) } else { Err(format!("{name} takes a time, not {}", t.name())) }
}

fn comparable(a: &Type, b: &Type) -> Result<(), String> {
    let (p, q) = (a.plain(), b.plain());
    let time = |t: &Type| matches!(t, Type::Time(_) | Type::Date);
    // A time beside a string is that string read as a time.
    if p.common(q).is_some() || *p == Type::Null || *q == Type::Null || (time(p) && *q == Type::Str) || (*p == Type::Str && time(q)) || (time(p) && q.is_number()) || (p.is_number() && time(q)) {
        return Ok(());
    }
    Err(format!("{} and {} don't compare", a.name(), b.name()))
}

fn math(a: &Args, whole: fn(i64, i64) -> i64, real: fn(f64, f64) -> f64) -> Out {
    let (x, y) = (&a.cols[0], &a.cols[1]);
    match a.out.plain() {
        Type::Float => a.f(|i| real(x.f64(i), y.f64(i))),
        // Two's complement: the same bits either way.
        Type::UInt => a.u(|i| whole(x.i64(i), y.i64(i)) as u64),
        _ => a.i(|i| whole(x.i64(i), y.i64(i))),
    }
}

fn whole(a: &Args, signed: fn(i64, i64) -> i64, unsigned: fn(u64, u64) -> u64) -> Out {
    let (x, y) = (&a.cols[0], &a.cols[1]);
    if (0..a.n).any(|i| y.i64(i) == 0) {
        return Err("division by zero".into());
    }
    if *a.out.plain() == Type::UInt { a.u(|i| unsigned(x.u64(i), y.u64(i))) } else { a.i(|i| signed(x.i64(i), y.i64(i))) }
}

/// A time a number later: of seconds for a time, of days for a date.
fn later(a: &Args, sign: i64) -> Out {
    let by = if *a.ty(0) == Type::Date { 1 } else { SECOND } * sign;
    a.i(|i| a.cols[0].i64(i) + a.cols[1].i64(i) * by)
}

/// What a time is after an interval: a date moved by hours is a time.
fn after_shift(t: &Type, by: &Type) -> Type {
    match (t, by) {
        (Type::Date, Type::Interval(Unit::Second | Unit::Minute | Unit::Hour)) => Type::Time(0),
        _ => t.clone(),
    }
}

/// `a.cols[time]` moved by the interval in the other argument, forwards or (`sign` -1) back.
fn moved(a: &Args, time: usize, sign: i64) -> Out {
    let sign = if sign < 0 { -1 } else { 1 };
    let Type::Interval(unit) = *a.ty(1 - time) else { return Err("not an interval".into()) };
    let (t, by) = (convert(&a.cols[time], a.ty(time), &Type::Time(6))?, &a.cols[1 - time]);
    let day = *a.out.plain() == Type::Date;
    a.i(|i| {
        let to = shift(t.i64(i), by.i64(i) * sign, unit);
        if day { to.div_euclid(DAY) } else { to }
    })
}

fn start_of(a: &Args, n: i64, unit: Unit) -> Out {
    let c = convert(&a.cols[0], a.ty(0), &Type::Time(6))?;
    a.i(|i| floor_to(c.i64(i), n, unit))
}

fn start_day(a: &Args, unit: Unit) -> Out {
    let c = convert(&a.cols[0], a.ty(0), &Type::Time(6))?;
    a.i(|i| floor_to(c.i64(i), 1, unit).div_euclid(DAY))
}

fn to_time(a: &Args, digits: u8) -> Out {
    let c = convert(&a.cols[0], a.ty(0), &Type::Time(6))?;
    if digits == 0 { a.i(|i| c.i64(i).div_euclid(SECOND) * SECOND) } else { Ok(c) }
}

fn narrow(a: &Args, bits: u32) -> Out {
    let c = convert(&a.cols[0], a.ty(0), &Type::UInt)?;
    a.u(|i| c.u64(i) & ((1 << bits) - 1))
}

fn compare(a: &Args, yes: fn(std::cmp::Ordering) -> bool) -> Out {
    let (p, q) = (a.ty(0), a.ty(1));
    let time = |t: &Type| matches!(t, Type::Time(_) | Type::Date);
    // Dates and times are compared as times, beside whatever they're beside.
    let (x, y) = if p != q && (time(p) || time(q)) {
        (Arc::new(convert(&a.cols[0], p, &Type::Time(6))?), Arc::new(convert(&a.cols[1], q, &Type::Time(6))?))
    } else {
        (a.cols[0].clone(), a.cols[1].clone())
    };
    match (&*x, &*y) {
        (Col::I(v), Col::C(c, _)) if matches!(**c, Col::I(_)) => {
            let to = c.i64(0);
            Ok(Col::U(v.iter().map(|v| u64::from(yes(v.cmp(&to)))).collect()))
        }
        (Col::U(v), Col::C(c, _)) if matches!(**c, Col::U(_)) => {
            let to = c.u64(0);
            Ok(Col::U(v.iter().map(|v| u64::from(yes(v.cmp(&to)))).collect()))
        }
        _ if *p == Type::Str => a.bool(|i| yes(x.str(i).cmp(y.str(i)))),
        _ if p.is_float() || q.is_float() => a.bool(|i| {
            let (x, y) = (x.f64(i), y.f64(i));
            // NaN is unequal to everything.
            if x.is_nan() || y.is_nan() { yes(std::cmp::Ordering::Less) && yes(std::cmp::Ordering::Greater) } else { yes(order_f64(x, y)) }
        }),
        _ if (p.is_number() || time(p)) && (q.is_number() || time(q)) => {
            let wide = |c: &Col, unsigned: bool, i: usize| if unsigned { i128::from(c.u64(i)) } else { i128::from(c.i64(i)) };
            let (pu, qu) = (matches!(p, Type::UInt | Type::Bool), matches!(q, Type::UInt | Type::Bool));
            a.bool(|i| yes(wide(&x, pu, i).cmp(&wide(&y, qu, i))))
        }
        _ => a.bool(|i| yes(x.get(i).order(&y.get(i)))),
    }
}

/// AND (`or` false) or OR: NULL where the NULLs would decide it.
fn logic(a: &Args, or: bool) -> Out {
    let mut out = vec![u64::from(!or); a.n];
    let mut unknown = vec![false; if a.out.is_nullable() { a.n } else { 0 }];
    for c in a.cols {
        for (i, o) in out.iter_mut().enumerate() {
            if !unknown.is_empty() && c.null(i) {
                unknown[i] = true;
            } else if c.truthy(i) == or {
                *o = u64::from(or);
            }
        }
    }
    if unknown.is_empty() {
        return Ok(Col::U(out));
    }
    for (u, o) in unknown.iter_mut().zip(&out) {
        *u &= *o != u64::from(or);
    }
    Ok(Col::N(unknown, Arc::new(Col::U(out))))
}

/// `if` and `multiIf`: conditions with their values, and what it is otherwise.
fn choose(a: &Args) -> Out {
    let last = a.cols.len() - 1;
    let values: Vec<Arc<Col>> = (0..=last)
        .map(|k| if k % 2 == 1 || k == last { convert(&a.cols[k], &a.types[k], a.out).map(Arc::new) } else { Ok(a.cols[k].clone()) })
        .collect::<Result<_, String>>()?;
    let pick = |i: usize| (0..last).step_by(2).find(|&k| values[k].truthy(i)).map_or(last, |k| k + 1);
    // Short words picked by conditions: a list of them, and each row's place in it.
    if *a.out == Type::Str && (1..=last).step_by(2).chain([last]).all(|k| values[k].is_const()) {
        let (mut list, mut at) = (Texts::default(), vec![0u32; last + 1]);
        for k in (1..=last).step_by(2).chain([last]) {
            at[k] = list.len() as u32;
            list.push(values[k].str(0));
        }
        return Ok(Col::D(Arc::new(list), (0..a.n).map(|i| at[pick(i)]).collect()));
    }
    let mut b = Build::new(a.out);
    for i in 0..a.n {
        b.push_from(&values[pick(i)], i);
    }
    Ok(b.done())
}

fn first_there(a: &Args) -> Out {
    if !a.types[0].is_nullable() {
        return convert(&a.cols[0], &a.types[0], a.out);
    }
    let cols: Vec<Col> = a.cols.iter().zip(a.types).map(|(c, t)| convert(c, t, &if t.is_nullable() { a.out.clone().nullable() } else { a.out.clone() })).collect::<Result<_, _>>()?;
    let mut b = Build::new(a.out);
    for i in 0..a.n {
        let c = cols.iter().find(|c| !c.null(i)).unwrap_or(&cols[cols.len() - 1]);
        match c {
            Col::N(nulls, inner) if !nulls[i] && !a.out.is_nullable() => b.push_from(inner, i),
            c => b.push_from(c, i),
        }
    }
    Ok(b.done())
}

fn extreme(a: &Args, want: std::cmp::Ordering) -> Out {
    let out = a.out.plain();
    let cols: Vec<Col> = a.cols.iter().zip(a.types).map(|(c, t)| convert(c, t.plain(), out)).collect::<Result<_, _>>()?;
    if *out == Type::Float {
        return a.f(|i| cols.iter().map(|c| c.f64(i)).reduce(|x, y| if order_f64(y, x) == want { y } else { x }).unwrap_or(0.0));
    }
    let mut b = Build::new(out);
    for i in 0..a.n {
        b.push(&cols.iter().map(|c| c.get(i)).reduce(|x, y| if y.order(&x) == want { y } else { x }).unwrap_or(Val::Null));
    }
    Ok(b.done())
}

fn rounded(a: &Args, how: fn(f64) -> f64) -> Out {
    if !a.types[0].is_float() {
        return Ok((*a.cols[0]).clone());
    }
    let digits = a.cols.get(1).map_or(Ok(0), |_| a.fixed(1, "how many digits").map(|v| v.i64()))?;
    let by = 10f64.powi(digits.clamp(-15, 15) as i32);
    a.f(|i| how(a.cols[0].f64(i) * by) / by)
}

/// Where a piece of `len` things starts (counted from 1, or from the end below 0) and its length.
fn piece(from: i64, take: Option<i64>, len: usize) -> (usize, usize) {
    let start = match from {
        f if f > 0 => (f as usize - 1).min(len),
        f => len.saturating_sub(f.unsigned_abs() as usize),
    };
    let rest = len - start;
    let take = match take {
        None => rest,
        Some(n) if n >= 0 => rest.min(n as usize),
        Some(n) => rest.saturating_sub(n.unsigned_abs() as usize),
    };
    (start, take)
}

fn find_bytes(s: &[u8], what: &[u8]) -> Option<usize> {
    memchr::memmem::find(s, what)
}

fn place(a: &Args, any_case: bool) -> Out {
    if !any_case {
        return a.u(|i| find_bytes(a.str(0, i), a.str(1, i)).map_or(0, |at| at as u64 + 1));
    }
    let low = |s: &[u8]| s.to_ascii_lowercase();
    let mut needle = (low(a.cols[1].str(0)), a.cols[1].is_const());
    let mut out = Vec::with_capacity(a.n);
    let mut folded = Vec::new();
    for i in 0..a.n {
        if !needle.1 {
            needle.0 = low(a.str(1, i));
        }
        folded.clear();
        folded.extend(a.str(0, i).iter().map(u8::to_ascii_lowercase));
        out.push(find_bytes(&folded, &needle.0).map_or(0, |at| at as u64 + 1));
    }
    Ok(Col::U(out))
}

/// LIKE: `%` is anything, `_` one character, a backslash takes the next as it is.
fn like(s: &[u8], pattern: &[u8], any_case: bool) -> bool {
    let same = |a: u8, b: u8| if any_case { a.eq_ignore_ascii_case(&b) } else { a == b };
    let (mut i, mut p) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while i < s.len() {
        match pattern.get(p) {
            Some(b'%') => {
                back = Some((p + 1, i));
                p += 1;
                continue;
            }
            Some(b'_') => {
                // A character is as long as its first byte says.
                i += match s[i] {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => 1,
                };
                p += 1;
                continue;
            }
            Some(b'\\') if pattern.get(p + 1).is_some_and(|c| same(*c, s[i])) => {
                i += 1;
                p += 2;
                continue;
            }
            Some(c) if *c != b'\\' && same(*c, s[i]) => {
                i += 1;
                p += 1;
                continue;
            }
            _ => {}
        }
        let Some((to_p, from_i)) = back else { return false };
        back = Some((to_p, from_i + 1));
        (p, i) = (to_p, from_i + 1);
    }
    pattern[p.min(pattern.len())..].iter().all(|c| *c == b'%')
}

/// Patterns are the schema's and the dashboard's own: a few, each compiled once.
fn regex(pattern: &str) -> Result<Arc<regex::bytes::Regex>, String> {
    static KNOWN: LazyLock<Mutex<HashMap<String, Arc<regex::bytes::Regex>>>> = LazyLock::new(Mutex::default);
    let mut known = KNOWN.lock().unwrap();
    if let Some(re) = known.get(pattern) {
        return Ok(re.clone());
    }
    let re = Arc::new(regex::bytes::RegexBuilder::new(pattern).size_limit(1 << 20).build().map_err(|e| format!("the pattern `{pattern}`: {e}"))?);
    if known.len() > 100 {
        known.clear();
    }
    known.insert(pattern.to_owned(), re.clone());
    Ok(re)
}

fn json_at(a: &Args, i: usize) -> Option<serde_json::Value> {
    let key = std::str::from_utf8(a.str(1, i)).ok()?;
    match serde_json::from_slice(a.str(0, i)).ok()? {
        serde_json::Value::Object(mut o) => o.remove(key),
        _ => None,
    }
}

/// Row `i`'s array: the items it's in, and which of them.
pub fn with_array(c: &Col, i: usize, f: impl FnOnce(&Col, std::ops::Range<usize>)) {
    match c {
        Col::A(ends, items) => f(items, Col::range(ends, i)),
        Col::C(c, _) => with_array(c, 0, f),
        Col::N(_, c) => with_array(c, i, f),
        _ => f(&Col::U(Vec::new()), 0..0),
    }
}

fn map_side(a: &Args, side: usize) -> Out {
    match &*a.cols[0] {
        Col::A(ends, items) => match &**items {
            Col::T(kv, _) => Ok(Col::A(ends.clone(), kv[side].clone())),
            _ => Err("not a map".into()),
        },
        _ => Err("not a map's column".into()),
    }
}

/// A column as another type: numbers, strings, times.
pub fn convert(c: &Col, from: &Type, to: &Type) -> Out {
    if from == to {
        return Ok(c.clone());
    }
    let n = c.len();
    if let Col::C(one, n) = c {
        return Ok(Col::C(Arc::new(convert(one, from, to)?), *n));
    }
    match (from, to) {
        (Type::Null, to) => {
            let mut b = Build::new(to);
            let v = if to.is_nullable() { Val::Null } else { to.default() };
            (0..n).for_each(|_| b.push(&v));
            return Ok(b.done());
        }
        (Type::Nullable(f), Type::Nullable(t)) => {
            let Col::N(nulls, inner) = c else { return Err("a nullable column without its NULLs".into()) };
            // What's under a NULL needn't read as the other type.
            if **f == Type::Str && **t != Type::Str {
                let mut b = Build::new(to);
                for (i, null) in nulls.iter().enumerate() {
                    b.push(&if *null { Val::Null } else { convert(&inner.take(&[i as u32]), f, t)?.get(0) });
                }
                return Ok(b.done());
            }
            return Ok(Col::N(nulls.clone(), Arc::new(convert(inner, f, t)?)));
        }
        (f, Type::Nullable(t)) => return Ok(Col::N(vec![false; n], Arc::new(convert(c, f, t)?))),
        (Type::Nullable(f), t) => {
            let Col::N(nulls, inner) = c else { return Err("a nullable column without its NULLs".into()) };
            let mut b = Build::new(t);
            let default = t.default();
            let whole = convert(inner, f, t)?;
            for (i, null) in nulls.iter().enumerate() {
                if *null { b.push(&default) } else { b.push_from(&whole, i) }
            }
            return Ok(b.done());
        }
        _ => {}
    }
    let i64s = |f: &dyn Fn(usize) -> i64| Col::I((0..n).map(f).collect());
    let text = |f: &dyn Fn(usize) -> String| {
        let mut t = Texts::default();
        (0..n).for_each(|i| t.push(f(i).as_bytes()));
        Col::S(Arc::new(t))
    };
    Ok(match (from, to) {
        (Type::UInt | Type::Bool, Type::UInt) => c.clone(),
        (f, Type::Bool) if f.is_number() => Col::U((0..n).map(|i| u64::from(c.truthy(i))).collect()),
        (f, Type::UInt) if f.is_number() => Col::U((0..n).map(|i| c.u64(i)).collect()),
        (f, Type::Int) if f.is_number() => i64s(&|i| c.i64(i)),
        (f, Type::Float) if f.is_number() => Col::F((0..n).map(|i| c.f64(i)).collect()),
        (f, Type::Float32) if f.is_number() => Col::F((0..n).map(|i| f64::from(c.f64(i) as f32)).collect()),
        (Type::Time(_), Type::UInt | Type::Int | Type::Float) => convert(&i64s(&|i| c.i64(i).div_euclid(SECOND)), &Type::Int, to)?,
        (Type::Date, Type::UInt | Type::Int | Type::Float) => convert(c, &Type::Int, to)?,
        (Type::Time(_), Type::Time(p)) => match 10i64.pow(6 - u32::from(*p.min(&6))) {
            1 => c.clone(),
            unit => i64s(&|i| c.i64(i).div_euclid(unit) * unit),
        },
        (Type::Date, Type::Time(_)) => i64s(&|i| c.i64(i) * DAY),
        (Type::Time(_), Type::Date) => i64s(&|i| c.i64(i).div_euclid(DAY)),
        (f, Type::Time(_)) if f.is_number() => i64s(&|i| (c.f64(i) * 1e6) as i64),
        (f, Type::Date) if f.is_number() => i64s(&|i| if c.i64(i) > 65_535 { c.i64(i).div_euclid(86_400) } else { c.i64(i) }),
        (Type::UInt | Type::Bool, Type::Str) if *from == Type::UInt => text(&|i| c.u64(i).to_string()),
        (Type::Bool, Type::Str) => text(&|i| c.truthy(i).to_string()),
        (Type::Int, Type::Str) => text(&|i| c.i64(i).to_string()),
        (Type::Float, Type::Str) => text(&|i| print_float(c.f64(i))),
        (Type::Float32, Type::Str) => text(&|i| print_float32(c.f64(i) as f32)),
        (Type::Date, Type::Str) => text(&|i| print_date(c.i64(i))),
        (Type::Time(p), Type::Str) => text(&|i| print_time(c.i64(i), *p)),
        (Type::Str, to) => {
            let mut b = Build::new(to);
            for i in 0..n {
                let s = String::from_utf8_lossy(c.str(i));
                b.push(&read(&s, to).ok_or_else(|| format!("`{}` isn't a {}", s.chars().take(40).collect::<String>(), to.name()))?);
            }
            b.done()
        }
        (Type::Array(f), Type::Array(t)) => match c {
            Col::A(ends, items) => Col::A(ends.clone(), Arc::new(convert(items, f, t)?)),
            _ => return Err("not an array's column".into()),
        },
        (Type::Tuple(f), Type::Tuple(t)) if f.len() == t.len() => match c {
            Col::T(of, n) => Col::T(of.iter().zip(f.iter().zip(t)).map(|(c, (f, t))| convert(c, f, t).map(Arc::new)).collect::<Result<_, _>>()?, *n),
            _ => return Err("not a tuple's column".into()),
        },
        _ => return Err(format!("{} can't be made {}", from.name(), to.name())),
    })
}

/// One value from its text.
pub fn read(s: &str, ty: &Type) -> Option<Val> {
    let s = if *ty == Type::Str { s } else { s.trim() };
    Some(match ty {
        Type::Str => Val::str(s),
        Type::UInt => Val::U(s.parse().ok()?),
        Type::Int => Val::I(s.parse().ok()?),
        Type::Float | Type::Float32 => Val::F(s.parse().ok()?),
        Type::Bool => Val::U(u64::from(match s {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return None,
        })),
        Type::Time(_) => Val::I(parse_time(s)?),
        Type::Date => Val::I(parse_time(s)?.div_euclid(DAY)),
        Type::Nullable(_) if s == "NULL" || s == "\\N" => Val::Null,
        Type::Nullable(t) => read(s, t)?,
        _ => return None,
    })
}

/// As ClickHouse prints them: the fewest digits that read back the same.
pub fn print_float(v: f64) -> String {
    match v {
        v if v.is_nan() => "nan".into(),
        v if v.is_infinite() => if v > 0.0 { "inf".into() } else { "-inf".into() },
        v if v != 0.0 && !(1e-6..1e21).contains(&v.abs()) => format!("{v:e}"),
        v => v.to_string(),
    }
}

pub fn print_float32(v: f32) -> String {
    match v {
        v if v.is_nan() => "nan".into(),
        v if v.is_infinite() => if v > 0.0 { "inf".into() } else { "-inf".into() },
        v if v != 0.0 && !(1e-6..1e21).contains(&v.abs()) => format!("{v:e}"),
        v => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        for (s, p, yes) in [
            ("system.slice/forkrail-router@a.service", "%forkrail-router@%", true),
            ("abc", "a%c", true),
            ("abcabd", "a%d", true),
            ("abc", "a_c", true),
            ("aéc", "a_c", true),
            ("abc", "abc%", true),
            ("abc", "ab", false),
            ("", "%", true),
            ("", "", true),
            ("50%", "50\\%", true),
            ("505", "50\\%", false),
        ] {
            assert_eq!(like(s.as_bytes(), p.as_bytes(), false), yes, "{s} LIKE {p}");
        }
        assert!(like(b"ABC", b"a%", true) && !like(b"ABC", b"a%", false));
    }

    #[test]
    fn floats_print_short() {
        assert_eq!((print_float(0.1), print_float(3.0), print_float32(12.3), print_float(1e-9)), ("0.1".into(), "3".into(), "12.3".into(), "1e-9".into()));
    }
}
