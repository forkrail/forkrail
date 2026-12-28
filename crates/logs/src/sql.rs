//! ClickHouse's SQL as the dashboard, the CLI and the router write it, read into a tree.
//!
//! Operators come out as the functions ClickHouse makes of them (`a + b` is `plus(a, b)`), so
//! there's one way to run either.

use crate::types::{Type, Unit, Val};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Ast {
    /// `project`, `q.project`
    Name(Option<String>, String),
    Lit(Val, Type),
    Param(String, String),
    /// `name(params)(args)`, `OVER ()`
    Call { name: String, params: Vec<Ast>, args: Vec<Ast>, over: bool },
    Lambda(Vec<String>, Box<Ast>),
    /// A query's one value.
    Scalar(Arc<Query>),
    InQuery(Box<Ast>, Arc<Query>, bool),
    /// `*`, `* EXCEPT (a, b)`
    Star(Option<String>, Vec<String>),
    /// A column of what's read, once names are settled (`plan.rs`).
    Field(usize),
}

impl Ast {
    pub fn call(name: &str, args: Vec<Ast>) -> Ast {
        Ast::Call { name: name.into(), params: Vec::new(), args, over: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub what: Ast,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum From {
    Table(String, String),
    Query(Arc<Query>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JoinKind {
    Inner,
    Left,
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub from: From,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    pub what: Ast,
    pub desc: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<Item>,
    pub from: Option<Source>,
    pub joins: Vec<(JoinKind, Source, Ast)>,
    pub arrays: Vec<Item>,
    pub filter: Option<Ast>,
    pub group: Vec<Ast>,
    pub having: Option<Ast>,
    pub order: Vec<Order>,
    pub limit_by: Option<(Ast, Vec<Ast>)>,
    pub limit: Option<Ast>,
    pub offset: Option<Ast>,
    pub settings: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum With {
    /// `name AS (SELECT …)`: read as a table.
    Rows(Arc<Query>),
    /// `expression AS name`: read as a value.
    Value(Ast),
}

/// SELECTs one after another (`UNION ALL`), with the ones they name (`WITH`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub with: Vec<(String, With)>,
    pub selects: Vec<Select>,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    /// In backquotes or double quotes: never a keyword.
    Quoted(String),
    Num(String),
    Text(String),
    Param(String, String),
    Sym(&'static str),
    End,
}

const SYMBOLS: [&str; 25] = ["->", "::", "<=", ">=", "!=", "<>", "==", "||", "(", ")", "[", "]", ",", ".", "+", "-", "*", "/", "%", "<", ">", "=", ";", "?", ":"];

fn tokens(sql: &str) -> Result<Vec<(Tok, usize)>, String> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    'next: while i < b.len() {
        let at = i;
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"--") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            i = sql[i..].find("*/").map(|n| i + n + 2).ok_or("a comment isn't closed")?;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push((Tok::Word(sql[at..i].to_owned()), at));
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit) && !matches!(out.last(), Some((Tok::Word(_) | Tok::Quoted(_) | Tok::Sym(")" | "]"), _)))) {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || (matches!(b[i], b'+' | b'-') && matches!(b[i - 1], b'e' | b'E'))) {
                i += 1;
            }
            out.push((Tok::Num(sql[at..i].to_owned()), at));
            continue;
        }
        if matches!(c, b'\'' | b'`' | b'"') {
            let mut text = Vec::new();
            i += 1;
            loop {
                match b.get(i) {
                    None => return Err("a string isn't closed".into()),
                    Some(b'\\') => {
                        let e = *b.get(i + 1).ok_or("a string isn't closed")?;
                        let e = match e {
                            b'n' => b'\n',
                            b't' => b'\t',
                            b'r' => b'\r',
                            b'0' => 0,
                            b'\\' | b'\'' | b'"' | b'`' | b'/' => e,
                            // ClickHouse keeps the backslash of one it doesn't know ('\d').
                            other => {
                                text.push(b'\\');
                                other
                            }
                        };
                        text.push(e);
                        i += 2;
                    }
                    Some(q) if *q == c => {
                        if b.get(i + 1) == Some(&c) {
                            text.push(c);
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    Some(other) => {
                        text.push(*other);
                        i += 1;
                    }
                }
            }
            let text = String::from_utf8_lossy(&text).into_owned();
            out.push((if c == b'\'' { Tok::Text(text) } else { Tok::Quoted(text) }, at));
            continue;
        }
        if c == b'{' {
            let end = sql[i..].find('}').ok_or("a parameter isn't closed")? + i;
            let (name, ty) = sql[i + 1..end].split_once(':').ok_or("a parameter has no type")?;
            out.push((Tok::Param(name.trim().to_owned(), ty.trim().to_owned()), at));
            i = end + 1;
            continue;
        }
        for s in SYMBOLS {
            if b[i..].starts_with(s.as_bytes()) {
                i += s.len();
                out.push((Tok::Sym(s), at));
                continue 'next;
            }
        }
        return Err(format!("unexpected `{}`", sql[i..].chars().next().unwrap_or(' ')));
    }
    out.push((Tok::End, sql.len()));
    Ok(out)
}

/// Words that end an expression's alias or a table's: never read as one.
const KEYWORDS: [&str; 41] = [
    "SELECT", "FROM", "WHERE", "GROUP", "ORDER", "BY", "HAVING", "LIMIT", "OFFSET", "UNION", "ALL", "JOIN", "LEFT", "FULL", "INNER", "OUTER", "ON", "ARRAY", "SETTINGS", "FORMAT", "AS", "AND", "OR", "NOT", "IN", "LIKE", "ILIKE",
    "BETWEEN", "IS", "ASC", "DESC", "WITH", "DISTINCT", "OVER", "THEN", "WHEN", "ELSE", "END", "FINAL", "SAMPLE", "PREWHERE",
];

pub struct Parser<'a> {
    sql: &'a str,
    toks: Vec<(Tok, usize)>,
    at: usize,
    depth: u32,
}

type R<T> = Result<T, String>;

impl<'a> Parser<'a> {
    pub fn new(sql: &'a str) -> R<Self> {
        Ok(Parser { sql, toks: tokens(sql)?, at: 0, depth: 0 })
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.at].0
    }

