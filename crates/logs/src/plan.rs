//! Queries, from their tree to rows.
//!
//! Names are settled first: every one becomes a column of what's read (`Ast::Field`), through the
//! aliases and the queries between, so two ways to write one thing are the same tree. What's read
//! goes through in blocks: skipped where the block's smallest and largest values say it has
//! nothing, then only the columns the query needs, first those its `WHERE` looks at.

use crate::aggs::{self, Agg, State};
use crate::funcs::{self, Args, Fun, convert};
use crate::sketch;
use crate::sql::{Ast, From, Item, JoinKind, Query, Select, With, type_named};
use crate::schema::Table;
use crate::segment::Piece;
use crate::store::Snapshot;
use crate::types::{Block, Build, Col, Type, Val, constant, key_of};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

type R<T> = Result<T, String>;

/// Where queries find tables, and what's known about the server.
pub trait Tables {
    fn snapshot(&self, table: &str) -> Option<Snapshot>;
    fn all(&self) -> Vec<(Arc<Table>, u64, u64)>;
    fn disk(&self) -> (u64, u64);
}

/// What a query may take: rows it answers with, groups it holds.
const MAX_RESULT: usize = 100_000;
const MAX_GROUPS: usize = 1_000_000;

pub struct Ctx<'a> {
    pub tables: &'a dyn Tables,
    pub params: &'a HashMap<String, String>,
    /// Microseconds, the same all through a query.
    pub now: i64,
    pub until: Instant,
}

#[derive(Clone, Debug)]
pub struct Rows {
    pub names: Vec<String>,
    pub types: Vec<Type>,
    pub block: Block,
}

/// The queries and values `WITH` names, the nearest last.
type Env = Vec<(String, With)>;

/// An expression ready to run.
#[derive(Clone, Debug)]
pub struct Expr {
    node: Node,
    pub ty: Type,
    reads: Reads,
}

#[derive(Clone, Debug)]
enum Node {
    Col(usize),
    /// A lambda's argument.
    Arg(usize),
    /// A column of one.
    Const(Arc<Col>),
    Call(Fun, Vec<Expr>),
    In(Box<Expr>, Arc<HashSet<Vec<u8>>>),
    Map(Box<Expr>, Vec<Expr>),
}

/// Which columns an expression depends on, as far as that helps.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reads {
    Nothing,
    One(usize),
    Many,
}

impl Reads {
    fn and(self, other: Reads) -> Reads {
        match (self, other) {
            (Reads::Nothing, r) | (r, Reads::Nothing) => r,
            (Reads::One(a), Reads::One(b)) if a == b => self,
            _ => Reads::Many,
        }
    }
}

struct Input<'a> {
    cols: &'a [Option<Arc<Col>>],
    args: &'a [Arc<Col>],
    n: usize,
}

impl Expr {
    fn constant(ty: Type, v: &Val) -> Expr {
        let Col::C(one, _) = constant(&ty, v, 1) else { unreachable!("a constant's column") };
        Expr { node: Node::Const(one), ty, reads: Reads::Nothing }
    }

    pub fn value(&self) -> Option<Val> {
        if let Node::Const(c) = &self.node { Some(c.get(0)) } else { None }
    }

    fn fields(&self, to: &mut BTreeSet<usize>) {
        match &self.node {
            Node::Col(i) => {
                to.insert(*i);
            }
            Node::Call(_, args) => args.iter().for_each(|a| a.fields(to)),
            Node::In(a, _) => a.fields(to),
            Node::Map(body, arrays) => {
                body.fields(to);
                arrays.iter().for_each(|a| a.fields(to));
            }
            _ => {}
        }
    }

    fn eval(&self, input: &Input) -> R<Arc<Col>> {
        // Of one column that's a list of a few words and places in it: worked out once for each
        // word.
        if let Reads::One(i) = self.reads
            && !matches!(self.node, Node::Col(_))
            && let Some(Col::D(words, places)) = input.cols.get(i).and_then(|c| c.as_deref())
            && words.len() * 2 <= input.n
        {
            let mut cols = vec![None; i + 1];
            cols[i] = Some(Arc::new(Col::S(words.clone())));
            let of_words = self.eval(&Input { cols: &cols, args: &[], n: words.len() })?;
            return Ok(Arc::new(of_words.take(places)));
        }
        match &self.node {
            Node::Col(i) => input.cols.get(*i).cloned().flatten().ok_or_else(|| "a column wasn't read".into()),
            Node::Arg(i) => Ok(input.args[*i].clone()),
            Node::Const(c) => Ok(Arc::new(Col::C(c.clone(), input.n))),
            Node::Call(f, args) => {
                let cols = args.iter().map(|a| a.eval(input)).collect::<R<Vec<_>>>()?;
                let types: Vec<Type> = args.iter().map(|a| a.ty.clone()).collect();
                call(*f, &cols, &types, &self.ty, input.n).map(Arc::new)
            }
            Node::In(what, set) => {
                let c = what.eval(input)?;
                let mut key = Vec::new();
                let one = |i: usize, key: &mut Vec<u8>| {
                    key.clear();
                    key_of(&c, i, key);
                    u64::from(set.contains(key.as_slice()))
                };
                if c.is_const() && input.n > 0 {
                    let found = Col::U(vec![one(0, &mut key)]);
                    return Ok(Arc::new(Col::C(Arc::new(if c.null(0) { Col::N(vec![true], Arc::new(found)) } else { found }), input.n)));
                }
                let found = Col::U((0..input.n).map(|i| one(i, &mut key)).collect());
                Ok(Arc::new(if what.ty.is_nullable() { Col::N((0..input.n).map(|i| c.null(i)).collect(), Arc::new(found)) } else { found }))
            }
            Node::Map(body, arrays) => {
                let arrays = arrays.iter().map(|a| a.eval(input)).collect::<R<Vec<_>>>()?;
                let (mut ends, mut rows) = (Vec::with_capacity(input.n), Vec::new());
                let mut picked: Vec<Vec<u32>> = vec![Vec::new(); arrays.len()];
                let mut items: Vec<Arc<Col>> = Vec::new();
                for i in 0..input.n {
                    let mut len = 0;
                    for (k, a) in arrays.iter().enumerate() {
                        funcs::with_array(a, i, |_, of| {
                            len = if k == 0 { of.len() } else { len.min(of.len()) };
                            picked[k].extend(of.map(|j| j as u32));
                        });
                    }
                    rows.extend(std::iter::repeat_n(i as u32, len));
                    ends.push(rows.len() as u32);
                }
                for (a, picked) in arrays.iter().zip(&picked) {
                    let mut all = Col::U(Vec::new());
                    if input.n > 0 {
                        funcs::with_array(a, 0, |c, _| all = c.take(picked));
                    }
                    items.push(Arc::new(all));
                }
                let mut wanted = BTreeSet::new();
                body.fields(&mut wanted);
                let cols: Vec<Option<Arc<Col>>> = input.cols.iter().enumerate().map(|(i, c)| c.as_ref().filter(|_| wanted.contains(&i)).map(|c| Arc::new(c.take(&rows)))).collect();
                let made = body.eval(&Input { cols: &cols, args: &items, n: rows.len() })?;
                let made = if let Col::C(..) = &*made { Arc::new(whole(&made, &body.ty)) } else { made };
                Ok(Arc::new(Col::A(ends, made)))
            }
        }
    }
}

/// A constant's column with every row there.
fn whole(c: &Col, ty: &Type) -> Col {
    let mut b = Build::new(ty);
    b.extend(c);
    b.done()
}

/// A function over columns: constants once, NULLs around it.
fn call(f: Fun, cols: &[Arc<Col>], types: &[Type], out: &Type, n: usize) -> R<Col> {
    if !cols.is_empty() && cols.iter().all(|c| c.is_const()) && n != 1 {
        let ones: Vec<Arc<Col>> = cols.iter().map(|c| if let Col::C(one, _) = &**c { one.clone() } else { c.clone() }).collect();
        return Ok(Col::C(Arc::new(call(f, &ones, types, out, 1)?), n));
    }
    if f.nulls || !types.iter().any(Type::is_nullable) {
        return (f.run)(&Args { cols, types, out, n });
    }
    let nulls: Vec<bool> = (0..n).map(|i| cols.iter().any(|c| c.null(i))).collect();
    if types.contains(&Type::Null) || nulls.iter().all(|n| *n) {
        let mut b = Build::new(out);
        (0..n).for_each(|_| b.push(&Val::Null));
        return Ok(b.done());
    }
    let bare: Vec<Arc<Col>> = cols
        .iter()
        .map(|c| match &**c {
            Col::N(_, inner) => inner.clone(),
            Col::C(one, n) => match &**one {
                Col::N(_, inner) => Arc::new(Col::C(inner.clone(), *n)),
                _ => c.clone(),
            },
            _ => c.clone(),
        })
        .collect();
    Ok(Col::N(nulls, Arc::new((f.run)(&Args { cols: &bare, types, out, n })?)))
}

