//! The tables and the rollups that fill themselves, from the same file ClickHouse is set up with
//! (deploy/aws/clickhouse/schema.sql). What only matters there (codecs, partitions, indexes but
//! those of whole values) is read past.

use crate::sql::{Ast, Parser, Query, type_named};
use crate::types::{Type, Unit, Val};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub ty: Type,
    /// What it is when a row doesn't say.
    pub default: Option<Ast>,
    /// Always worked out from the others, never given.
    pub made: bool,
    /// Looked for by its whole value: blocks keep a filter of theirs.
    pub looked_for: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Engine {
    Plain,
    /// Rows with the same key become one, added up.
    Adding,
    /// Of rows with the same key the last stays.
    Last,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Engine::Plain => "MergeTree",
            Engine::Adding => "AggregatingMergeTree",
            Engine::Last => "ReplacingMergeTree",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Table {
    pub name: String,
    pub cols: Vec<Column>,
    pub engine: Engine,
    pub order: Vec<usize>,
    /// The time its rows are old by.
    pub time: Option<usize>,
    /// How long rows are kept.
    pub keeps: Option<(i64, Unit)>,
}

impl Table {
    pub fn col(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.name == name)
    }
}

/// A rollup: what `query` makes of rows that arrive in `from` is added to `to`.
#[derive(Clone, Debug)]
pub struct View {
    pub name: String,
    pub from: String,
    pub to: String,
    pub query: Arc<Query>,
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub tables: Vec<Table>,
    pub views: Vec<View>,
}

type R<T> = Result<T, String>;

pub fn read(sql: &str) -> R<Schema> {
    let mut p = Parser::new(sql)?;
    let mut s = Schema::default();
    while !p.at_end() {
        statement(&mut p, &mut s)?;
        if !p.done() && !p.semicolon() {
            return Err(format!("the schema has more than was read, near `{}`", p.rest().chars().take(60).collect::<String>()));
        }
    }
    Ok(s)
}

fn if_not_exists(p: &mut Parser) -> R<()> {
    if p.eat("IF") {
        p.need("NOT")?;
        p.need("EXISTS")?;
    }
    Ok(())
}

fn statement(p: &mut Parser, s: &mut Schema) -> R<()> {
    if p.eat("CREATE") {
        if p.eat("DATABASE") {
            if_not_exists(p)?;
            p.name()?;
            return Ok(());
        }
        if p.eat("MATERIALIZED") {
            p.need("VIEW")?;
            if_not_exists(p)?;
            let (_, name) = p.table()?;
            p.need("TO")?;
            let (_, to) = p.table()?;
            p.need("AS")?;
            let query = p.query()?;
            let from = read_from(&query)?;
            s.views.push(View { name, from, to, query: Arc::new(query) });
            return Ok(());
        }
        p.need("TABLE")?;
        if_not_exists(p)?;
        let table = table(p)?;
        s.tables.push(table);
        return Ok(());
    }
    p.need("ALTER")?;
    p.need("TABLE")?;
    let (_, name) = p.table()?;
    if p.eat("MODIFY") {
        p.need("QUERY")?;
        let query = p.query()?;
        let view = s.views.iter_mut().find(|v| v.name == name).ok_or_else(|| format!("no view {name}"))?;
        view.from = read_from(&query)?;
        view.query = Arc::new(query);
        return Ok(());
    }
    let table = s.tables.iter_mut().find(|t| t.name == name).ok_or_else(|| format!("no table {name}"))?;
    loop {
        p.need("ADD")?;
        if p.eat("INDEX") {
            if_not_exists(p)?;
            index(p, &mut table.cols)?;
        } else {
            p.need("COLUMN")?;
            if_not_exists(p)?;
            let c = column(p)?;
            table.cols.push(c);
        }
        if !p.comma() {
            return Ok(());
        }
    }
}

fn read_from(q: &Query) -> R<String> {
    match q.selects.as_slice() {
        [one] => match one.from.as_ref().map(|f| &f.from) {
            Some(crate::sql::From::Table(_, t)) => Ok(t.clone()),
            _ => Err("a view reads one table".into()),
        },
        _ => Err("a view is one SELECT".into()),
    }
}

fn column(p: &mut Parser) -> R<Column> {
    let name = p.name()?;
    let ty = type_named(&p.type_name()?)?;
    let mut c = Column { name, ty, default: None, made: false, looked_for: false };
    loop {
        if p.eat("CODEC") {
            p.open()?;
            p.skip_piece();
            while p.comma() {
                p.skip_piece();
            }
            p.close();
        } else if p.eat("DEFAULT") {
            c.default = Some(p.expr()?);
        } else if p.eat("MATERIALIZED") {
            c.default = Some(p.expr()?);
            c.made = true;
        } else {
            return Ok(c);
        }
    }
}

