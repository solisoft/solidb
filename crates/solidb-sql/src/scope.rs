//! What the translator knows while it works: the tables in scope and the
//! variable of each, the groups after a `GROUP BY`, the names handed out,
//! and the text pieces it builds.

use crate::{err, DbResult};
use solidb_types::error::DbError;
use sqlparser::ast::{Expr, Ident, Query};
use sqlparser::dialect::Dialect;
use sqlparser::tokenizer::{Token, Tokenizer};
use std::collections::{HashMap, HashSet};

/// Words of SDBQL that cannot be a bare variable or field name.
const RESERVED: &[&str] = &[
    "FOR",
    "IN",
    "FILTER",
    "SORT",
    "ORDER",
    "LIMIT",
    "RETURN",
    "LET",
    "ASC",
    "DESC",
    "AND",
    "OR",
    "NOT",
    "LIKE",
    "TRUE",
    "FALSE",
    "NULL",
    "INSERT",
    "INTO",
    "UPDATE",
    "UPSERT",
    "WITH",
    "RECURSIVE",
    "REMOVE",
    "REPLACE",
    "OUTBOUND",
    "INBOUND",
    "ANY",
    "SHORTEST_PATH",
    "GRAPH",
    "TO",
    "OVER",
    "PARTITION",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "COLLECT",
    "AGGREGATE",
    "SATISFIES",
    "CREATE",
    "STREAM",
    "AS",
    "WINDOW",
    "TUMBLING",
    "SLIDING",
    "SIZE",
    "MATERIALIZED",
    "VIEW",
    "REFRESH",
    "JOIN",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "ON",
    "DISTINCT",
    "KEEP",
    "NEW",
    "OLD",
    "CURRENT",
    "OPTIONS",
    "QUALIFY",
    "SEARCH",
    "PRUNE",
    "ALL",
    "NONE",
    "EXPLAIN",
    "ROLLUP",
    "CUBE",
    "BY",
    "SAMPLE",
    "MATCH",
    "BETWEEN",
    "IS",
    "NULLS",
];

/// A name usable as is: letters, digits and `_`, not starting with a digit,
/// and not a word of SDBQL.
pub(crate) fn is_plain(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.iter().any(|w| w.eq_ignore_ascii_case(name))
}

/// Words of SDBQL that open a clause or an expression: before a
/// parenthesis too, they are not read as a function's name.
const NOT_FUNCTIONS: &[&str] = &[
    "AGGREGATE",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "CASE",
    "COLLECT",
    "CREATE",
    "DESC",
    "ELSE",
    "END",
    "FALSE",
    "FOR",
    "FULL",
    "GRAPH",
    "IN",
    "INBOUND",
    "INSERT",
    "INTO",
    "LET",
    "LIMIT",
    "MATERIALIZED",
    "NOT",
    "NULL",
    "ON",
    "OR",
    "ORDER",
    "OUTBOUND",
    "OUTER",
    "OVER",
    "RECURSIVE",
    "REFRESH",
    "REMOVE",
    "RETURN",
    "SATISFIES",
    "SHORTEST_PATH",
    "SIZE",
    "SLIDING",
    "SORT",
    "STREAM",
    "THEN",
    "TO",
    "TRUE",
    "TUMBLING",
    "UPDATE",
    "UPSERT",
    "VIEW",
    "WHEN",
    "WINDOW",
    "WITH",
];

/// Whether SDBQL reads `name(` as a call.
pub(crate) fn is_function_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !NOT_FUNCTIONS.iter().any(|w| w.eq_ignore_ascii_case(name))
}

/// A field, collection or variable name as SDBQL reads it: bare when it
/// can be, between backticks otherwise.
pub(crate) fn name_text(name: &str) -> DbResult<String> {
    if is_plain(name) {
        Ok(name.to_string())
    } else if name.contains('`') || name.is_empty() {
        Err(err(format!("the name '{name}' cannot be written in SDBQL")))
    } else {
        Ok(format!("`{name}`"))
    }
}

/// `.field`, or `.\`field\`` for a name that needs quoting.
pub(crate) fn field_access(name: &str) -> DbResult<String> {
    Ok(format!(".{}", name_text(name)?))
}

/// An object key: bare when it can be, quoted otherwise.
pub(crate) fn object_key(name: &str) -> String {
    if is_plain(name) {
        name.to_string()
    } else {
        string_literal(name)
    }
}

/// A string literal of SDBQL.
pub(crate) fn string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The number of each `?`, by its line and column.
pub(crate) type Placeholders = HashMap<(u64, u64), usize>;

