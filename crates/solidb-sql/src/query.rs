//! Queries: WITH, SELECT, the FROM clause and its joins, GROUP BY,
//! ORDER BY, LIMIT, DISTINCT, and UNION / INTERSECT / EXCEPT.

use crate::functions::{has_aggregate, has_window};
use crate::scope::{name_text, object_key, Block, Cte, Frame, Group, Rel, Root, Shape, Tx};
use crate::{err, unsupported, DbResult, Translator};
use sqlparser::ast::{
    Distinct, Expr, GroupByExpr, Join, JoinConstraint, JoinOperator, LimitClause, OrderByExpr,
    OrderByKind, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator,
    SetQuantifier, TableFactor, TableWithJoins, Value, Values,
};

/// The rows to skip and to keep.
#[derive(Default)]
pub(crate) struct Limit {
    count: Option<Tx>,
    offset: Option<Tx>,
}

impl Limit {
    fn is_some(&self) -> bool {
        self.count.is_some() || self.offset.is_some()
    }
    fn line(&self) -> Option<String> {
        match (&self.offset, &self.count) {
            (None, None) => None,
            (None, Some(n)) => Some(format!("LIMIT {}", n.s)),
            (Some(o), Some(n)) => Some(format!("LIMIT {}, {}", o.s, n.s)),
            // OFFSET alone: everything after it.
            (Some(o), None) => Some(format!("LIMIT {}, 9007199254740991", o.s)),
        }
    }
}

/// One SELECT item, before translation.
pub(crate) struct Item<'a> {
    expr: Option<&'a Expr>,
    alias: Option<String>,
    /// `*` (None) or `t.*` (Some("t")).
    wildcard: Option<Option<String>>,
}

/// The value a SELECT returns.
pub(crate) enum Projection {
    /// One field per column.
    Fields(Vec<(String, Tx)>),
    /// A whole value: a document, or documents merged.
    Whole(String),
}

/// Delimiters in generated strings and quoted identifiers are data.
fn unquoted(s: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    s.bytes().enumerate().filter(move |&(_, c)| {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            return false;
        }
        match c {
            b'"' | b'\'' | b'`' => quote = Some(c),
            _ => return true,
        }
        false
    })
}

/// A flat SQL chain can expand to nested calls in SDBQL. The target parser
/// spends two of its 64 levels on the query and its outer expression, then
/// one on each delimiter, each unary operator (`NOT`, `-`, `~`) and each
/// subquery inside another.
pub(super) fn check_nesting(s: &str) -> DbResult<()> {
    const MAX_LEVELS: usize = 64 - 2;
    let bytes = s.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    // What each open delimiter took, with the unary operators before it.
    let mut open: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    // Unary operators whose operand is being read.
    let mut unary = 0usize;
    for (i, c) in unquoted(s) {
        let word = if is_word(c) && (i == 0 || !is_word(bytes[i - 1])) {
            let len = bytes[i..].iter().take_while(|b| is_word(**b)).count();
            &s[i..i + len]
        } else {
            ""
        };
        match (c, word) {
            (_, "NOT") | (b'~', _) => unary += 1,
            (b'-', _) if !ends_operand(&s[..i]) => unary += 1,
            (_, "AND" | "OR") | (b',' | b'?' | b':' | b'\n', _) => unary = 0,
            (_, "FOR" | "LET" | "RETURN") if s[..i].trim_end().ends_with('(') => {
                depth += 1;
                if let Some(cost) = open.last_mut() {
                    *cost += 1;
                }
            }
            (b'(' | b'[' | b'{', _) => {
                open.push(1 + unary);
                depth += 1 + unary;
                unary = 0;
            }
            (b')' | b']' | b'}', _) => {
                depth -= open.pop().unwrap_or(0).min(depth);
                unary = 0;
            }
            _ => {}
        }
        if depth + unary > MAX_LEVELS {
            return Err(err("translated expression exceeds the SDBQL nesting limit"));
        }
    }
    Ok(())
}

/// Whether a `-` written after `before` subtracts from what it ends with,
/// rather than negates what follows.
fn ends_operand(before: &str) -> bool {
    let before = before.trim_end();
    let word = before
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    match word {
        "" => before.ends_with([')', ']', '}', '"', '\'', '`']),
        "AND" | "OR" | "NOT" | "IN" | "LIKE" | "RETURN" | "FILTER" | "SORT" | "LIMIT" => false,
        _ => true,
    }
}

/// `(a AND b)` → `a AND b`, when the outer parentheses enclose it all.
pub(crate) fn strip_parens(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'(') || bytes.last() != Some(&b')') {
        return s;
    }
    let mut depth = 0i32;
    for (i, c) in unquoted(s) {
        match c {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 && i != bytes.len() - 1 {
                    return s;
                }
            }
            _ => {}
        }
    }
    &s[1..s.len() - 1]
}

/// The column name SQL gives an expression without an alias.
fn default_name(e: &Expr) -> String {
    match e {
        Expr::Identifier(id) => id.value.trim_start_matches('@').to_string(),
        Expr::CompoundIdentifier(ids) => ids.last().map(|i| i.value.clone()).unwrap_or_default(),
        Expr::CompoundFieldAccess { root, access_chain } => match access_chain.last() {
            Some(sqlparser::ast::AccessExpr::Dot(Expr::Identifier(id))) => id.value.clone(),
            _ => default_name(root),
        },
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => default_name(inner),
        Expr::Function(f) => crate::functions::function_name(f).to_ascii_lowercase(),
        Expr::Case { .. } => "case".into(),
        Expr::Extract { .. } => "extract".into(),
        Expr::Substring { .. } => "substring".into(),
        Expr::Position { .. } => "position".into(),
        Expr::Trim { .. } => "trim".into(),
        Expr::Ceil { .. } => "ceil".into(),
        Expr::Floor { .. } => "floor".into(),
        Expr::Exists { .. } => "exists".into(),
        _ => "?column?".into(),
    }
}

/// Names made unique: a second `name` becomes `name_2`.
fn dedupe(names: &mut [String]) {
    let mut seen: Vec<String> = Vec::new();
    for name in names.iter_mut() {
        let mut candidate = name.clone();
        let mut n = 1;
        while seen.contains(&candidate) {
            n += 1;
            candidate = format!("{name}_{n}");
        }
        seen.push(candidate.clone());
        *name = candidate;
    }
}

fn number_literal(e: &Expr) -> Option<i64> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(n, _) => n.parse().ok(),
            _ => None,
        },
        _ => None,
    }
}

impl Translator {
    /// A SELECT (or UNION…) that is the whole statement.
    pub fn top_query(&mut self, q: &Query) -> DbResult<String> {
        let block = self.rooted(0, |t| t.query(q, Shape::Rows, true))?;
        Ok(block.multiline())
    }