/// A column names can mean.
#[derive(Clone, Debug)]
struct Named {
    /// Not among what `*` stands for: columns a table makes itself.
    hidden: bool,
    of: Option<String>,
    name: String,
    /// In terms of what's read.
    what: Ast,
}

/// What a SELECT reads: rows, and the names for them.
struct Read {
    from: Rowsource,
    types: Vec<Type>,
    names: Vec<Named>,
    filter: Vec<Ast>,
}

enum Rowsource {
    Table(Snapshot),
    Rows(Block),
}

/// Marks a lambda's argument among names: no table is called this.
const LAMBDA: &str = "\u{1}";

/// The places of keys, aggregates and windows among a group's columns.
const AGGS: usize = 256;
const WINDOWS: usize = 512;

struct Names<'a, 'b> {
    ctx: &'a Ctx<'b>,
    env: &'a Env,
    aliases: HashMap<String, Ast>,
    names: &'a [Named],
}

impl Names<'_, '_> {
    /// `ast` with every name settled. `busy`: the aliases being read, which mean the column
    /// inside themselves; `args`: a lambda's; `inside`: whether in an aggregate.
    fn settle(&self, ast: &Ast, busy: &mut Vec<String>, args: &mut Vec<String>, inside: bool) -> R<Ast> {
        Ok(match ast {
            Ast::Name(None, n) => {
                if args.contains(n) {
                    return Ok(Ast::Name(Some(LAMBDA.into()), n.clone()));
                }
                if let Some(def) = self.aliases.get(n)
                    && !busy.contains(n)
                    && !(inside && has_agg(def))
                {
                    busy.push(n.clone());
                    let settled = self.settle(def, busy, &mut Vec::new(), inside);
                    busy.pop();
                    return settled;
                }
                if let Some(c) = self.names.iter().find(|c| c.name == *n) {
                    return Ok(c.what.clone());
                }
                if let Some((at, (_, With::Value(v)))) = self.env.iter().enumerate().rev().find(|(_, (name, w))| name == n && matches!(w, With::Value(_))) {
                    let before = self.env[..at].to_vec();
                    let outer = Names { ctx: self.ctx, env: &before, aliases: HashMap::new(), names: &[] };
                    return outer.settle(v, &mut Vec::new(), &mut Vec::new(), false);
                }
                return Err(format!("Unknown identifier `{n}`"));
            }
            Ast::Name(Some(q), n) => match self.names.iter().find(|c| c.name == *n && c.of.as_deref() == Some(q)) {
                Some(c) => c.what.clone(),
                None => return Err(format!("Unknown identifier `{q}.{n}`")),
            },
            Ast::Param(name, ty) => {
                let ty = type_named(ty)?;
                let text = self.ctx.params.get(name).ok_or_else(|| format!("Query parameter `{name}` was not set"))?;
                Ast::Lit(param(text, &ty).ok_or_else(|| format!("Query parameter `{name}` isn't a {}", ty.name()))?, ty)
            }
            Ast::Call { name, params, args: given, over } => {
                let inside = inside || (aggs::is_agg(name) && !over);
                Ast::Call {
                    name: name.clone(),
                    params: params.iter().map(|p| self.settle(p, busy, args, inside)).collect::<R<_>>()?,
                    args: given.iter().map(|a| self.settle(a, busy, args, inside)).collect::<R<_>>()?,
                    over: *over,
                }
            }
            Ast::Lambda(names, body) => {
                let before = args.len();
                args.extend(names.iter().cloned());
                let body = self.settle(body, busy, args, inside);
                args.truncate(before);
                Ast::Lambda(names.clone(), Box::new(body?))
            }
            Ast::Scalar(q) => {
                let rows = run(self.ctx, q, self.env)?;
                if rows.types.len() != 1 || rows.block.rows > 1 {
                    return Err("a query used as a value has more than one".into());
                }
                let ty = rows.types[0].clone();
                if rows.block.rows == 0 { Ast::Lit(Val::Null, ty.nullable()) } else { Ast::Lit(rows.block.cols[0].get(0), ty) }
            }
            Ast::InQuery(what, q, not) => {
                let what = self.settle(what, busy, args, inside)?;
                let rows = run(self.ctx, q, self.env)?;
                let list = Val::A((0..rows.block.rows).map(|i| if rows.types.len() == 1 { rows.block.cols[0].get(i) } else { Val::A(rows.block.cols.iter().map(|c| c.get(i)).collect()) }).collect());
                let ty = if rows.types.len() == 1 { rows.types[0].clone() } else { Type::Tuple(rows.types) };
                let found = Ast::call("in", vec![what, Ast::Lit(list, Type::Array(Box::new(ty)))]);
                if *not { Ast::call("not", vec![found]) } else { found }
            }
            Ast::Star(..) => return Err("`*` is only for SELECT's own list".into()),
            Ast::Lit(..) | Ast::Field(_) => ast.clone(),
        })
    }

    fn settled(&self, ast: &Ast) -> R<Ast> {
        self.settle(ast, &mut Vec::new(), &mut Vec::new(), false)
    }
}

fn has_agg(ast: &Ast) -> bool {
    match ast {
        Ast::Call { name, args, over, .. } => (aggs::is_agg(name) && !over) || args.iter().any(has_agg),
        Ast::Lambda(_, body) => has_agg(body),
        Ast::InQuery(what, ..) => has_agg(what),
        _ => false,
    }
}

/// A parameter's text as its type: strings with backslashes read as ClickHouse reads them.
fn param(text: &str, ty: &Type) -> Option<Val> {
    match ty {
        Type::Array(of) => {
            let Ast::Call { name, args, .. } = crate::sql::Parser::new(text).ok()?.expr().ok()? else { return None };
            if name != "array" {
                return None;
            }
            let item = |a: &Ast| match (a, &**of) {
                (Ast::Lit(Val::S(s), _), Type::Str) => Some(Val::S(s.clone())),
                (Ast::Lit(v @ (Val::U(_) | Val::I(_) | Val::F(_)), _), t) if t.is_number() => funcs::read(&print_number(v), t),
                _ => None,
            };
            args.iter().map(item).collect::<Option<_>>().map(Val::A)
        }
        Type::Str if text.contains('\\') => {
            let mut out = Vec::new();
            let mut bytes = text.bytes();
            while let Some(b) = bytes.next() {
                out.push(match b {
                    b'\\' => match bytes.next()? {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        b'0' => 0,
                        other => other,
                    },
                    b => b,
                });
            }
            Some(Val::S(Arc::from(out)))
        }
        _ => funcs::read(text, ty),
    }
}

fn print_number(v: &Val) -> String {
    match v {
        Val::U(v) => v.to_string(),
        Val::I(v) => v.to_string(),
        v => v.f64().to_string(),
    }
}

/// Settled expressions, ready to run on columns of these types.
struct Compiler<'a> {
    ctx: &'a Ctx<'a>,
    types: &'a dyn Fn(usize) -> Option<Type>,
}

