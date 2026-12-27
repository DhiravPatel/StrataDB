//! Recursive-descent parser for the StrataDB query subset. The grammar is
//! normative in `docs/query-language/grammar.md`; anything not listed there is
//! rejected with a positioned error (spec §2.3: never expose unimplemented SQL).

use std::collections::{BTreeSet, HashMap};

use stratadb_common::time::{parse_rfc3339, NANOS_PER_SEC};
use stratadb_common::{Error, Result};
use stratadb_schema::Value;

use crate::ast::*;
use crate::diag::clip;
use crate::lexer::{tokenize, Tok, Token};

mod errors;

/// Parser limits (spec §13.2, §18.8).
#[derive(Debug, Clone, Copy)]
pub struct ParseLimits {
    pub max_query_bytes: usize,
    /// Parentheses, `NOT`s and function calls inside one another. Parsing and
    /// every walk over an expression recurse, so this limit keeps them within
    /// a thread's stack: `AND`/`OR` chains are one node however long, and a
    /// nesting level adds at most four nodes to the height of the tree (`OR`,
    /// `AND`, a predicate and a function). The bounds of a `BETWEEN` are one
    /// level more, and the value before it, which is copied, may not hold
    /// another `BETWEEN`: nested copies would double at every level.
    pub max_depth: usize,
    pub max_in_list: usize,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_query_bytes: 64 * 1024,
            max_depth: 64,
            max_in_list: 10_000,
        }
    }
}

const RESERVED: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "GROUP",
    "BY",
    "ORDER",
    "LIMIT",
    "AND",
    "OR",
    "NOT",
    "IS",
    "NULL",
    "MISSING",
    "IN",
    "LIKE",
    "ILIKE",
    "AS",
    "ASC",
    "DESC",
    "TRUE",
    "FALSE",
    "TIMESTAMP",
    "INTERVAL",
    "EXPLAIN",
    "ANALYZE",
    "DISTINCT",
    "HAVING",
    "BETWEEN",
];

/// Reserved only since ADR-0074: a query that has one of them as an alias may
/// still name it in `ORDER BY` without quotes. There the case of its letters
/// counts, as in every alias.
const LATE_WORDS: &[&str] = &["DISTINCT", "HAVING", "BETWEEN"];

/// Every function, for error messages.
const FUNCTIONS: &[&str] = &[
    "count",
    "min",
    "max",
    "sum",
    "avg",
    "approx_count_distinct",
    "approx_quantile",
    "approx_top_k",
    "time_bucket",
];

fn is_one_of(name: &str, words: &[&str]) -> bool {
    words.iter().any(|w| name.eq_ignore_ascii_case(w))
}

/// Whether `word` is a reserved word, in any case.
pub(crate) fn is_reserved(word: &str) -> bool {
    is_one_of(word, RESERVED)
}

/// Whether the reserved word `word` can still name an alias where a key of
/// `GROUP BY` or `ORDER BY` starts.
pub(crate) fn is_late_word(word: &str) -> bool {
    is_one_of(word, LATE_WORDS)
}

pub fn parse(src: &str, lim: &ParseLimits) -> Result<Statement> {
    if src.len() > lim.max_query_bytes {
        return Err(Error::invalid_input(format!(
            "query is {} bytes; limit is {}",
            src.len(),
            lim.max_query_bytes
        )));
    }
    let mut p = Parser {
        src,
        toks: tokenize(src)?,
        i: 0,
        depth: 0,
        table: Table::Logs,
        lim: *lim,
        items: Vec::new(),
        named: HashMap::new(),
        aliases: false,
        betweens: 0,
        tried: Vec::new(),
        tried_at: 0,
    };
    let stmt = p.statement()?;
    if p.peek() == &Tok::Semi {
        p.i += 1;
    }
    if p.peek() != &Tok::Eof {
        p.missed(errors::END);
        return Err(p.unexpected());
    }
    Ok(stmt)
}

struct Parser<'a> {
    src: &'a str,
    toks: Vec<Token>,
    i: usize,
    depth: usize,
    /// The table whose columns names refer to.
    table: Table,
    lim: ParseLimits,
    /// The select list, once it is read (empty: `*`).
    items: Vec<SelectItem>,
    /// The first item with each alias, and whether another one with that
    /// alias is a different expression. Looked up for every name, so that a
    /// query of many names and many aliases is not read in quadratic time.
    named: HashMap<String, (usize, bool)>,
    /// Whether a name may be an alias of the select list (in `HAVING`,
    /// outside the arguments of aggregates).
    aliases: bool,
    /// `BETWEEN`s read so far.
    betweens: usize,
    /// What was looked for at token `tried_at` and not found.
    tried: Vec<&'static str>,
    tried_at: usize,
}

