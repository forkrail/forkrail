//! Rows as they arrive: a JSON object each, one after another.

use crate::plan::Ctx;
use crate::schema::Table;
use crate::store::made_of;
use crate::types::{Block, Build, DAY, Type, Val, parse_time};
use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

struct Row<'a> {
    places: &'a HashMap<&'a str, usize>,
    types: &'a [Type],
    to: &'a mut [Build],
    /// Which columns this row has said, by the row's number.
    said: &'a mut [usize],
    row: usize,
}

impl<'de> DeserializeSeed<'de> for Row<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

/// A column's name in a row, without a copy where the text has none of its own to undo.
struct Name<'a>(&'a HashMap<&'a str, usize>);

impl<'de> DeserializeSeed<'de> for Name<'_> {
    type Value = Option<usize>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Option<usize>, D::Error> {
        d.deserialize_str(self)
    }
}

impl Visitor<'_> for Name<'_> {
    type Value = Option<usize>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a column's name")
    }
    fn visit_str<E: Error>(self, name: &str) -> Result<Option<usize>, E> {
        Ok(self.0.get(name).copied())
    }
}

impl<'de> Visitor<'de> for Row<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a row, as an object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(at) = map.next_key_seed(Name(self.places))? {
            match at.filter(|c| self.said[*c] != self.row) {
                Some(c) => {
                    map.next_value_seed(Cell { to: &mut self.to[c], ty: &self.types[c] })?;
                    self.said[c] = self.row;
                }
                // A column nobody knows, or one said twice.
                None => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

struct Cell<'a> {
    to: &'a mut Build,
    ty: &'a Type,
}

impl<'de> DeserializeSeed<'de> for Cell<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl Cell<'_> {
    fn put<E: Error>(self, v: &Val, what: &str) -> Result<(), E> {
        let ty = self.ty.plain();
        let v = match (ty, v) {
            (Type::UInt, Val::I(i)) if *i < 0 => return Err(E::custom(format!("{what} isn't a {}", ty.name()))),
            (Type::UInt | Type::Int | Type::Float | Type::Bool, v) => v.clone(),
            (Type::Float32, v) => Val::F(f64::from(v.f64() as f32)),
            // A number for a time: seconds, or finer ones by their size.
            (Type::Time(_), v) => Val::I(parse_time(&v.f64().to_string()).ok_or_else(|| E::custom("not a time"))?),
            (Type::Str, Val::F(f)) => Val::str(&f.to_string()),
            (Type::Str, v) => Val::str(&v.i64().to_string()),
            _ => return Err(E::custom(format!("{what} isn't a {}", ty.name()))),
        };
        self.to.push(&v);
        Ok(())
    }
}

impl<'de> Visitor<'de> for Cell<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "a {}", self.ty.name())
    }
    fn visit_unit<E: Error>(self) -> Result<(), E> {
        // NULL where there can't be one is the type's empty value.
        self.to.push(&self.ty.default());
        Ok(())
    }
    fn visit_bool<E: Error>(self, v: bool) -> Result<(), E> {
        if *self.ty.plain() == Type::Str {
            self.to.push(&Val::str(if v { "true" } else { "false" }));
            return Ok(());
        }
        self.put(&Val::U(u64::from(v)), "a yes or no")
    }
    fn visit_u64<E: Error>(self, v: u64) -> Result<(), E> {
        self.put(&Val::U(v), "a number")
    }
    fn visit_i64<E: Error>(self, v: i64) -> Result<(), E> {
        self.put(&Val::I(v), "a number")
    }
    fn visit_f64<E: Error>(self, v: f64) -> Result<(), E> {
        self.put(&Val::F(v), "a number")
    }
    fn visit_str<E: Error>(self, v: &str) -> Result<(), E> {
        match (self.ty.plain(), &mut *self.to) {
            (Type::Str, Build::S(to)) => to.push(v.as_bytes()),
            (Type::Time(p), to) => {
                let us = parse_time(v).ok_or_else(|| E::custom(format!("`{v}` isn't a time")))?;
                let unit = 10i64.pow(6 - u32::from(*p.min(&6)));
                to.push(&Val::I(us.div_euclid(unit) * unit));
            }
            (Type::Date, to) => to.push(&Val::I(parse_time(v).ok_or_else(|| E::custom(format!("`{v}` isn't a date")))?.div_euclid(DAY))),
            (ty, to) => to.push(&crate::funcs::read(v, ty).ok_or_else(|| E::custom(format!("`{}` isn't a {}", v.chars().take(40).collect::<String>(), ty.name())))?),
        }
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let (Type::Array(ty), Build::A(ends, items)) = (self.ty, self.to) else { return Err(A::Error::custom("a list where there's none")) };
        while seq.next_element_seed(Cell { to: items, ty })?.is_some() {}
        ends.push(items.len() as u32);
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let (Type::Map(_, v), Build::A(ends, items)) = (self.ty, self.to) else { return Err(A::Error::custom("an object where there's none")) };
        let Build::T(kv, n) = &mut **items else { return Err(A::Error::custom("an object where there's none")) };
        while let Some(key) = map.next_key::<String>()? {
            kv[0].push(&Val::str(&key));
            map.next_value_seed(Cell { to: &mut kv[1], ty: v })?;
            *n += 1;
        }
        ends.push(*n as u32);
        Ok(())
    }
}

pub fn read(ctx: &Ctx, t: &Table, body: &[u8]) -> Result<Block, String> {
    let places: HashMap<&str, usize> = t.cols.iter().enumerate().filter(|(_, c)| !c.made).map(|(i, c)| (c.name.as_str(), i)).collect();
    let types: Vec<Type> = t.cols.iter().map(|c| c.ty.clone()).collect();
    let mut to: Vec<Build> = types.iter().map(Build::new).collect();
    let mut said = vec![0; types.len()];
    let empty: Vec<Val> = types.iter().map(Type::default).collect();
    // Rows that didn't say a column with a default of its own.
    let mut unsaid: Vec<Vec<u32>> = vec![Vec::new(); types.len()];
    let mut rows = 0;
    let mut from = serde_json::Deserializer::from_slice(body);
    loop {
        // The rest may be only spaces.
        if from.end().is_ok() {
            break;
        }
        let row = Row { places: &places, types: &types, to: &mut to, said: &mut said, row: rows + 1 };
        row.deserialize(&mut from).map_err(|e| format!("Cannot parse row {}: {e}", rows + 1))?;
        rows += 1;
        for c in (0..types.len()).filter(|c| said[*c] != rows) {
            to[c].push(&empty[c]);
            if t.cols[c].default.is_some() {
                unsaid[c].push(rows as u32 - 1);
            }
        }
    }
    let mut block = Block { cols: to.into_iter().map(|b| Arc::new(b.done())).collect(), rows };
    if rows == 0 {
        return Ok(block);
    }
    for (c, made) in made_of(ctx, t)? {
        if unsaid[c].is_empty() {
            continue;
        }
        let all = made.make(&block.cols, rows)?;
        block.cols[c] = Arc::new(if unsaid[c].len() == rows {
            all
        } else {
            let mut b = Build::new(&types[c]);
            let mut missing = unsaid[c].iter().peekable();
            for i in 0..rows {
                b.push_from(if missing.next_if(|m| **m as usize == i).is_some() { &all } else { &block.cols[c] }, i);
            }
            b.done()
        });
    }
    Ok(block)
}