impl Compiler<'_> {
    fn expr(&self, ast: &Ast) -> R<Expr> {
        self.within(ast, &[])
    }

    fn within(&self, ast: &Ast, args: &[(String, Type)]) -> R<Expr> {
        let Ast::Call { name, params, args: given, over } = ast else {
            return match ast {
                Ast::Field(i) => Ok(Expr { node: Node::Col(*i), ty: (self.types)(*i).ok_or("a column that's neither in GROUP BY nor under an aggregate")?, reads: Reads::One(*i) }),
                Ast::Lit(v, ty) => Ok(Expr::constant(ty.clone(), v)),
                Ast::Name(Some(l), n) if l == LAMBDA => {
                    let i = args.iter().rposition(|(name, _)| name == n).ok_or_else(|| format!("Unknown identifier `{n}`"))?;
                    Ok(Expr { node: Node::Arg(i), ty: args[i].1.clone(), reads: Reads::Many })
                }
                Ast::Lambda(..) => Err("a lambda is only for arrayMap".into()),
                other => Err(format!("{other:?} isn't settled")),
            };
        };
        if *over || !params.is_empty() || aggs::is_agg(name) {
            return Err(format!("{name} is an aggregate, which can't be here"));
        }
        if name == "arrayMap" {
            let [Ast::Lambda(names, body), arrays @ ..] = given.as_slice() else { return Err("arrayMap takes a lambda and arrays".into()) };
            let arrays = arrays.iter().map(|a| self.within(a, args)).collect::<R<Vec<_>>>()?;
            if !args.is_empty() || names.len() != arrays.len() || arrays.is_empty() {
                return Err("arrayMap's lambda takes one argument for each array, and isn't in another".into());
            }
            let of = names.iter().zip(&arrays).map(|(n, a)| if let Type::Array(t) = &a.ty { Ok((n.clone(), (**t).clone())) } else { Err("arrayMap takes arrays".to_owned()) }).collect::<R<Vec<_>>>()?;
            let body = self.within(body, &of)?;
            let ty = Type::Array(Box::new(body.ty.clone()));
            return Ok(Expr { ty, node: Node::Map(Box::new(body), arrays), reads: Reads::Many });
        }
        if let Some(v) = self.server(name, given)? {
            return Ok(v);
        }
        let mut given = given.iter().map(|a| self.within(a, args)).collect::<R<Vec<_>>>()?;
        if name == "in" {
            let [what, list] = &given[..] else { return Err("IN takes a list".into()) };
            return is_in(what, list);
        }
        if matches!(name.as_str(), "and" | "or") {
            let or = name == "or";
            // What's certain already is left out, or decides it.
            if given.iter().any(|e| e.value().is_some_and(|v| v != Val::Null && v.truthy() == or)) {
                return Ok(Expr::constant(Type::UInt, &Val::U(u64::from(or))));
            }
            given.retain(|e| e.value().is_none_or(|v| v == Val::Null));
            if given.is_empty() {
                return Ok(Expr::constant(Type::UInt, &Val::U(u64::from(!or))));
            }
        }
        let types: Vec<Type> = given.iter().map(|a| a.ty.clone()).collect();
        let fixed: Vec<Option<Val>> = given.iter().map(Expr::value).collect();
        let (f, ty) = funcs::find(name, &types, &fixed)?;
        let reads = given.iter().fold(Reads::Nothing, |r, a| r.and(a.reads));
        if !given.is_empty() && fixed.iter().all(Option::is_some) {
            let cols: Vec<Arc<Col>> = given.iter().map(|a| if let Node::Const(c) = &a.node { c.clone() } else { unreachable!("all are constants") }).collect();
            let made = call(f, &cols, &types, &ty, 1)?;
            return Ok(Expr { node: Node::Const(Arc::new(made)), ty, reads });
        }
        Ok(Expr { node: Node::Call(f, given), ty, reads })
    }

    /// What depends on the moment or the server, not on rows.
    fn server(&self, name: &str, given: &[Ast]) -> R<Option<Expr>> {
        let us = self.ctx.now;
        Ok(Some(match name {
            "now" => Expr::constant(Type::Time(0), &Val::I(us.div_euclid(1_000_000) * 1_000_000)),
            "now64" => {
                let digits = match given.first() {
                    Some(Ast::Lit(v, _)) => v.i64().clamp(0, 6) as u8,
                    _ => 3,
                };
                let unit = 10i64.pow(6 - u32::from(digits));
                Expr::constant(Type::Time(digits), &Val::I(us.div_euclid(unit) * unit))
            }
            "today" => Expr::constant(Type::Date, &Val::I(us.div_euclid(crate::types::DAY))),
            "currentDatabase" => Expr::constant(Type::Str, &Val::str("forkrail")),
            "version" => Expr::constant(Type::Str, &Val::str(concat!("forkrail-logs ", env!("CARGO_PKG_VERSION")))),
            "filesystemAvailable" => Expr::constant(Type::UInt, &Val::U(self.ctx.tables.disk().0)),
            "filesystemCapacity" => Expr::constant(Type::UInt, &Val::U(self.ctx.tables.disk().1)),
            _ => return Ok(None),
        }))
    }
}

fn is_in(what: &Expr, list: &Expr) -> R<Expr> {
    let Some(values) = list.value() else { return Err("IN takes constants, or a query".into()) };
    // `(1, 2)` is a tuple, `[1, 2]` an array, and `('a')` just 'a'.
    let (values, types): (Vec<Val>, Vec<Type>) = match (&list.ty, values) {
        (Type::Array(t), Val::A(v)) => {
            let types = vec![(**t).clone(); v.len()];
            (v, types)
        }
        // A tuple on both sides is one tuple to find, unless its parts are tuples.
        (Type::Tuple(of), v) if matches!(what.ty, Type::Tuple(_)) && !of.iter().all(|t| matches!(t, Type::Tuple(_))) => (vec![v], vec![list.ty.clone()]),
        (Type::Tuple(of), Val::A(v)) => (v, of.clone()),
        (t, v) => (vec![v], vec![t.clone()]),
    };
    let to = what.ty.plain().clone();
    let mut set = HashSet::with_capacity(values.len());
    for (v, t) in values.iter().zip(&types) {
        if *v == Val::Null {
            continue;
        }
        let Col::C(one, _) = constant(t, v, 1) else { unreachable!("a constant's column") };
        // A number that isn't the column's kind of number isn't in it, but for whole ones.
        let same = to.is_number() && t.is_number();
        let one = if same { (*one).clone() } else { convert(&one, t.plain(), &to).map_err(|e| format!("IN: {e}"))? };
        let mut key = Vec::new();
        key_of(&if let Col::N(_, inner) = &one { (**inner).clone() } else { one }, 0, &mut key);
        set.insert(key);
    }
    let ty = if what.ty.is_nullable() { Type::UInt.nullable() } else { Type::UInt };
    let made = Expr { reads: what.reads, node: Node::In(Box::new(what.clone()), Arc::new(set)), ty };
    Ok(match &what.node {
        Node::Const(_) => {
            let v = made.eval(&Input { cols: &[], args: &[], n: 1 })?;
            Expr::constant(made.ty.clone(), &v.get(0))
        }
        _ => made,
    })
}

/// What a block has to have for any of its rows to count.
struct Needs {
    col: usize,
    low: Option<Val>,
    high: Option<Val>,
    one_of: Option<Vec<Val>>,
}

fn needs(e: &Expr, names: &[(&str, fn(&Args) -> R<Col>)], types: &[Type], to: &mut Vec<Needs>) {
    let Node::Call(f, args) = &e.node else {
        return;
    };
    let is = |name: &str| names.iter().any(|(n, run)| *n == name && std::ptr::fn_addr_eq(*run, f.run));
    if is("and") {
        args.iter().for_each(|a| needs(a, names, types, to));
        return;
    }
    let [a, b] = args.as_slice() else { return };
    let (col, value, flipped) = match (&a.node, &b.node) {
        (Node::Col(i), Node::Const(c)) => (*i, (c, &b.ty), false),
        (Node::Const(c), Node::Col(i)) => (*i, (c, &a.ty), true),
        _ => return,
    };
    let Some(ty) = types.get(col) else { return };
    let ty = ty.plain();
    // Compared as the column's type; a fraction beside whole numbers is left to the rows.
    if value.1.is_float() && !ty.is_float() {
        return;
    }
    let Ok(v) = convert(value.0, value.1, ty) else { return };
    let v = v.get(0);
    if v == Val::Null || (matches!(ty, Type::UInt) && value.0.get(0).f64() < 0.0) {
        return;
    }
    let mut need = Needs { col, low: None, high: None, one_of: None };
    if is("equals") {
        need.one_of = Some(vec![v]);
    } else if (is("less") || is("lessOrEquals")) != flipped && (is("less") || is("lessOrEquals") || is("greater") || is("greaterOrEquals")) {
        need.high = Some(v);
    } else if is("less") || is("lessOrEquals") || is("greater") || is("greaterOrEquals") {
        need.low = Some(v);
    } else {
        return;
    }
    to.push(need);
}