    /// Translates with a new place for hoisted subqueries, and puts them
    /// after the block's WITH / CTE lines.
    pub fn rooted(
        &mut self,
        base: usize,
        f: impl FnOnce(&mut Self) -> DbResult<(Block, usize)>,
    ) -> DbResult<Block> {
        self.roots.push(Root {
            base,
            lets: Vec::new(),
            enabled: true,
        });
        let out = f(self);
        let root = self.roots.pop();
        let (mut block, at) = out?;
        if let Some(root) = root {
            let lets: Vec<(usize, String)> = root.lets.into_iter().map(|l| (0, l)).collect();
            block.lines.splice(at..at, lets);
        }
        Ok(block)
    }

    /// A query: its WITH, its body, its ORDER BY and LIMIT. Returns the
    /// block and the line where hoisted LETs may go.
    pub fn query(&mut self, q: &Query, shape: Shape, top: bool) -> DbResult<(Block, usize)> {
        if !q.locks.is_empty()
            || q.for_clause.is_some()
            || q.settings.is_some()
            || q.format_clause.is_some()
            || !q.pipe_operators.is_empty()
        {
            return Err(unsupported(format!(
                "`{q}`: FOR UPDATE, SETTINGS, FORMAT and pipes"
            )));
        }
        let cte_mark = self.ctes.len();
        let mut block = Block::default();
        if let Some(with) = &q.with {
            if with.recursive && !top {
                return Err(err(
                    "WITH RECURSIVE is translated only at the start of the statement, \
                     not inside a subquery",
                ));
            }
            let mut parts = Vec::new();
            for cte in &with.cte_tables {
                if cte.from.is_some() {
                    return Err(unsupported(format!("`{}` in a CTE", cte.alias)));
                }
                let name = cte.alias.name.value.clone();
                let columns: Vec<String> = cte
                    .alias
                    .columns
                    .iter()
                    .map(|c| c.name.value.clone())
                    .collect();
                self.reserved.remove(&name.to_ascii_lowercase());
                let var = self.fresh_var(&name);
                let base = self.frames.len();
                let entry = Cte {
                    name: name.clone(),
                    var: var.clone(),
                    query: cte.query.clone(),
                    columns: columns.clone(),
                    base,
                    recursive: with.recursive,
                };
                if with.recursive {
                    self.ctes.push(entry.clone());
                }
                let shape = if columns.is_empty() {
                    Shape::Rows
                } else {
                    Shape::Named(columns)
                };
                let body = self.rooted(base, |t| t.query(&cte.query, shape, false))?;
                if !with.recursive {
                    self.ctes.push(entry);
                }
                if top {
                    parts.push(format!("{var} AS ({})", body.inline()));
                } else {
                    block.push(0, format!("LET {var} = ({})", body.inline()));
                }
            }
            if top {
                let recursive = if with.recursive { "RECURSIVE " } else { "" };
                block.push(0, format!("WITH {recursive}{}", parts.join(", ")));
            }
        }
        let at = block.lines.len();
        let limit = self.limit(q)?;
        let order: &[OrderByExpr] = match &q.order_by {
            None => &[],
            Some(o) => match &o.kind {
                OrderByKind::Expressions(items) => items,
                OrderByKind::All(_) => return Err(unsupported("ORDER BY ALL")),
            },
        };
        let body = self.body(&q.body, order, &limit, &shape);
        self.ctes.truncate(cte_mark);
        let body = body?;
        block.lines.extend(body.lines);
        block.names = body.names;
        Ok((block, at))
    }

    fn limit(&mut self, q: &Query) -> DbResult<Limit> {
        let mut out = Limit::default();
        match &q.limit_clause {
            None => {}
            Some(LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) => {
                if !limit_by.is_empty() {
                    return Err(unsupported("LIMIT … BY"));
                }
                if let Some(l) = limit {
                    out.count = self.limit_value(l)?;
                }
                if let Some(o) = offset {
                    out.offset = self.limit_value(&o.value)?;
                }
            }
            Some(LimitClause::OffsetCommaLimit { offset, limit }) => {
                out.offset = self.limit_value(offset)?;
                out.count = self.limit_value(limit)?;
            }
        }
        if let Some(fetch) = &q.fetch {
            if fetch.with_ties || fetch.percent {
                return Err(unsupported("FETCH … WITH TIES / PERCENT"));
            }
            out.count = match &fetch.quantity {
                Some(n) => self.limit_value(n)?,
                None => Some(Tx::nonnull("1")),
            };
        }
        Ok(out)
    }

    /// A row count: a whole number or a parameter. `LIMIT ALL` is none.
    fn limit_value(&mut self, e: &Expr) -> DbResult<Option<Tx>> {
        if let Expr::Value(v) = e {
            match &v.value {
                Value::Null => return Ok(None),
                Value::Number(n, _) => {
                    let ok = n.parse::<u64>().is_ok();
                    if !ok {
                        return Err(err(format!(
                            "LIMIT and OFFSET take a whole number, not {n}"
                        )));
                    }
                    return Ok(Some(Tx::nonnull(n.clone())));
                }
                _ => {}
            }
        }
        if matches!(e, Expr::Identifier(id) if id.value.eq_ignore_ascii_case("ALL")) {
            return Ok(None);
        }
        let tx = self.expr(e)?;
        if !tx.s.starts_with('@') {
            return Err(err(format!(
                "LIMIT and OFFSET take a number or a parameter, not `{e}`"
            )));
        }
        Ok(Some(tx))
    }

    fn body(
        &mut self,
        body: &SetExpr,
        order: &[OrderByExpr],
        limit: &Limit,
        shape: &Shape,
    ) -> DbResult<Block> {
        match body {
            SetExpr::Select(sel) => self.select(sel, order, limit, shape),
            SetExpr::Query(q) => {
                let (inner, _) = self.query(q, shape.clone(), false)?;
                if order.is_empty() && !limit.is_some() {
                    Ok(inner)
                } else {
                    self.sorted_wrap(inner, order, limit, shape)
                }
            }
            SetExpr::SetOperation {
                left,
                op,
                set_quantifier,
                right,
            } => {
                let block = self.set_operation(left, op, set_quantifier, right, shape)?;
                if order.is_empty() && !limit.is_some() {
                    Ok(block)
                } else {
                    self.sorted_wrap(block, order, limit, shape)
                }
            }
            SetExpr::Values(values) => {
                let block = self.values(values, shape)?;
                if order.is_empty() && !limit.is_some() {
                    Ok(block)
                } else {
                    self.sorted_wrap(block, order, limit, shape)
                }
            }
            other => Err(unsupported(format!("`{other}` as a query"))),
        }
    }