/// The number each `?` placeholder gets, by where it is written (the
/// translation reads the clauses in another order than the text), and the
/// names written where a table goes (after FROM, JOIN, INTO, UPDATE, USING,
/// or a comma of a FROM list): no loop variable takes one of them, so a
/// variable never hides a collection read further on.
pub(crate) fn prescan(dialect: &dyn Dialect, sql: &str) -> DbResult<(Placeholders, Vec<String>)> {
    use sqlparser::keywords::Keyword;
    let tokens = Tokenizer::new(dialect, sql)
        .tokenize_with_location()
        .map_err(|e| DbError::ParseError(e.to_string()))?;
    let mut numbers = HashMap::new();
    let mut tables = Vec::new();
    // Depth of the FROM lists open, by parenthesis depth.
    let mut from_at: Vec<i32> = Vec::new();
    let mut depth = 0i32;
    let mut expect_table = false;
    for token in tokens {
        match &token.token {
            Token::Whitespace(_) => continue,
            Token::Placeholder(p) if p == "?" => {
                let at = (token.span.start.line, token.span.start.column);
                let n = numbers.len() + 1;
                numbers.insert(at, n);
            }
            Token::LParen => depth += 1,
            Token::RParen => {
                from_at.retain(|d| *d < depth);
                depth -= 1;
            }
            Token::Comma if from_at.last() == Some(&depth) => {
                expect_table = true;
                continue;
            }
            Token::Word(w) => {
                // Reserving a word that is not a table costs nothing.
                if expect_table {
                    tables.push(w.value.to_ascii_lowercase());
                }
                match w.keyword {
                    Keyword::FROM => {
                        from_at.retain(|d| *d < depth);
                        from_at.push(depth);
                        expect_table = true;
                        continue;
                    }
                    Keyword::JOIN | Keyword::INTO | Keyword::UPDATE | Keyword::USING => {
                        expect_table = true;
                        continue;
                    }
                    Keyword::WHERE
                    | Keyword::GROUP
                    | Keyword::HAVING
                    | Keyword::ORDER
                    | Keyword::LIMIT
                    | Keyword::UNION
                    | Keyword::EXCEPT
                    | Keyword::INTERSECT
                    | Keyword::SET
                    | Keyword::RETURNING => from_at.retain(|d| *d < depth),
                    _ => {}
                }
            }
            _ => {}
        }
        expect_table = false;
    }
    Ok((numbers, tables))
}

/// A translated expression.
#[derive(Clone, Debug)]
pub(crate) struct Tx {
    /// The SDBQL text. Anything made of several parts is in parentheses.
    pub s: String,
    /// Never null: a literal, a count, a comparison.
    pub nonnull: bool,
    /// Holds a subquery: not to be written twice.
    pub heavy: bool,
}

impl Tx {
    pub fn new(s: impl Into<String>) -> Self {
        Tx {
            s: s.into(),
            nonnull: false,
            heavy: false,
        }
    }
    pub fn nonnull(s: impl Into<String>) -> Self {
        Tx {
            s: s.into(),
            nonnull: true,
            heavy: false,
        }
    }
    /// The same flags as `self`, other text.
    pub fn with(&self, s: impl Into<String>) -> Self {
        Tx {
            s: s.into(),
            nonnull: self.nonnull,
            heavy: self.heavy,
        }
    }
    pub fn heavy(mut self, heavy: bool) -> Self {
        self.heavy |= heavy;
        self
    }
    /// Can be tested for null by writing it a second time.
    pub fn may_be_null(&self) -> bool {
        !self.nonnull && !self.heavy
    }
}

/// A table of the FROM clause, with the variable SDBQL loops over.
#[derive(Clone, Debug)]
pub(crate) struct Rel {
    /// The SQL name that qualifies its columns: the alias, or the table.
    pub name: String,
    pub var: String,
    /// Position in the FROM clause, for the order of `SELECT *`.
    pub order: usize,
}

/// One aggregate of a grouped block: the SQL call and what reads it after
/// the COLLECT.
#[derive(Clone, Debug)]
pub(crate) struct Agg {
    pub key: String,
    pub value: Tx,
}

/// A block after its COLLECT.
#[derive(Clone, Debug, Default)]
pub(crate) struct Group {
    /// Row-level text of each key, and its variable.
    pub keys: Vec<(String, String)>,
    pub aggs: Vec<Agg>,
    /// The COLLECT carries ROLLUP or CUBE: GROUPING() is SDBQL's.
    pub rolled: bool,
}

/// The tables of one SELECT (or one statement), innermost last.
#[derive(Clone, Debug, Default)]
pub(crate) struct Frame {
    pub rels: Vec<Rel>,
    pub group: Option<Group>,
    /// After a COLLECT, SDBQL forgets the variables declared before it,
    /// those of the enclosing queries included.
    pub collected: bool,
}