/// `col IN (…)`, whose list `needs` can't see any more: from the settled tree.
fn lists(ast: &Ast, types: &[Type], to: &mut Vec<Needs>) {
    match ast {
        Ast::Call { name, args, .. } if name == "and" => args.iter().for_each(|a| lists(a, types, to)),
        Ast::Call { name, args, .. } if name == "in" => {
            let (Some(Ast::Field(col)), Some(list)) = (args.first(), args.get(1)) else { return };
            let Some(ty) = types.get(*col).map(|t| t.plain().clone()) else { return };
            let values: Option<Vec<Val>> = match list {
                Ast::Lit(Val::A(v), Type::Array(t)) if **t == ty => Some(v.clone()),
                Ast::Call { name, args, .. } if name == "tuple" => args.iter().map(|a| if let Ast::Lit(v, t) = a { (*t == ty).then(|| v.clone()) } else { None }).collect(),
                Ast::Lit(v, t) if *t == ty => Some(vec![v.clone()]),
                _ => None,
            };
            if let Some(values) = values {
                to.push(Needs { col: *col, low: None, high: None, one_of: Some(values) });
            }
        }
        _ => {}
    }
}

impl Needs {
    fn met(&self, piece: &Piece) -> bool {
        let Some((low, high)) = piece.range(self.col) else { return true };
        if self.low.as_ref().is_some_and(|v| high.order(v).is_lt()) || self.high.as_ref().is_some_and(|v| low.order(v).is_gt()) {
            return false;
        }
        match &self.one_of {
            Some(values) => values.iter().any(|v| v.order(&low).is_ge() && v.order(&high).is_le() && piece.may_have(self.col, v)),
            None => true,
        }
    }
}

/// Run a query.
pub fn run(ctx: &Ctx, q: &Query, env: &[(String, With)]) -> R<Rows> {
    let mut env = env.to_vec();
    env.extend(q.with.iter().cloned());
    let mut all: Vec<Rows> = Vec::new();
    for s in &q.selects {
        all.push(select(ctx, s, &env)?);
    }
    if all.len() == 1 {
        return Ok(all.remove(0));
    }
    let mut types = all[0].types.clone();
    for r in &all[1..] {
        if r.types.len() != types.len() {
            return Err("UNION ALL of queries with different numbers of columns".into());
        }
        for (t, o) in types.iter_mut().zip(&r.types) {
            *t = t.common(o).ok_or_else(|| format!("UNION ALL of {} and {}", t.name(), o.name()))?;
        }
    }
    let mut blocks = Vec::new();
    for r in &all {
        let cols = r.block.cols.iter().zip(r.types.iter().zip(&types)).map(|(c, (f, t))| convert(c, f, t).map(Arc::new)).collect::<R<_>>()?;
        blocks.push(Block { cols, rows: r.block.rows });
    }
    Ok(Rows { names: all.remove(0).names, block: Block::concat(&types, &blocks), types })
}

/// The virtual tables `system.columns` and `system.tables`.
fn system(ctx: &Ctx, table: &str) -> R<Rows> {
    let all = ctx.tables.all();
    let (names, types): (&[&str], Vec<Type>) = match table {
        "columns" => (&["database", "table", "name", "type"], vec![Type::Str; 4]),
        "tables" => (&["database", "name", "engine", "total_rows", "total_bytes"], vec![Type::Str, Type::Str, Type::Str, Type::UInt, Type::UInt]),
        "one" => (&["dummy"], vec![Type::UInt]),
        _ => return Err(format!("Table system.{table} does not exist")),
    };
    let mut to: Vec<Build> = types.iter().map(Build::new).collect();
    let mut rows = 0;
    let mut row = |of: Vec<Val>| {
        to.iter_mut().zip(&of).for_each(|(b, v)| b.push(v));
        rows += 1;
    };
    match table {
        "one" => row(vec![Val::U(0)]),
        "columns" => all.iter().for_each(|(t, ..)| t.cols.iter().for_each(|c| row(vec![Val::str("forkrail"), Val::str(&t.name), Val::str(&c.name), Val::str(&c.ty.name())]))),
        _ => all.iter().for_each(|(t, n, bytes)| row(vec![Val::str("forkrail"), Val::str(&t.name), Val::str(t.engine.name()), Val::U(*n), Val::U(*bytes)])),
    }
    Ok(Rows { names: names.iter().map(|n| (*n).to_owned()).collect(), types, block: Block { cols: to.into_iter().map(|b| Arc::new(b.done())).collect(), rows } })
}

/// What `from` is, as rows and names.
fn read(ctx: &Ctx, source: &crate::sql::Source, env: &Env) -> R<Read> {
    let named = |of: &Option<String>, names: &[String]| names.iter().enumerate().map(|(i, n)| Named { hidden: false, of: of.clone(), name: n.clone(), what: Ast::Field(i) }).collect();
    let rows = |r: Rows, of: &Option<String>| Read { names: named(of, &r.names), types: r.types, from: Rowsource::Rows(r.block), filter: Vec::new() };
    match &source.from {
        From::Table(db, table) => {
            let of = source.alias.clone().or_else(|| Some(table.clone()));
            if db.is_empty()
                && let Some(at) = env.iter().rposition(|(n, w)| n == table && matches!(w, With::Rows(_)))
                && let With::Rows(q) = &env[at].1
            {
                return Ok(rows(run(ctx, q, &env[..at])?, &of));
            }
            if db == "system" {
                return Ok(rows(system(ctx, table)?, &of));
            }
            if !db.is_empty() && db != "forkrail" {
                return Err(format!("Database {db} does not exist"));
            }
            let snapshot = ctx.tables.snapshot(table).ok_or_else(|| format!("Table forkrail.{table} does not exist"))?;
            let names: Vec<String> = snapshot.table.cols.iter().map(|c| c.name.clone()).collect();
            let mut names: Vec<Named> = named(&of, &names);
            names.iter_mut().zip(&snapshot.table.cols).for_each(|(n, c)| n.hidden = c.made);
            Ok(Read { names, types: snapshot.table.cols.iter().map(|c| c.ty.clone()).collect(), from: Rowsource::Table(snapshot), filter: Vec::new() })
        }
        From::Query(q) => {
            // One that only renames and filters is read through, so what's asked of it reaches the
            // table.
            if let [s] = q.selects.as_slice()
                && s.joins.is_empty()
                && s.arrays.is_empty()
                && !s.distinct
                && s.group.is_empty()
                && s.having.is_none()
                && s.limit.is_none()
                && s.limit_by.is_none()
                && s.order.is_empty()
                && let Some(inner) = &s.from
                && !s.items.iter().any(|i| has_agg(&i.what) || has_window(&i.what))
            {
                let mut env = env.clone();
                env.extend(q.with.iter().cloned());
                let mut read = read(ctx, inner, &env)?;
                let names = Names { ctx, env: &env, aliases: aliases(&s.items), names: &read.names };
                let mut items = Vec::new();
                for (name, what) in listed(&s.items, &read.names)? {
                    items.push(Named { hidden: false, of: source.alias.clone(), what: names.settle(&what, &mut vec![name.clone()], &mut Vec::new(), false)?, name });
                }
                let filter = s.filter.as_ref().map(|f| names.settled(f)).transpose()?;
                read.filter.extend(filter);
                read.names = items;
                return Ok(read);
            }
            Ok(rows(run(ctx, q, env)?, &source.alias))
        }
    }
}

fn aliases(items: &[Item]) -> HashMap<String, Ast> {
    items.iter().filter_map(|i| Some((i.alias.clone()?, i.what.clone()))).collect()
}

fn has_window(ast: &Ast) -> bool {
    match ast {
        Ast::Call { args, over, .. } => *over || args.iter().any(has_window),
        _ => false,
    }
}

/// SELECT's list with `*` written out, each with its name.
fn listed(items: &[Item], names: &[Named]) -> R<Vec<(String, Ast)>> {
    let mut out = Vec::new();
    for item in items {
        if let Ast::Star(of, except) = &item.what {
            for c in names.iter().filter(|c| !c.hidden && (of.is_none() || c.of == *of) && !except.contains(&c.name)) {
                out.push((c.name.clone(), c.what.clone()));
            }
            continue;
        }
        let name = item.alias.clone().unwrap_or_else(|| match &item.what {
            Ast::Name(_, n) => n.clone(),
            Ast::Call { name, .. } => format!("{name}()"),
            _ => format!("column{}", out.len() + 1),
        });
        out.push((name, item.what.clone()));
    }
    Ok(out)
}

