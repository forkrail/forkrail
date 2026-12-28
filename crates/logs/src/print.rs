//! Answers as text: a JSON object for each row, or values between tabs.

use crate::funcs::{print_float, print_float32, with_array};
use crate::plan::Rows;
use crate::types::{Col, Type, print_date, print_time};
use std::io::Write;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Json,
    Tabs,
}

impl Format {
    pub fn named(name: &str) -> Option<Format> {
        match name {
            "JSONEachRow" | "JSONLines" | "NDJSON" => Some(Format::Json),
            "TabSeparated" | "TSV" => Some(Format::Tabs),
            _ => None,
        }
    }
}

pub fn print(rows: &Rows, format: Format) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.block.rows * rows.names.len() * 16);
    let names: Vec<Vec<u8>> = rows
        .names
        .iter()
        .map(|n| {
            let mut to = Vec::new();
            json_text(n.as_bytes(), &mut to);
            to.push(b':');
            to
        })
        .collect();
    for i in 0..rows.block.rows {
        if format == Format::Json {
            out.push(b'{');
        }
        for (c, col) in rows.block.cols.iter().enumerate() {
            match format {
                Format::Json => {
                    if c > 0 {
                        out.push(b',');
                    }
                    out.extend_from_slice(&names[c]);
                    json(col, i, &rows.types[c], &mut out);
                }
                Format::Tabs => {
                    if c > 0 {
                        out.push(b'\t');
                    }
                    if col.null(i) {
                        out.extend_from_slice(b"\\N");
                    } else {
                        tabbed(col, i, &rows.types[c], &mut out);
                    }
                }
            }
        }
        out.extend_from_slice(if format == Format::Json { b"}\n" } else { b"\n" });
    }
    out
}

/// Text of a number, a time and the like, without quotes.
fn plain(c: &Col, i: usize, ty: &Type, out: &mut Vec<u8>) {
    let _ = match ty {
        Type::UInt => write!(out, "{}", c.u64(i)),
        Type::Int => write!(out, "{}", c.i64(i)),
        Type::Float => write!(out, "{}", print_float(c.f64(i))),
        Type::Float32 => write!(out, "{}", print_float32(c.f64(i) as f32)),
        Type::Bool => write!(out, "{}", c.truthy(i)),
        Type::Time(p) => write!(out, "{}", print_time(c.i64(i), *p)),
        Type::Date => write!(out, "{}", print_date(c.i64(i))),
        _ => Ok(()),
    };
}

fn json(c: &Col, i: usize, ty: &Type, out: &mut Vec<u8>) {
    if c.null(i) {
        return out.extend_from_slice(b"null");
    }
    match ty.plain() {
        Type::Float | Type::Float32 if !c.f64(i).is_finite() => out.extend_from_slice(b"null"),
        ty @ (Type::UInt | Type::Int | Type::Float | Type::Float32 | Type::Bool) => plain(c, i, ty, out),
        ty @ (Type::Time(_) | Type::Date) => {
            out.push(b'"');
            plain(c, i, ty, out);
            out.push(b'"');
        }
        Type::Str | Type::Digest | Type::Uniq => json_text(c.str(i), out),
        Type::Array(ty) => {
            out.push(b'[');
            with_array(c, i, |items, at| {
                for (n, j) in at.enumerate() {
                    if n > 0 {
                        out.push(b',');
                    }
                    json(items, j, ty, out);
                }
            });
            out.push(b']');
        }
        Type::Map(_, v) => {
            out.push(b'{');
            with_array(c, i, |items, at| {
                let Col::T(kv, _) = items else { return };
                for (n, j) in at.enumerate() {
                    if n > 0 {
                        out.push(b',');
                    }
                    json_text(kv[0].str(j), out);
                    out.push(b':');
                    json(&kv[1], j, v, out);
                }
            });
            out.push(b'}');
        }
        Type::Tuple(types) => {
            out.push(b'[');
            tuple(c, i, |n, c, i| {
                if n > 0 {
                    out.push(b',');
                }
                json(c, i, &types[n], out);
            });
            out.push(b']');
        }
        _ => out.extend_from_slice(b"null"),
    }
}

fn tuple(c: &Col, i: usize, mut f: impl FnMut(usize, &Col, usize)) {
    match c {
        Col::T(of, _) => of.iter().enumerate().for_each(|(n, c)| f(n, c, i)),
        Col::C(c, _) => tuple(c, 0, f),
        Col::N(_, c) => tuple(c, i, f),
        _ => {}
    }
}

fn json_text(s: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    // Whatever an app logged: bytes that aren't text become the sign for that.
    let s = String::from_utf8_lossy(s);
    let mut from = 0;
    for (i, b) in s.bytes().enumerate() {
        let short: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0..=31 => b"",
            _ => continue,
        };
        out.extend_from_slice(&s.as_bytes()[from..i]);
        from = i + 1;
        if short.is_empty() {
            let _ = write!(out, "\\u{b:04x}");
        } else {
            out.extend_from_slice(short);
        }
    }
    out.extend_from_slice(&s.as_bytes()[from..]);
    out.push(b'"');
}

fn tabbed(c: &Col, i: usize, ty: &Type, out: &mut Vec<u8>) {
    let escaped = |s: &[u8], out: &mut Vec<u8>| {
        for b in s {
            match b {
                b'\t' => out.extend_from_slice(b"\\t"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\'' => out.extend_from_slice(b"\\'"),
                0 => out.extend_from_slice(b"\\0"),
                b => out.push(*b),
            }
        }
    };
    match ty.plain() {
        Type::Str | Type::Digest | Type::Uniq => escaped(c.str(i), out),
        ty @ (Type::Array(_) | Type::Map(..) | Type::Tuple(_)) => quoted(c, i, ty, out),
        ty => plain(c, i, ty, out),
    }
}

/// Lists in tabbed answers: `['a','b']`.
fn quoted(c: &Col, i: usize, ty: &Type, out: &mut Vec<u8>) {
    if c.null(i) {
        return out.extend_from_slice(b"NULL");
    }
    match ty.plain() {
        ty @ (Type::Str | Type::Time(_) | Type::Date) => {
            out.push(b'\'');
            tabbed(c, i, ty, out);
            out.push(b'\'');
        }
        Type::Array(ty) => {
            out.push(b'[');
            with_array(c, i, |items, at| {
                for (n, j) in at.enumerate() {
                    if n > 0 {
                        out.push(b',');
                    }
                    quoted(items, j, ty, out);
                }
            });
            out.push(b']');
        }
        Type::Map(k, v) => {
            out.push(b'{');
            with_array(c, i, |items, at| {
                for (n, j) in at.enumerate() {
                    if n > 0 {
                        out.push(b',');
                    }
                    tuple(items, j, |side, c, i| {
                        if side == 1 {
                            out.push(b':');
                        }
                        quoted(c, i, if side == 0 { k } else { v }, out);
                    });
                }
            });
            out.push(b'}');
        }
        Type::Tuple(types) => {
            out.push(b'(');
            tuple(c, i, |n, c, i| {
                if n > 0 {
                    out.push(b',');
                }
                quoted(c, i, &types[n], out);
            });
            out.push(b')');
        }
        ty => plain(c, i, ty, out),
    }
}