impl Parser<'_> {
    fn token(&self, i: usize) -> &Token {
        &self.toks[i.min(self.toks.len() - 1)]
    }

    fn peek(&self) -> &Tok {
        &self.token(self.i).tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        &self.token(self.i + n).tok
    }

    fn next(&mut self) -> Tok {
        let t = self.peek().clone();
        if self.i < self.toks.len() {
            self.i += 1;
        }
        t
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &'static str) -> bool {
        let found = self.is_kw(kw);
        if found {
            self.i += 1;
        } else {
            self.missed(kw);
        }
        found
    }

    fn expect_kw(&mut self, kw: &'static str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    /// `what`: the token in backticks, for messages.
    fn eat(&mut self, t: Tok, what: &'static str) -> bool {
        let found = self.peek() == &t;
        if found {
            self.i += 1;
        } else {
            self.missed(what);
        }
        found
    }

    fn eat_comma(&mut self) -> bool {
        self.eat(Tok::Comma, "`,`")
    }

    fn expect(&mut self, t: Tok, what: &'static str) -> Result<()> {
        if self.eat(t, what) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > self.lim.max_depth {
            return Err(self.err(format!("expression nesting exceeds {}", self.lim.max_depth)));
        }
        Ok(())
    }

    fn statement(&mut self) -> Result<Statement> {
        let explain = if self.eat_kw("EXPLAIN") {
            if self.eat_kw("ANALYZE") {
                ExplainMode::Analyze
            } else {
                ExplainMode::Plan
            }
        } else {
            ExplainMode::None
        };
        Ok(Statement {
            explain,
            query: self.query()?,
        })
    }

    fn query(&mut self) -> Result<Query> {
        self.expect_kw("SELECT")?;
        let distinct = self.eat_kw("DISTINCT");
        self.table = self.table_ahead()?;
        if !self.eat(Tok::Star, "`*`") {
            let mut items = vec![self.select_item()?];
            while self.eat_comma() {
                items.push(self.select_item()?);
            }
            for (i, it) in items.iter().enumerate() {
                if let Some(alias) = &it.alias {
                    let (first, several) = self.named.entry(alias.clone()).or_insert((i, false));
                    *several |= items[*first].expr != it.expr;
                }
            }
            self.items = items;
        }
        self.expect_kw("FROM")?;
        let table = self.table()?;
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            let mut used = BTreeSet::new();
            loop {
                group_by.extend(self.group_key(&mut used)?);
                if !self.eat_comma() {
                    break;
                }
            }
        }
        let having = if self.eat_kw("HAVING") {
            self.aliases = true;
            let e = self.expr()?;
            self.aliases = false;
            Some(e)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let at = self.i;
                let key = match self.peek() {
                    Tok::Int(n) => {
                        let n = *n;
                        self.i += 1;
                        if n < 1 {
                            return Err(self.err_at(at, "ORDER BY position must be >= 1"));
                        }
                        OrderKey::Position(n as usize)
                    }
                    _ => match self.alias_key(true) {
                        Some(name) => {
                            if !self.named.contains_key(&name) {
                                self.aliases = true;
                                return Err(self.unknown_column(at, &name));
                            }
                            self.i += 1;
                            OrderKey::Alias(name)
                        }
                        None => OrderKey::Expr(self.expr()?),
                    },
                };
                let desc = if self.eat_kw("DESC") {
                    true
                } else {
                    self.eat_kw("ASC");
                    false
                };
                order_by.push(OrderBy { key, desc });
                if !self.eat_comma() {
                    break;
                }
            }
        }
        let limit = if self.eat_kw("LIMIT") {
            match self.peek() {
                Tok::Int(n) if *n >= 0 => {
                    let n = *n as u64;
                    self.i += 1;
                    Some(n)
                }
                _ => return Err(self.expected("a non-negative integer after LIMIT")),
            }
        } else {
            None
        };
        let items = std::mem::take(&mut self.items);
        Ok(Query {
            table,
            distinct,
            select: (!items.is_empty()).then_some(items),
            filter,
            group_by,
            having,
            order_by,
            limit,
        })
    }

    /// The name at the current token when it can only be an alias of the
    /// select list. A column of that name wins, in `GROUP BY` as in
    /// `ORDER BY`. `late`: [`LATE_WORDS`] need no quotes as an alias.
    fn alias_key(&self, late: bool) -> Option<String> {
        let (name, quoted) = match self.peek() {
            Tok::Ident(n) => (n, false),
            Tok::QuotedIdent(n) => (n, true),
            _ => return None,
        };
        let is_alias = |name: &str| self.named.contains_key(name);
        let keyword =
            !quoted && is_reserved(name) && !(late && is_late_word(name) && is_alias(name));
        let expression = keyword
            || self.table.column(name).is_some()
            || (!self.table.is_built() && name.eq_ignore_ascii_case("resource"))
            || matches!(self.peek_at(1), Tok::LParen | Tok::LBracket | Tok::Dot);
        (!expression).then(|| name.clone())
    }

    /// The select item with this alias. `at`: the token, for messages.
    fn item_named(&self, name: &str, at: usize) -> Result<usize> {
        match self.named.get(name) {
            Some((item, false)) => Ok(*item),
            Some((_, true)) => {
                let name = clip(name);
                Err(self.err_at(at, format!("`{name}` is the alias of several columns")))
            }
            None => Err(self.unknown_column(at, name)),
        }
    }

    /// A `GROUP BY` key: an expression, or a select item by its alias or its
    /// position. An item in `used` is a key already (`None`), so the keys
    /// never hold more than one copy of the select list.
    fn group_key(&mut self, used: &mut BTreeSet<usize>) -> Result<Option<Expr>> {
        let at = self.i;
        let item = if let Some(name) = self.alias_key(false) {
            self.aliases = true; // for the message
            let item = self.item_named(&name, at)?;
            self.aliases = false;
            self.i += 1;
            item
        } else {
            match self.expr()? {
                Expr::Literal(Value::Int(n)) if self.i == at + 1 => {
                    let item = usize::try_from(n).ok().and_then(|n| n.checked_sub(1));
                    item.filter(|i| *i < self.items.len()).ok_or_else(|| {
                        let range = match self.items.len() {
                            0 => "`*` has no positions".to_owned(),
                            len => format!("1..={len}"),
                        };
                        self.err_at(
                            at,
                            format!("GROUP BY position {n} is out of range ({range})"),
                        )
                    })?
                }
                e => return Ok(Some(e)),
            }
        };
        if used.contains(&item) {
            return Ok(None);
        }
        let expr = &self.items[item].expr;
        if expr.contains_agg() {
            let written = clip(expr);
            let msg = format!("GROUP BY cannot use the aggregate `{written}`");
            return Err(self.err_at(at, msg));
        }
        used.insert(item);
        Ok(Some(expr.clone()))
    }

    /// `logs` or `system.<name>`.
    fn table(&mut self) -> Result<Table> {
        let name = |t: &Tok| match t {
            Tok::Ident(t) | Tok::QuotedIdent(t) => Some(t.to_ascii_lowercase()),
            _ => None,
        };
        let found = match name(self.peek()).as_deref() {
            Some("logs") => Some((Table::Logs, 1)),
            Some("system") if self.peek_at(1) == &Tok::Dot => name(self.peek_at(2))
                .and_then(|n| Table::system(&n))
                .map(|t| (t, 3)),
            _ => None,
        };
        let Some((table, tokens)) = found else {
            return Err(self.unknown_table());
        };
        self.i += tokens;
        Ok(table)
    }

    /// The table of the query whose select list starts here. It decides what
    /// the names in the list mean, so an unknown one is reported before them;
    /// a query without `FROM` is refused when the parser gets there.
    fn table_ahead(&mut self) -> Result<Table> {
        let mut depth = 0usize;
        let mut is_alias = false;
        for n in self.i..self.toks.len() {
            // `AS from` names an item.
            if std::mem::take(&mut is_alias) {
                continue;
            }
            match &self.toks[n].tok {
                Tok::Ident(s) if s.eq_ignore_ascii_case("AS") => is_alias = true,
                Tok::LParen => depth += 1,
                Tok::RParen => depth = depth.saturating_sub(1),
                Tok::Ident(s) if depth == 0 && s.eq_ignore_ascii_case("FROM") => {
                    let start = std::mem::replace(&mut self.i, n + 1);
                    let table = self.table();
                    self.i = start;
                    return table;
                }
                _ => {}
            }
        }
        Ok(Table::Logs)
    }

    fn select_item(&mut self) -> Result<SelectItem> {
        let expr = self.expr()?;
        let alias = if self.eat_kw("AS") {
            match self.next() {
                Tok::Ident(s) | Tok::QuotedIdent(s) => Some(s),
                _ => {
                    self.i -= 1;
                    return Err(self.expected("an alias after AS"));
                }
            }
        } else {
            None
        };
        Ok(SelectItem { expr, alias })
    }

    fn expr(&mut self) -> Result<Expr> {
        self.enter()?;
        let mut e = self.and_expr()?;
        while self.eat_kw("OR") {
            e = Expr::or(e, self.and_expr()?);
        }
        self.depth -= 1;
        Ok(e)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let mut e = self.not_expr()?;
        while self.eat_kw("AND") {
            e = Expr::and(e, self.not_expr()?);
        }
        Ok(e)
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            self.enter()?;
            let e = Expr::Not(Box::new(self.not_expr()?));
            self.depth -= 1;
            return Ok(e);
        }
        self.predicate()
    }

    /// Every nesting level goes through this function, [`Self::primary`] and
    /// [`Self::function`]. They leave the rest to others, which keeps the
    /// stack of a level small (`tests/deep_queries.rs`).
    fn predicate(&mut self) -> Result<Expr> {
        let betweens = self.betweens;
        let left = self.primary()?;
        let op = match self.peek() {
            Tok::Eq => Some(CmpOp::Eq),
            Tok::Ne => Some(CmpOp::Ne),
            Tok::Lt => Some(CmpOp::Lt),
            Tok::Le => Some(CmpOp::Le),
            Tok::Gt => Some(CmpOp::Gt),
            Tok::Ge => Some(CmpOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.i += 1;
            let right = self.primary()?;
            return Ok(Expr::Cmp(Box::new(left), op, Box::new(right)));
        }
        self.test(left, betweens)
    }

    /// `x IS NULL`, `x IN (..)` and the like, after `x`; `betweens`: those
    /// read before `x`.
    fn test(&mut self, left: Expr, betweens: usize) -> Result<Expr> {
        if self.eat_kw("IS") {
            let negated = self.eat_kw("NOT");
            if self.eat_kw("NULL") {
                return Ok(Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                });
            }
            if self.eat_kw("MISSING") {
                return Ok(Expr::IsMissing {
                    expr: Box::new(left),
                    negated,
                });
            }
            return Err(self.expected("NULL or MISSING after IS"));
        }
        let negated = self.eat_kw("NOT");
        if self.eat_kw("BETWEEN") {
            if self.betweens != betweens {
                return Err(self.err_at(
                    self.i - 1,
                    "the value before BETWEEN cannot contain another BETWEEN",
                ));
            }
            self.betweens += 1;
            return self.between(left, negated);
        }
        if self.eat_kw("IN") {
            return self.in_list(left, negated);
        }
        for (kw, ci) in [("LIKE", false), ("ILIKE", true)] {
            if self.eat_kw(kw) {
                return match self.next() {
                    Tok::Str(pattern) => Ok(Expr::Like {
                        expr: Box::new(left),
                        pattern,
                        negated,
                        case_insensitive: ci,
                    }),
                    _ => {
                        self.i -= 1;
                        Err(self.expected(format!("a pattern in single quotes after {kw}")))
                    }
                };
            }
        }
        if negated {
            return Err(self.expected("BETWEEN, IN, LIKE or ILIKE after NOT"));
        }
        Ok(left)
    }

    fn in_list(&mut self, x: Expr, negated: bool) -> Result<Expr> {
        self.expect(Tok::LParen, "`(`")?;
        let mut list = vec![self.literal()?];
        while self.eat_comma() {
            list.push(self.literal()?);
            if list.len() > self.lim.max_in_list {
                return Err(self.err(format!("IN list exceeds {} items", self.lim.max_in_list)));
            }
        }
        self.expect(Tok::RParen, "`)`")?;
        Ok(Expr::InList {
            expr: Box::new(x),
            list,
            negated,
        })
    }

    /// `x BETWEEN a AND b`, after the keyword: `x >= a AND x <= b`. The two
    /// comparisons are what the user could have written, so they skip
    /// segments and run vectorized without anything else knowing `BETWEEN`.
    fn between(&mut self, x: Expr, negated: bool) -> Result<Expr> {
        self.enter()?;
        // Neither bound is a whole expression: the first AND ends the lower.
        let low = self.primary()?;
        self.expect_kw("AND")?;
        let high = self.primary()?;
        self.depth -= 1;
        let cmp = |x, op, bound| Expr::Cmp(Box::new(x), op, Box::new(bound));
        Ok(if negated {
            Expr::Or(vec![
                cmp(x.clone(), CmpOp::Lt, low),
                cmp(x, CmpOp::Gt, high),
            ])
        } else {
            Expr::And(vec![
                cmp(x.clone(), CmpOp::Ge, low),
                cmp(x, CmpOp::Le, high),
            ])
        })
    }

    /// A literal value (used in IN lists).
    fn literal(&mut self) -> Result<Value> {
        let at = self.i;
        match self.primary()? {
            Expr::Literal(v) => Ok(v),
            e => {
                let e = clip(e);
                Err(self.err_at(at, format!("IN takes literal values, not `{e}`")))
            }
        }
    }

    fn primary(&mut self) -> Result<Expr> {
        let tok = self.next();
        match tok {
            Tok::Str(s) => Ok(Expr::Literal(Value::String(s))),
            Tok::Int(n) => Ok(Expr::Literal(Value::Int(n))),
            Tok::Float(f) => Ok(Expr::Literal(Value::Float(f))),
            Tok::Minus => match self.next() {
                Tok::Int(n) => Ok(Expr::Literal(Value::Int(-n))),
                Tok::Float(f) => Ok(Expr::Literal(Value::Float(-f))),
                _ => {
                    self.i -= 1;
                    Err(self.expected("a number after `-` (arithmetic is not supported)"))
                }
            },
            Tok::LParen => {
                let e = self.expr()?;
                self.expect(Tok::RParen, "`)`")?;
                Ok(e)
            }
            Tok::QuotedIdent(name) => self.column(&name),
            Tok::Ident(name) => {
                let upper = name.to_ascii_uppercase();
                match upper.as_str() {
                    "TRUE" => return Ok(Expr::Literal(Value::Bool(true))),
                    "FALSE" => return Ok(Expr::Literal(Value::Bool(false))),
                    "NULL" => return Ok(Expr::Literal(Value::Null)),
                    "TIMESTAMP" => return self.timestamp_literal(),
                    _ => {}
                }
                if RESERVED.contains(&upper.as_str()) {
                    self.i -= 1;
                    return Err(self.expected("an expression"));
                }
                if self.peek() == &Tok::LParen {
                    return self.function(&name, &upper);
                }
                self.column(&name)
            }
            _ => {
                self.i -= 1;
                Err(self.expected("an expression"))
            }
        }
    }

    fn timestamp_literal(&mut self) -> Result<Expr> {
        match self.next() {
            Tok::Str(s) => {
                // A literal without a zone designator is interpreted as UTC.
                let t = parse_rfc3339(&s)
                    .or_else(|_| parse_rfc3339(&format!("{s}Z")))
                    .map_err(|_| {
                        let s = clip(s);
                        self.err_at(
                            self.i - 1,
                            format!("TIMESTAMP '{s}' is not a time like '2026-01-31T12:00:00Z'"),
                        )
                    })?;
                Ok(Expr::Literal(Value::Timestamp(t)))
            }
            _ => {
                self.i -= 1;
                Err(self.expected("an RFC 3339 time in single quotes after TIMESTAMP"))
            }
        }
    }

    fn column(&mut self, name: &str) -> Result<Expr> {
        let at = self.i - 1;
        // A built table has neither maps nor `resource`.
        let lower = if self.table.is_built() {
            String::new()
        } else {
            name.to_ascii_lowercase()
        };
        let map_kind = match lower.as_str() {
            "attributes" => Some(true),
            "resource_attributes" | "resource" => Some(false),
            _ => None,
        };
        if let Some(is_attr) = map_kind {
            if self.peek() == &Tok::LBracket {
                self.i += 1;
                let key = match self.next() {
                    Tok::Str(k) => k,
                    _ => {
                        self.i -= 1;
                        return Err(self.expected("a quoted key, e.g. attributes['region']"));
                    }
                };
                self.expect(Tok::RBracket, "`]`")?;
                return Ok(Expr::Column(if is_attr {
                    ColumnRef::Attr(key)
                } else {
                    ColumnRef::Resource(key)
                }));
            }
            if lower == "resource" {
                return Err(self.err("use resource_attributes['key']"));
            }
        }
        if self.peek() == &Tok::Dot && !self.table.is_built() {
            return Err(self.err("dotted names are not supported; use attributes['a.b']"));
        }
        if let Some(c) = self.table.column(name) {
            return Ok(Expr::Column(c));
        }
        if !self.aliases {
            return Err(self.unknown_column(at, name));
        }
        Ok(Expr::Computed {
            from: Slot::Item(self.item_named(name, at)?),
            name: name.to_owned(),
        })
    }

    /// The argument of an aggregate: evaluated per row, so it can use neither
    /// an alias nor another aggregate.
    fn agg_arg(&mut self) -> Result<Expr> {
        let at = self.i;
        let aliases = std::mem::replace(&mut self.aliases, false);
        let a = self.expr()?;
        self.aliases = aliases;
        if a.contains_agg() {
            return Err(self.err_at(at, "aggregate functions cannot be nested"));
        }
        Ok(a)
    }

    fn function(&mut self, name: &str, upper: &str) -> Result<Expr> {
        let at = self.i - 1;
        self.expect(Tok::LParen, "`(`")?;
        match upper {
            "COUNT" => self.aggregate(AggFunc::Count),
            "MIN" => self.aggregate(AggFunc::Min),
            "MAX" => self.aggregate(AggFunc::Max),
            "SUM" => self.aggregate(AggFunc::Sum),
            "AVG" => self.aggregate(AggFunc::Avg),
            "APPROX_COUNT_DISTINCT" => self.aggregate(AggFunc::ApproxCountDistinct),
            "APPROX_QUANTILE" => self.aggregate_with(|e| {
                let q = match e {
                    Expr::Literal(Value::Float(q)) => Quantile::new(*q),
                    Expr::Literal(Value::Int(q)) => Quantile::new(*q as f64),
                    Expr::Literal(Value::UInt(q)) => Quantile::new(*q as f64),
                    _ => None,
                };
                q.map(AggFunc::ApproxQuantile).ok_or_else(|| {
                    "approx_quantile(x, q) needs a number q between 0 and 1, like 0.95".to_owned()
                })
            }),
            "APPROX_TOP_K" => self.aggregate_with(|e| {
                let k = match e {
                    Expr::Literal(Value::Int(k)) => TopKSize::new(*k),
                    _ => None,
                };
                k.map(AggFunc::ApproxTopK).ok_or_else(|| {
                    let max = TopKSize::MAX;
                    format!("approx_top_k(x, k) needs a whole number k from 1 to {max}")
                })
            }),
            "TIME_BUCKET" => self.time_bucket(),
            _ => Err(self.unknown_function(at, name)),
        }
    }

    /// `f(x)`, `count(*)` and `count(DISTINCT x)`, after the bracket.
    fn aggregate(&mut self, mut func: AggFunc) -> Result<Expr> {
        if func == AggFunc::Count && self.eat_kw("DISTINCT") {
            func = AggFunc::CountDistinct;
        } else if self.is_kw("DISTINCT") {
            return Err(self.err("DISTINCT is only supported in count(DISTINCT x)"));
        }
        let arg = if func == AggFunc::Count && self.peek() == &Tok::Star {
            self.i += 1;
            None
        } else {
            Some(Box::new(self.agg_arg()?))
        };
        self.expect(Tok::RParen, "`)`")?;
        Ok(Expr::Agg { func, arg })
    }

    /// `f(x, setting)`, after the bracket; `func` says which aggregate a
    /// setting makes, or what is wrong with it.
    fn aggregate_with(
        &mut self,
        func: impl Fn(&Expr) -> std::result::Result<AggFunc, String>,
    ) -> Result<Expr> {
        let arg = Some(Box::new(self.agg_arg()?));
        self.expect(Tok::Comma, "`,`")?;
        let at = self.i;
        let setting = self.expr()?;
        let func = func(&setting).map_err(|m| self.err_at(at, m))?;
        self.expect(Tok::RParen, "`)`")?;
        Ok(Expr::Agg { func, arg })
    }

    /// After the bracket.
    fn time_bucket(&mut self) -> Result<Expr> {
        self.expect_kw("INTERVAL")?;
        let width_ns = self.width()?;
        self.expect(Tok::Comma, "`,`")?;
        let expr = Box::new(self.expr()?);
        self.expect(Tok::RParen, "`)`")?;
        Ok(Expr::TimeBucket { width_ns, expr })
    }

    fn width(&mut self) -> Result<i64> {
        match self.next() {
            Tok::Str(s) => parse_interval(&s).map_err(|m| self.err_at(self.i - 1, m)),
            _ => {
                self.i -= 1;
                Err(self.expected("a time span like '5 minutes' after INTERVAL"))
            }
        }
    }
}