    fn peek2(&self) -> &Tok {
        &self.toks[(self.at + 1).min(self.toks.len() - 1)].0
    }

    fn bump(&mut self) -> Tok {
        let t = self.toks[self.at].0.clone();
        if self.at + 1 < self.toks.len() {
            self.at += 1;
        }
        t
    }

    fn wrong<T>(&self, wanted: &str) -> R<T> {
        let from = self.toks[self.at].1;
        let near: String = self.sql[from..].chars().take(40).collect();
        Err(format!("Syntax error: wanted {wanted} at position {from}, near `{near}`"))
    }

    pub fn is(&self, word: &str) -> bool {
        matches!(self.peek(), Tok::Word(w) if w.eq_ignore_ascii_case(word))
    }

    fn is2(&self, word: &str) -> bool {
        matches!(self.peek2(), Tok::Word(w) if w.eq_ignore_ascii_case(word))
    }

    pub fn eat(&mut self, word: &str) -> bool {
        let yes = self.is(word);
        if yes {
            self.bump();
        }
        yes
    }

    pub fn need(&mut self, word: &str) -> R<()> {
        if self.eat(word) { Ok(()) } else { self.wrong(word) }
    }

    fn sym(&mut self, s: &str) -> bool {
        let yes = matches!(self.peek(), Tok::Sym(t) if *t == s);
        if yes {
            self.bump();
        }
        yes
    }

    fn need_sym(&mut self, s: &str) -> R<()> {
        if self.sym(s) { Ok(()) } else { self.wrong(&format!("`{s}`")) }
    }

    pub fn name(&mut self) -> R<String> {
        match self.peek() {
            Tok::Word(w) | Tok::Quoted(w) => {
                let w = w.clone();
                self.bump();
                Ok(w)
            }
            _ => self.wrong("a name"),
        }
    }

