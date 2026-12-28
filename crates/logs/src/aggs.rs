//! Aggregates: a running state for each group, fed a column at a time.

use crate::sketch::{Digest, Uniq, hash};
use crate::types::{Build, Col, Type, Val, key_of, order_f64};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    ArgMin,
    ArgMax,
    Any,
    /// Percentiles from a digest; `state` in: of digests kept, out: a digest to keep.
    Digest { levels: Vec<f64>, one: bool, from_state: bool, to_state: bool },
    /// Percentiles of the values themselves (a sample, of many).
    Quantile { levels: Vec<f64>, one: bool },
    Uniq { from_state: bool, to_state: bool },
    UniqExact,
    TopK(usize),
    GroupArray(usize),
    GroupUniqArray,
    /// `countResample(from, to, step)`: a count for each step of the last argument.
    CountResample { from: i64, to: i64, step: i64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Agg {
    pub kind: Kind,
    /// Whether the last argument says which rows count (`…If`).
    pub cond: bool,
    /// NULL where there was nothing (a nullable argument, `…OrNull`).
    pub or_null: bool,
    pub out: Type,
}

/// Names that are aggregates, whatever their endings.
pub fn is_agg(name: &str) -> bool {
    parts(name).is_some()
}

struct Parts {
    base: &'static str,
    cond: bool,
    state: bool,
    merge: bool,
    or_null: bool,
    resample: bool,
}

const BASES: [&str; 19] = [
    "count", "sum", "avg", "min", "max", "argMin", "argMax", "any", "quantileTDigest", "quantilesTDigest", "quantile", "quantiles", "quantileExact", "median", "uniq", "uniqExact", "topK", "groupArray", "groupUniqArray",
];

fn parts(name: &str) -> Option<Parts> {
    let mut p = Parts { base: "", cond: false, state: false, merge: false, or_null: false, resample: false };
    let mut rest = name;
    loop {
        if let Some(base) = BASES.iter().find(|b| **b == rest) {
            p.base = base;
            return Some(p);
        }
        rest = if let Some(r) = rest.strip_suffix("If") {
            p.cond = true;
            r
        } else if let Some(r) = rest.strip_suffix("State") {
            p.state = true;
            r
        } else if let Some(r) = rest.strip_suffix("Merge") {
            p.merge = true;
            r
        } else if let Some(r) = rest.strip_suffix("OrNull") {
            p.or_null = true;
            r
        } else if let Some(r) = rest.strip_suffix("Resample") {
            p.resample = true;
            r
        } else {
            return None;
        };
    }
}

pub fn find(name: &str, params: &[Val], types: &[Type]) -> Result<Agg, String> {
    let p = parts(name).ok_or_else(|| format!("Unknown aggregate {name}"))?;
    let args = types.len().checked_sub(usize::from(p.cond)).ok_or_else(|| format!("{name} needs a condition"))?;
    let t = &types[..args];
    let need = |n: usize| if args == n { Ok(()) } else { Err(format!("{name} takes {n} argument(s), not {args}")) };
    let number = |i: usize| if t.get(i).is_some_and(Type::is_number) { Ok(()) } else { Err(format!("{name} takes numbers")) };
    let levels = || params.iter().map(Val::f64).collect::<Vec<_>>();
    let nullable = t.iter().any(Type::is_nullable) || p.or_null;
    let first = t.first().map(|t| t.plain().clone());
    if p.resample {
        if p.base != "count" || params.len() != 3 {
            return Err(format!("{name} isn't here"));
        }
        let (from, to, step) = (params[0].i64(), params[1].i64(), params[2].i64());
        need(1)?;
        if step <= 0 || (to - from) / step > 10_000 {
            return Err("countResample's steps are wrong".into());
        }
        return Ok(Agg { kind: Kind::CountResample { from, to, step }, cond: p.cond, or_null: false, out: Type::Array(Box::new(Type::UInt)) });
    }
    if (p.state || p.merge) && !matches!(p.base, "quantilesTDigest" | "quantileTDigest" | "uniq") {
        return Err(format!("{name} isn't here"));
    }
    let (kind, out) = match p.base {
        "count" => (Kind::Count, Type::UInt),
        "sum" => {
            need(1)?;
            number(0)?;
            let out = match first.expect("one argument") {
                Type::Bool => Type::UInt,
                Type::Float32 => Type::Float,
                t => t,
            };
            (Kind::Sum, out)
        }
        "avg" => {
            need(1)?;
            number(0)?;
            (Kind::Avg, Type::Float)
        }
        "min" | "max" | "any" => {
            need(1)?;
            let kind = match p.base {
                "min" => Kind::Min,
                "max" => Kind::Max,
                _ => Kind::Any,
            };
            (kind, first.expect("one argument"))
        }
        "argMin" | "argMax" => {
            need(2)?;
            (if p.base == "argMin" { Kind::ArgMin } else { Kind::ArgMax }, first.expect("two arguments"))
        }
        "quantileTDigest" | "quantilesTDigest" => {
            need(1)?;
            if p.merge != (first == Some(Type::Digest)) {
                return Err(format!("{name} of {}", t[0].name()));
            }
            if !p.merge {
                number(0)?;
            }
            let one = p.base == "quantileTDigest";
            let levels = if one && params.is_empty() { vec![0.5] } else { levels() };
            let out = match (p.state, one) {
                (true, _) => Type::Digest,
                (_, true) => Type::Float32,
                _ => Type::Array(Box::new(Type::Float32)),
            };
            (Kind::Digest { levels, one, from_state: p.merge, to_state: p.state }, out)
        }
        "quantile" | "quantiles" | "quantileExact" | "median" => {
            need(1)?;
            number(0)?;
            let one = p.base != "quantiles";
            let levels = if one && params.is_empty() { vec![0.5] } else { levels() };
            (Kind::Quantile { levels, one }, if one { Type::Float } else { Type::Array(Box::new(Type::Float)) })
        }
        "uniq" => {
            if p.merge != (first == Some(Type::Uniq)) || args == 0 {
                return Err(format!("{name} takes what to count"));
            }
            (Kind::Uniq { from_state: p.merge, to_state: p.state }, if p.state { Type::Uniq } else { Type::UInt })
        }
        "uniqExact" => (Kind::UniqExact, Type::UInt),
        "topK" => {
            need(1)?;
            (Kind::TopK(params.first().map_or(10, |v| v.i64().clamp(1, 1000) as usize)), Type::Array(Box::new(first.expect("one argument"))))
        }
        "groupArray" => {
            need(1)?;
            (Kind::GroupArray(params.first().map_or(1_000_000, |v| v.i64().max(0) as usize)), Type::Array(Box::new(first.expect("one argument"))))
        }
        _ => {
            need(1)?;
            (Kind::GroupUniqArray, Type::Array(Box::new(first.expect("one argument"))))
        }
    };
    let or_null = nullable && !matches!(kind, Kind::Count | Kind::Uniq { .. } | Kind::UniqExact) && !matches!(out, Type::Array(_) | Type::Digest | Type::Tuple(_));
    let out = if or_null { out.nullable() } else { out };
    Ok(Agg { kind, cond: p.cond, or_null, out })
}

/// The states of an aggregate's groups.
pub struct State {
    agg: Agg,
    /// Of the first argument, and what the values are made as.
    ty: Type,
    acc: Acc,
    /// Whether a group had anything, for `or_null`.
    seen: Vec<bool>,
}

enum Acc {
    U(Vec<u64>),
    I(Vec<i64>),
    F(Vec<f64>),
    Avg(Vec<(f64, u64)>),
    Best(Vec<Option<Val>>),
    ArgBest(Vec<Option<(Val, Val)>>),
    Digest(Vec<Digest>),
    Values(Vec<Sample>),
    Uniq(Vec<Uniq>),
    Exact(Vec<HashSet<Vec<u8>>>),
    Counts(Vec<HashMap<Vec<u8>, (u64, Val)>>),
    List(Vec<Vec<Val>>),
    Steps(Vec<Vec<u64>>),
}

/// All of a group's values, or of many, some picked evenly by chance.
#[derive(Clone, Default)]
struct Sample {
    values: Vec<f64>,
    all: u64,
}

const SAMPLE: usize = 32_768;

impl Sample {
    fn add(&mut self, v: f64) {
        self.all += 1;
        if self.values.len() < SAMPLE {
            self.values.push(v);
        } else {
            let at = hash(&self.all.to_le_bytes()) % self.all;
            if let Some(old) = self.values.get_mut(at as usize) {
                *old = v;
            }
        }
    }

    fn quantiles(&mut self, levels: &[f64]) -> Vec<f64> {
        self.values.sort_unstable_by(|a, b| order_f64(*a, *b));
        let last = self.values.len().saturating_sub(1) as f64;
        levels
            .iter()
            .map(|level| {
                if self.values.is_empty() {
                    return f64::NAN;
                }
                let at = level * last;
                let (low, high) = (self.values[at.floor() as usize], self.values[at.ceil() as usize]);
                low + (high - low) * at.fract()
            })
            .collect()
    }
}

impl State {
    pub fn new(agg: &Agg, types: &[Type]) -> State {
        let acc = match &agg.kind {
            Kind::Count => Acc::U(Vec::new()),
            Kind::Sum => match agg.out.plain() {
                Type::Float => Acc::F(Vec::new()),
                Type::Int => Acc::I(Vec::new()),
                _ => Acc::U(Vec::new()),
            },
            Kind::Avg => Acc::Avg(Vec::new()),
            Kind::Min | Kind::Max | Kind::Any => Acc::Best(Vec::new()),
            Kind::ArgMin | Kind::ArgMax => Acc::ArgBest(Vec::new()),
            Kind::Digest { .. } => Acc::Digest(Vec::new()),
            Kind::Quantile { .. } => Acc::Values(Vec::new()),
            Kind::Uniq { .. } => Acc::Uniq(Vec::new()),
            Kind::UniqExact => Acc::Exact(Vec::new()),
            Kind::TopK(_) | Kind::GroupUniqArray => Acc::Counts(Vec::new()),
            Kind::GroupArray(_) => Acc::List(Vec::new()),
            Kind::CountResample { .. } => Acc::Steps(Vec::new()),
        };
        State { agg: agg.clone(), ty: types.first().map_or(Type::UInt, |t| t.plain().clone()), acc, seen: Vec::new() }
    }

    fn grow(&mut self, n: usize) {
        match &mut self.acc {
            Acc::U(v) => v.resize(n, 0),
            Acc::I(v) => v.resize(n, 0),
            Acc::F(v) => v.resize(n, 0.0),
            Acc::Avg(v) => v.resize(n, (0.0, 0)),
            Acc::Best(v) => v.resize(n, None),
            Acc::ArgBest(v) => v.resize(n, None),
            Acc::Digest(v) => v.resize_with(n, Digest::default),
            Acc::Values(v) => v.resize_with(n, Sample::default),
            Acc::Uniq(v) => v.resize_with(n, Uniq::default),
            Acc::Exact(v) => v.resize_with(n, HashSet::new),
            Acc::Counts(v) => v.resize_with(n, HashMap::new),
            Acc::List(v) => v.resize_with(n, Vec::new),
            Acc::Steps(v) => v.resize_with(n, Vec::new),
        }
        if self.agg.or_null {
            self.seen.resize(n, false);
        }
    }

    /// Rows of the arguments, each for the group named beside it.
    pub fn add(&mut self, groups: &[u32], n_groups: usize, cols: &[Arc<Col>]) {
        self.grow(n_groups);
        let (args, cond) = if self.agg.cond { (&cols[..cols.len() - 1], cols.last()) } else { (cols, None) };
        let may_miss = cond.is_some() || args.iter().any(|c| matches!(**c, Col::N(..)) || matches!(&**c, Col::C(c, _) if matches!(**c, Col::N(..))));
        let counts = |i: usize| !may_miss || (cond.is_none_or(|c| c.truthy(i)) && !args.iter().any(|c| c.null(i)));
        let rows = || groups.iter().enumerate().filter(|(i, _)| counts(*i)).map(|(i, g)| (i, *g as usize));
        if self.agg.or_null {
            for (_, g) in rows() {
                self.seen[g] = true;
            }
        }
        let first = args.first().map(|c| &**c);
        match (&mut self.acc, &self.agg.kind) {
            (Acc::U(v), Kind::Count) => rows().for_each(|(_, g)| v[g] += 1),
            (Acc::U(v), _) => {
                let c = first.expect("sum's argument");
                rows().for_each(|(i, g)| v[g] = v[g].wrapping_add(c.u64(i)));
            }
            (Acc::I(v), _) => {
                let c = first.expect("sum's argument");
                rows().for_each(|(i, g)| v[g] = v[g].wrapping_add(c.i64(i)));
            }
            (Acc::F(v), _) => {
                let c = first.expect("sum's argument");
                rows().for_each(|(i, g)| v[g] += c.f64(i));
            }
            (Acc::Avg(v), _) => {
                let c = first.expect("avg's argument");
                rows().for_each(|(i, g)| {
                    v[g].0 += c.f64(i);
                    v[g].1 += 1;
                });
            }
            (Acc::Best(v), kind) => {
                let c = first.expect("an argument");
                let want = match kind {
                    Kind::Min => Some(Ordering::Less),
                    Kind::Max => Some(Ordering::Greater),
                    _ => None,
                };
                for (i, g) in rows() {
                    if v[g].as_ref().is_none_or(|best| want.is_some_and(|w| order_of(c, i, best) == w)) {
                        v[g] = Some(c.get(i));
                    }
                }
            }
            (Acc::ArgBest(v), kind) => {
                let (what, by) = (&args[0], &args[1]);
                let want = if *kind == Kind::ArgMin { Ordering::Less } else { Ordering::Greater };
                for (i, g) in rows() {
                    if v[g].as_ref().is_none_or(|(_, best)| order_of(by, i, best) == want) {
                        v[g] = Some((what.get(i), by.get(i)));
                    }
                }
            }
            (Acc::Digest(v), Kind::Digest { from_state, .. }) => {
                let c = first.expect("an argument");
                for (i, g) in rows() {
                    if *from_state { v[g].merge(&Digest::read(c.str(i))) } else { v[g].add(c.f64(i)) }
                }
            }
            (Acc::Values(v), _) => {
                let c = first.expect("an argument");
                rows().for_each(|(i, g)| v[g].add(c.f64(i)));
            }
            (Acc::Uniq(v), Kind::Uniq { from_state, .. }) => {
                let mut key = Vec::new();
                for (i, g) in rows() {
                    if *from_state {
                        v[g].merge(&Uniq::read(args[0].str(i)));
                        continue;
                    }
                    key.clear();
                    args.iter().for_each(|c| key_of(c, i, &mut key));
                    v[g].add(hash(&key));
                }
            }
            (Acc::Exact(v), _) => {
                for (i, g) in rows() {
                    let mut key = Vec::new();
                    args.iter().for_each(|c| key_of(c, i, &mut key));
                    v[g].insert(key);
                }
            }
            (Acc::Counts(v), _) => {
                let c = first.expect("an argument");
                let mut key = Vec::new();
                for (i, g) in rows() {
                    key.clear();
                    key_of(c, i, &mut key);
                    match v[g].get_mut(&key) {
                        Some((n, _)) => *n += 1,
                        None => {
                            v[g].insert(key.clone(), (1, c.get(i)));
                        }
                    }
                }
            }
            (Acc::List(v), Kind::GroupArray(max)) => {
                let c = first.expect("an argument");
                for (i, g) in rows() {
                    if v[g].len() < *max {
                        v[g].push(c.get(i));
                    }
                }
            }
            (Acc::Steps(v), Kind::CountResample { from, to, step }) => {
                let c = first.expect("an argument");
                let steps = ((to - from) as u64).div_ceil(*step as u64) as usize;
                for (i, g) in rows() {
                    let at = c.i64(i);
                    if at >= *from && at < *to {
                        v[g].resize(steps, 0);
                        v[g][((at - from) / step) as usize] += 1;
                    }
                }
            }
            _ => unreachable!("a state is made for its aggregate"),
        }
    }

    /// Each group's answer.
    pub fn finish(mut self, n_groups: usize) -> Col {
        self.grow(n_groups);
        let out = self.agg.out.plain().clone();
        let mut b = Build::new(&out);
        let default = self.ty.default();
        match self.acc {
            Acc::U(v) if self.seen.is_empty() => return Col::U(v),
            Acc::U(v) => v.iter().for_each(|v| b.push(&Val::U(*v))),
            Acc::I(v) => v.iter().for_each(|v| b.push(&Val::I(*v))),
            Acc::F(v) => v.iter().for_each(|v| b.push(&Val::F(*v))),
            Acc::Avg(v) => v.iter().for_each(|(sum, n)| b.push(&Val::F(sum / *n as f64))),
            Acc::Best(v) => v.iter().for_each(|v| b.push(v.as_ref().unwrap_or(&default))),
            Acc::ArgBest(v) => v.iter().for_each(|v| b.push(v.as_ref().map_or(&default, |v| &v.0))),
            Acc::Digest(mut v) => {
                let Kind::Digest { levels, one, to_state, .. } = &self.agg.kind else { unreachable!("a digest's state") };
                for d in &mut v {
                    b.push(&if *to_state {
                        Val::S(Arc::from(d.write()))
                    } else if *one {
                        Val::F(f64::from(d.quantile(levels[0])))
                    } else {
                        Val::A(levels.iter().map(|l| Val::F(f64::from(d.quantile(*l)))).collect())
                    });
                }
            }
            Acc::Values(mut v) => {
                let Kind::Quantile { levels, one } = &self.agg.kind else { unreachable!("a sample's state") };
                for s in &mut v {
                    let found = s.quantiles(levels);
                    b.push(&if *one { Val::F(found[0]) } else { Val::A(found.into_iter().map(Val::F).collect()) });
                }
            }
            Acc::Uniq(v) => {
                let to_state = matches!(self.agg.kind, Kind::Uniq { to_state: true, .. });
                v.iter().for_each(|u| b.push(&if to_state { Val::S(Arc::from(u.write())) } else { Val::U(u.count()) }));
            }
            Acc::Exact(v) => v.iter().for_each(|s| b.push(&Val::U(s.len() as u64))),
            Acc::Counts(v) => {
                for counts in v {
                    let mut all: Vec<(u64, Val)> = counts.into_values().collect();
                    match self.agg.kind {
                        Kind::TopK(n) => {
                            all.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.order(&b.1)));
                            all.truncate(n);
                        }
                        _ => all.sort_by(|a, b| a.1.order(&b.1)),
                    }
                    b.push(&Val::A(all.into_iter().map(|(_, v)| v).collect()));
                }
            }
            Acc::List(v) => v.into_iter().for_each(|v| b.push(&Val::A(v))),
            Acc::Steps(v) => {
                let Kind::CountResample { from, to, step } = self.agg.kind else { unreachable!("steps' state") };
                let steps = ((to - from) as u64).div_ceil(step as u64) as usize;
                for mut v in v {
                    v.resize(steps, 0);
                    b.push(&Val::A(v.into_iter().map(Val::U).collect()));
                }
            }
        }
        let col = b.done();
        if self.agg.or_null { Col::N(self.seen.iter().map(|s| !s).collect(), Arc::new(col)) } else { col }
    }
}