/// Rows of several sources beside each other where they match.
fn joined(ctx: &Ctx, s: &Select, first: Read, env: &Env) -> R<Read> {
    let whole = |r: Read| -> R<(Block, Vec<Type>, Vec<Named>)> {
        let Read { from, types, names, filter } = r;
        match from {
            Rowsource::Rows(b) if filter.is_empty() => Ok((b, types, names)),
            // A table in a join is read whole, but only what it's asked for by name.
            from => {
                let read = Read { from, types: types.clone(), names: Vec::new(), filter };
                let mut items = Vec::new();
                let mut named = Vec::new();
                for n in names {
                    named.push(Named { hidden: n.hidden, of: n.of, name: n.name.clone(), what: Ast::Field(items.len()) });
                    items.push((n.name, n.what));
                }
                let rows = plain_rows(ctx, &Select::default(), read, &items, &[], &[])?;
                Ok((rows.block, rows.types, named))
            }
        }
    };
    let (mut left, mut types, mut names) = whole(first)?;
    for (kind, source, on) in &s.joins {
        let (right, right_types, right_names) = whole(read(ctx, source, env)?)?;
        let width = types.len();
        names.extend(right_names.into_iter().map(|n| Named { what: if let Ast::Field(i) = n.what { Ast::Field(i + width) } else { n.what }, ..n }));
        types.extend(right_types.iter().cloned());
        let settle = Names { ctx, env, aliases: HashMap::new(), names: &names };
        let mut pairs = Vec::new();
        let on = settle.settled(on)?;
        let terms = match &on {
            Ast::Call { name, args, .. } if name == "and" => args.clone(),
            other => vec![other.clone()],
        };
        let of = |i: usize| types.get(i).cloned();
        let compiler = Compiler { ctx, types: &of };
        for term in &terms {
            let Ast::Call { name, args, .. } = term else { return Err("JOIN is only on values that are equal".into()) };
            if name != "equals" {
                return Err("JOIN is only on values that are equal".into());
            }
            let (a, b) = (compiler.expr(&args[0])?, compiler.expr(&args[1])?);
            let side = |e: &Expr| {
                let mut f = BTreeSet::new();
                e.fields(&mut f);
                (f.iter().all(|i| *i < width), f.iter().all(|i| *i >= width))
            };
            match (side(&a), side(&b)) {
                ((true, _), (_, true)) => pairs.push((a, b)),
                ((_, true), (true, _)) => pairs.push((b, a)),
                _ => return Err("JOIN's sides are mixed".into()),
            }
        }
        let cols_of = |b: &Block, before: usize| -> Vec<Option<Arc<Col>>> { std::iter::repeat_n(None, before).chain(b.cols.iter().cloned().map(Some)).collect() };
        let keys = |b: &Block, before: usize, right: bool| -> R<Vec<Vec<u8>>> {
            let cols = cols_of(b, before);
            let made = pairs.iter().map(|(l, r)| if right { r } else { l }.eval(&Input { cols: &cols, args: &[], n: b.rows })).collect::<R<Vec<_>>>()?;
            Ok((0..b.rows)
                .map(|i| {
                    let mut k = Vec::new();
                    made.iter().for_each(|c| key_of(c, i, &mut k));
                    k
                })
                .collect())
        };
        let mut at: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();
        for (i, k) in keys(&right, width, true)?.into_iter().enumerate() {
            at.entry(k).or_default().push(i as u32);
        }
        const NONE: u32 = u32::MAX;
        let (mut l, mut r) = (Vec::new(), Vec::new());
        let mut used = vec![false; right.rows];
        for (i, k) in keys(&left, 0, false)?.iter().enumerate() {
            match at.get(k) {
                Some(found) => {
                    for j in found {
                        l.push(i as u32);
                        r.push(*j);
                        used[*j as usize] = true;
                    }
                }
                None if *kind != JoinKind::Inner => {
                    l.push(i as u32);
                    r.push(NONE);
                }
                None => {}
            }
            if l.len() > MAX_GROUPS {
                return Err("a JOIN with too many rows".into());
            }
        }
        if *kind == JoinKind::Full {
            for (j, _) in used.iter().enumerate().filter(|(_, u)| !**u) {
                l.push(NONE);
                r.push(j as u32);
            }
        }
        let pick = |cols: &[Arc<Col>], types: &[Type], rows: &[u32]| -> Vec<Arc<Col>> {
            cols.iter()
                .zip(types)
                .map(|(c, t)| {
                    let (mut b, default) = (Build::new(t), t.default());
                    rows.iter().for_each(|&i| if i == NONE { b.push(&default) } else { b.push_from(c, i as usize) });
                    Arc::new(b.done())
                })
                .collect()
        };
        let mut cols = pick(&left.cols, &types[..width], &l);
        cols.extend(pick(&right.cols, &right_types, &r));
        left = Block { cols, rows: l.len() };
    }
    Ok(Read { from: Rowsource::Rows(left), types, names, filter: Vec::new() })
}

fn select(ctx: &Ctx, s: &Select, env: &Env) -> R<Rows> {
    let mut read = match &s.from {
        Some(source) => read(ctx, source, env)?,
        None => Read { from: Rowsource::Rows(Block { cols: Vec::new(), rows: 1 }), types: Vec::new(), names: Vec::new(), filter: Vec::new() },
    };
    if !s.joins.is_empty() {
        read = joined(ctx, s, read, env)?;
    }
    // Arrays taken apart are columns after the others.
    let width = read.types.len();
    let mut arrays = Vec::new();
    for (i, item) in s.arrays.iter().enumerate() {
        let what = Names { ctx, env, aliases: HashMap::new(), names: &read.names }.settled(&item.what)?;
        arrays.push(what);
        let name = item.alias.clone().or_else(|| if let Ast::Name(_, n) = &item.what { Some(n.clone()) } else { None }).ok_or("ARRAY JOIN needs a name")?;
        // It hides a column of the same name.
        read.names.insert(0, Named { hidden: false, of: None, name, what: Ast::Field(width + i) });
    }
    let items = listed(&s.items, &read.names)?;
    let names = Names { ctx, env, aliases: aliases(&s.items), names: &read.names };
    let settled = items
        .iter()
        .map(|(name, what)| {
            let mut busy: Vec<String> = s.items.iter().any(|i| i.alias.as_ref() == Some(name)).then(|| name.clone()).into_iter().collect();
            names.settle(what, &mut busy, &mut Vec::new(), false).map(|w| (name.clone(), w))
        })
        .collect::<R<Vec<_>>>()?;
    let filter = s.filter.as_ref().map(|f| names.settled(f)).transpose()?;
    let having = s.having.as_ref().map(|f| names.settled(f)).transpose()?;
    let order = s.order.iter().map(|o| names.settled(&o.what)).collect::<R<Vec<_>>>()?;
    let by = s.limit_by.iter().flat_map(|(_, by)| by).map(|b| names.settled(b)).collect::<R<Vec<_>>>()?;
    let keys = s.group.iter().map(|g| names.settled(g)).collect::<R<Vec<_>>>()?;
    read.filter.extend(filter);
    let grouped = !keys.is_empty() || settled.iter().any(|(_, w)| has_agg(w)) || having.as_ref().is_some_and(has_agg);
    if grouped {
        let mut plan = Grouping { keys, aggs: Vec::new(), windows: Vec::new() };
        let items = settled.into_iter().map(|(n, w)| plan.over(&w).map(|w| (n, w))).collect::<R<Vec<_>>>()?;
        let having = having.map(|h| plan.over(&h)).transpose()?;
        let order = order.iter().map(|o| plan.over(o)).collect::<R<Vec<_>>>()?;
        let by = by.iter().map(|o| plan.over(o)).collect::<R<Vec<_>>>()?;
        let (block, types) = plan.gather(ctx, s, read, &arrays)?;
        return after(ctx, s, block, &types, &plan.windows, &items, having.as_ref(), &order, &by);
    }
    if settled.iter().any(|(_, w)| has_window(w)) || having.is_some() {
        return Err("OVER and HAVING are only for groups".into());
    }
    if arrays.is_empty() && s.limit_by.is_none() && !s.distinct {
        return plain_rows(ctx, s, read, &settled, &order, &arrays);
    }
    // Everything it needs first, then what's done to all rows together.
    let mut wanted = settled.clone();
    wanted.extend(order.iter().chain(&by).cloned().map(|w| (String::new(), w)));
    let bare = Select::default();
    let rows = plain_rows(ctx, &bare, read, &wanted, &[], &arrays)?;
    let types: HashMap<usize, Type> = rows.types.iter().cloned().enumerate().collect();
    let cols = rows.block.cols.iter().cloned().enumerate().collect();
    let field = |i: usize| Ast::Field(i);
    let items: Vec<(String, Ast)> = settled.iter().enumerate().map(|(i, (n, _))| (n.clone(), field(i))).collect();
    let order: Vec<Ast> = (0..order.len()).map(|i| field(items.len() + i)).collect();
    let by: Vec<Ast> = (0..by.len()).map(|i| field(items.len() + order.len() + i)).collect();
    after(ctx, s, (cols, rows.block.rows), &types, &[], &items, None, &order, &by)
}