/// `name expression TYPE kind GRANULARITY n`: of the ones that find whole values, a filter here.
fn index(p: &mut Parser, cols: &mut [Column]) -> R<()> {
    p.name()?;
    let what = p.expr()?;
    p.need("TYPE")?;
    let kind = p.type_name()?;
    p.need("GRANULARITY")?;
    p.expr()?;
    if kind.starts_with("bloom_filter")
        && let Ast::Name(_, n) = &what
        && let Some(c) = cols.iter_mut().find(|c| c.name == *n)
    {
        c.looked_for = true;
    }
    Ok(())
}

fn table(p: &mut Parser) -> R<Table> {
    let (_, name) = p.table()?;
    p.open()?;
    let mut cols = Vec::new();
    loop {
        if p.eat("INDEX") {
            index(p, &mut cols)?;
        } else {
            cols.push(column(p)?);
        }
        if !p.comma() {
            break;
        }
    }
    if !p.close() {
        return Err(format!("{name}'s columns don't end, near `{}`", p.rest().chars().take(60).collect::<String>()));
    }
    let mut t = Table { name, cols, engine: Engine::Plain, order: Vec::new(), time: None, keeps: None };
    while !p.done() && !p.semicolon() {
        if p.eat("ENGINE") {
            p.equals();
            let kind = p.type_name()?;
            t.engine = match kind.split('(').next().unwrap_or("") {
                "MergeTree" => Engine::Plain,
                "AggregatingMergeTree" | "SummingMergeTree" => Engine::Adding,
                "ReplacingMergeTree" => Engine::Last,
                other => return Err(format!("the engine {other} isn't here")),
            };
        } else if p.eat("PARTITION") {
            p.need("BY")?;
            p.expr()?;
        } else if p.eat("ORDER") {
            p.need("BY")?;
            let by = match p.expr()? {
                Ast::Call { name, args, .. } if name == "tuple" => args,
                one => vec![one],
            };
            for a in by {
                let Ast::Name(_, n) = a else { return Err("ORDER BY is of columns here".into()) };
                t.order.push(t.col(&n).ok_or_else(|| format!("no column {n} to order by"))?);
            }
        } else if p.eat("TTL") {
            t.keeps = Some(keeps(&p.expr()?).ok_or("a TTL is a time and an INTERVAL")?);
        } else if p.eat("SETTINGS") {
            loop {
                p.name()?;
                p.equals();
                p.expr()?;
                if !p.comma() {
                    break;
                }
            }
        } else {
            return Err(format!("{}: near `{}`", t.name, p.rest().chars().take(60).collect::<String>()));
        }
    }
    t.time = t.order.iter().copied().find(|c| matches!(t.cols[*c].ty, Type::Time(_))).or_else(|| t.cols.iter().position(|c| matches!(c.ty, Type::Time(_))));
    Ok(t)
}

fn keeps(e: &Ast) -> Option<(i64, Unit)> {
    let Ast::Call { name, args, .. } = e else { return None };
    let (true, Some(Ast::Call { name: by, args, .. })) = (name == "plus", args.get(1)) else { return None };
    match (by.as_str(), args.as_slice()) {
        ("interval", [Ast::Lit(Val::U(n), _), Ast::Lit(_, Type::Interval(unit))]) => Some((*n as i64, *unit)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_is_read_whole() {
        let s = read(crate::SCHEMA).unwrap();
        let t = |name: &str| s.tables.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("{name}"));
        let requests = t("requests");
        assert_eq!(requests.order.iter().map(|i| requests.cols[*i].name.as_str()).collect::<Vec<_>>(), ["project", "time"]);
        assert!(requests.cols[requests.col("request").unwrap()].looked_for && requests.col("edge").is_some());
        assert!(t("invocations").cols[t("invocations").col("cold").unwrap()].made);
        assert_eq!((t("requests_1m").engine, t("build_logs").engine, t("usage").keeps), (Engine::Adding, Engine::Last, Some((35, Unit::Day))));
        assert_eq!(t("web_events").keeps, Some((13, Unit::Month)));
        assert!(t("build_logs").cols[t("build_logs").col("received").unwrap()].default.is_some());
        assert_eq!(s.views.len(), 9, "{:?}", s.views.iter().map(|v| &v.name).collect::<Vec<_>>());
        for v in &s.views {
            t(&v.from);
            // What a view makes are columns of its table, and nothing else.
            for i in &v.query.selects[0].items {
                let name = i.alias.clone().unwrap_or_else(|| if let Ast::Name(_, n) = &i.what { n.clone() } else { panic!("{}: a column without a name", v.name) });
                assert!(t(&v.to).col(&name).is_some(), "{}: {name}", v.name);
            }
        }
    }
}