/// Parse `'<n> <unit>'` into nanoseconds.
pub fn parse_interval(s: &str) -> std::result::Result<i64, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| format!("interval '{}' needs a unit, like '5 minutes'", clip(s)))?;
    let n: i64 = s[..split]
        .parse()
        .map_err(|_| format!("interval '{}' needs a positive integer", clip(s)))?;
    let unit = s[split..].trim().to_ascii_lowercase();
    let mult = match unit.as_str() {
        "ns" | "nanosecond" | "nanoseconds" => 1,
        "us" | "microsecond" | "microseconds" => 1_000,
        "ms" | "millisecond" | "milliseconds" => 1_000_000,
        "s" | "sec" | "second" | "seconds" => NANOS_PER_SEC,
        "m" | "min" | "minute" | "minutes" => 60 * NANOS_PER_SEC,
        "h" | "hour" | "hours" => 3_600 * NANOS_PER_SEC,
        "d" | "day" | "days" => 86_400 * NANOS_PER_SEC,
        _ => {
            return Err(format!(
                "unknown interval unit '{}'; the units are ns, us, ms, seconds, minutes, hours and days",
                clip(unit)
            ))
        }
    };
    match n.checked_mul(mult) {
        Some(v) if v > 0 => Ok(v),
        _ => Err(format!(
            "interval '{}' must be positive and fit in 292 years",
            clip(s)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Statement> {
        parse(s, &ParseLimits::default())
    }

    #[test]
    fn parses_spec_example() {
        let s = p(
            "SELECT event_time, service, severity, body, trace_id FROM logs \
                   WHERE event_time >= TIMESTAMP '2026-11-20 10:00:00' \
                   AND event_time < TIMESTAMP '2026-11-20 11:00:00' AND severity = 'ERROR' \
                   ORDER BY event_time DESC LIMIT 100;",
        )
        .unwrap();
        assert_eq!(s.query.select.as_ref().unwrap().len(), 5);
        assert_eq!(s.query.limit, Some(100));
        assert!(s.query.order_by[0].desc);
    }

    #[test]
    fn parses_aggregates_and_buckets() {
        let s = p("SELECT service, time_bucket(INTERVAL '5 minutes', event_time) AS b, count(*) \
                   FROM logs GROUP BY service, time_bucket(INTERVAL '5 minutes', event_time) ORDER BY 3 DESC")
        .unwrap();
        assert_eq!(s.query.group_by.len(), 2);
        assert_eq!(s.query.order_by[0].key, OrderKey::Position(3));
    }

    #[test]
    fn tables() {
        assert_eq!(p("SELECT * FROM logs").unwrap().query.table, Table::Logs);
        assert_eq!(p("SELECT * FROM LOGS").unwrap().query.table, Table::Logs);
        for q in [
            "SELECT * FROM system.query_log",
            "SELECT * FROM SYSTEM.Query_Log",
        ] {
            assert_eq!(p(q).unwrap().query.table, Table::QueryLog);
        }
        for bad in [
            "SELECT * FROM system",
            "SELECT * FROM system.",
            "SELECT * FROM system.part",
            "SELECT * FROM other",
            "SELECT nothing FROM other",
        ] {
            let e = p(bad).unwrap_err().to_string();
            assert!(e.contains("unknown table"), "{bad}: {e}");
        }
    }

    /// The look-ahead for the table does not take an alias for the clause.
    #[test]
    fn from_can_be_an_alias() {
        for (q, table) in [
            ("SELECT service AS from FROM logs", Table::Logs),
            (
                "SELECT rows AS from, id AS b FROM system.parts",
                Table::Parts,
            ),
        ] {
            let q = p(q).unwrap().query;
            assert_eq!(q.table, table);
            assert_eq!(q.select.unwrap()[0].alias.as_deref(), Some("from"));
        }
        let e = p("SELECT count(*) AS FROM logs").unwrap_err().to_string();
        assert!(e.contains("expected `,` or FROM, found `logs`"), "{e}");
    }

    #[test]
    fn parses_predicates() {
        let s = p(
            "SELECT * FROM logs WHERE attributes['http.status_code'] >= 500 \
                   AND resource_attributes['host'] NOT IN ('a', 'b') AND body ILIKE '%time%out%' \
                   AND trace_id IS NOT MISSING AND NOT (service = 'x' OR service IS NULL)",
        )
        .unwrap();
        assert!(s.query.filter.is_some());
        assert!(s.query.select.is_none());
    }

    #[test]
    fn chains_keep_their_grouping() {
        let f = |s: &str| {
            let s = p(&format!("SELECT * FROM logs WHERE {s}")).unwrap();
            s.query.filter.unwrap()
        };
        let chain = f("body OR service OR trace_id");
        assert_eq!(chain.to_string(), "((body OR service) OR trace_id)");
        assert_eq!(chain, f("(body OR service) OR trace_id"));
        let right = f("body OR (service OR trace_id)");
        assert_eq!(right.to_string(), "(body OR (service OR trace_id))");
        assert_ne!(chain, right);
        assert_eq!(
            f("body AND service OR NOT trace_id AND span_id AND event_id OR body").to_string(),
            "(((body AND service) OR ((NOT trace_id AND span_id) AND event_id)) OR body)"
        );
    }

    #[test]
    fn rejects_unsupported_syntax_with_positions() {
        for bad in [
            "SELECT * FROM other",
            "SELECT * FROM logs JOIN x",
            "SELECT region FROM logs",
            "SELECT a.b FROM logs",
            "SELECT count(count(*)) FROM logs",
            "SELECT * FROM logs WHERE 1 + 2 = 3",
            "SELECT * FROM logs LIMIT -1",
            "SELECT now() FROM logs",
            "UPDATE logs SET x = 1",
            "SELECT * FROM logs WHERE x NOT = 1",
            "SELECT time_bucket(INTERVAL '5 parsecs', event_time) FROM logs",
        ] {
            let e = p(bad).unwrap_err();
            assert_eq!(e.kind(), stratadb_common::ErrorKind::InvalidInput, "{bad}");
        }
        let e = p("SELECT * FROM logs WHERE zzz = 1").unwrap_err();
        assert!(e.to_string().contains("offset 25"), "{e}");
    }

    /// The message after `syntax error `.
    fn message(s: &str) -> String {
        let e = p(s).unwrap_err();
        assert_eq!(e.kind(), stratadb_common::ErrorKind::InvalidInput, "{s}");
        let e = e.to_string();
        let e = e.strip_prefix("invalid_input: syntax error ").unwrap();
        e.to_owned()
    }

    #[test]
    fn messages_say_where_what_and_what_was_meant() {
        for (sql, expected) in [
            // Keywords.
            (
                "SELEC * FROM logs",
                "at offset 0 (line 1, column 1): expected EXPLAIN or SELECT, found `SELEC`; \
                 did you mean `SELECT`?",
            ),
            (
                "SELECT *\n  FORM logs",
                "at offset 11 (line 2, column 3): expected FROM, found `FORM`; did you mean `FROM`?",
            ),
            (
                "SELECT * FROM logs WERE severity = 'ERROR'",
                "at offset 19 (line 1, column 20): expected WHERE, GROUP BY, HAVING, ORDER BY, \
                 LIMIT or the end of the query, found `WERE`; did you mean `WHERE`?",
            ),
            (
                "SELECT * FROM logs WHERE severity = 'ERROR' ADN service = 'a'",
                "at offset 44 (line 1, column 45): expected an operator, GROUP BY, HAVING, \
                 ORDER BY, LIMIT or the end of the query, found `ADN`; did you mean `AND`?",
            ),
            (
                "SELECT * FROM logs WHERE service NOT LIK 'a%'",
                "at offset 37 (line 1, column 38): expected BETWEEN, IN, LIKE or ILIKE after NOT, \
                 found `LIK`; did you mean `LIKE`?",
            ),
            (
                "SELECT service, count(*) FROM logs GRUOP BY service",
                "at offset 35 (line 1, column 36): expected WHERE, GROUP BY, HAVING, ORDER BY, \
                 LIMIT or the end of the query, found `GRUOP`; did you mean `GROUP BY`?",
            ),
            (
                "SELECT count(*) FROM logs GROUP service",
                "at offset 32 (line 1, column 33): expected BY, found `service`",
            ),
            (
                "SELECT * FROM logs LIMIT 5 WHERE service = 'a'",
                "at offset 27 (line 1, column 28): expected the end of the query, found `WHERE`; \
                 the order is SELECT, FROM, WHERE, GROUP BY, HAVING, ORDER BY, LIMIT",
            ),
            (
                "SELECT max((body) FROM logs",
                "at offset 18 (line 1, column 19): expected an operator or `)`, found `FROM`",
            ),
            (
                "SELECT count(*) n FROM logs",
                "at offset 16 (line 1, column 17): expected an operator, AS, `,` or FROM, \
                 found `n`; an alias is written after AS",
            ),
            // Columns.
            (
                "SELECT sevrity FROM logs",
                "at offset 7 (line 1, column 8): unknown column `sevrity`; did you mean `severity`?",
            ),
            (
                "SELECT region FROM logs",
                "at offset 7 (line 1, column 8): unknown column `region`; attribute fields are \
                 accessed as attributes['region']",
            ),
            (
                "SELECT * FROM logs WHERE service = \"checkout\"",
                "at offset 35 (line 1, column 36): unknown column `checkout`; text is written in \
                 single quotes: 'checkout'",
            ),
            (
                "SELECT * FROM logs WHERE severity = ERROR",
                "at offset 36 (line 1, column 37): unknown column `ERROR`; text is written in \
                 single quotes: 'ERROR'",
            ),
            (
                "SELECT count(*) AS n FROM logs WHERE n > 5",
                "at offset 37 (line 1, column 38): unknown column `n`; an alias can be used in \
                 GROUP BY, HAVING and ORDER BY, not here",
            ),
            (
                "SELECT count(*) AS events FROM logs ORDER BY evnets",
                "at offset 45 (line 1, column 46): unknown column or alias `evnets`; \
                 did you mean `events`?",
            ),
            (
                "SELECT * FROM logs WHERE nto service = 'a'",
                "at offset 25 (line 1, column 26): unknown column `nto`; did you mean `NOT`?",
            ),
            // Functions.
            (
                "SELECT cuont(*) FROM logs",
                "at offset 7 (line 1, column 8): unknown function `cuont`; did you mean `count`?",
            ),
            (
                "SELECT now() FROM logs",
                "at offset 7 (line 1, column 8): unknown function `now`; the functions are count, \
                 min, max, sum, avg, approx_count_distinct, approx_quantile, approx_top_k, \
                 time_bucket",
            ),
            (
                "SELECT count(DISTINC body) FROM logs",
                "at offset 13 (line 1, column 14): unknown column `DISTINC`; \
                 did you mean `DISTINCT`?",
            ),
            (
                "SELECT count(DISTINCT *) FROM logs",
                "at offset 22 (line 1, column 23): expected an expression, found `*`",
            ),
            (
                "SELECT sum(DISTINCT body) FROM logs",
                "at offset 11 (line 1, column 12): DISTINCT is only supported in count(DISTINCT x)",
            ),
            (
                "SELECT approx_topk(body, 5) FROM logs",
                "at offset 7 (line 1, column 8): unknown function `approx_topk`; \
                 did you mean `approx_top_k`?",
            ),
            (
                "SELECT approx_top_k(body, 0) FROM logs",
                "at offset 26 (line 1, column 27): approx_top_k(x, k) needs a whole number k \
                 from 1 to 1000",
            ),
            (
                "SELECT approx_top_k(count(DISTINCT body), 5) FROM logs",
                "at offset 20 (line 1, column 21): aggregate functions cannot be nested",
            ),
            (
                "SELECT count FROM logs",
                "at offset 7 (line 1, column 8): unknown column `count`; did you mean `count(...)`?",
            ),
            // Tables, signs and values.
            (
                "SELECT * FROM log",
                "at offset 14 (line 1, column 15): unknown table `log`; the tables are `logs`, \
                 `system.query_log`, `system.build_info`, `system.parts`, `system.snapshots`, \
                 `system.workload_stats`, `system.metrics` and `system.columns`; did you mean \
                 `logs`?",
            ),
            (
                "SELECT * FROM",
                "at offset 13 (line 1, column 14): expected a table; the tables are `logs`, \
                 `system.query_log`, `system.build_info`, `system.parts`, `system.snapshots`, \
                 `system.workload_stats`, `system.metrics` and `system.columns`",
            ),
            (
                "SELECT * FROM logs WHERE",
                "at offset 24 (line 1, column 25): expected an expression, found the end of the \
                 query",
            ),
            (
                "SELECT * FROM logs WHERE service IN ('a' 'b')",
                "at offset 41 (line 1, column 42): expected `,` or `)`, found `'b'`",
            ),
            (
                "SELECT * FROM logs WHERE service IN (body)",
                "at offset 37 (line 1, column 38): IN takes literal values, not `body`",
            ),
            (
                "SELECT 'é', 'ü' x FROM logs",
                "at offset 18 (line 1, column 17): expected an operator, AS, `,` or FROM, \
                 found `x`; an alias is written after AS",
            ),
            (
                "SELECT * FROM logs WHERE event_time > TIMESTAMP 'yesterday'",
                "at offset 48 (line 1, column 49): TIMESTAMP 'yesterday' is not a time like \
                 '2026-01-31T12:00:00Z'",
            ),
            (
                "SELECT time_bucket(INTERVAL '5 parsecs', event_time) FROM logs",
                "at offset 28 (line 1, column 29): unknown interval unit 'parsecs'; the units are \
                 ns, us, ms, seconds, minutes, hours and days",
            ),
            (
                "SELECT * FROM logs WHERE body = 'open",
                "at offset 32 (line 1, column 33): unterminated quoted text",
            ),
            // A character that cannot be seen is shown by its number.
            (
                "SELECT\u{a0}service FROM logs",
                "at offset 6 (line 1, column 7): unexpected character `\\u{a0}`",
            ),
            (
                "SELECT \x1b[31m FROM logs",
                "at offset 7 (line 1, column 8): unexpected character `\\u{1b}`",
            ),
            (
                "SELECT \\ FROM logs",
                "at offset 7 (line 1, column 8): unexpected character `\\`",
            ),
            // The new forms.
            (
                "SELECT * FROM logs WHERE severity_number BETWEEN 1, 5",
                "at offset 50 (line 1, column 51): expected AND, found `,`",
            ),
            (
                "SELECT service FROM logs GROUP BY 2",
                "at offset 34 (line 1, column 35): GROUP BY position 2 is out of range (1..=1)",
            ),
            (
                "SELECT * FROM logs GROUP BY 1",
                "at offset 28 (line 1, column 29): GROUP BY position 1 is out of range \
                 (`*` has no positions)",
            ),
            (
                "SELECT service, count(*) AS n FROM logs GROUP BY service, n",
                "at offset 58 (line 1, column 59): GROUP BY cannot use the aggregate `count(*)`",
            ),
            (
                "SELECT service AS x, body AS x FROM logs GROUP BY x",
                "at offset 50 (line 1, column 51): `x` is the alias of several columns",
            ),
        ] {
            assert_eq!(message(sql), expected, "{sql}");
        }
    }

    #[test]
    fn messages_repeat_only_a_short_piece_of_the_query() {
        let long = "x".repeat(20_000);
        for sql in [
            format!("SELECT {long} FROM logs"),
            format!("SELECT \"{long}\" FROM logs"),
            format!("SELECT {long}(1) FROM logs"),
            format!("SELECT * FROM {long}.{long}"),
            format!("SELECT * FROM logs ORDER BY {long}"),
            format!("SELECT body AS {long} FROM logs WHERE {long} = 1"),
            format!("SELECT body AS {long}, service AS {long} FROM logs GROUP BY {long}"),
            format!("SELECT * FROM logs WHERE body = 'a' '{long}'"),
            format!("SELECT * FROM logs WHERE body = {}", "9".repeat(20_000)),
            format!("SELECT * FROM logs WHERE event_time > TIMESTAMP '{long}'"),
            format!("SELECT time_bucket(INTERVAL '{long}', event_time) FROM logs"),
            format!("SELECT time_bucket(INTERVAL '5 {long}', event_time) FROM logs"),
            format!("SELECT * FROM logs WHERE body IN (attributes['{long}'])"),
            format!("SELECT count(attributes['{long}']) AS n FROM logs GROUP BY n"),
        ] {
            let m = message(&sql);
            assert!(m.len() < 300, "{} bytes: {}", m.len(), &m[..300]);
            assert!(m.starts_with("at offset "), "{m}");
        }
    }

    #[test]
    fn function_names_for_messages_are_those_of_the_parser() {
        for f in FUNCTIONS {
            let m = message(&format!("SELECT {f}() FROM logs"));
            assert!(!m.contains("unknown function"), "{m}");
        }
    }

    #[test]
    fn group_by_names_select_items() {
        let q = |s: &str| p(s).unwrap().query;
        let written = q(
            "SELECT service AS s, body IS NULL AS empty, count(*) FROM logs \
                         GROUP BY service, body IS NULL",
        );
        for keys in [
            "1, 2",
            "s, empty",
            "service, 2",
            "\"s\", 2",
            "1, s, service, 2, 2",
        ] {
            let sql = format!(
                "SELECT service AS s, body IS NULL AS empty, count(*) FROM logs GROUP BY {keys}"
            );
            let mut got = q(&sql).group_by;
            got.dedup();
            assert_eq!(got, written.group_by, "{keys}");
        }
        // A column wins over an alias of the same name, as in ORDER BY.
        assert_eq!(
            q("SELECT body AS service FROM logs GROUP BY service").group_by,
            [Expr::Column(ColumnRef::Service)]
        );
        // Only a bare number is a position: these are constants, as before.
        for key in ["(1)", "-1", "'1'", "1.0"] {
            let keys = q(&format!("SELECT service FROM logs GROUP BY {key}")).group_by;
            assert!(matches!(keys[..], [Expr::Literal(_)]), "{key}: {keys:?}");
        }
        // Repeating a long key by its position does not repeat its text.
        let sql = format!(
            "SELECT attributes['{}'] FROM logs GROUP BY 1{}",
            "k".repeat(30_000),
            ", 1".repeat(9_000)
        );
        assert_eq!(q(&sql).group_by.len(), 1);
    }

    #[test]
    fn having_and_aliases() {
        let h = |s: &str| {
            let sql = format!(
                "SELECT service AS body, count(*) AS n FROM logs GROUP BY service HAVING {s}"
            );
            p(&sql).map(|s| s.query.having.unwrap())
        };
        let alias = |name: &str, i| Expr::Computed {
            name: name.into(),
            from: Slot::Item(i),
        };
        let Expr::Cmp(l, ..) = h("n > 5").unwrap() else {
            panic!()
        };
        assert_eq!(*l, alias("n", 1));
        // A column wins, and aggregates read columns only.
        assert!(
            matches!(h("body = 'a'").unwrap(), Expr::Cmp(l, ..) if *l == Expr::Column(ColumnRef::Body))
        );
        assert!(h("sum(n) > 5").is_err());
        assert!(h("N > 5")
            .unwrap_err()
            .to_string()
            .contains("column or alias"));
        // The order of the clauses.
        assert!(p("SELECT count(*) FROM logs HAVING count(*) > 1 WHERE body = 'a'").is_err());
        assert!(p("SELECT count(*) FROM logs ORDER BY 1 HAVING count(*) > 1").is_err());
    }

    #[test]
    fn between_is_two_comparisons() {
        let f = |s: &str| {
            let s = p(&format!("SELECT * FROM logs WHERE {s}")).unwrap();
            s.query.filter.unwrap()
        };
        for (short, long) in [
            (
                "severity_number BETWEEN 1 AND 5",
                "severity_number >= 1 AND severity_number <= 5",
            ),
            (
                "severity_number NOT BETWEEN 1 AND 5",
                "severity_number < 1 OR severity_number > 5",
            ),
            // The first AND belongs to BETWEEN, the next one does not.
            (
                "severity_number BETWEEN 1 AND 5 AND body = 'a' OR service = 'b'",
                "severity_number >= 1 AND severity_number <= 5 AND body = 'a' OR service = 'b'",
            ),
            (
                "body = 'a' AND severity_number between -1 and (5)",
                "body = 'a' AND (severity_number >= -1 AND severity_number <= 5)",
            ),
            (
                "NOT severity_number BETWEEN 1 AND 5 AND body = 'a'",
                "NOT (severity_number >= 1 AND severity_number <= 5) AND body = 'a'",
            ),
            (
                "5 BETWEEN severity_number AND (body BETWEEN 1 AND 2)",
                "5 >= severity_number AND 5 <= (body >= 1 AND body <= 2)",
            ),
        ] {
            assert_eq!(f(short), f(long), "{short}");
        }
        // The value is copied, so copies of copies are refused.
        let e = message("SELECT * FROM logs WHERE (body BETWEEN 1 AND 2) BETWEEN 3 AND 4");
        assert!(e.contains("cannot contain another BETWEEN"), "{e}");
    }

    #[test]
    fn words_that_became_keywords_still_work_as_aliases() {
        for w in ["distinct", "having", "between"] {
            let sql = format!("SELECT service AS {w} FROM logs ORDER BY {w} DESC");
            let q = p(&sql).unwrap().query;
            assert_eq!(q.order_by[0].key, OrderKey::Alias(w.into()));
            let sql = format!("SELECT service AS {w} FROM logs GROUP BY \"{w}\"");
            assert_eq!(p(&sql).unwrap().query.group_by.len(), 1);
            // Only ORDER BY took them before.
            let e = message(&format!("SELECT service AS {w} FROM logs GROUP BY {w}"));
            assert!(e.contains("expected an expression"), "{e}");
        }
        assert!(p("SELECT service FROM logs ORDER BY between").is_err());
    }

    #[test]
    fn enforces_limits() {
        let deep = format!(
            "SELECT * FROM logs WHERE {}service = 'a'{}",
            "(".repeat(100),
            ")".repeat(100)
        );
        assert!(p(&deep).is_err());
        let nots = format!(
            "SELECT * FROM logs WHERE {}service = 'a'",
            "NOT ".repeat(100)
        );
        assert!(p(&nots).is_err());
        let long = format!("SELECT * FROM logs WHERE body = '{}'", "x".repeat(70_000));
        assert!(p(&long).is_err());
    }

    #[test]
    fn intervals() {
        assert_eq!(parse_interval("5 minutes").unwrap(), 300 * NANOS_PER_SEC);
        assert_eq!(parse_interval("1h").unwrap(), 3600 * NANOS_PER_SEC);
        assert!(parse_interval("0 s").is_err());
        assert!(parse_interval("99999999999 days").is_err());
    }
}