    pub fn at_end(&mut self) -> bool {
        while self.sym(";") {}
        *self.peek() == Tok::End
    }

    /// `[database.]table`
    pub fn table(&mut self) -> R<(String, String)> {
        let first = self.name()?;
        if self.sym(".") { Ok((first, self.name()?)) } else { Ok((String::new(), first)) }
    }

    pub fn query(&mut self) -> R<Query> {
        self.depth += 1;
        if self.depth > 24 {
            return Err("queries inside each other too deep".into());
        }
        let mut q = Query::default();
        if self.eat("WITH") {
            loop {
                if matches!(self.peek(), Tok::Word(_) | Tok::Quoted(_)) && self.is2("AS") {
                    let name = self.name()?;
                    self.need("AS")?;
                    self.need_sym("(")?;
                    q.with.push((name, With::Rows(Arc::new(self.query()?))));
                    self.need_sym(")")?;
                } else {
                    let value = self.expr()?;
                    self.need("AS")?;
                    q.with.push((self.name()?, With::Value(value)));
                }
                if !self.sym(",") {
                    break;
                }
            }
        }
        loop {
            if self.sym("(") {
                let mut inner = self.query()?;
                self.need_sym(")")?;
                q.selects.append(&mut inner.selects);
            } else {
                q.selects.push(self.select()?);
            }
            if self.eat("UNION") {
                self.need("ALL")?;
            } else {
                break;
            }
        }
        self.depth -= 1;
        Ok(q)
    }

    fn select(&mut self) -> R<Select> {
        self.need("SELECT")?;
        let mut s = Select { distinct: self.eat("DISTINCT"), ..Select::default() };
        s.items = self.items()?;
        if self.eat("FROM") {
            s.from = Some(self.source()?);
            loop {
                if self.is("ARRAY") && self.is2("JOIN") {
                    self.bump();
                    self.bump();
                    s.arrays.extend(self.items()?);
                    continue;
                }
                let kind = if self.eat("FULL") {
                    JoinKind::Full
                } else if self.eat("LEFT") {
                    JoinKind::Left
                } else if self.eat("INNER") || self.is("JOIN") {
                    JoinKind::Inner
                } else {
                    break;
                };
                self.eat("OUTER");
                self.need("JOIN")?;
                let with = self.source()?;
                self.need("ON")?;
                s.joins.push((kind, with, self.expr()?));
            }
        }
        if self.eat("WHERE") {
            s.filter = Some(self.expr()?);
        }
        if self.eat("GROUP") {
            self.need("BY")?;
            s.group = self.list()?;
        }
        if self.eat("HAVING") {
            s.having = Some(self.expr()?);
        }
        if self.eat("ORDER") {
            self.need("BY")?;
            loop {
                let what = self.expr()?;
                let desc = self.eat("DESC");
                if !desc {
                    self.eat("ASC");
                }
                s.order.push(Order { what, desc });
                if !self.sym(",") {
                    break;
                }
            }
        }
        while self.eat("LIMIT") {
            let n = self.expr()?;
            if self.eat("BY") {
                s.limit_by = Some((n, self.list()?));
                continue;
            }
            s.limit = Some(n);
            if self.eat("OFFSET") {
                s.offset = Some(self.expr()?);
            }
        }
        if self.eat("SETTINGS") {
            loop {
                let name = self.name()?;
                self.need_sym("=")?;
                let value = match self.bump() {
                    Tok::Num(v) | Tok::Text(v) | Tok::Word(v) => v,
                    _ => return self.wrong("a setting's value"),
                };
                s.settings.push((name, value));
                if !self.sym(",") {
                    break;
                }
            }
        }
        Ok(s)
    }

    fn source(&mut self) -> R<Source> {
        let from = if self.sym("(") {
            let q = self.query()?;
            self.need_sym(")")?;
            From::Query(Arc::new(q))
        } else {
            let (db, table) = self.table()?;
            From::Table(db, table)
        };
        Ok(Source { from, alias: self.alias()? })
    }