type Sparse = HashMap<usize, Arc<Col>>;

fn dense(cols: &Sparse) -> Vec<Option<Arc<Col>>> {
    let mut out = vec![None; cols.keys().max().map_or(0, |m| m + 1)];
    cols.iter().for_each(|(i, c)| out[*i] = Some(c.clone()));
    out
}

struct Grouping {
    keys: Vec<Ast>,
    aggs: Vec<Ast>,
    windows: Vec<(Ast, String)>,
}

impl Grouping {
    /// An expression over groups: of keys, aggregates and windows, each by its place.
    fn over(&mut self, ast: &Ast) -> R<Ast> {
        if let Some(i) = self.keys.iter().position(|k| k == ast) {
            return Ok(Ast::Field(i));
        }
        Ok(match ast {
            Ast::Call { name, args, over: true, .. } => {
                let [arg] = args.as_slice() else { return Err("only sum(…) OVER () is here".into()) };
                if !matches!(name.as_str(), "sum" | "max" | "min") {
                    return Err("only sum, min and max are here with OVER ()".into());
                }
                let window = (self.over(arg)?, name.clone());
                let at = self.windows.iter().position(|w| *w == window).unwrap_or_else(|| {
                    self.windows.push(window);
                    self.windows.len() - 1
                });
                Ast::Field(WINDOWS + at)
            }
            Ast::Call { name, args, .. } if aggs::is_agg(name) => {
                if args.iter().any(has_agg) {
                    return Err(format!("{name} of another aggregate"));
                }
                let at = self.aggs.iter().position(|a| a == ast).unwrap_or_else(|| {
                    self.aggs.push(ast.clone());
                    self.aggs.len() - 1
                });
                if at >= WINDOWS - AGGS {
                    return Err("too many aggregates".into());
                }
                Ast::Field(AGGS + at)
            }
            Ast::Call { name, params, args, over } => Ast::Call { name: name.clone(), params: params.clone(), args: args.iter().map(|a| self.over(a)).collect::<R<_>>()?, over: *over },
            Ast::Lambda(names, body) => Ast::Lambda(names.clone(), Box::new(self.over(body)?)),
            // Nothing by this place: refused with its reason when it's compiled.
            Ast::Field(_) => Ast::Field(usize::MAX),
            other => other.clone(),
        })
    }

    fn gather(&self, ctx: &Ctx, s: &Select, read: Read, arrays: &[Ast]) -> R<((Sparse, usize), HashMap<usize, Type>)> {
        let scan = Scan::new(ctx, read, arrays)?;
        let of = |i: usize| scan.types.get(i).cloned();
        let compiler = Compiler { ctx, types: &of };
        let keys = self.keys.iter().map(|k| compiler.expr(k)).collect::<R<Vec<_>>>()?;
        let mut aggs: Vec<(Agg, Vec<Expr>)> = Vec::new();
        for a in &self.aggs {
            let Ast::Call { name, params, args, .. } = a else { unreachable!("aggregates are calls") };
            let params = params.iter().map(|p| compiler.expr(p)?.value().ok_or_else(|| format!("{name}'s parameters have to be constants"))).collect::<R<Vec<_>>>()?;
            // `count(*)` is `count()`.
            let args = args.iter().filter(|a| !matches!(a, Ast::Star(..))).map(|a| compiler.expr(a)).collect::<R<Vec<_>>>()?;
            let types: Vec<Type> = args.iter().map(|a| a.ty.clone()).collect();
            aggs.push((aggs::find(name, &params, &types)?, args));
        }
        let mut states: Vec<State> = aggs.iter().map(|(a, args)| State::new(a, &args.iter().map(|a| a.ty.clone()).collect::<Vec<_>>())).collect();
        let setting = |name: &str| s.settings.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        let most = setting("max_rows_to_group_by").and_then(|v| v.parse().ok()).unwrap_or(MAX_GROUPS).min(MAX_GROUPS);
        let any = setting("group_by_overflow_mode") == Some("any");
        let mut places: HashMap<Vec<u8>, u32, Hashed> = HashMap::default();
        let mut made: Vec<Build> = keys.iter().map(|k| Build::new(&k.ty)).collect();
        // Without GROUP BY all rows are one group, there or not.
        let mut n_groups = usize::from(keys.is_empty());
        let mut wanted = BTreeSet::new();
        keys.iter().chain(aggs.iter().flat_map(|(_, args)| args)).for_each(|e| e.fields(&mut wanted));
        scan.each(ctx, &wanted, None, |input| {
            let columns = keys.iter().map(|k| k.eval(input)).collect::<R<Vec<_>>>()?;
            let mut groups = vec![0u32; input.n];
            let mut left_out = Vec::new();
            if !keys.is_empty() {
                let mut key = Vec::new();
                for (i, group) in groups.iter_mut().enumerate() {
                    key.clear();
                    columns.iter().for_each(|c| key_of(c, i, &mut key));
                    *group = match places.get(key.as_slice()) {
                        Some(g) => *g,
                        None if n_groups >= most => {
                            if !any {
                                return Err(format!("more than {most} groups"));
                            }
                            left_out.push(i as u32);
                            continue;
                        }
                        None => {
                            places.insert(key.clone(), n_groups as u32);
                            made.iter_mut().zip(&columns).for_each(|(b, c)| b.push_from(c, i));
                            n_groups += 1;
                            n_groups as u32 - 1
                        }
                    };
                }
            }
            let kept: Option<Vec<u32>> = (!left_out.is_empty()).then(|| {
                let out: HashSet<u32> = left_out.iter().copied().collect();
                (0..input.n as u32).filter(|i| !out.contains(i)).collect()
            });
            if let Some(kept) = &kept {
                groups = kept.iter().map(|i| groups[*i as usize]).collect();
            }
            for (state, (_, args)) in states.iter_mut().zip(&aggs) {
                let cols = args.iter().map(|a| a.eval(input).map(|c| if let Some(kept) = &kept { Arc::new(c.take(kept)) } else { c })).collect::<R<Vec<_>>>()?;
                state.add(&groups, n_groups, &cols);
            }
            Ok(true)
        })?;
        let mut cols: Sparse = HashMap::new();
        let mut types = HashMap::new();
        for (i, (b, k)) in made.into_iter().zip(&keys).enumerate() {
            cols.insert(i, Arc::new(b.done()));
            types.insert(i, k.ty.clone());
        }
        for (i, (state, (agg, _))) in states.into_iter().zip(&aggs).enumerate() {
            cols.insert(AGGS + i, Arc::new(state.finish(n_groups)));
            types.insert(AGGS + i, agg.out.clone());
        }
        Ok(((cols, n_groups), types))
    }
}

/// Keys are spread by the same hash that's kept in states.
#[derive(Clone, Copy, Default)]
struct Hashed(u64);

impl std::hash::BuildHasher for Hashed {
    type Hasher = Hashed;
    fn build_hasher(&self) -> Hashed {
        Hashed(0)
    }
}

impl std::hash::Hasher for Hashed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0 ^= sketch::hash(bytes);
    }
    fn write_usize(&mut self, _: usize) {}
}