    /// `FOR r IN (block) SORT … LIMIT … RETURN r`: ORDER BY and LIMIT over
    /// rows already made, read by their column names.
    fn sorted_wrap(
        &mut self,
        inner: Block,
        order: &[OrderByExpr],
        limit: &Limit,
        shape: &Shape,
    ) -> DbResult<Block> {
        let r = self.hidden("r");
        let names = inner.names.clone();
        let mut block = Block {
            lines: vec![(0, format!("FOR {r} IN ({})", inner.inline()))],
            names: names.clone(),
        };
        if !order.is_empty() {
            let scalar = matches!(shape, Shape::Scalar);
            let keys = self.sort_keys(order, &mut |_, e| {
                if scalar {
                    return Ok(Tx::new(r.clone()));
                }
                let column = match (e, &names) {
                    (Expr::Value(_), Some(names)) => number_literal(e)
                        .and_then(|n| usize::try_from(n - 1).ok())
                        .and_then(|i| names.get(i).cloned()),
                    (Expr::Identifier(id), _) => Some(id.value.clone()),
                    (Expr::CompoundIdentifier(ids), _) => ids.last().map(|i| i.value.clone()),
                    _ => None,
                };
                match column {
                    Some(c) => Ok(Tx::new(format!("{r}{}", crate::scope::field_access(&c)?))),
                    None => Err(err(format!(
                        "ORDER BY `{e}`: after UNION or in a parenthesized query, sort by a \
                         column name or position"
                    ))),
                }
            })?;
            block.push(1, format!("SORT {}", keys.join(", ")));
        }
        if let Some(line) = limit.line() {
            block.push(1, line);
        }
        block.push(1, format!("RETURN {r}"));
        Ok(block)
    }

    fn set_operation(
        &mut self,
        left: &SetExpr,
        op: &SetOperator,
        quantifier: &SetQuantifier,
        right: &SetExpr,
        shape: &Shape,
    ) -> DbResult<Block> {
        let word = match (op, quantifier) {
            (SetOperator::Union, SetQuantifier::All) => "UNION ALL",
            (SetOperator::Union, SetQuantifier::Distinct | SetQuantifier::None) => "UNION",
            (SetOperator::Intersect, SetQuantifier::Distinct | SetQuantifier::None) => "INTERSECT",
            (
                SetOperator::Except | SetOperator::Minus,
                SetQuantifier::Distinct | SetQuantifier::None,
            ) => "EXCEPT",
            _ => return Err(unsupported(format!("{op} {quantifier}"))),
        };
        let side_shape = match shape {
            Shape::Exists => Shape::Rows,
            other => other.clone(),
        };
        // A LET before the second block of a set operation is not seen by
        // it: nothing is hoisted out of the sides.
        self.roots.push(Root {
            base: self.frames.len(),
            lets: Vec::new(),
            enabled: false,
        });
        let out = (|| {
            let l = self.set_side(left, &side_shape)?;
            let right_shape = match (&side_shape, &l.names) {
                (Shape::Scalar, _) => Shape::Scalar,
                (_, Some(names)) => Shape::Named(names.clone()),
                (other, None) => other.clone(),
            };
            let r = self.set_side(right, &right_shape)?;
            Ok::<_, solidb_types::error::DbError>((l, r))
        })();
        self.roots.pop();
        let (l, r) = out?;
        let mut block = Block {
            lines: l.lines,
            names: l.names,
        };
        block.push(0, word);
        block.lines.extend(r.lines);
        Ok(block)
    }

    fn set_side(&mut self, side: &SetExpr, shape: &Shape) -> DbResult<Block> {
        let block = self.body(side, &[], &Limit::default(), shape)?;
        if matches!(side, SetExpr::SetOperation { .. }) {
            let r = self.hidden("r");
            return Ok(Block {
                lines: vec![(0, format!("FOR {r} IN ({}) RETURN {r}", block.inline()))],
                names: block.names,
            });
        }
        Ok(block)
    }

    /// `VALUES (1, 'a'), (2, 'b')` as rows: column1, column2…
    fn values(&mut self, values: &Values, shape: &Shape) -> DbResult<Block> {
        self.frames.push(Frame::default());
        let out = self.values_inner(values, shape);
        self.frames.pop();
        out
    }