    fn alias(&mut self) -> R<Option<String>> {
        if self.eat("AS") {
            return self.name().map(Some);
        }
        Ok(match self.peek() {
            Tok::Word(w) if !KEYWORDS.iter().any(|k| w.eq_ignore_ascii_case(k)) => Some(self.name()?),
            Tok::Quoted(_) => Some(self.name()?),
            _ => None,
        })
    }

    fn items(&mut self) -> R<Vec<Item>> {
        let mut items = Vec::new();
        loop {
            let what = self.expr()?;
            items.push(Item { what, alias: self.alias()? });
            if !self.sym(",") {
                return Ok(items);
            }
        }
    }

    fn list(&mut self) -> R<Vec<Ast>> {
        let mut list = vec![self.expr()?];
        while self.sym(",") {
            list.push(self.expr()?);
        }
        Ok(list)
    }

    pub fn expr(&mut self) -> R<Ast> {
        self.depth += 1;
        if self.depth > 200 {
            return Err("an expression too deep".into());
        }
        let mut left = self.and()?;
        if self.is("OR") {
            let mut all = vec![left];
            while self.eat("OR") {
                all.push(self.and()?);
            }
            left = Ast::call("or", all);
        }
        self.depth -= 1;
        Ok(left)
    }

    fn and(&mut self) -> R<Ast> {
        let first = self.not()?;
        if !self.is("AND") {
            return Ok(first);
        }
        let mut all = vec![first];
        while self.eat("AND") {
            all.push(self.not()?);
        }
        Ok(Ast::call("and", all))
    }

    fn not(&mut self) -> R<Ast> {
        if self.eat("NOT") {
            return Ok(Ast::call("not", vec![self.not()?]));
        }
        self.compare()
    }

    fn compare(&mut self) -> R<Ast> {
        let mut left = self.sum()?;
        loop {
            let op = match self.peek() {
                Tok::Sym("=" | "==") => "equals",
                Tok::Sym("!=" | "<>") => "notEquals",
                Tok::Sym("<") => "less",
                Tok::Sym("<=") => "lessOrEquals",
                Tok::Sym(">") => "greater",
                Tok::Sym(">=") => "greaterOrEquals",
                _ => "",
            };
            if !op.is_empty() {
                self.bump();
                left = Ast::call(op, vec![left, self.sum()?]);
                continue;
            }
            if self.eat("IS") {
                let not = self.eat("NOT");
                self.need("NULL")?;
                left = Ast::call(if not { "isNotNull" } else { "isNull" }, vec![left]);
                continue;
            }
            let not = self.is("NOT") && (self.is2("IN") || self.is2("LIKE") || self.is2("ILIKE") || self.is2("BETWEEN"));
            if not {
                self.bump();
            }
            let mut found = if self.eat("BETWEEN") {
                let low = self.sum()?;
                self.need("AND")?;
                let high = self.sum()?;
                Ast::call("and", vec![Ast::call("greaterOrEquals", vec![left.clone(), low]), Ast::call("lessOrEquals", vec![left, high])])
            } else if self.eat("LIKE") {
                Ast::call("like", vec![left, self.sum()?])
            } else if self.eat("ILIKE") {
                Ast::call("ilike", vec![left, self.sum()?])
            } else if self.eat("IN") {
                if matches!(self.peek(), Tok::Sym("(")) && (matches!(self.peek2(), Tok::Word(w) if w.eq_ignore_ascii_case("SELECT") || w.eq_ignore_ascii_case("WITH"))) {
                    self.bump();
                    let q = self.query()?;
                    self.need_sym(")")?;
                    left = Ast::InQuery(Box::new(left), Arc::new(q), not);
                    continue;
                }
                Ast::call("in", vec![left, self.sum()?])
            } else {
                return Ok(left);
            };
            if not {
                found = Ast::call("not", vec![found]);
            }
            left = found;
        }
    }

    fn sum(&mut self) -> R<Ast> {
        let mut left = self.product()?;
        loop {
            let op = match self.peek() {
                Tok::Sym("+") => "plus",
                Tok::Sym("-") => "minus",
                Tok::Sym("||") => "concat",
                _ => return Ok(left),
            };
            self.bump();
            left = Ast::call(op, vec![left, self.product()?]);
        }
    }