/// What's done to all rows together: HAVING, OVER, the list, DISTINCT, ORDER BY, LIMIT.
#[allow(clippy::too_many_arguments)]
fn after(ctx: &Ctx, s: &Select, (mut cols, mut n): (Sparse, usize), types: &HashMap<usize, Type>, windows: &[(Ast, String)], items: &[(String, Ast)], having: Option<&Ast>, order: &[Ast], by: &[Ast]) -> R<Rows> {
    let mut types = types.clone();
    let compile = |ast: &Ast, types: &HashMap<usize, Type>| {
        let of = |i: usize| types.get(&i).cloned();
        Compiler { ctx, types: &of }.expr(ast)
    };
    if let Some(h) = having {
        let keep = compile(h, &types)?.eval(&Input { cols: &dense(&cols), args: &[], n })?;
        let rows: Vec<u32> = (0..n).filter(|i| keep.truthy(*i)).map(|i| i as u32).collect();
        cols.values_mut().for_each(|c| *c = Arc::new(c.take(&rows)));
        n = rows.len();
    }
    for (i, (what, how)) in windows.iter().enumerate() {
        let e = compile(what, &types)?;
        let c = e.eval(&Input { cols: &dense(&cols), args: &[], n })?;
        let agg = aggs::find(how, &[], std::slice::from_ref(&e.ty))?;
        let mut state = State::new(&agg, std::slice::from_ref(&e.ty));
        state.add(&vec![0; n], 1, &[c]);
        cols.insert(WINDOWS + i, Arc::new(Col::C(Arc::new(state.finish(1)), n)));
        types.insert(WINDOWS + i, agg.out);
    }
    let there = dense(&cols);
    let input = Input { cols: &there, args: &[], n };
    let list = items.iter().map(|(_, w)| compile(w, &types)).collect::<R<Vec<_>>>()?;
    let made = list.iter().map(|e| e.eval(&input)).collect::<R<Vec<_>>>()?;
    let sort = order.iter().map(|o| compile(o, &types)?.eval(&input)).collect::<R<Vec<_>>>()?;
    let by = by.iter().map(|o| compile(o, &types)?.eval(&input)).collect::<R<Vec<_>>>()?;
    let mut rows: Vec<u32> = (0..n as u32).collect();
    let mut seen: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut nth = |of: &[Arc<Col>], i: u32| {
        let mut key = Vec::new();
        of.iter().for_each(|c| key_of(c, i as usize, &mut key));
        let n = seen.entry(key).or_insert(0);
        *n += 1;
        *n
    };
    if s.distinct {
        rows.retain(|i| nth(&made, *i) == 1);
    }
    let desc: Vec<bool> = s.order.iter().map(|o| o.desc).collect();
    if !sort.is_empty() {
        rows.sort_by(|a, b| ordered(&sort, &desc, *a as usize, &sort, *b as usize));
    }
    let fixed = |a: &Option<Ast>| -> R<Option<usize>> { a.as_ref().map(|a| amount(ctx, a)).transpose() };
    if let Some((per, _)) = &s.limit_by {
        let per = amount(ctx, per)? as u64;
        rows.retain(|i| nth(&by, *i) <= per);
    }
    let skip = fixed(&s.offset)?.unwrap_or(0);
    let rows: Vec<u32> = rows.into_iter().skip(skip).take(fixed(&s.limit)?.unwrap_or(MAX_RESULT).min(MAX_RESULT)).collect();
    let block = Block { cols: made.iter().map(|c| Arc::new(c.take(&rows))).collect(), rows: rows.len() };
    Ok(Rows { names: items.iter().map(|(n, _)| n.clone()).collect(), types: list.into_iter().map(|e| e.ty).collect(), block })
}

/// A LIMIT's number.
fn amount(ctx: &Ctx, ast: &Ast) -> R<usize> {
    let settled = Names { ctx, env: &Vec::new(), aliases: HashMap::new(), names: &[] }.settled(ast)?;
    let v = Compiler { ctx, types: &|_| None }.expr(&settled)?.value().ok_or("LIMIT takes a number")?;
    usize::try_from(v.i64()).map_err(|_| "LIMIT takes a number from 0".into())
}

pub fn ordered(a: &[Arc<Col>], desc: &[bool], i: usize, b: &[Arc<Col>], j: usize) -> Ordering {
    for ((a, b), desc) in a.iter().zip(b).zip(desc) {
        let nan = |c: &Col, i: usize| c.null(i) || (matches!(c, Col::F(_)) && c.f64(i).is_nan());
        let o = match (nan(a, i), nan(b, j)) {
            // NULL and NaN are last either way.
            (true, true) => Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            _ => match (&**a, &**b) {
                (Col::I(a), Col::I(b)) => a[i].cmp(&b[j]),
                (Col::U(a), Col::U(b)) => a[i].cmp(&b[j]),
                (Col::F(a), Col::F(b)) => a[i].total_cmp(&b[j]),
                (Col::S(_) | Col::D(..), Col::S(_) | Col::D(..)) => a.str(i).cmp(b.str(j)),
                _ => a.get(i).order(&b.get(j)),
            },
        };
        if o.is_ne() {
            return if *desc { o.reverse() } else { o };
        }
    }
    Ordering::Equal
}

/// Reading rows: the pieces that may have some that count, the filter, arrays taken apart.
struct Scan {
    pieces: Vec<Piece>,
    types: Vec<Type>,
    filter: Option<Expr>,
    /// The part of the filter that looks at arrays' items.
    late: Option<Expr>,
    arrays: Vec<Expr>,
    width: usize,
}

impl Scan {
    fn new(ctx: &Ctx, read: Read, arrays: &[Ast]) -> R<Scan> {
        let width = read.types.len();
        let mut types = read.types;
        let of = |i: usize| types.get(i).cloned();
        let arrays = arrays.iter().map(|a| Compiler { ctx, types: &of }.expr(a)).collect::<R<Vec<_>>>()?;
        for a in &arrays {
            let Type::Array(t) = &a.ty else { return Err("ARRAY JOIN takes arrays".into()) };
            types.push((**t).clone());
        }
        let of = |i: usize| types.get(i).cloned();
        let compiler = Compiler { ctx, types: &of };
        let mut terms = Vec::new();
        for f in read.filter {
            match f {
                Ast::Call { name, args, .. } if name == "and" => terms.extend(args),
                f => terms.push(f),
            }
        }
        let (mut early, mut late) = (Vec::new(), Vec::new());
        for t in terms {
            let e = compiler.expr(&t)?;
            let mut fields = BTreeSet::new();
            e.fields(&mut fields);
            if fields.iter().any(|f| *f >= width) { late.push(t) } else { early.push(t) }
        }
        let all = |terms: &[Ast]| if terms.is_empty() { Ok(None) } else { compiler.expr(&Ast::call("and", terms.to_vec())).map(Some) };
        let filter = all(&early)?;
        let late = all(&late)?;
        let mut pieces = match read.from {
            Rowsource::Rows(b) => vec![Piece::Memory(Arc::new(b))],
            Rowsource::Table(t) => t.pieces(),
        };
        let mut want = Vec::new();
        if let Some(f) = &filter {
            if f.value().is_some_and(|v| !v.truthy()) {
                pieces.clear();
            }
            let names: Vec<(&str, fn(&Args) -> R<Col>)> =
                ["and", "equals", "less", "lessOrEquals", "greater", "greaterOrEquals"].iter().filter_map(|n| Some((*n, funcs::find(n, &[Type::UInt, Type::UInt], &[None, None]).ok()?.0.run))).collect();
            needs(f, &names, &types, &mut want);
        }
        early.iter().for_each(|t| lists(t, &types, &mut want));
        pieces.retain(|p| want.iter().all(|w| w.met(p)));
        Ok(Scan { pieces, types, filter: filter.filter(|f| f.value().is_none()), late, arrays, width })
    }

