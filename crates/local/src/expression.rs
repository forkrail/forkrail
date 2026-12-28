//! DynamoDB's expressions: conditions and filters, key conditions, projections and updates. Values
//! are in DynamoDB's own JSON (`{"S": "a"}`), as the items are kept.

use std::cmp::Ordering;

use serde_json::{Map, Value, json};

pub type Item = Map<String, Value>;

/// The names (`#a`) and values (`:a`) an expression uses.
pub struct Given<'a> {
    pub names: Option<&'a Map<String, Value>>,
    pub values: Option<&'a Map<String, Value>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Name(String),
    Value(Value),
    Word(String),
    Sign(&'static str),
    Number(usize),
}

fn tokens(text: &str, given: &Given<'_>) -> Result<Vec<Token>, String> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let used = if let Some(sign) = ["<>", "<=", ">=", "<", ">", "=", "(", ")", ",", "+", "-", ".", "[", "]"].into_iter().find(|s| rest.starts_with(s)) {
            out.push(Token::Sign(sign));
            sign.len()
        } else {
            let prefix = usize::from(matches!(first, '#' | ':'));
            let len = prefix + rest[prefix..].find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len() - prefix);
            let word = &rest[..len];
            if len == prefix {
                return Err(format!("unexpected {first:?}"));
            }
            out.push(match first {
                '#' => Token::Name(given.names.and_then(|n| n.get(word)?.as_str()).ok_or_else(|| format!("{word} isn't in ExpressionAttributeNames"))?.to_owned()),
                ':' => Token::Value(given.values.and_then(|v| v.get(word)).ok_or_else(|| format!("{word} isn't in ExpressionAttributeValues"))?.clone()),
                '0'..='9' => Token::Number(word.parse().map_err(|_| format!("unexpected {word}"))?),
                _ => Token::Word(word.to_owned()),
            });
            len
        };
        rest = rest[used..].trim_start();
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Field(String),
    At(usize),
}
pub type Path = Vec<Step>;

#[derive(Clone, Debug, PartialEq)]
pub enum Operand {
    Path(Path),
    Value(Value),
    Size(Path),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
    Compare(Operand, &'static str, Operand),
    Between(Operand, Operand, Operand),
    In(Operand, Vec<Operand>),
    Exists(Path, bool),
    BeginsWith(Path, Operand),
    Contains(Path, Operand),
}

struct Parser {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
}

impl Parser {
    fn new(text: &str, given: &Given<'_>) -> Result<Self, String> {
        Ok(Self { tokens: tokens(text, given)?.into_iter().peekable() })
    }

    fn word(&mut self, word: &str) -> bool {
        self.tokens.next_if(|t| matches!(t, Token::Word(w) if w.eq_ignore_ascii_case(word))).is_some()
    }

    fn sign(&mut self, sign: &str) -> bool {
        self.tokens.next_if(|t| matches!(t, Token::Sign(s) if *s == sign)).is_some()
    }

    fn need(&mut self, sign: &str) -> Result<(), String> {
        if self.sign(sign) { Ok(()) } else { Err(format!("expected {sign:?}, not {:?}", self.tokens.peek())) }
    }

    fn end(&mut self) -> Result<(), String> {
        self.tokens.next().map_or(Ok(()), |t| Err(format!("unexpected {t:?}")))
    }