/// A query whose leading LETs can receive the subqueries that do not
/// depend on the row: they then run once, not once per row.
#[derive(Clone, Debug)]
pub(crate) struct Root {
    /// Index of the first frame of that query.
    pub base: usize,
    pub lets: Vec<String>,
    pub enabled: bool,
}

/// A subquery being translated: does it read a row of the queries around it?
#[derive(Clone, Debug)]
pub(crate) struct Tracker {
    pub base: usize,
    pub correlated: bool,
    /// The deepest point where a CTE it reads was declared.
    pub cte_depth: usize,
}

/// A common table expression in scope.
#[derive(Clone, Debug)]
pub(crate) struct Cte {
    pub name: String,
    pub var: String,
    pub query: Box<Query>,
    pub columns: Vec<String>,
    /// Index of the first frame of the query that declares it.
    pub base: usize,
    pub recursive: bool,
}

/// What a query is asked to return.
#[derive(Clone, Debug)]
pub(crate) enum Shape {
    /// Rows as objects, one field per column.
    Rows,
    /// The single column's value, not an object (`IN (SELECT …)`).
    Scalar,
    /// Objects with these field names, in the order of the columns
    /// (the other sides of a UNION, `INSERT … SELECT`, a CTE column list).
    Named(Vec<String>),
    /// Only whether there is a row (`EXISTS`).
    Exists,
}

/// Translated lines and the names of the columns they return, when known.
#[derive(Clone, Debug, Default)]
pub(crate) struct Block {
    pub lines: Vec<(usize, String)>,
    pub names: Option<Vec<String>>,
}

impl Block {
    pub fn push(&mut self, depth: usize, line: impl Into<String>) {
        self.lines.push((depth, line.into()));
    }
    /// One line per clause, indented.
    pub fn multiline(&self) -> String {
        self.lines
            .iter()
            .map(|(depth, line)| format!("{}{}", "  ".repeat(*depth), line))
            .collect::<Vec<_>>()
            .join("\n")
    }
    /// On one line, for a subquery inside an expression.
    pub fn inline(&self) -> String {
        let text = self
            .lines
            .iter()
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        // A SELECT without FROM has no source, and SDBQL reads `(RETURN 1)`
        // as an expression in parentheses, not as a subquery: one row to
        // read makes it one.
        match text.split(' ').next() {
            Some("RETURN" | "LIMIT" | "SORT") => format!("FOR _one IN [0] {text}"),
            _ => text,
        }
    }
}

/// Everything the translator carries from clause to clause.
#[derive(Clone)]
pub(crate) struct Translator {
    pub positional: HashMap<(u64, u64), usize>,
    pub frames: Vec<Frame>,
    pub trackers: Vec<Tracker>,
    pub roots: Vec<Root>,
    pub ctes: Vec<Cte>,
    pub used: HashSet<String>,
    /// Names written where a table goes: no variable takes one, but a CTE
    /// by that name, which hides the collection in SQL too.
    pub reserved: HashSet<String>,
    pub counter: usize,
    /// The columns of a grouped SELECT, which its HAVING may name.
    pub aliases: Vec<(String, Tx)>,
    /// The grouping set being translated (ROLLUP, CUBE, GROUPING SETS),
    /// and the keys of the other sets.
    pub grouping: Option<(Vec<Expr>, Vec<Expr>)>,
}

impl Translator {
    pub fn new(positional: HashMap<(u64, u64), usize>) -> Self {
        Translator {
            positional,
            frames: Vec::new(),
            trackers: Vec::new(),
            roots: Vec::new(),
            ctes: Vec::new(),
            used: HashSet::new(),
            reserved: HashSet::new(),
            counter: 0,
            aliases: Vec::new(),
            grouping: None,
        }
    }

    /// A variable name no other part of the statement uses, close to `base`.
    pub fn fresh_var(&mut self, base: &str) -> String {
        let base = if is_plain(base) && !base.starts_with('_') {
            base.to_string()
        } else {
            let cleaned: String = base
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if is_plain(&cleaned) && !cleaned.starts_with('_') {
                cleaned
            } else {
                "t".to_string()
            }
        };
        let mut name = base.clone();
        let mut n = 1;
        while self.used.contains(&name.to_ascii_lowercase())
            || self.reserved.contains(&name.to_ascii_lowercase())
        {
            n += 1;
            name = format!("{base}{n}");
        }
        self.used.insert(name.to_ascii_lowercase());
        name
    }

    /// A hidden variable: `_m1`, `_a2`…
    pub fn hidden(&mut self, prefix: &str) -> String {
        loop {
            self.counter += 1;
            let name = format!("_{prefix}{}", self.counter);
            if self.used.insert(name.to_ascii_lowercase()) {
                return name;
            }
        }
    }

    pub fn top(&mut self) -> DbResult<&mut Frame> {
        self.frames
            .last_mut()
            .ok_or_else(|| err("internal: no table scope"))
    }