    fn values_inner(&mut self, values: &Values, shape: &Shape) -> DbResult<Block> {
        let width = values.rows.first().map(|r| r.content.len()).unwrap_or(0);
        let names: Vec<String> = match shape {
            Shape::Named(names) => names.clone(),
            _ => (1..=width).map(|i| format!("column{i}")).collect(),
        };
        let mut rows = Vec::new();
        for row in &values.rows {
            if row.content.len() != names.len() {
                return Err(err(format!(
                    "a VALUES row has {} values where {} are expected",
                    row.content.len(),
                    names.len()
                )));
            }
            let mut fields = Vec::new();
            for (name, e) in names.iter().zip(&row.content) {
                fields.push((name, self.expr(e)?.s));
            }
            rows.push(match shape {
                Shape::Scalar => fields
                    .first()
                    .map(|(_, v)| v.clone())
                    .ok_or_else(|| err("an empty VALUES row"))?,
                _ => format!(
                    "{{ {} }}",
                    fields
                        .iter()
                        .map(|(k, v)| format!("{}: {v}", object_key(k)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
        let v = self.hidden("v");
        let mut block = Block::default();
        block.push(0, format!("FOR {v} IN [{}]", rows.join(", ")));
        block.push(1, format!("RETURN {v}"));
        block.names = Some(names);
        Ok(block)
    }

    fn select(
        &mut self,
        sel: &Select,
        order: &[OrderByExpr],
        limit: &Limit,
        shape: &Shape,
    ) -> DbResult<Block> {
        if sel.top.is_some()
            || sel.into.is_some()
            || !sel.lateral_views.is_empty()
            || sel.prewhere.is_some()
            || !sel.connect_by.is_empty()
            || !sel.cluster_by.is_empty()
            || !sel.distribute_by.is_empty()
            || !sel.sort_by.is_empty()
            || !sel.named_window.is_empty()
            || sel.qualify.is_some()
            || sel.value_table_mode.is_some()
            || sel.exclude.is_some()
        {
            return Err(unsupported(format!(
                "`{sel}`: TOP, INTO, QUALIFY, WINDOW, EXCLUDE and dialect clauses"
            )));
        }
        if native_rollup(&sel.group_by).is_none() {
            if let Some((sets, all)) = grouping_sets(&sel.group_by)? {
                return self.grouping_union(sel, &sets, &all, order, limit, shape);
            }
        }
        self.frames.push(Frame::default());
        let out = self.select_inner(sel, order, limit, shape);
        self.frames.pop();
        out
    }

    /// ROLLUP, CUBE, GROUPING SETS: one grouped query per set of keys, the
    /// keys of the other sets null, gathered by UNION ALL; ORDER BY and
    /// LIMIT apply to the whole.
    fn grouping_union(
        &mut self,
        sel: &Select,
        sets: &[Vec<Expr>],
        all: &[Expr],
        order: &[OrderByExpr],
        limit: &Limit,
        shape: &Shape,
    ) -> DbResult<Block> {
        self.roots.push(Root {
            base: self.frames.len(),
            lets: Vec::new(),
            enabled: false,
        });
        let out = (|| {
            let mut block = Block::default();
            for set in sets {
                let texts: Vec<String> = set.iter().map(|e| e.to_string()).collect();
                let absent: Vec<Expr> = all
                    .iter()
                    .filter(|e| !texts.contains(&e.to_string()))
                    .cloned()
                    .collect();
                let side_shape = match (&block.names, shape) {
                    (_, Shape::Scalar) => Shape::Scalar,
                    (Some(names), _) => Shape::Named(names.clone()),
                    (None, Shape::Exists) => Shape::Rows,
                    (None, other) => other.clone(),
                };
                self.grouping = Some((set.clone(), absent));
                self.frames.push(Frame::default());
                let side = self.select_inner(sel, &[], &Limit::default(), &side_shape);
                self.frames.pop();
                self.grouping = None;
                let side = side?;
                if block.lines.is_empty() {
                    block.names = side.names;
                } else {
                    block.push(0, "UNION ALL");
                }
                block.lines.extend(side.lines);
            }
            Ok::<_, solidb_types::error::DbError>(block)
        })();
        self.roots.pop();
        let block = out?;
        if order.is_empty() && !limit.is_some() {
            Ok(block)
        } else {
            self.sorted_wrap(block, order, limit, shape)
        }
    }

    fn select_inner(
        &mut self,
        sel: &Select,
        order: &[OrderByExpr],
        limit: &Limit,
        shape: &Shape,
    ) -> DbResult<Block> {
        let mut b = Block::default();
        let mut depth = 0usize;
        let only = sel.from.len() == 1;
        for item in &sel.from {
            self.read_from_item(item, only, true, &mut b, &mut depth)?;
        }
        if let Some(w) = &sel.selection {
            if has_aggregate(w) {
                return Err(err(
                    "an aggregate cannot be used in WHERE: filter the groups with HAVING",
                ));
            }
            if has_window(w) {
                return Err(err(
                    "a window function cannot be used in WHERE: compute it in a subquery \
                     and filter the outer query",
                ));
            }
            if sel.from.is_empty() {
                return Err(unsupported("WHERE without FROM"));
            }
            let c = self.cond(w, false)?;
            b.push(depth, format!("FILTER {}", strip_parens(&c.s)));
        }

        let items = self.items(&sel.projection)?;
        // One grouping set of ROLLUP, CUBE or GROUPING SETS, and the keys
        // of the others.
        let grouping = self.grouping.take();
        let rolled = native_rollup(&sel.group_by);
        let (group_exprs, absent): (Vec<&Expr>, Vec<Expr>) = match (&grouping, &rolled) {
            (Some((set, absent)), _) => (set.iter().collect(), absent.clone()),
            (None, Some((_, keys))) => (keys.clone(), Vec::new()),
            (None, None) => match &sel.group_by {
                GroupByExpr::Expressions(exprs, _) => (exprs.iter().collect(), Vec::new()),
                GroupByExpr::All(_) => return Err(unsupported("GROUP BY ALL")),
            },
        };
        let rolled = rolled.map(|(kind, _)| kind);
        let grouped = grouping.is_some()
            || !group_exprs.is_empty()
            || sel.having.is_some()
            || items.iter().any(|i| i.expr.is_some_and(has_aggregate))
            || order.iter().any(|o| has_aggregate(&o.expr));
        if grouped {
            if sel.from.is_empty() {
                return Err(unsupported("an aggregate without FROM"));
            }
            if items.iter().any(|i| i.wildcard.is_some()) {
                return Err(err(
                    "SELECT * cannot be grouped: name the columns, each one in GROUP BY \
                     or inside an aggregate",
                ));
            }
            self.group(
                (&group_exprs, &absent, rolled),
                &items,
                sel.having.as_ref(),
                order,
                &mut b,
                depth,
            )?;
        }

        let distinct = matches!(sel.distinct, Some(Distinct::Distinct));
        // DISTINCT ON (k): the first row of each k, in the ORDER BY order.
        let distinct_on = match &sel.distinct {
            Some(Distinct::On(exprs)) => {
                let mut parts = Vec::new();
                for e in exprs {
                    parts.push(self.expr(e)?.s);
                }
                Some(parts.join(", "))
            }
            _ => None,
        };

        // The returned value.
        let exists = matches!(shape, Shape::Exists);
        let mut projection = if exists {
            Projection::Whole("1".into())
        } else {
            self.project(&items, shape)?
        };
        if grouped {
            // HAVING may name a column of the SELECT by its alias.
            self.aliases = match &projection {
                Projection::Fields(fields) => fields.clone(),
                Projection::Whole(_) => Vec::new(),
            };
            let having = sel.having.as_ref().map(|h| self.cond(h, false)).transpose();
            self.aliases.clear();
            if let Some(c) = having? {
                b.push(depth, format!("FILTER {}", strip_parens(&c.s)));
            }
        }

        // Window functions are computed in LETs, before SORT and LIMIT: SQL
        // computes them on every row, and SDBQL ignores one written in SORT.
        if let Projection::Fields(fields) = &mut projection {
            for (_, tx) in fields.iter_mut() {
                if tx.s.contains(" OVER (") {
                    let w = self.hidden("w");
                    b.push(depth, format!("LET {w} = {}", tx.s));
                    *tx = Tx::new(w);
                }
            }
        }

        // ORDER BY: a column of the result by its name or position, or any
        // expression on the rows (or on the groups).
        if !order.is_empty() && !exists {
            let mut values = Vec::new();
            for item in order {
                let e = &item.expr;
                let picked = match (&projection, number_literal(e), e) {
                    (Projection::Fields(fields), Some(n), _) => {
                        let i = usize::try_from(n - 1)
                            .ok()
                            .filter(|i| *i < fields.len())
                            .ok_or_else(|| {
                                err(format!(
                                    "ORDER BY {n}: the SELECT has {} columns",
                                    fields.len()
                                ))
                            })?;
                        Some(fields[i].1.clone())
                    }
                    (Projection::Whole(_), Some(n), _) => {
                        return Err(err(format!(
                            "ORDER BY {n}: a position needs named columns, not SELECT *"
                        )))
                    }
                    (Projection::Fields(fields), None, Expr::Identifier(id)) => fields
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case(&id.value))
                        .map(|(_, tx)| tx.clone()),
                    _ => None,
                };
                let mut tx = match picked {
                    Some(tx) => tx,
                    None => self.expr(e)?,
                };
                if tx.s.contains(" OVER (") {
                    let w = self.hidden("w");
                    b.push(depth, format!("LET {w} = {}", tx.s));
                    tx = Tx::new(w);
                }
                values.push(tx);
            }
            let keys = crate::functions::sort_text(order, &values)?;
            if let Some(on) = &distinct_on {
                b.push(
                    depth,
                    format!(
                        "QUALIFY ROW_NUMBER() OVER (PARTITION BY {on} ORDER BY {}) == 1",
                        keys.join(", ")
                    ),
                );
            }
            b.push(depth, format!("SORT {}", keys.join(", ")));
        } else if let Some(on) = &distinct_on {
            b.push(
                depth,
                format!("QUALIFY ROW_NUMBER() OVER (PARTITION BY {on}) == 1"),
            );
        }

        let names = match &projection {
            Projection::Fields(fields) if !matches!(shape, Shape::Scalar) => {
                Some(fields.iter().map(|(n, _)| n.clone()).collect())
            }
            _ => None,
        };
        let value = match (&projection, shape) {
            (Projection::Whole(v), _) => v.clone(),
            (Projection::Fields(fields), Shape::Scalar) => match fields.as_slice() {
                [(_, tx)] => tx.s.clone(),
                _ => {
                    return Err(err(format!(
                        "a subquery used as a value returns one column, this one returns {}",
                        fields.len()
                    )))
                }
            },
            (Projection::Fields(fields), _) => format!(
                "{{ {} }}",
                fields
                    .iter()
                    .map(|(name, tx)| format!("{}: {}", object_key(name), tx.s))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let mut limit_line = limit.line();
        if exists && limit_line.is_none() {
            limit_line = Some("LIMIT 1".into());
        }
        if distinct && limit_line.is_some() {
            // LIMIT counts the distinct rows: the DISTINCT goes inside.
            b.push(depth, format!("RETURN DISTINCT {value}"));
            let r = self.hidden("r");
            let mut outer = Block {
                lines: vec![(0, format!("FOR {r} IN ({})", b.inline()))],
                names,
            };
            if let Some(line) = limit_line {
                outer.push(1, line);
            }
            outer.push(1, format!("RETURN {r}"));
            return Ok(outer);
        }
        if let Some(line) = limit_line {
            b.push(depth, line);
        }
        let distinct_word = if distinct { "DISTINCT " } else { "" };
        b.push(depth, format!("RETURN {distinct_word}{value}"));
        b.names = names;
        Ok(b)
    }

    pub(crate) fn items<'a>(&mut self, projection: &'a [SelectItem]) -> DbResult<Vec<Item<'a>>> {
        let mut items = Vec::new();
        for item in projection {
            items.push(match item {
                SelectItem::UnnamedExpr(e) => Item {
                    expr: Some(e),
                    alias: None,
                    wildcard: None,
                },
                SelectItem::ExprWithAlias { expr, alias } => Item {
                    expr: Some(expr),
                    alias: Some(alias.value.clone()),
                    wildcard: None,
                },
                SelectItem::Wildcard(_) => Item {
                    expr: None,
                    alias: None,
                    wildcard: Some(None),
                },
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(n),
                    _,
                ) => Item {
                    expr: None,
                    alias: None,
                    wildcard: Some(Some(n.to_string())),
                },
                other => return Err(unsupported(format!("the SELECT item `{other}`"))),
            });
        }
        Ok(items)
    }

    /// The returned value: one field per column, or whole documents.
    pub(crate) fn project(&mut self, items: &[Item], shape: &Shape) -> DbResult<Projection> {
        let mut wholes: Vec<String> = Vec::new();
        let mut fields: Vec<(String, Tx)> = Vec::new();
        let frame_rels: Vec<Rel> = self
            .frames
            .last()
            .map(|f| {
                let mut rels = f.rels.clone();
                rels.sort_by_key(|r| r.order);
                rels
            })
            .unwrap_or_default();
        for item in items {
            match (&item.wildcard, item.expr) {
                (Some(None), _) => {
                    if frame_rels.is_empty() {
                        return Err(err("SELECT * needs a FROM"));
                    }
                    if !fields.is_empty() {
                        wholes.push(fields_object(&fields));
                        fields.clear();
                    }
                    wholes.extend(frame_rels.iter().map(|r| r.var.clone()));
                }
                (Some(Some(table)), _) => {
                    let rel = frame_rels
                        .iter()
                        .find(|r| r.name.eq_ignore_ascii_case(table))
                        .ok_or_else(|| {
                            err(format!("{table}.*: no table or alias {table} in FROM"))
                        })?;
                    if !fields.is_empty() {
                        wholes.push(fields_object(&fields));
                        fields.clear();
                    }
                    wholes.push(rel.var.clone());
                }
                (None, Some(e)) => {
                    let name = item.alias.clone().unwrap_or_else(|| default_name(e));
                    let tx = self.expr(e)?;
                    fields.push((name, tx));
                }
                (None, None) => return Err(err("internal: empty SELECT item")),
            }
        }
        if wholes.is_empty() {
            let mut names: Vec<String> = fields.iter().map(|(n, _)| n.clone()).collect();
            if let Shape::Named(wanted) = shape {
                if wanted.len() != names.len() {
                    return Err(err(format!(
                        "the query returns {} columns where {} are expected",
                        names.len(),
                        wanted.len()
                    )));
                }
                names = wanted.clone();
            }
            dedupe(&mut names);
            return Ok(Projection::Fields(
                names
                    .into_iter()
                    .zip(fields.into_iter().map(|(_, tx)| tx))
                    .collect(),
            ));
        }
        if matches!(shape, Shape::Named(_) | Shape::Scalar) {
            return Err(err(
                "SELECT * cannot stand where columns are matched by position \
                 (UNION, INSERT … SELECT, a subquery value): name the columns",
            ));
        }
        if !fields.is_empty() {
            wholes.push(fields_object(&fields));
        }
        Ok(Projection::Whole(if wholes.len() == 1 {
            wholes.remove(0)
        } else {
            format!("MERGE({})", wholes.join(", "))
        }))
    }

    /// GROUP BY: the COLLECT with its keys and aggregates.
    /// `keys`: the GROUP BY keys, and those of the other grouping sets
    /// (null here).
    fn group(
        &mut self,
        (group_exprs, absent, rolled): (&[&Expr], &[Expr], Option<&str>),
        items: &[Item],
        having: Option<&Expr>,
        order: &[OrderByExpr],
        b: &mut Block,
        depth: usize,
    ) -> DbResult<()> {
        let mut keys: Vec<(String, String)> = Vec::new();
        let mut key_lines = Vec::new();
        for g in group_exprs {
            let g = group_expr(g, items)?;
            if matches!(g, Expr::Rollup(_) | Expr::Cube(_) | Expr::GroupingSets(_)) {
                return Err(err(
                    "ROLLUP, CUBE and GROUPING SETS go at the top of GROUP BY, not nested",
                ));
            }
            if has_aggregate(g) {
                return Err(err("an aggregate cannot be a GROUP BY key"));
            }
            let tx = self.expr(g)?;
            if keys.iter().any(|(text, _)| *text == tx.s) {
                continue;
            }
            let var = match g {
                Expr::Identifier(id) => self.fresh_var(&id.value),
                Expr::CompoundIdentifier(ids) => {
                    let last = ids.last().map(|i| i.value.clone()).unwrap_or_default();
                    self.fresh_var(&last)
                }
                _ => self.hidden("g"),
            };
            key_lines.push(format!("{var} = {}", tx.s));
            keys.push((tx.s, var));
        }
        // Keys of another grouping set are null in this one.
        for g in absent {
            let g = group_expr(g, items)?;
            let tx = self.expr(g)?;
            if !keys.iter().any(|(text, _)| *text == tx.s) {
                keys.push((tx.s, "null".to_string()));
            }
        }
        let mut sources: Vec<&Expr> = items.iter().filter_map(|i| i.expr).collect();
        if let Some(h) = having {
            sources.push(h);
        }
        sources.extend(order.iter().map(|o| &o.expr));
        let (aggs, mut decls) = self.collect_aggregates(&sources)?;
        if keys.is_empty() && decls.is_empty() {
            let n = self.hidden("n");
            decls.push((n, "COUNT()".into()));
        }
        let mut line = "COLLECT".to_string();
        if !key_lines.is_empty() {
            line.push(' ');
            line.push_str(&key_lines.join(", "));
        }
        if let Some(kind) = rolled {
            line.push(' ');
            line.push_str(kind);
        }
        if !decls.is_empty() {
            let decl_text: Vec<String> = decls.iter().map(|(v, c)| format!("{v} = {c}")).collect();
            line.push_str(" AGGREGATE ");
            line.push_str(&decl_text.join(", "));
        }
        b.push(depth, line);
        let frame = self.top()?;
        frame.group = Some(Group {
            keys,
            aggs,
            rolled: rolled.is_some(),
        });
        frame.collected = true;
        Ok(())
    }

    /// A FROM (or USING) item of a write, read like those of a SELECT. Its
    /// RIGHT and FULL JOINs are refused: they would read the document the
    /// write changes as a copy.
    pub(crate) fn write_source(
        &mut self,
        item: &TableWithJoins,
        b: &mut Block,
        depth: &mut usize,
    ) -> DbResult<()> {
        self.read_from_item(item, false, false, b, depth)
    }

    /// One FROM item and its joins. `regroup`: the rows joined so far may be
    /// gathered in a list, for a RIGHT or FULL JOIN that is not first.
    fn read_from_item(
        &mut self,
        item: &TableWithJoins,
        only: bool,
        regroup: bool,
        b: &mut Block,
        depth: &mut usize,
    ) -> DbResult<()> {
        let mut joins: Vec<&Join> = item.joins.iter().collect();
        let right_first = matches!(
            joins.first().map(|j| &j.join_operator),
            Some(JoinOperator::Right(_) | JoinOperator::RightOuter(_))
        );
        let order = self.frames.last().map(|f| f.rels.len()).unwrap_or(0);
        if right_first && only {
            let j = joins.remove(0);
            let constraint = match &j.join_operator {
                JoinOperator::Right(c) | JoinOperator::RightOuter(c) => c,
                _ => return Err(err("internal: RIGHT JOIN")),
            };
            // a RIGHT JOIN b ON c is b LEFT JOIN a ON c.
            self.loop_over(&j.relation, order + 1, b, depth)?;
            self.left_join(&item.relation, constraint, order, b, depth)?;
        } else {
            self.loop_over(&item.relation, order, b, depth)?;
        }
        for j in joins {
            let order = self.frames.last().map(|f| f.rels.len()).unwrap_or(0);
            match &j.join_operator {
                JoinOperator::Join(c) | JoinOperator::Inner(c) | JoinOperator::CrossJoin(c) => {
                    self.loop_over(&j.relation, order, b, depth)?;
                    if let Some(on) = self.join_condition(c)? {
                        b.push(*depth, format!("FILTER {on}"));
                    }
                }
                JoinOperator::Left(c) | JoinOperator::LeftOuter(c) => {
                    self.left_join(&j.relation, c, order, b, depth)?;
                }
                JoinOperator::Right(c) | JoinOperator::RightOuter(c) if regroup => {
                    self.outer_join(&j.relation, c, false, order, b, depth)?;
                }
                JoinOperator::FullOuter(c) if regroup => {
                    self.outer_join(&j.relation, c, true, order, b, depth)?;
                }
                JoinOperator::Right(_)
                | JoinOperator::RightOuter(_)
                | JoinOperator::FullOuter(_) => {
                    return Err(err(
                        "RIGHT and FULL JOIN are not translated in the FROM of an UPDATE or a \
                         DELETE: write a JOIN or a LEFT JOIN",
                    ))
                }
                _ => {
                    return Err(unsupported(
                        "this kind of join (JOIN, LEFT, RIGHT, FULL and CROSS JOIN are)",
                    ))
                }
            }
        }
        Ok(())
    }

    /// RIGHT JOIN (`full` false) or FULL JOIN after other tables. The rows
    /// joined so far are gathered in a list of `{ a: a, b: b }`, then:
    ///
    /// - RIGHT: each row of the new table, with the rows of the list it
    ///   matches, or with nulls;
    /// - FULL: each row of the list with its matches or a null (a LEFT
    ///   JOIN), then the rows of the new table that match none of the list.
    ///
    /// The loop that follows binds every table's variable again with LET.
    fn outer_join(
        &mut self,
        factor: &TableFactor,
        constraint: &JoinConstraint,
        full: bool,
        order: usize,
        b: &mut Block,
        depth: &mut usize,
    ) -> DbResult<()> {
        let before: Vec<String> = self.top()?.rels.iter().map(|r| r.var.clone()).collect();
        let (name, source, aliased) = self.table_source(factor)?;
        let var = self.loop_var(&name, aliased);
        self.top()?.rels.push(Rel {
            name,
            var: var.clone(),
            order,
        });
        let on = self.join_condition(constraint)?;
        let filter = on.map(|o| format!(" FILTER {o}")).unwrap_or_default();

        // The rows so far, as a list.
        let tuple = |vars: &[String]| {
            format!(
                "{{ {} }}",
                vars.iter()
                    .map(|v| format!("{}: {v}", object_key(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        b.push(*depth, format!("RETURN {}", tuple(&before)));
        let rows = Block {
            lines: std::mem::take(&mut b.lines),
            names: None,
        }
        .inline();
        let l = self.hidden("l");
        b.push(0, format!("LET {l} = ({rows})"));
        *depth = 0;
        let rebind = |t: &str, vars: &[String]| {
            vars.iter()
                .map(|v| {
                    format!(
                        " LET {v} = {t}{}",
                        crate::scope::field_access(v).unwrap_or_default()
                    )
                })
                .collect::<String>()
        };
        let mut all = before.clone();
        all.push(var.clone());
        let nulls: Vec<String> = before
            .iter()
            .map(|v| format!("{}: null", object_key(v)))
            .collect();
        let t = self.hidden("t");
        let source_rows = if full {
            let m = self.hidden("m");
            let left = format!(
                "(FOR {t} IN {l}{} LET {m} = (FOR {var} IN {source}{filter} RETURN {var}) \
                 FOR {var} IN (LENGTH({m}) > 0 ? {m} : [null]) RETURN {})",
                rebind(&t, &before),
                tuple(&all)
            );
            let alone = format!(
                "(FOR {var} IN {source} FILTER LENGTH((FOR {t} IN {l}{}{filter} LIMIT 1 RETURN 1)) == 0 \
                 RETURN {{ {}{}: {var} }})",
                rebind(&t, &before),
                nulls.iter().map(|n| format!("{n}, ")).collect::<String>(),
                object_key(&var)
            );
            format!("APPEND({left}, {alone})")
        } else {
            let m = self.hidden("m");
            format!(
                "(FOR {var} IN {source} LET {m} = (FOR {t} IN {l}{}{filter} RETURN {t}) \
                 FOR {t} IN (LENGTH({m}) > 0 ? {m} : [null]) RETURN MERGE({t} == null ? {{ {} }} : {t}, {{ {}: {var} }}))",
                rebind(&t, &before),
                nulls.join(", "),
                object_key(&var)
            )
        };
        let row = self.hidden("j");
        b.push(0, format!("FOR {row} IN {source_rows}"));
        *depth = 1;
        for v in &all {
            b.push(
                1,
                format!("LET {v} = {row}{}", crate::scope::field_access(v)?),
            );
        }
        Ok(())
    }

    /// `FOR var IN source`, and the table in scope.
    fn loop_over(
        &mut self,
        factor: &TableFactor,
        order: usize,
        b: &mut Block,
        depth: &mut usize,
    ) -> DbResult<()> {
        let (name, source, aliased) = self.table_source(factor)?;
        let var = self.loop_var(&name, aliased);
        b.push(*depth, format!("FOR {var} IN {source}"));
        *depth += 1;
        self.top()?.rels.push(Rel { name, var, order });
        Ok(())
    }

    /// LEFT JOIN: the matches of the row in a subquery, then a loop over
    /// them, or over a single null when there is none.
    fn left_join(
        &mut self,
        factor: &TableFactor,
        constraint: &JoinConstraint,
        order: usize,
        b: &mut Block,
        depth: &mut usize,
    ) -> DbResult<()> {
        let (name, source, aliased) = self.table_source(factor)?;
        let var = self.loop_var(&name, aliased);
        self.top()?.rels.push(Rel {
            name,
            var: var.clone(),
            order,
        });
        let on = self.join_condition(constraint)?;
        let m = self.hidden("m");
        let filter = on.map(|o| format!(" FILTER {o}")).unwrap_or_default();
        b.push(
            *depth,
            format!("LET {m} = (FOR {var} IN {source}{filter} RETURN {var})"),
        );
        b.push(
            *depth,
            format!("FOR {var} IN (LENGTH({m}) > 0 ? {m} : [null])"),
        );
        *depth += 1;
        Ok(())
    }

    /// The loop variable of a table: its alias, or the first letter of
    /// the table's name.
    fn loop_var(&mut self, name: &str, aliased: bool) -> String {
        if aliased {
            return self.fresh_var(name);
        }
        let short: String = name
            .chars()
            .find(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_lowercase().to_string())
            .unwrap_or_else(|| "t".into());
        self.fresh_var(&short)
    }

    fn join_condition(&mut self, constraint: &JoinConstraint) -> DbResult<Option<String>> {
        match constraint {
            JoinConstraint::None => Ok(None),
            JoinConstraint::On(e) => {
                if has_aggregate(e) {
                    return Err(err("an aggregate cannot be used in a JOIN condition"));
                }
                let c = self.cond(e, false)?;
                Ok(Some(strip_parens(&c.s).to_string()))
            }
            JoinConstraint::Using(columns) => {
                let rels = self
                    .frames
                    .last()
                    .map(|f| f.rels.clone())
                    .unwrap_or_default();
                let (new, before) = match rels.split_last() {
                    Some((new, before)) if before.len() == 1 => (new.clone(), before[0].clone()),
                    _ => {
                        return Err(err(
                            "JOIN … USING is translated after a single table; with more, \
                             write the ON condition",
                        ))
                    }
                };
                let mut tests = Vec::new();
                for c in columns {
                    let field = crate::scope::field_access(&c.to_string())?;
                    let left = Tx::new(format!("{}{field}", before.var));
                    let right = Tx::new(format!("{}{field}", new.var));
                    tests.push(crate::expr::compare(crate::expr::Cmp::Eq, &left, &right).s);
                }
                Ok(Some(tests.join(" AND ")))
            }
            JoinConstraint::Natural => Err(err(
                "NATURAL JOIN is not supported: documents have no fixed columns to match, \
                 write the ON condition",
            )),
            other => Err(unsupported(format!("the join condition `{other:?}`"))),
        }
    }

    /// What a FROM item loops over, the name its columns are qualified by,
    /// and whether that name is an alias.
    fn table_source(&mut self, factor: &TableFactor) -> DbResult<(String, String, bool)> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                args,
                with_hints,
                version,
                partitions,
                json_path,
                sample,
                index_directives,
                ..
            } => {
                if args.is_some()
                    || !with_hints.is_empty()
                    || version.is_some()
                    || !partitions.is_empty()
                    || json_path.is_some()
                    || sample.is_some()
                    || !index_directives.is_empty()
                {
                    return Err(unsupported(format!("`{factor}` in FROM")));
                }
                let parts: Vec<String> = name
                    .0
                    .iter()
                    .map(|p| match p {
                        sqlparser::ast::ObjectNamePart::Identifier(id) => Ok(id.value.clone()),
                        other => Err(unsupported(format!("the table name `{other}`"))),
                    })
                    .collect::<DbResult<_>>()?;
                let table = match parts.as_slice() {
                    [one] => one.clone(),
                    _ => {
                        return Err(err(format!(
                            "`{name}`: a table is a collection of the database the request \
                             names, written without a schema"
                        )))
                    }
                };
                if let Some(alias) = alias {
                    if !alias.columns.is_empty() {
                        return Err(unsupported("column names after a table alias"));
                    }
                }
                let sql_name = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .unwrap_or_else(|| table.clone());
                let source = match self.find_cte(&table) {
                    Some(i) => self.cte_source(i)?,
                    None => name_text(&table)?,
                };
                Ok((sql_name, source, alias.is_some()))
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
                ..
            } => {
                let shape = match alias {
                    Some(a) if !a.columns.is_empty() => {
                        Shape::Named(a.columns.iter().map(|c| c.name.value.clone()).collect())
                    }
                    _ => Shape::Rows,
                };
                let (block, _) = self.query(subquery, shape, false)?;
                let name = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .unwrap_or_else(|| "subquery".into());
                Ok((name, format!("({})", block.inline()), alias.is_some()))
            }
            TableFactor::NestedJoin { .. } => Err(unsupported(
                "parenthesized joins in FROM: write the joins one after the other",
            )),
            other => Err(unsupported(format!("`{other}` in FROM"))),
        }
    }

    fn find_cte(&self, name: &str) -> Option<usize> {
        self.ctes
            .iter()
            .rposition(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// The rows of a CTE: its variable, or its query again where the
    /// variable is no longer readable (after a GROUP BY).
    fn cte_source(&mut self, index: usize) -> DbResult<String> {
        let cte = self.ctes[index].clone();
        for tracker in &mut self.trackers {
            tracker.cte_depth = tracker.cte_depth.max(cte.base);
        }
        if self.preamble_visible(cte.base) {
            return Ok(cte.var);
        }
        if cte.recursive {
            return Err(err(format!(
                "the recursive CTE {} cannot be read after a GROUP BY",
                cte.name
            )));
        }
        let shape = if cte.columns.is_empty() {
            Shape::Rows
        } else {
            Shape::Named(cte.columns.clone())
        };
        let visible = self.ctes[..index].to_vec();
        let saved = std::mem::replace(&mut self.ctes, visible);
        let out = self.query(&cte.query, shape, false);
        self.ctes = saved;
        Ok(format!("({})", out?.0.inline()))
    }
}

/// A GROUP BY key: `GROUP BY 2` is the second column of the SELECT,
/// `GROUP BY alias` the column of that alias.
fn group_expr<'a>(g: &'a Expr, items: &[Item<'a>]) -> DbResult<&'a Expr> {
    Ok(match number_literal(g) {
        Some(n) => items
            .get(usize::try_from(n - 1).unwrap_or(usize::MAX))
            .and_then(|i| i.expr)
            .ok_or_else(|| err(format!("GROUP BY {n}: no such column in the SELECT")))?,
        None => match g {
            Expr::Identifier(id) => items
                .iter()
                .find(|i| {
                    i.alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(&id.value))
                        && !matches!(i.expr, Some(Expr::Identifier(x)) if x.value.eq_ignore_ascii_case(&id.value))
                })
                .and_then(|i| i.expr)
                .unwrap_or(g),
            _ => g,
        },
    })
}

/// `GROUP BY ROLLUP (a, b)`, `CUBE (a, b)`, `a, b WITH ROLLUP`: SDBQL's own
/// `COLLECT … ROLLUP` / `CUBE`, which reads the rows once. Other forms
/// (GROUPING SETS, a ROLLUP beside other keys, a part of several columns)
/// are one COLLECT per grouping set.
fn native_rollup(group_by: &GroupByExpr) -> Option<(&'static str, Vec<&Expr>)> {
    use sqlparser::ast::GroupByWithModifier;
    let GroupByExpr::Expressions(exprs, modifiers) = group_by else {
        return None;
    };
    let single = |parts: &'_ [Vec<Expr>]| -> bool { parts.iter().all(|p| p.len() == 1) };
    let plain = |e: &Expr| !matches!(e, Expr::Rollup(_) | Expr::Cube(_) | Expr::GroupingSets(_));
    match (exprs.as_slice(), modifiers.as_slice()) {
        ([Expr::Rollup(parts)], []) if single(parts) && !parts.is_empty() => {
            Some(("ROLLUP", parts.iter().map(|p| &p[0]).collect()))
        }
        ([Expr::Cube(parts)], []) if single(parts) && !parts.is_empty() => {
            Some(("CUBE", parts.iter().map(|p| &p[0]).collect()))
        }
        (keys, [GroupByWithModifier::Rollup]) if !keys.is_empty() && keys.iter().all(plain) => {
            Some(("ROLLUP", keys.iter().collect()))
        }
        (keys, [GroupByWithModifier::Cube]) if !keys.is_empty() && keys.iter().all(plain) => {
            Some(("CUBE", keys.iter().collect()))
        }
        _ => None,
    }
}

/// The sets of keys, and every key they use.
type GroupingSets = (Vec<Vec<Expr>>, Vec<Expr>);

/// The sets of keys of a GROUP BY with ROLLUP, CUBE or GROUPING SETS, and
/// every key they use; None for a plain GROUP BY. MySQL's `WITH ROLLUP`
/// is a ROLLUP of the keys.
fn grouping_sets(group_by: &GroupByExpr) -> DbResult<Option<GroupingSets>> {
    use sqlparser::ast::GroupByWithModifier;
    let GroupByExpr::Expressions(exprs, modifiers) = group_by else {
        return Ok(None);
    };
    let rolled;
    let exprs: &[Expr] = match modifiers.as_slice() {
        [] => exprs,
        [GroupByWithModifier::Rollup] => {
            rolled = vec![Expr::Rollup(
                exprs.iter().map(|e| vec![e.clone()]).collect(),
            )];
            &rolled
        }
        [GroupByWithModifier::Cube] => {
            rolled = vec![Expr::Cube(exprs.iter().map(|e| vec![e.clone()]).collect())];
            &rolled
        }
        _ => return Err(unsupported("GROUP BY … WITH TOTALS")),
    };
    let mut sets: Vec<Vec<Expr>> = vec![Vec::new()];
    let mut special = false;
    for g in exprs {
        let choices: Vec<Vec<Expr>> = match g {
            // ROLLUP (a, b): (a, b), (a), ().
            Expr::Rollup(parts) => {
                special = true;
                (0..=parts.len())
                    .rev()
                    .map(|n| parts[..n].concat())
                    .collect()
            }
            // CUBE (a, b): every subset, the largest first.
            Expr::Cube(parts) => {
                special = true;
                let n = parts.len();
                if n > 6 {
                    return Err(err("CUBE takes six keys at most (64 groupings)"));
                }
                let mut masks: Vec<u32> = (0..1u32 << n).collect();
                masks.sort_by_key(|m| std::cmp::Reverse(m.count_ones()));
                masks
                    .into_iter()
                    .map(|m| {
                        (0..n)
                            .filter(|i| m & (1 << (n - 1 - i)) != 0)
                            .flat_map(|i| parts[i].clone())
                            .collect()
                    })
                    .collect()
            }
            Expr::GroupingSets(list) => {
                special = true;
                list.clone()
            }
            other => vec![vec![other.clone()]],
        };
        let mut next = Vec::new();
        for set in &sets {
            for choice in &choices {
                let mut joined = set.clone();
                joined.extend(choice.iter().cloned());
                next.push(joined);
            }
        }
        sets = next;
        if sets.len() > 64 {
            return Err(err("GROUP BY makes more than 64 groupings"));
        }
    }
    if !special {
        return Ok(None);
    }
    let mut all: Vec<Expr> = Vec::new();
    for e in sets.iter().flatten() {
        if !all.iter().any(|a| a.to_string() == e.to_string()) {
            all.push(e.clone());
        }
    }
    Ok(Some((sets, all)))
}

fn fields_object(fields: &[(String, Tx)]) -> String {
    format!(
        "{{ {} }}",
        fields
            .iter()
            .map(|(name, tx)| format!("{}: {}", object_key(name), tx.s))
            .collect::<Vec<_>>()
            .join(", ")
    )
}