    fn or(&mut self) -> Result<Condition, String> {
        let mut left = self.and()?;
        while self.word("OR") {
            left = Condition::Or(Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Condition, String> {
        let mut left = self.not()?;
        while self.word("AND") {
            left = Condition::And(Box::new(left), Box::new(self.not()?));
        }
        Ok(left)
    }

    fn not(&mut self) -> Result<Condition, String> {
        if self.word("NOT") {
            return Ok(Condition::Not(Box::new(self.not()?)));
        }
        if self.sign("(") {
            let inner = self.or()?;
            self.need(")")?;
            return Ok(inner);
        }
        for (name, exists) in [("attribute_exists", true), ("attribute_not_exists", false)] {
            if self.word(name) {
                self.need("(")?;
                let path = self.path()?;
                self.need(")")?;
                return Ok(Condition::Exists(path, exists));
            }
        }
        for name in ["begins_with", "contains"] {
            if self.word(name) {
                self.need("(")?;
                let path = self.path()?;
                self.need(",")?;
                let operand = self.operand()?;
                self.need(")")?;
                return Ok(if name == "contains" { Condition::Contains(path, operand) } else { Condition::BeginsWith(path, operand) });
            }
        }
        let left = self.operand()?;
        if self.word("BETWEEN") {
            let low = self.operand()?;
            if !self.word("AND") {
                return Err("BETWEEN needs AND".to_owned());
            }
            return Ok(Condition::Between(left, low, self.operand()?));
        }
        if self.word("IN") {
            self.need("(")?;
            let mut list = vec![self.operand()?];
            while self.sign(",") {
                list.push(self.operand()?);
            }
            self.need(")")?;
            return Ok(Condition::In(left, list));
        }
        match self.tokens.next() {
            Some(Token::Sign(sign @ ("=" | "<>" | "<" | "<=" | ">" | ">="))) => Ok(Condition::Compare(left, sign, self.operand()?)),
            other => Err(format!("expected a comparison, not {other:?}")),
        }
    }

    fn operand(&mut self) -> Result<Operand, String> {
        if let Some(Token::Value(v)) = self.tokens.next_if(|t| matches!(t, Token::Value(_))) {
            return Ok(Operand::Value(v));
        }
        let path = self.path()?;
        if path == [Step::Field("size".to_owned())] && self.sign("(") {
            let of = self.path()?;
            self.need(")")?;
            return Ok(Operand::Size(of));
        }
        Ok(Operand::Path(path))
    }

    fn path(&mut self) -> Result<Path, String> {
        let mut path = vec![self.field()?];
        loop {
            if self.sign(".") {
                path.push(self.field()?);
            } else if self.sign("[") {
                match self.tokens.next() {
                    Some(Token::Number(n)) => path.push(Step::At(n)),
                    other => return Err(format!("expected a place in a list, not {other:?}")),
                }
                self.need("]")?;
            } else {
                return Ok(path);
            }
        }
    }

    fn field(&mut self) -> Result<Step, String> {
        match self.tokens.next() {
            Some(Token::Name(name) | Token::Word(name)) => Ok(Step::Field(name)),
            other => Err(format!("expected a name, not {other:?}")),
        }
    }
}

pub fn condition(text: &str, given: &Given<'_>) -> Result<Condition, String> {
    let mut parser = Parser::new(text, given)?;
    let condition = parser.or()?;
    parser.end()?;
    Ok(condition)
}

fn get<'a>(item: &'a Item, path: &[Step]) -> Option<&'a Value> {
    let (Step::Field(first), rest) = path.split_first()? else { return None };
    rest.iter().try_fold(item.get(first)?, |value, step| match step {
        Step::Field(name) => value.get("M")?.get(name),
        Step::At(n) => value.get("L")?.get(n),
    })
}

/// Two values of the same type compared; numbers by what they are, not how they're written.
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    let (a, b) = (a.as_object()?.iter().next()?, b.as_object()?.iter().next()?);
    if a.0 != b.0 {
        return None;
    }
    match a.0.as_str() {
        "N" => numbers(a.1.as_str()?, b.1.as_str()?),
        // Base64 keeps no order, and nothing here asks for one.
        "S" => Some(a.1.as_str()?.cmp(b.1.as_str()?)),
        _ => (a.1 == b.1).then_some(Ordering::Equal),
    }
}

fn numbers(a: &str, b: &str) -> Option<Ordering> {
    match (a.parse::<i128>(), b.parse::<i128>()) {
        (Ok(a), Ok(b)) => Some(a.cmp(&b)),
        _ => a.parse::<f64>().ok()?.partial_cmp(&b.parse::<f64>().ok()?),
    }
}

impl Condition {
    pub fn holds(&self, item: &Item) -> bool {
        let value = |o: &Operand| -> Option<Value> {
            match o {
                Operand::Value(v) => Some(v.clone()),
                Operand::Path(path) => get(item, path).cloned(),
                Operand::Size(path) => {
                    let (kind, v) = get(item, path)?.as_object()?.iter().next()?;
                    let n = match (kind.as_str(), v) {
                        ("S", Value::String(s)) => s.len(),
                        ("B", Value::String(s)) => s.trim_end_matches('=').len() * 3 / 4,
                        (_, Value::Array(a)) => a.len(),
                        (_, Value::Object(o)) => o.len(),
                        _ => return None,
                    };
                    Some(json!({"N": n.to_string()}))
                }
            }
        };
        match self {
            Self::And(a, b) => a.holds(item) && b.holds(item),
            Self::Or(a, b) => a.holds(item) || b.holds(item),
            Self::Not(a) => !a.holds(item),
            Self::Exists(path, exists) => get(item, path).is_some() == *exists,
            Self::Compare(a, sign, b) => {
                let (Some(a), Some(b)) = (value(a), value(b)) else { return false };
                let order = compare(&a, &b);
                match *sign {
                    "=" => order == Some(Ordering::Equal),
                    "<>" => order != Some(Ordering::Equal),
                    "<" => order == Some(Ordering::Less),
                    "<=" => matches!(order, Some(Ordering::Less | Ordering::Equal)),
                    ">" => order == Some(Ordering::Greater),
                    _ => matches!(order, Some(Ordering::Greater | Ordering::Equal)),
                }
            }
            Self::Between(a, low, high) => {
                let (Some(a), Some(low), Some(high)) = (value(a), value(low), value(high)) else { return false };
                matches!(compare(&a, &low), Some(Ordering::Greater | Ordering::Equal)) && matches!(compare(&a, &high), Some(Ordering::Less | Ordering::Equal))
            }
            Self::In(a, list) => value(a).is_some_and(|a| list.iter().filter_map(&value).any(|b| compare(&a, &b) == Some(Ordering::Equal))),
            Self::BeginsWith(path, with) => match (get(item, path).and_then(|v| v["S"].as_str()), value(with).as_ref().and_then(|v| v["S"].as_str())) {
                (Some(text), Some(with)) => text.starts_with(with),
                _ => false,
            },
            Self::Contains(path, what) => {
                let (Some(of), Some(what)) = (get(item, path), value(what)) else { return false };
                match (of["S"].as_str(), what["S"].as_str()) {
                    (Some(text), Some(part)) => text.contains(part),
                    _ => {
                        let has = |kind: &str, one: &str| of[kind].as_array().is_some_and(|a| a.contains(&what[one]));
                        has("SS", "S") || has("NS", "N") || has("BS", "B") || of["L"].as_array().is_some_and(|a| a.contains(&what))
                    }
                }
            }
        }
    }