/// Row `i` against a value of the same column, without making a value of it where that costs.
fn order_of(c: &Col, i: usize, v: &Val) -> Ordering {
    match (c, v) {
        (Col::I(c), Val::I(v)) => c[i].cmp(v),
        (Col::U(c), Val::U(v)) => c[i].cmp(v),
        (Col::S(_) | Col::D(..), Val::S(v)) => c.str(i).cmp(v),
        // NaN is never the largest.
        (Col::F(c), Val::F(v)) => c[i].partial_cmp(v).unwrap_or(if v.is_nan() && !c[i].is_nan() { Ordering::Greater } else { Ordering::Equal }),
        _ => c.get(i).order(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_their_endings() {
        for (name, yes) in [("count", true), ("countIf", true), ("quantilesTDigestMerge", true), ("argMaxIf", true), ("minOrNull", true), ("countResample", true), ("greatest", false), ("round", false), ("If", false)] {
            assert_eq!(is_agg(name), yes, "{name}");
        }
        assert!(find("sum", &[], &[Type::Str]).is_err());
        assert_eq!(find("avg", &[], &[Type::UInt.nullable()]).unwrap().out, Type::Float.nullable());
    }

    #[test]
    fn groups_of_nothing_have_the_types_empty_value() {
        for (name, types, wanted) in [
            ("sum", vec![Type::UInt], Val::U(0)),
            ("max", vec![Type::Time(0)], Val::I(0)),
            ("argMax", vec![Type::Str, Type::UInt], Val::str("")),
            ("max", vec![Type::UInt.nullable()], Val::Null),
            ("minOrNull", vec![Type::UInt], Val::Null),
            ("topK", vec![Type::Str], Val::A(vec![])),
        ] {
            let agg = find(name, &[], &types).unwrap();
            assert_eq!(State::new(&agg, &types).finish(1).get(0), wanted, "{name}");
        }
    }
}