    /// Are the leading LETs of the query whose frames start at `base`
    /// still readable here?
    pub fn preamble_visible(&self, base: usize) -> bool {
        !self.frames.iter().skip(base).any(|frame| frame.collected)
    }

    /// Notes that the frame at `index` was read: every subquery being
    /// translated inside it is then correlated.
    pub fn note_frame_read(&mut self, index: usize) {
        for tracker in &mut self.trackers {
            if tracker.base > index {
                tracker.correlated = true;
            }
        }
    }

    /// Resolves a column reference: `name`, `t.name`, `t.a.b`, `a.b`.
    pub fn column(&mut self, ids: &[Ident]) -> DbResult<Tx> {
        let Some(first) = ids.first() else {
            return Err(err("internal: empty column name"));
        };
        // In HAVING, a column of the SELECT by its alias.
        if ids.len() == 1 {
            if let Some((_, tx)) = self
                .aliases
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&first.value))
            {
                return Ok(tx.clone());
            }
        }
        // A qualifier: the alias or the table of a FROM item, innermost first.
        if ids.len() > 1 {
            for index in (0..self.frames.len()).rev() {
                if let Some(rel) = self.frames[index]
                    .rels
                    .iter()
                    .find(|rel| rel.name.eq_ignore_ascii_case(&first.value))
                {
                    let var = rel.var.clone();
                    return self.read_path(index, &var, &ids[1..]);
                }
            }
        }
        // The whole row of a table named alone (`SELECT u FROM users u`).
        if ids.len() == 1 {
            if let Some(index) = self.frames.iter().rposition(|f| !f.rels.is_empty()) {
                if let Some(rel) = self.frames[index]
                    .rels
                    .iter()
                    .find(|rel| rel.name.eq_ignore_ascii_case(&first.value))
                {
                    let var = rel.var.clone();
                    return self.read_path(index, &var, &[]);
                }
            }
        }
        // A column of the innermost FROM: it must have a single table.
        let Some(index) = self.frames.iter().rposition(|f| !f.rels.is_empty()) else {
            return Err(err(format!(
                "column `{}` has no table to come from: the query has no FROM",
                join_idents(ids)
            )));
        };
        let rels = &self.frames[index].rels;
        if rels.len() > 1 {
            let names: Vec<&str> = rels.iter().map(|r| r.name.as_str()).collect();
            return Err(err(format!(
                "column `{}` is ambiguous: the query reads several tables ({}). \
                 Documents have no fixed columns, so name the table: {}",
                join_idents(ids),
                names.join(", "),
                names
                    .iter()
                    .map(|n| format!("{n}.{}", join_idents(ids)))
                    .collect::<Vec<_>>()
                    .join(" or ")
            )));
        }
        let var = rels[0].var.clone();
        self.read_path(index, &var, ids)
    }

    /// `var.a.b` read from the frame at `index`; after a GROUP BY only a
    /// grouping key, or a field of one, can be read.
    fn read_path(&mut self, index: usize, var: &str, path: &[Ident]) -> DbResult<Tx> {
        self.note_frame_read(index);
        let mut text = var.to_string();
        for part in path {
            text.push_str(&field_access(&part.value)?);
        }
        if let Some(group) = &self.frames[index].group {
            return group_key(group, &text).ok_or_else(|| {
                err(format!(
                    "column `{}` must be in GROUP BY or inside an aggregate function",
                    sql_path(path, var)
                ))
            });
        }
        Ok(Tx::new(text))
    }

    /// Runs `f` and puts everything back as it was: to try a translation
    /// whose text is only compared.
    pub fn trial<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = self.clone();
        let out = f(self);
        *self = saved;
        out
    }
}

/// The key variable holding `text`, or a field of one.
pub(crate) fn group_key(group: &Group, text: &str) -> Option<Tx> {
    for (key_text, var) in &group.keys {
        // A key of another grouping set: null, and so is any field of it.
        if var == "null"
            && (key_text == text
                || text.starts_with(&format!("{key_text}."))
                || text.starts_with(&format!("{key_text}[")))
        {
            return Some(Tx::new("null"));
        }
        if key_text == text {
            return Some(Tx::new(var.clone()));
        }
        if let Some(rest) = text.strip_prefix(key_text.as_str()) {
            if rest.starts_with('.') || rest.starts_with('[') {
                return Some(Tx::new(format!("{var}{rest}")));
            }
        }
    }
    None
}

fn join_idents(ids: &[Ident]) -> String {
    ids.iter()
        .map(|i| i.value.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn sql_path(path: &[Ident], var: &str) -> String {
    if path.is_empty() {
        var.to_string()
    } else {
        join_idents(path)
    }
}