    /// As a query's key condition: the partition's value, and the range of sort keys.
    pub fn keys(&self, hash: &str, range: Option<&str>) -> Result<(Value, Range), String> {
        let is = |o: &Operand, name: &str| matches!(o, Operand::Path(p) if *p == [Step::Field(name.to_owned())]);
        let (first, second) = match self {
            Self::And(a, b) => (&**a, Some(&**b)),
            one => (one, None),
        };
        let partition = |c: &Self| match c {
            Self::Compare(a, "=", Operand::Value(v)) if is(a, hash) => Some(v.clone()),
            _ => None,
        };
        let (value, other) = match (partition(first), second) {
            (Some(v), other) => (v, other),
            (None, Some(second)) => (partition(second).ok_or("a query needs one value of the partition key")?, Some(first)),
            _ => return Err("a query needs one value of the partition key".to_owned()),
        };
        let Some(other) = other else { return Ok((value, Range::All)) };
        let sort = range.ok_or("the table has no sort key")?;
        let text = |v: &Value| v["S"].as_str().map(str::to_owned).ok_or("only text sort keys are supported".to_owned());
        let range = match other {
            Self::Compare(a, sign, Operand::Value(v)) if is(a, sort) && *sign != "<>" => Range::Compare(sign, text(v)?),
            Self::Between(a, Operand::Value(low), Operand::Value(high)) if is(a, sort) => Range::Between(text(low)?, text(high)?),
            Self::BeginsWith(path, Operand::Value(v)) if *path == [Step::Field(sort.to_owned())] => Range::BeginsWith(text(v)?),
            _ => return Err("that isn't a condition on the sort key".to_owned()),
        };
        Ok((value, range))
    }
}

/// Which sort keys a query asks for.
#[derive(Debug, PartialEq)]
pub enum Range {
    All,
    Compare(&'static str, String),
    Between(String, String),
    BeginsWith(String),
}

/// What a projection keeps of an item.
pub fn project(text: &str, given: &Given<'_>, item: &Item) -> Result<Item, String> {
    let mut parser = Parser::new(text, given)?;
    let mut out = Item::new();
    loop {
        match parser.path()?.as_slice() {
            [Step::Field(name)] => {
                if let Some(value) = item.get(name) {
                    out.insert(name.clone(), value.clone());
                }
            }
            _ => return Err("only whole attributes can be asked for".to_owned()),
        }
        if !parser.sign(",") {
            parser.end()?;
            return Ok(out);
        }
    }
}

/// Change an item as an update says. Returns the names it touched.
pub fn update(text: &str, given: &Given<'_>, item: &mut Item) -> Result<Vec<String>, String> {
    let mut parser = Parser::new(text, given)?;
    // Every value is read from the item as it was.
    let before = item.clone();
    let mut touched = Vec::new();
    while parser.tokens.peek().is_some() {
        let action = ["SET", "REMOVE", "ADD"].into_iter().find(|a| parser.word(a)).ok_or_else(|| format!("expected SET, REMOVE or ADD, not {:?}", parser.tokens.peek()))?;
        loop {
            let path = parser.path()?;
            if let Some(Step::Field(name)) = path.first() {
                touched.push(name.clone());
            }
            match action {
                "SET" => {
                    parser.need("=")?;
                    let mut value = settable(&mut parser, &before)?;
                    while let Some(sign) = ["+", "-"].into_iter().find(|s| parser.sign(s)) {
                        value = add(&value, &settable(&mut parser, &before)?, sign == "-")?;
                    }
                    put(item, &path, value)?;
                }
                "REMOVE" => remove(item, &path)?,
                _ => {
                    let Some(Token::Value(by)) = parser.tokens.next() else { return Err("ADD needs a value".to_owned()) };
                    let value = match get(&before, &path) {
                        Some(now) => add(now, &by, false)?,
                        None => by,
                    };
                    put(item, &path, value)?;
                }
            }
            if !parser.sign(",") {
                break;
            }
        }
    }
    Ok(touched)
}

fn settable(parser: &mut Parser, item: &Item) -> Result<Value, String> {
    if parser.word("if_not_exists") {
        parser.need("(")?;
        let path = parser.path()?;
        parser.need(",")?;
        let or = settable(parser, item)?;
        parser.need(")")?;
        return Ok(get(item, &path).cloned().unwrap_or(or));
    }
    if parser.word("list_append") {
        parser.need("(")?;
        let mut first = settable(parser, item)?;
        parser.need(",")?;
        let second = settable(parser, item)?;
        parser.need(")")?;
        let (Some(a), Some(b)) = (first["L"].as_array_mut(), second["L"].as_array()) else { return Err("list_append needs two lists".to_owned()) };
        a.extend(b.iter().cloned());
        return Ok(first);
    }
    match parser.operand()? {
        Operand::Value(v) => Ok(v),
        Operand::Path(path) => get(item, &path).cloned().ok_or_else(|| "the item has no such attribute".to_owned()),
        Operand::Size(_) => Err("size() can't be set".to_owned()),
    }
}

fn add(a: &Value, b: &Value, minus: bool) -> Result<Value, String> {
    let (Some(a), Some(b)) = (a["N"].as_str(), b["N"].as_str()) else { return Err("only numbers can be added".to_owned()) };
    let sum = match (a.parse::<i128>(), b.parse::<i128>()) {
        (Ok(a), Ok(b)) => (if minus { a.checked_sub(b) } else { a.checked_add(b) }).ok_or("the number is too big")?.to_string(),
        _ => {
            let (a, b) = (a.parse::<f64>().map_err(|e| e.to_string())?, b.parse::<f64>().map_err(|e| e.to_string())?);
            // Counts of fractions of a cent, kept to more places than they're read with.
            let text = format!("{:.12}", if minus { a - b } else { a + b });
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
    };
    Ok(json!({"N": sum}))
}

fn holder<'a>(item: &'a mut Item, path: &'a [Step]) -> Result<(&'a mut Item, &'a str), String> {
    const NO_PLACE: &str = "the document path provided in the update expression is invalid for update";
    let (last, before) = path.split_last().ok_or(NO_PLACE)?;
    let mut at = item;
    for step in before {
        let Step::Field(name) = step else { return Err(NO_PLACE.to_owned()) };
        at = at.get_mut(name).and_then(|v| v.get_mut("M")).and_then(Value::as_object_mut).ok_or(NO_PLACE)?;
    }
    match last {
        Step::Field(name) => Ok((at, name)),
        Step::At(_) => Err("places in lists can't be changed one by one".to_owned()),
    }
}

fn put(item: &mut Item, path: &[Step], value: Value) -> Result<(), String> {
    let (at, name) = holder(item, path)?;
    at.insert(name.to_owned(), value);
    Ok(())
}

fn remove(item: &mut Item, path: &[Step]) -> Result<(), String> {
    let (at, name) = holder(item, path)?;
    at.remove(name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(value: Value) -> Item {
        value.as_object().unwrap().clone()
    }

    fn holds(text: &str, of: &Value) -> bool {
        let names = item(json!({"#a": "a", "#until": "until", "#v": "v"}));
        let values = item(json!({":one": {"N": "1"}, ":ten": {"N": "10"}, ":x": {"S": "x"}, ":now": {"N": "100"}}));
        condition(text, &Given { names: Some(&names), values: Some(&values) }).unwrap().holds(&item(of.clone()))
    }

    #[test]
    fn conditions_hold_as_dynamodbs_do() {
        let of = json!({"a": {"N": "9"}, "s": {"S": "xyz"}, "m": {"M": {"v": {"N": "1"}}}, "l": {"L": [{"S": "x"}]}});
        for (text, expected) in [
            ("#a < :ten", true), // as numbers, not as text
            ("#a > :ten OR attribute_exists(s)", true),
            ("NOT attribute_exists(s) AND #a = #a", false),
            ("attribute_not_exists(#until) OR #until < :now", true),
            ("#until < :now", false), // nothing compares with what isn't there
            ("#until <> :now", false),
            ("begins_with(s, :x)", true),
            ("contains(s, :x) AND contains(l, :x)", true),
            ("m.#v = :one", true),
            ("l[0] = :x", true),
            ("size(s) BETWEEN :one AND :ten", true),
            ("#a IN (:one, :ten)", false),
            ("s = :one", false),
        ] {
            assert_eq!(holds(text, &of), expected, "{text}");
        }
    }

    #[test]
    fn what_it_does_not_know_is_an_error_and_not_a_yes() {
        let given = Given { names: None, values: None };
        for text in ["", "#a = :b", "a", "a = ", "a = b c", "(a = b", "attribute_type(a, b)", "a ! b", "a.[0] = b"] {
            assert!(condition(text, &given).is_err(), "{text}");
        }
        assert!(update("DELETE a :b", &given, &mut Item::new()).is_err());
    }

    #[test]
    fn a_query_reads_its_keys_in_either_order() {
        let values = item(json!({":p": {"S": "p"}, ":s": {"S": "s/"}}));
        let given = Given { names: None, values: Some(&values) };
        let keys = |text: &str| condition(text, &given).unwrap().keys("pk", Some("sk"));
        assert_eq!(keys("pk = :p"), Ok((json!({"S": "p"}), Range::All)));
        assert_eq!(keys("pk = :p AND begins_with(sk, :s)"), Ok((json!({"S": "p"}), Range::BeginsWith("s/".into()))));
        assert_eq!(keys("sk >= :s AND pk = :p"), Ok((json!({"S": "p"}), Range::Compare(">=", "s/".into()))));
        assert!(keys("sk = :s").is_err());
        assert!(keys("pk = :p AND other = :s").is_err());
        assert!(keys("pk = :p OR sk = :s").is_err());
    }

    #[test]
    fn updates_read_the_item_as_it_was() {
        let values = item(json!({":one": {"N": "1"}, ":half": {"N": "0.5"}, ":x": {"S": "x"}}));
        let given = Given { names: None, values: Some(&values) };
        let mut it = item(json!({"n": {"N": "4"}, "old": {"S": "o"}, "m": {"M": {}}}));
        let touched = update("SET n = n + :one, was = n, c = if_not_exists(c, :one), m.k = :x REMOVE old, gone ADD hits :one, cost :half", &given, &mut it).unwrap();
        assert_eq!(Value::Object(it.clone()), json!({"n": {"N": "5"}, "was": {"N": "4"}, "c": {"N": "1"}, "m": {"M": {"k": {"S": "x"}}}, "hits": {"N": "1"}, "cost": {"N": "0.5"}}));
        assert_eq!(touched, ["n", "was", "c", "m", "old", "gone", "hits", "cost"]);
        update("ADD cost :half", &given, &mut it).unwrap();
        assert_eq!(it["cost"], json!({"N": "1"}));
        assert!(update("SET a = missing", &given, &mut it).is_err());
    }
}