    fn product(&mut self) -> R<Ast> {
        let mut left = self.unary()?;
        loop {
            let op = match self.peek() {
                Tok::Sym("*") => "multiply",
                Tok::Sym("/") => "divide",
                Tok::Sym("%") => "modulo",
                _ => return Ok(left),
            };
            self.bump();
            left = Ast::call(op, vec![left, self.unary()?]);
        }
    }

    fn unary(&mut self) -> R<Ast> {
        if self.sym("-") {
            return Ok(match self.unary()? {
                Ast::Lit(Val::U(v), _) if v <= 1 << 63 => Ast::Lit(Val::I((v as i64).wrapping_neg()), Type::Int),
                Ast::Lit(Val::F(v), t) => Ast::Lit(Val::F(-v), t),
                e => Ast::call("negate", vec![e]),
            });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> R<Ast> {
        let mut e = self.atom()?;
        loop {
            if self.sym("[") {
                let i = self.expr()?;
                self.need_sym("]")?;
                e = Ast::call("arrayElement", vec![e, i]);
            } else if matches!((self.peek(), self.peek2()), (Tok::Sym("."), Tok::Num(_))) {
                self.bump();
                let Tok::Num(n) = self.bump() else { unreachable!("just looked") };
                let n: u64 = n.parse().map_err(|_| "a tuple's part is a whole number")?;
                e = Ast::call("tupleElement", vec![e, Ast::Lit(Val::U(n), Type::UInt)]);
            } else if self.sym("::") {
                let ty = self.type_name()?;
                e = Ast::call("CAST", vec![e, Ast::Lit(Val::str(&ty), Type::Str)]);
            } else {
                return Ok(e);
            }
        }
    }

    /// A type as it's written, `LowCardinality(String)`.
    pub fn type_name(&mut self) -> R<String> {
        let from = self.toks[self.at].1;
        self.name()?;
        let mut open = 0;
        loop {
            match self.peek() {
                Tok::Sym("(") => open += 1,
                Tok::Sym(")") if open == 0 => break,
                Tok::Sym(")") => {
                    open -= 1;
                    if open == 0 {
                        self.bump();
                        break;
                    }
                }
                Tok::End => break,
                _ if open == 0 => break,
                _ => {}
            }
            self.bump();
        }
        let text = &self.sql[from..self.toks[self.at].1];
        Ok(text.split("--").next().unwrap_or(text).trim().to_owned())
    }

    fn atom(&mut self) -> R<Ast> {
        match self.bump() {
            Tok::Num(n) => number(&n),
            Tok::Text(t) => Ok(Ast::Lit(Val::str(&t), Type::Str)),
            Tok::Param(name, ty) => Ok(Ast::Param(name, ty)),
            Tok::Sym("*") => Ok(Ast::Star(None, self.except()?)),
            Tok::Sym("[") => {
                let items = if matches!(self.peek(), Tok::Sym("]")) { Vec::new() } else { self.list()? };
                self.need_sym("]")?;
                Ok(Ast::call("array", items))
            }
            Tok::Sym("(") => {
                if self.is("SELECT") || self.is("WITH") {
                    let q = self.query()?;
                    self.need_sym(")")?;
                    return Ok(Ast::Scalar(Arc::new(q)));
                }
                let mut list = self.list()?;
                self.need_sym(")")?;
                if matches!(self.peek(), Tok::Sym("->")) {
                    return self.lambda(&list);
                }
                Ok(if list.len() == 1 { list.remove(0) } else { Ast::call("tuple", list) })
            }
            Tok::Quoted(n) => self.named(n),
            Tok::Word(w) => {
                if matches!(self.peek(), Tok::Sym("->")) {
                    return self.lambda(&[Ast::Name(None, w)]);
                }
                match w.to_ascii_uppercase().as_str() {
                    "NULL" => return Ok(Ast::Lit(Val::Null, Type::Null)),
                    "TRUE" => return Ok(Ast::Lit(Val::U(1), Type::Bool)),
                    "FALSE" => return Ok(Ast::Lit(Val::U(0), Type::Bool)),
                    "INTERVAL" if !matches!(self.peek(), Tok::Sym(_) | Tok::End) => {
                        let n = self.unary()?;
                        let unit = self.name()?;
                        let Some(unit) = unit_named(&unit) else { return self.wrong("an interval's unit") };
                        return Ok(Ast::call("interval", vec![n, Ast::Lit(Val::I(0), Type::Interval(unit))]));
                    }
                    "CAST" if matches!(self.peek(), Tok::Sym("(")) => {
                        self.bump();
                        let what = self.expr()?;
                        let ty = if self.eat("AS") {
                            self.type_name()?
                        } else {
                            self.need_sym(",")?;
                            match self.bump() {
                                Tok::Text(t) => t,
                                _ => return self.wrong("a type"),
                            }
                        };
                        self.need_sym(")")?;
                        return Ok(Ast::call("CAST", vec![what, Ast::Lit(Val::str(&ty), Type::Str)]));
                    }
                    "CASE" => return self.case(),
                    k if KEYWORDS.contains(&k) => {
                        self.at -= 1;
                        return self.wrong("an expression");
                    }
                    _ => {}
                }
                self.named(w)
            }
            _ => {
                self.at = self.at.saturating_sub(usize::from(self.at + 1 < self.toks.len()));
                self.wrong("an expression")
            }
        }
    }

    fn case(&mut self) -> R<Ast> {
        let mut args = Vec::new();
        while self.eat("WHEN") {
            args.push(self.expr()?);
            self.need("THEN")?;
            args.push(self.expr()?);
        }
        args.push(if self.eat("ELSE") { self.expr()? } else { Ast::Lit(Val::Null, Type::Null) });
        self.need("END")?;
        Ok(Ast::call("multiIf", args))
    }

    fn lambda(&mut self, names: &[Ast]) -> R<Ast> {
        self.need_sym("->")?;
        let names = names.iter().map(|n| if let Ast::Name(None, n) = n { Ok(n.clone()) } else { Err("a lambda's arguments are names".to_owned()) }).collect::<R<_>>()?;
        Ok(Ast::Lambda(names, Box::new(self.expr()?)))
    }

    fn except(&mut self) -> R<Vec<String>> {
        let mut out = Vec::new();
        if self.eat("EXCEPT") {
            let many = self.sym("(");
            loop {
                out.push(self.name()?);
                if !many || !self.sym(",") {
                    break;
                }
            }
            if many {
                self.need_sym(")")?;
            }
        }
        Ok(out)
    }

    fn named(&mut self, first: String) -> R<Ast> {
        if self.sym("(") {
            let mut args = self.args()?;
            let mut params = Vec::new();
            if self.sym("(") {
                params = args;
                args = self.args()?;
            }
            let over = self.eat("OVER");
            if over {
                self.need_sym("(")?;
                if !self.sym(")") {
                    return self.wrong("OVER (), the only window there is");
                }
            }
            return Ok(Ast::Call { name: first, params, args, over });
        }
        if matches!(self.peek(), Tok::Sym(".")) && !matches!(self.peek2(), Tok::Num(_)) {
            self.bump();
            if self.sym("*") {
                return Ok(Ast::Star(Some(first), self.except()?));
            }
            return Ok(Ast::Name(Some(first), self.name()?));
        }
        Ok(Ast::Name(None, first))
    }

    fn args(&mut self) -> R<Vec<Ast>> {
        if self.sym(")") {
            return Ok(Vec::new());
        }
        let args = self.list()?;
        self.need_sym(")")?;
        Ok(args)
    }

    /// Where the parser is, for what is taken as text (a view's query).
    pub fn rest(&self) -> &'a str {
        &self.sql[self.toks[self.at].1..]
    }

    /// Everything to the parenthesis that closes the one just read, or to a comma beside it.
    pub fn skip_piece(&mut self) {
        let mut open = 0;
        loop {
            match self.peek() {
                Tok::End => return,
                Tok::Sym("(" | "[") => open += 1,
                Tok::Sym(")" | "]") if open == 0 => return,
                Tok::Sym(")" | "]") => open -= 1,
                Tok::Sym("," | ";") if open == 0 => return,
                _ => {}
            }
            self.bump();
        }
    }

    pub fn open(&mut self) -> R<()> {
        self.need_sym("(")
    }

    pub fn close(&mut self) -> bool {
        self.sym(")")
    }

    pub fn comma(&mut self) -> bool {
        self.sym(",")
    }

    pub fn equals(&mut self) -> bool {
        self.sym("=")
    }

    pub fn done(&self) -> bool {
        *self.peek() == Tok::End
    }

    pub fn semicolon(&self) -> bool {
        matches!(self.peek(), Tok::Sym(";"))
    }
}

pub fn unit_named(name: &str) -> Option<Unit> {
    Some(match name.trim_end_matches(['s', 'S']).to_ascii_uppercase().as_str() {
        "SECOND" => Unit::Second,
        "MINUTE" => Unit::Minute,
        "HOUR" => Unit::Hour,
        "DAY" => Unit::Day,
        "WEEK" => Unit::Week,
        "MONTH" => Unit::Month,
        "QUARTER" => Unit::Quarter,
        "YEAR" => Unit::Year,
        _ => return None,
    })
}

fn number(n: &str) -> R<Ast> {
    if n.bytes().all(|c| c.is_ascii_digit())
        && let Ok(v) = n.parse()
    {
        return Ok(Ast::Lit(Val::U(v), Type::UInt));
    }
    n.parse().map(|v| Ast::Lit(Val::F(v), Type::Float)).map_err(|_| format!("`{n}` isn't a number"))
}

/// A query on its own, to the end of the text, and the format it names after it.
pub fn parse(sql: &str) -> R<(Query, Option<String>)> {
    let mut p = Parser::new(sql)?;
    let q = p.query()?;
    let format = if p.eat("FORMAT") { Some(p.name()?) } else { None };
    if p.at_end() { Ok((q, format)) } else { p.wrong("the query's end") }
}

/// A type by its name, as the schema and parameters have it.
pub fn type_named(name: &str) -> R<Type> {
    let name = name.trim();
    let (head, inner) = match name.split_once('(') {
        Some((h, i)) => (h.trim(), i.trim_end().strip_suffix(')').ok_or_else(|| format!("`{name}` isn't a type"))?.trim()),
        None => (name, ""),
    };
    Ok(match head {
        "UInt8" | "UInt16" | "UInt32" | "UInt64" => Type::UInt,
        "Int8" | "Int16" | "Int32" | "Int64" => Type::Int,
        "Float64" => Type::Float,
        "Float32" => Type::Float32,
        "Bool" => Type::Bool,
        "String" => Type::Str,
        "Date" => Type::Date,
        "DateTime" => Type::Time(0),
        "DateTime64" => Type::Time(inner.split(',').next().and_then(|p| p.trim().parse().ok()).unwrap_or(3)),
        "LowCardinality" => type_named(inner)?,
        "Nullable" => type_named(inner)?.nullable(),
        "Array" => Type::Array(Box::new(type_named(inner)?)),
        "Map" => {
            let (k, v) = split_types(inner).ok_or_else(|| format!("`{name}` isn't a type"))?;
            Type::Map(Box::new(type_named(k)?), Box::new(type_named(v)?))
        }
        "SimpleAggregateFunction" => type_named(split_types(inner).ok_or_else(|| format!("`{name}` isn't a type"))?.1)?,
        "AggregateFunction" => match inner {
            i if i.starts_with("quantilesTDigest") => Type::Digest,
            i if i.starts_with("uniq") => Type::Uniq,
            _ => return Err(format!("`{name}` isn't a type kept here")),
        },
        _ => return Err(format!("`{name}` isn't a type known here")),
    })
}

/// The first of two types and the second, at the comma between them.
fn split_types(inner: &str) -> Option<(&str, &str)> {
    let mut open = 0;
    for (i, c) in inner.char_indices() {
        match c {
            '(' => open += 1,
            ')' => open -= 1,
            ',' if open == 0 => return Some((&inner[..i], &inner[i + 1..])),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str) -> Ast {
        Ast::Name(None, n.into())
    }

    fn one(sql: &str) -> Ast {
        parse(&format!("SELECT {sql}")).unwrap().0.selects.remove(0).items.remove(0).what
    }

    #[test]
    fn operators_are_functions() {
        let n = |v| Ast::Lit(Val::U(v), Type::UInt);
        assert_eq!(one("a + 1 * 2"), Ast::call("plus", vec![name("a"), Ast::call("multiply", vec![n(1), n(2)])]));
        assert_eq!(one("NOT a = 1 AND b"), Ast::call("and", vec![Ast::call("not", vec![Ast::call("equals", vec![name("a"), n(1)])]), name("b")]));
        assert_eq!(one("a NOT IN (1, 2)"), Ast::call("not", vec![Ast::call("in", vec![name("a"), Ast::call("tuple", vec![n(1), n(2)])])]));
        assert_eq!(one("m['k']"), Ast::call("arrayElement", vec![name("m"), Ast::Lit(Val::str("k"), Type::Str)]));
        assert_eq!(one("p.1"), Ast::call("tupleElement", vec![name("p"), n(1)]));
        assert_eq!(one("x -> x"), Ast::Lambda(vec!["x".into()], Box::new(name("x"))));
        assert_eq!(one("-1"), Ast::Lit(Val::I(-1), Type::Int));
        assert_eq!(one("'a\\'b\\\\n'"), Ast::Lit(Val::str("a'b\\n"), Type::Str));
        assert_eq!(one("1e-9"), Ast::Lit(Val::F(1e-9), Type::Float));
        assert!(matches!(one("quantile(0.5)(a)"), Ast::Call { params, args, .. } if params.len() == 1 && args.len() == 1));
        assert!(matches!(one("sum(count()) OVER ()"), Ast::Call { over: true, .. }));
    }

    #[test]
    fn clauses() {
        let (q, format) = parse(
            "WITH (SELECT 2) AS v, a AS (SELECT 1) SELECT q.x AS y, count() n FROM db.t AS q ARRAY JOIN b AS c FULL OUTER JOIN a ON q.k = a.k
             WHERE x > {p:Array(String)} GROUP BY y HAVING n > 0 ORDER BY n DESC, y LIMIT 1 BY y LIMIT 5 SETTINGS a = 1, b = 'any' FORMAT JSONEachRow",
        )
        .unwrap();
        assert_eq!(format.as_deref(), Some("JSONEachRow"));
        let s = &q.selects[0];
        assert_eq!((q.with.len(), s.items.len(), s.arrays.len(), s.joins.len(), s.order.len(), s.settings.len()), (2, 2, 1, 1, 2, 2));
        assert!(s.limit_by.is_some() && s.limit.is_some() && s.having.is_some());
        assert_eq!(s.items[1].alias.as_deref(), Some("n"));
        assert_eq!(parse("(SELECT 1) UNION ALL (SELECT 2)").unwrap().0.selects.len(), 2);
        for bad in ["SELECT", "SELECT 1 FROM", "SELECT (1", "SELECT 'a", "DROP TABLE x", "SELECT 1 2 3", "SELECT 1; SELECT 2", "SELECT x FROM t FINAL"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn types() {
        assert_eq!(type_named("LowCardinality(Nullable(String))"), Ok(Type::Str.nullable()));
        assert_eq!(type_named("DateTime64(6, 'UTC')"), Ok(Type::Time(6)));
        assert_eq!(type_named("Map(LowCardinality(String), String)"), Ok(Type::Map(Box::new(Type::Str), Box::new(Type::Str))));
        assert_eq!(type_named("SimpleAggregateFunction(sum, UInt64)"), Ok(Type::UInt));
        assert_eq!(type_named("AggregateFunction(quantilesTDigest(0.5, 0.95), UInt32)"), Ok(Type::Digest));
    }
}