    /// Give `f` the rows that count, with the columns `wanted`, until it says that's enough.
    /// `best`: a column by which the pieces are taken, highest first (or lowest), and whether the
    /// rest can be left once a piece's best is given.
    fn each(&self, ctx: &Ctx, wanted: &BTreeSet<usize>, best: Option<(usize, bool, &dyn Fn(&Val) -> bool)>, mut f: impl FnMut(&Input) -> R<bool>) -> R<()> {
        let mut all: BTreeSet<usize> = wanted.iter().copied().filter(|i| *i < self.width).collect();
        self.arrays.iter().chain(&self.late).for_each(|e| e.fields(&mut all));
        all.retain(|i| *i < self.width);
        let mut first = BTreeSet::new();
        if let Some(e) = &self.filter {
            e.fields(&mut first);
        }
        let mut order: Vec<usize> = (0..self.pieces.len()).collect();
        let key = |i: usize, col: usize, desc: bool| self.pieces[i].range(col).map(|(low, high)| if desc { high } else { low });
        if let Some((col, desc, _)) = best {
            // Pieces that don't say are first.
            order.sort_by(|a, b| match (key(*a, col, desc), key(*b, col, desc)) {
                (Some(a), Some(b)) => if desc { b.order(&a) } else { a.order(&b) },
                (a, b) => a.is_some().cmp(&b.is_some()),
            });
        }
        for i in order {
            if Instant::now() > ctx.until {
                return Err("Timeout exceeded".into());
            }
            let piece = &self.pieces[i];
            if let Some((col, desc, enough)) = best
                && let Some(v) = key(i, col, desc)
                && enough(&v)
            {
                break;
            }
            let mut cols: Vec<Option<Arc<Col>>> = vec![None; self.width];
            let mut n = piece.rows();
            piece.load(&first, &mut cols)?;
            let mut rows = None;
            if let Some(e) = &self.filter {
                let keep = e.eval(&Input { cols: &cols, args: &[], n })?;
                let kept: Vec<u32> = (0..n).filter(|i| keep.truthy(*i)).map(|i| i as u32).collect();
                if kept.is_empty() {
                    continue;
                }
                if kept.len() < n {
                    rows = Some(kept);
                }
            }
            let rest: BTreeSet<usize> = all.difference(&first).copied().collect();
            piece.load(&rest, &mut cols)?;
            if let Some(rows) = &rows {
                cols.iter_mut().flatten().for_each(|c| *c = Arc::new(c.take(rows)));
                n = rows.len();
            }
            if !self.arrays.is_empty() {
                let arrays = self.arrays.iter().map(|a| a.eval(&Input { cols: &cols, args: &[], n })).collect::<R<Vec<_>>>()?;
                let mut rows = Vec::new();
                let mut items: Vec<Build> = self.types[self.width..].iter().map(Build::new).collect();
                for i in 0..n {
                    let mut len = 0;
                    for (k, a) in arrays.iter().enumerate() {
                        funcs::with_array(a, i, |from, of| {
                            if k == 0 {
                                len = of.len();
                            }
                            of.take(len).for_each(|j| items[k].push_from(from, j));
                        });
                    }
                    rows.extend(std::iter::repeat_n(i as u32, len));
                }
                cols.iter_mut().flatten().for_each(|c| *c = Arc::new(c.take(&rows)));
                cols.extend(items.into_iter().map(|b| Some(Arc::new(b.done()))));
                n = rows.len();
                if let Some(e) = &self.late {
                    let keep = e.eval(&Input { cols: &cols, args: &[], n })?;
                    let kept: Vec<u32> = (0..n).filter(|i| keep.truthy(*i)).map(|i| i as u32).collect();
                    cols.iter_mut().flatten().for_each(|c| *c = Arc::new(c.take(&kept)));
                    n = kept.len();
                }
            }
            if n > 0 && !f(&Input { cols: &cols, args: &[], n })? {
                break;
            }
        }
        Ok(())
    }
}

/// Rows as they are, without groups: the list for each, the best of them by ORDER BY.
fn plain_rows(ctx: &Ctx, s: &Select, read: Read, items: &[(String, Ast)], order: &[Ast], arrays: &[Ast]) -> R<Rows> {
    let limit = s.limit.as_ref().map(|l| amount(ctx, l)).transpose()?;
    let skip = s.offset.as_ref().map(|l| amount(ctx, l)).transpose()?.unwrap_or(0);
    // Without a LIMIT of its own a query for a person ends at the most rows an answer has; one
    // that others are made of (it has no list of its own) at what fits in memory.
    let own = !s.items.is_empty();
    let most = limit.unwrap_or(usize::MAX).min(if own { MAX_RESULT } else { 4 * MAX_GROUPS }) + skip;
    let scan = Scan::new(ctx, read, arrays)?;
    let of = |i: usize| scan.types.get(i).cloned();
    let compiler = Compiler { ctx, types: &of };
    let list = items.iter().map(|(_, w)| compiler.expr(w)).collect::<R<Vec<_>>>()?;
    let sort = order.iter().map(|o| compiler.expr(o)).collect::<R<Vec<_>>>()?;
    let desc: Vec<bool> = s.order.iter().map(|o| o.desc).collect();
    let mut wanted = BTreeSet::new();
    list.iter().chain(&sort).for_each(|e| e.fields(&mut wanted));
    let types: Vec<Type> = list.iter().chain(&sort).map(|e| e.ty.clone()).collect();
    let width = list.len();
    // Rows so far: the best `most`, once there are many more than that.
    let kept: std::cell::RefCell<(Vec<Block>, usize, Option<Val>)> = Default::default();
    let trim = |blocks: &mut Vec<Block>, rows: &mut usize, worst: &mut Option<Val>| {
        let all = Block::concat(&types, blocks);
        let keys = &all.cols[width..];
        let mut places: Vec<u32> = (0..all.rows as u32).collect();
        if !keys.is_empty() {
            places.sort_by(|a, b| ordered(keys, &desc, *a as usize, keys, *b as usize));
        }
        places.truncate(most);
        *worst = if places.len() == most && most > 0 { keys.first().map(|k| k.get(places[most - 1] as usize)) } else { None };
        *rows = places.len();
        // Copied, so what was read isn't kept alive by the few rows left of it.
        let picked = all.take(&places);
        let cols = picked.cols.iter().zip(&types).map(|(c, t)| Arc::new(whole(c, t))).collect();
        *blocks = vec![Block { cols, rows: picked.rows }];
    };
    let enough = |piece: &Val| kept.borrow().2.as_ref().is_some_and(|worst| if desc[0] { piece.order(worst).is_lt() } else { piece.order(worst).is_gt() });
    let best = match sort.first().map(|e| &e.node) {
        Some(Node::Col(i)) if *i < scan.width && !scan.types[*i].is_nullable() && !scan.types[*i].is_float() => Some((*i, desc[0], &enough as &dyn Fn(&Val) -> bool)),
        _ => None,
    };
    scan.each(ctx, &wanted, best, |input| {
        let cols = list.iter().chain(&sort).map(|e| e.eval(input)).collect::<R<Vec<_>>>()?;
        let mut kept = kept.borrow_mut();
        let (blocks, rows, worst) = &mut *kept;
        blocks.push(Block { cols, rows: input.n });
        *rows += input.n;
        if sort.is_empty() {
            return Ok(*rows < most);
        }
        if *rows > most.saturating_mul(2).saturating_add(4096) || (*rows >= most && worst.is_none()) {
            trim(blocks, rows, worst);
        }
        Ok(true)
    })?;
    let (mut blocks, mut rows, mut worst) = kept.into_inner();
    if !sort.is_empty() || rows > most {
        trim(&mut blocks, &mut rows, &mut worst);
    }
    let all = Block::concat(&types, &blocks);
    if !own && all.rows >= 4 * MAX_GROUPS {
        return Err("a query over too many rows".into());
    }
    let mut block = Block { cols: all.cols[..width].to_vec(), rows: all.rows };
    if skip > 0 || block.rows > most {
        block = block.take(&(skip.min(all.rows) as u32..all.rows.min(most) as u32).collect::<Vec<_>>());
    }
    Ok(Rows { names: items.iter().map(|(n, _)| n.clone()).collect(), types: list.into_iter().map(|e| e.ty).collect(), block })
}

/// Expressions of a table's own columns, for what the schema works out as rows arrive.
pub struct Made {
    expr: Expr,
    ty: Type,
}

impl Made {
    pub fn new(ctx: &Ctx, ast: &Ast, names: &[String], types: &[Type], ty: &Type) -> R<Made> {
        let named: Vec<Named> = names.iter().enumerate().map(|(i, n)| Named { hidden: false, of: None, name: n.clone(), what: Ast::Field(i) }).collect();
        let settled = Names { ctx, env: &Vec::new(), aliases: HashMap::new(), names: &named }.settled(ast)?;
        let of = |i: usize| types.get(i).cloned();
        Ok(Made { expr: Compiler { ctx, types: &of }.expr(&settled)?, ty: ty.clone() })
    }

    pub fn make(&self, cols: &[Arc<Col>], n: usize) -> R<Col> {
        let cols: Vec<Option<Arc<Col>>> = cols.iter().cloned().map(Some).collect();
        let c = self.expr.eval(&Input { cols: &cols, args: &[], n })?;
        Ok(whole(&convert(&c, &self.expr.ty, &self.ty)?, &self.ty))
    }
}
