//! Parser module for SDBQL query language.
//!
//! This module contains the parser for SDBQL (SoliDB Query Language), which converts
//! tokenized input into an Abstract Syntax Tree (AST).

mod clauses;
mod expressions;
#[cfg(test)]
mod tests;

use super::ast::*;
use super::lexer::{Lexer, Token};
use crate::error::{DbError, DbResult};

/// Parser for SDBQL queries
pub struct Parser {
    pub tokens: Vec<Token>,
    /// Beside each keyword token, the word as written (see the lexer).
    pub words: Vec<Option<String>>,
    pub position: usize,
    pub allow_in_operator: bool,
    depth: usize,
    view_source: Option<String>,
    // Expand local calls into ordinary lambda nodes for binding, permission
    // checks and cache analysis. Charge nested expansions before cloning.
    locals: Vec<(String, Expression, usize)>,
    expanded: usize,
    expansion_limit: usize,
}

const MAX_PARSE_DEPTH: usize = 64;

impl Parser {
    /// Create a new parser from an input string
    pub fn new(input: &str) -> DbResult<Self> {
        let mut lexer = Lexer::new(input);
        let (tokens, words) = lexer.tokenize_with_words()?;

        Ok(Self {
            tokens,
            words,
            position: 0,
            allow_in_operator: true,
            depth: 0,
            view_source: lexer.view_source,
            locals: Vec::new(),
            expanded: 0,
            expansion_limit: (4_194_304 / input.len().max(1)).min(64),
        })
    }

    /// Check and increment depth, returning error if too deep
    fn check_depth(&mut self) -> DbResult<()> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(DbError::ParseError(
                "Query nesting too deep (max 64)".to_string(),
            ));
        }
        self.depth += 1;
        Ok(())
    }

    pub fn ident_eq(&self, want: &str) -> bool {
        matches!(self.current_token(), Token::Identifier(n) if n.eq_ignore_ascii_case(want))
    }

    /// Decrement depth when leaving a nested parse
    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    /// Run `f` with the `IN` operator allowed, restoring the previous setting.
    ///
    /// Mutation clauses switch `IN` off so an expression stops before the
    /// clause's own `IN collection`. Inside a delimited construct — `( )`,
    /// `[ ]`, `{ }`, function arguments — that `IN` cannot occur, so `IN` is
    /// an operator again: `UPDATE d WITH { ok: d.x IN [1, 2] } IN c` used to
    /// stop at the inner `IN` and fail.
    pub fn with_in_allowed<T>(&mut self, f: impl FnOnce(&mut Self) -> DbResult<T>) -> DbResult<T> {
        let saved = self.allow_in_operator;
        self.allow_in_operator = true;
        let result = f(self);
        self.allow_in_operator = saved;
        result
    }

    /// Parse an expression that must stop before a clause keyword `IN`.
    pub fn parse_expression_no_in(&mut self) -> DbResult<Expression> {
        let saved = self.allow_in_operator;
        self.allow_in_operator = false;
        let result = self.parse_expression();
        self.allow_in_operator = saved;
        result
    }

    /// Get the current token
    pub fn current_token(&self) -> &Token {
        self.tokens.get(self.position).unwrap_or(&Token::Eof)
    }

    /// Peek at a token at a given offset from the current position
    pub fn peek_token(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.position + offset)
            .unwrap_or(&Token::Eof)
    }

    /// Advance to the next token
    pub fn advance(&mut self) {
        if self.position < self.tokens.len() {
            self.position += 1;
        }
    }

    /// Expect a specific token and advance, or return an error
    pub fn expect(&mut self, expected: Token) -> DbResult<()> {
        if self.current_token() == &expected {
            self.advance();
            Ok(())
        } else {
            Err(DbError::ParseError(format!(
                "Expected {:?}, got {:?}",
                expected,
                self.current_token()
            )))
        }
    }

    /// Parse a complete query
    pub fn parse(&mut self) -> DbResult<Query> {
        let leads = self.ident_eq("EXPLAIN");
        let query = self.parse_query(true)?;
        // EXPLAIN opens the statement, nowhere else. Inside a set-operation
        // operand, a CTE or a subquery it ran without the bindings its
        // block was given, and an ANALYZE there reset the outer query's
        // caches; `(EXPLAIN FOR …) UNION (…)` explained the whole union and
        // let a write operand pass as a read.
        if (query.explain.is_some() && !leads) || explains_inside(&query) {
            return Err(DbError::ParseError(
                "EXPLAIN is only valid at the start of a statement".to_string(),
            ));
        }
        Ok(query)
    }

    /// Parse a query, optionally checking for trailing tokens (false for subqueries)
    pub fn parse_query(&mut self, check_trailing: bool) -> DbResult<Query> {
        self.parse_query_with(check_trailing, true)
    }

    /// Parse a single query block, stopping *before* any set operator.
    ///
    /// Used for the bare (unparenthesized) operand of a set operation: if the
    /// operand consumed the following operator itself, `a EXCEPT b EXCEPT c`
    /// would nest to the right and mean `a EXCEPT (b EXCEPT c)`.
    fn parse_query_block(&mut self) -> DbResult<Query> {
        self.parse_query_with(false, false)
    }

    fn parse_query_with(&mut self, check_trailing: bool, parse_set_ops: bool) -> DbResult<Query> {
        self.check_depth()?;
        let start = self.locals.len();
        let result = self.parse_query_inner(check_trailing, parse_set_ops);
        self.locals.truncate(start);
        self.leave_depth();
        result
    }

    pub fn parse_query_inner(
        &mut self,
        check_trailing: bool,
        parse_set_ops: bool,
    ) -> DbResult<Query> {
        // `EXPLAIN [ANALYZE]` wraps the query that follows, including a
        // parenthesized block: `EXPLAIN (FOR …) UNION …`.
        let explain = self.parse_explain_prefix()?;

        // A parenthesized leading block: `(FOR ...) UNION (FOR ...)`. The
        // parentheses only group, so the inner block *is* this query and any
        // following set operations hang off it.
        if parse_set_ops
            && matches!(self.current_token(), Token::LeftParen)
            && starts_query(self.peek_token(1))
        {
            let mut query = self.parse_parenthesized_query(check_trailing)?;
            self.stamp_explain(&mut query, explain)?;
            return Ok(query);
        }

        // Parse optional CREATE STREAM or CREATE MATERIALIZED VIEW
        let (create_stream_clause, create_mv_clause) =
            if matches!(self.current_token(), Token::Create) {
                if matches!(self.peek_token(1), Token::Stream) {
                    (Some(self.parse_create_stream_clause()?), None)
                } else if matches!(self.peek_token(1), Token::Materialized) {
                    (None, Some(self.parse_create_materialized_view_clause()?))
                } else {
                    return Err(DbError::ParseError(
                        "Expected STREAM or MATERIALIZED VIEW after CREATE".to_string(),
                    ));
                }
            } else {
                (None, None)
            };

        // Parse optional REFRESH MATERIALIZED VIEW
        let refresh_mv_clause = if matches!(self.current_token(), Token::Refresh) {
            Some(self.parse_refresh_materialized_view_clause()?)
        } else {
            None
        };

        // Parse optional WITH clause for CTEs (Common Table Expressions)
        let with_clause = if matches!(self.current_token(), Token::With) {
            Some(self.parse_with_clause()?)
        } else {
            None
        };

        // Parse initial LET clauses (before any FOR - these are evaluated once)
        // Supports multiple comma-separated bindings: LET a = 1, b = 2, c = 3
        let mut let_clauses = Vec::new();
        while matches!(self.current_token(), Token::Let) {
            let before = self.expanded;
            let bindings = self.parse_let_clause()?;
            for binding in bindings {
                if let Expression::Lambda { params, .. } = &binding.expression {
                    let name = binding.variable.to_uppercase();
                    if self.locals.iter().any(|(n, _, _)| n == &name)
                        || super::executor::builtins::route(&name).is_some()
                    {
                        return Err(DbError::ParseError(format!(
                            "Duplicate or reserved local function {name}"
                        )));
                    }
                    if params
                        .iter()
                        .collect::<std::collections::HashSet<_>>()
                        .len()
                        != params.len()
                    {
                        return Err(DbError::ParseError(
                            "Duplicate local function parameter".into(),
                        ));
                    }
                    self.locals
                        .push((name, binding.expression, 1 + self.expanded - before));
                } else {
                    let_clauses.push(binding)
                }
            }
        }

        // Parse body clauses (FOR, LET, FILTER) preserving order for correlated subqueries
        let mut body_clauses = Vec::new();
        let mut for_clauses = Vec::new();
        let mut filter_clauses = Vec::new();

        // Parse FOR, FILTER, INSERT, and additional LET clauses (they can be interleaved in SDBQL)
        loop {
            if matches!(self.current_token(), Token::For) {
                // Try to parse as graph traversal first, fallback to regular FOR
                match self.try_parse_for_or_graph()? {
                    ForOrGraph::For(for_clause) => {
                        let for_clause = *for_clause;
                        for_clauses.push(for_clause.clone());
                        body_clauses.push(BodyClause::For(for_clause));
                    }
                    ForOrGraph::GraphTraversal(gt_clause) => {
                        body_clauses.push(BodyClause::GraphTraversal(gt_clause));
                    }
                    ForOrGraph::ShortestPath(sp_clause) => {
                        body_clauses.push(BodyClause::ShortestPath(sp_clause));
                    }
                }
            } else if matches!(self.current_token(), Token::Filter) {
                let filter_clause = self.parse_filter_clause()?;
                filter_clauses.push(filter_clause.clone());
                body_clauses.push(BodyClause::Filter(filter_clause));
            } else if self.ident_eq("SEARCH") {
                self.advance();
                let expression = self.parse_expression()?;
                let filter_clause = FilterClause { expression };
                body_clauses.push(BodyClause::Search(filter_clause));
            } else if self.ident_eq("MATCH") {
                let gt = self.parse_match_clause()?;
                body_clauses.push(BodyClause::GraphTraversal(gt));
            } else if matches!(self.current_token(), Token::Insert) {
                let insert_clause = self.parse_insert_clause()?;
                body_clauses.push(BodyClause::Insert(insert_clause));
            } else if matches!(self.current_token(), Token::Update | Token::Replace) {
                // REPLACE shares UPDATE's clause, with `replace` set.
                let update_clause = self.parse_update_clause()?;
                body_clauses.push(BodyClause::Update(update_clause));
            } else if matches!(self.current_token(), Token::Remove) {
                let remove_clause = self.parse_remove_clause()?;
                body_clauses.push(BodyClause::Remove(remove_clause));
            } else if matches!(self.current_token(), Token::Upsert) {
                let upsert_clause = self.parse_upsert_clause()?;
                body_clauses.push(BodyClause::Upsert(upsert_clause));
            } else if matches!(self.current_token(), Token::Let) {
                let let_clauses_parsed = self.parse_let_clause()?;
                // LET after FOR goes to body_clauses (correlated), not let_clauses
                for let_clause in let_clauses_parsed {
                    body_clauses.push(BodyClause::Let(let_clause));
                }
            } else if matches!(self.current_token(), Token::Collect) {
                let collect_clause = self.parse_collect_clause()?;
                body_clauses.push(BodyClause::Collect(collect_clause));
            } else if matches!(self.current_token(), Token::Join)
                || (matches!(self.current_token(), Token::Left)
                    && matches!(self.peek_token(1), Token::Join))
                || (matches!(self.current_token(), Token::Right)
                    && matches!(self.peek_token(1), Token::Join))
                || (matches!(self.current_token(), Token::Full)
                    && (matches!(self.peek_token(1), Token::Join)
                        || matches!(self.peek_token(1), Token::Outer)))
                || ((self.ident_eq("ASOF") || self.ident_eq("SEMI") || self.ident_eq("ANTI"))
                    && matches!(self.peek_token(1), Token::Join))
            {
                let join_clause = self.parse_join_clause()?;
                body_clauses.push(BodyClause::Join(join_clause));
            } else if matches!(self.current_token(), Token::Window) {
                // WINDOW clause inside body (stream processing)
                let window_clause = self.parse_window_clause()?;
                // Note: We might want to store this in body_clauses to preserve order relative to filters
                body_clauses.push(BodyClause::Window(window_clause));
            } else {
                break;
            }
        }

        // QUALIFY sits after the body and before SORT. A SORT written first
        // is already consumed below, so `SORT … QUALIFY …` stays a parse error.
        let qualify = if self.ident_eq("LATEST") {
            Some(self.parse_latest()?)
        } else if self.ident_eq("QUALIFY") {
            self.advance();
            let expression = self.parse_expression()?;
            if self.ident_eq("QUALIFY") {
                return Err(DbError::ParseError(
                    "A query has one QUALIFY clause".to_string(),
                ));
            }
            Some(expression)
        } else {
            None
        };

        // FOR clause is now optional - allow simple RETURN queries
        // e.g., RETURN 1 + 1, RETURN MERGE({a: 1}, {b: 2})

        let mut sort_clause = if matches!(self.current_token(), Token::Sort) {
            Some(self.parse_sort_clause()?)
        } else {
            None
        };
        // A window function in SORT is computed in a LET at the end of the
        // body, as one written there would be, and SORT reads its value:
        // windows are computed over the rows a LET sees, which SORT alone
        // never did (the key came out null and the order was the scan's).
        if let Some(sort) = &mut sort_clause {
            for (i, (expr, _)) in sort.fields.iter_mut().enumerate() {
                if crate::sdbql::executor::contains_window_functions(expr) {
                    let variable = format!("__sort_window_{}", i + 1);
                    let expression =
                        std::mem::replace(expr, Expression::Variable(variable.clone()));
                    body_clauses.push(BodyClause::Let(LetClause {
                        variable,
                        expression,
                    }));
                }
            }
        }

        // Optional standalone OFFSET before LIMIT: OFFSET n LIMIT m
        let mut offset_expr: Option<Expression> = None;
        if self.ident_eq("OFFSET") {
            self.advance();
            offset_expr = Some(self.parse_expression()?);
        }

        let mut limit_clause = if matches!(self.current_token(), Token::Limit) {
            Some(self.parse_limit_clause()?)
        } else {
            None
        };

        // OFFSET after LIMIT: LIMIT n OFFSET m
        if self.ident_eq("OFFSET") {
            if offset_expr.is_some() {
                return Err(DbError::ParseError("Duplicate OFFSET clause".to_string()));
            }
            self.advance();
            offset_expr = Some(self.parse_expression()?);
        }

        // Merge a standalone OFFSET into the limit clause. Without LIMIT the
        // offset applies alone and the row count stays unbounded (`None`) --
        // never a sentinel maximum, which would reach storage as an
        // allocation hint.
        if let Some(offset) = offset_expr {
            limit_clause = Some(LimitClause {
                paginate: false,
                facets: Vec::new(),
                page_filter: None,
                offset,
                count: limit_clause.and_then(|limit| limit.count),
            });
        }

        if self.ident_eq("PAGINATE") {
            if limit_clause.is_some() {
                return Err(DbError::ParseError(
                    "PAGINATE replaces LIMIT and OFFSET".into(),
                ));
            }
            self.advance();
            let offset = self.parse_expression()?;
            self.expect(Token::Comma)?;
            let count = self.parse_expression()?;
            if ![&offset, &count]
                .iter()
                .all(|e| matches!(e, Expression::BindVariable(_) | Expression::Literal(_)))
            {
                return Err(DbError::ParseError(
                    "PAGINATE takes literal or bound page and size".into(),
                ));
            }
            let mut facets = Vec::new();
            let mut page_filter = None;
            if self.ident_eq("FACETS") {
                self.advance();
                // Keep this clause row-local. A LET before PAGINATE can supply
                // computed values without introducing another query scope.
                fn simple(e: &Expression) -> bool {
                    match e {
                        Expression::FieldAccess(base, _)
                        | Expression::UnaryOp { operand: base, .. } => simple(base),
                        Expression::BinaryOp { left, right, .. } => simple(left) && simple(right),
                        Expression::Array(a) => a.iter().all(simple),
                        Expression::Variable(_)
                        | Expression::Literal(_)
                        | Expression::BindVariable(_) => true,
                        _ => false,
                    }
                }
                let invalid = || {
                    DbError::ParseError("FACETS needs a nonempty object of unique named row expressions and an optional row FILTER".into())
                };
                let Expression::Object(fields) = self.parse_expression()? else {
                    return Err(invalid());
                };
                let mut seen = std::collections::HashSet::new();
                if fields.is_empty()
                    || fields
                        .iter()
                        .any(|(name, e)| !seen.insert(name) || !simple(e))
                {
                    return Err(invalid());
                }
                facets = fields;
                if matches!(self.current_token(), Token::Filter) {
                    let expr = self.parse_filter_clause()?.expression;
                    if !simple(&expr) {
                        return Err(invalid());
                    }
                    page_filter = Some(Box::new(expr));
                }
            }
            limit_clause = Some(LimitClause {
                paginate: true,
                facets,
                page_filter,
                offset,
                count: Some(count),
            });
        }

        // `LET` after `LIMIT`, which AQL allows and this parser used to reject
        // outright ("Unexpected token: Let"). The clause order above is fixed --
        // body, SORT, LIMIT, RETURN -- so a binding written past the limit had
        // nowhere to go.
        //
        // It is collected separately rather than pushed onto `body_clauses`:
        // the executor applies the body before SORT and LIMIT, so folding it in
        // would evaluate the binding for every row the query touches instead of
        // the handful that survive. Accepting the syntax while silently doing
        // the expensive thing would be worse than the parse error it replaces.
        let mut post_limit_lets = Vec::new();
        while matches!(self.current_token(), Token::Let) {
            post_limit_lets.extend(self.parse_let_clause()?);
        }

        if limit_clause.as_ref().is_some_and(|l| l.paginate)
            && !matches!(self.current_token(), Token::Return)
        {
            return Err(DbError::ParseError("PAGINATE requires RETURN".into()));
        }

        // A mutation after SORT / LIMIT (card #1193): `FOR d IN c SORT d.at
        // LIMIT 1000 REMOVE d IN c` acts on the rows that are left, in sorted
        // order. It is rewritten as a loop over those rows, read by a
        // subquery that returns the variables the mutation may use: the
        // executor's paths keep their single shape (body, SORT, LIMIT,
        // RETURN), and the subquery is the workaround this used to need.
        if (sort_clause.is_some() || limit_clause.is_some())
            && matches!(
                self.current_token(),
                Token::Insert | Token::Update | Token::Replace | Token::Remove | Token::Upsert
            )
        {
            if let Some(clause) = body_clauses.iter().find(|c| {
                !matches!(
                    c,
                    BodyClause::For(_) | BodyClause::Let(_) | BodyClause::Filter(_)
                )
            }) {
                let what = match clause {
                    BodyClause::Collect(_) => "COLLECT",
                    BodyClause::Insert(_)
                    | BodyClause::Update(_)
                    | BodyClause::Remove(_)
                    | BodyClause::Upsert(_) => "another mutation",
                    BodyClause::Join(_) => "JOIN",
                    _ => "a graph traversal, WINDOW or SEARCH",
                };
                return Err(DbError::ParseError(format!(
                    "a mutation after SORT/LIMIT is accepted when the loop before it holds only \
                     FOR, FILTER and LET, not {what}: put the sorted rows in a subquery, \
                     FOR d IN (FOR x IN … SORT … LIMIT … RETURN x) UPDATE d … IN …"
                )));
            }
            let mut bound: Vec<String> = Vec::new();
            for clause in &body_clauses {
                let name = match clause {
                    BodyClause::For(f) => &f.variable,
                    BodyClause::Let(l) => &l.variable,
                    _ => continue,
                };
                if !bound.contains(name) {
                    bound.push(name.clone());
                }
            }
            for l in &post_limit_lets {
                if !bound.contains(&l.variable) {
                    bound.push(l.variable.clone());
                }
            }
            let row = "__sorted_row".to_string();
            let inner = Query {
                with_clause: None,
                create_stream_clause: None,
                create_materialized_view_clause: None,
                refresh_materialized_view_clause: None,
                let_clauses: Vec::new(),
                for_clauses,
                join_clauses: Vec::new(),
                filter_clauses,
                sort_clause,
                limit_clause,
                return_clause: Some(ReturnClause {
                    expression: Expression::Object(
                        bound
                            .iter()
                            .map(|v| (v.clone(), Expression::Variable(v.clone())))
                            .collect(),
                    ),
                    distinct: false,
                }),
                window_clause: None,
                post_limit_lets,
                body_clauses,
                set_operations: Vec::new(),
                explain: None,
                qualify,
            };
            let outer_for = ForClause {
                variable: row.clone(),
                collection: String::new(),
                source_variable: None,
                source_expression: Some(Expression::Subquery(std::sync::Arc::new(inner))),
                system_time: None,
                valid_time: None,
                options: None,
                sample: None,
            };
            let mut outer_body = vec![BodyClause::For(outer_for.clone())];
            for v in &bound {
                outer_body.push(BodyClause::Let(LetClause {
                    variable: v.clone(),
                    expression: Expression::FieldAccess(
                        Box::new(Expression::Variable(row.clone())),
                        v.clone(),
                    ),
                }));
            }
            loop {
                match self.current_token() {
                    Token::Insert => {
                        outer_body.push(BodyClause::Insert(self.parse_insert_clause()?))
                    }
                    Token::Update | Token::Replace => {
                        outer_body.push(BodyClause::Update(self.parse_update_clause()?))
                    }
                    Token::Remove => {
                        outer_body.push(BodyClause::Remove(self.parse_remove_clause()?))
                    }
                    Token::Upsert => {
                        outer_body.push(BodyClause::Upsert(self.parse_upsert_clause()?))
                    }
                    Token::Let => {
                        for l in self.parse_let_clause()? {
                            outer_body.push(BodyClause::Let(l));
                        }
                    }
                    _ => break,
                }
            }
            let return_clause =
                if matches!(self.current_token(), Token::Return) || self.ident_eq("RETURNING") {
                    Some(self.parse_return_clause()?)
                } else {
                    None
                };
            if check_trailing && !matches!(self.current_token(), Token::Eof) {
                return Err(DbError::ParseError(format!(
                    "Unexpected token after query: {:?}",
                    self.current_token()
                )));
            }
            let mut query = Query {
                with_clause,
                create_stream_clause,
                create_materialized_view_clause: create_mv_clause,
                refresh_materialized_view_clause: refresh_mv_clause,
                let_clauses,
                for_clauses: vec![outer_for],
                join_clauses: Vec::new(),
                filter_clauses: Vec::new(),
                sort_clause: None,
                limit_clause: None,
                return_clause,
                window_clause: None,
                post_limit_lets: Vec::new(),
                body_clauses: outer_body,
                set_operations: Vec::new(),
                explain: None,
                qualify: None,
            };
            self.stamp_explain(&mut query, explain)?;
            mark_mutation_bindings(&mut query);
            return Ok(query);
        }

        // RETURN clause is optional - mutations (INSERT/UPDATE/REMOVE) don't require it
        let return_clause = if matches!(self.current_token(), Token::Return)
            || (self.ident_eq("RETURNING")
                && body_clauses.iter().any(|c| {
                    matches!(
                        c,
                        BodyClause::Insert(_)
                            | BodyClause::Update(_)
                            | BodyClause::Upsert(_)
                            | BodyClause::Remove(_)
                    )
                })) {
            Some(self.parse_return_clause()?)
        } else if self.ident_eq("PIVOT") && body_clauses.is_empty() {
            // Desugar to the scalar form so the normal visitors see the source.
            self.advance();
            let mut args = vec![self.parse_expression()?];
            for keyword in ["BY", ",", "SUM"] {
                if keyword == "," {
                    self.expect(Token::Comma)?
                } else if self.ident_eq(keyword) {
                    self.advance()
                } else {
                    return Err(DbError::ParseError(format!("PIVOT expected {keyword}")));
                }
                let Token::Identifier(field) = self.current_token() else {
                    return Err(DbError::ParseError("PIVOT expects field names".into()));
                };
                args.push(Expression::Literal(field.clone().into()));
                self.advance();
            }
            Some(ReturnClause {
                expression: Expression::FunctionCall {
                    name: "PIVOT".into(),
                    args,
                },
                distinct: false,
            })
        } else {
            None
        };

        // Set operations combining this query block with more blocks:
        // q1 UNION [ALL] q2 INTERSECT q3 EXCEPT q4
        let mut set_operations = Vec::new();
        if parse_set_ops {
            while let Some(op) = self.try_parse_set_operator() {
                let operand = self.parse_set_operation_operand()?;
                push_set_operation(&mut set_operations, op, operand);
            }
        }

        // Only validate at top-level, not for subqueries
        if check_trailing {
            // Validate that we have a valid query structure
            // A query must have either:
            // 1. A RETURN clause (with or without FOR)
            // 2. A mutation (INSERT/UPDATE/REMOVE)
            // FOR without RETURN or mutation is invalid
            let has_mutation = body_clauses.iter().any(|c| {
                matches!(
                    c,
                    BodyClause::Insert(_)
                        | BodyClause::Update(_)
                        | BodyClause::Remove(_)
                        | BodyClause::Upsert(_)
                )
            });

            if return_clause.is_none()
                && !has_mutation
                && create_stream_clause.is_none()
                && create_mv_clause.is_none()
                && refresh_mv_clause.is_none()
            {
                // Check if there are unexpected tokens
                if !matches!(self.current_token(), Token::Eof) {
                    return Err(DbError::ParseError(format!(
                        "Unexpected token: {:?}. Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE",
                        self.current_token()
                    )));
                }
                return Err(DbError::ParseError(
                    "Invalid query: missing RETURN clause or mutation (INSERT/UPDATE/REMOVE)"
                        .to_string(),
                ));
            }

            // Check for trailing tokens after a valid query
            if !matches!(self.current_token(), Token::Eof) {
                return Err(DbError::ParseError(format!(
                    "Unexpected token after query: {:?}",
                    self.current_token()
                )));
            }
        }

        // Extract window clause for top-level access if present
        let window_clause = body_clauses.iter().find_map(|c| match c {
            BodyClause::Window(w) => Some(w.clone()),
            _ => None,
        });

        // Extract join clauses for top-level access
        let join_clauses: Vec<JoinClause> = body_clauses
            .iter()
            .filter_map(|c| match c {
                BodyClause::Join(j) => Some(j.clone()),
                _ => None,
            })
            .collect();

        let mut query = Query {
            with_clause,
            create_stream_clause,
            create_materialized_view_clause: create_mv_clause,
            refresh_materialized_view_clause: refresh_mv_clause,
            let_clauses,
            for_clauses,
            join_clauses,
            filter_clauses,
            sort_clause,
            limit_clause,
            return_clause,
            window_clause,
            post_limit_lets,
            body_clauses,
            set_operations,
            explain: None,
            qualify,
        };
        if query.paginated()
            && (query.has_mutations() || query.return_clause.as_ref().is_none_or(|r| r.distinct))
        {
            return Err(DbError::ParseError(
                "PAGINATE requires a read and a non-distinct RETURN".into(),
            ));
        }
        self.stamp_explain(&mut query, explain)?;
        mark_mutation_bindings(&mut query);
        Ok(query)
    }

    /// `EXPLAIN` or `EXPLAIN ANALYZE` at the start of a query block.
    fn parse_explain_prefix(&mut self) -> DbResult<Option<ExplainMode>> {
        if !self.ident_eq("EXPLAIN") {
            return Ok(None);
        }
        self.advance();
        if self.ident_eq("ANALYZE") {
            self.advance();
            Ok(Some(ExplainMode::Analyze))
        } else if self.ident_eq("ADVISOR") {
            self.advance();
            Ok(Some(ExplainMode::Advisor))
        } else {
            Ok(Some(ExplainMode::Plan))
        }
    }

    fn stamp_explain(&self, query: &mut Query, explain: Option<ExplainMode>) -> DbResult<()> {
        if explain.is_none() {
            return Ok(());
        }
        if query.explain.is_some() {
            return Err(DbError::ParseError("EXPLAIN cannot be nested".to_string()));
        }
        // A stream or materialized-view statement is run before anything
        // looks at `explain` (the /cursor handler creates the stream, the
        // executor runs the view DDL), and a plan-only EXPLAIN counts as a
        // read: accepting one would let a reader create them.
        if query.create_stream_clause.is_some()
            || query.create_materialized_view_clause.is_some()
            || query.refresh_materialized_view_clause.is_some()
        {
            return Err(DbError::ParseError(
                "EXPLAIN applies to queries, not to CREATE STREAM or materialized-view statements"
                    .to_string(),
            ));
        }
        query.explain = explain;
        Ok(())
    }

    /// `SAMPLE <expr> [PERCENT]`, after a FOR source and before OPTIONS.
    fn parse_sample(&mut self) -> DbResult<Option<SampleSpec>> {
        if !self.ident_eq("SAMPLE") {
            return Ok(None);
        }
        self.advance();
        let expr = self.parse_expression()?;
        if self.ident_eq("PERCENT") {
            self.advance();
            Ok(Some(SampleSpec::Percent(expr)))
        } else {
            Ok(Some(SampleSpec::Count(expr)))
        }
    }

    /// Try to parse a set-operation keyword (UNION [ALL] / INTERSECT / EXCEPT)
    /// at the current position. Consumes the keyword(s) when found.
    fn try_parse_set_operator(&mut self) -> Option<SetOperator> {
        if self.ident_eq("UNION") {
            self.advance();
            if matches!(self.current_token(), Token::Identifier(id) if id.eq_ignore_ascii_case("ALL"))
            {
                self.advance();
                Some(SetOperator::UnionAll)
            } else {
                Some(SetOperator::Union)
            }
        } else if self.ident_eq("INTERSECT") {
            self.advance();
            Some(SetOperator::Intersect)
        } else if self.ident_eq("EXCEPT") {
            self.advance();
            Some(SetOperator::Except)
        } else {
            None
        }
    }

    /// Parse a query whose left-hand side is parenthesized:
    /// `(<query>) [UNION|INTERSECT|EXCEPT <operand>]*`.
    fn parse_parenthesized_query(&mut self, check_trailing: bool) -> DbResult<Query> {
        self.advance(); // consume (
        let mut query = self.parse_query(false)?;
        self.expect(Token::RightParen)?;

        // Operations that follow apply to the whole parenthesized group, so the
        // first one never re-groups: `(a UNION b) INTERSECT c` intersects the
        // union, it does not intersect `b` alone.
        let mut chain: Vec<SetOperationClause> = Vec::new();
        while let Some(op) = self.try_parse_set_operator() {
            let operand = self.parse_set_operation_operand()?;
            if chain.is_empty() {
                chain.push(SetOperationClause {
                    op,
                    query: Box::new(operand),
                });
            } else {
                push_set_operation(&mut chain, op, operand);
            }
        }
        query.set_operations.extend(chain);

        if check_trailing && !matches!(self.current_token(), Token::Eof) {
            return Err(DbError::ParseError(format!(
                "Unexpected token after query: {:?}",
                self.current_token()
            )));
        }

        Ok(query)
    }

    /// Parse the right-hand operand of a set operation: either a parenthesized
    /// query `(FOR ... RETURN ...)` or a plain query block starting with a
    /// query keyword (FOR/LET/WITH/RETURN/mutation/DDL).
    fn parse_set_operation_operand(&mut self) -> DbResult<Query> {
        if matches!(self.current_token(), Token::LeftParen) && starts_query(self.peek_token(1)) {
            self.advance();
            let query = self.parse_query(false)?;
            self.expect(Token::RightParen)?;
            Ok(query)
        } else if starts_query(self.current_token()) {
            // A bare operand is one block only: the operator after it belongs
            // to the enclosing chain, not to this operand.
            self.parse_query_block()
        } else {
            Err(DbError::ParseError(
                "Expected a query after UNION/INTERSECT/EXCEPT, e.g. UNION (FOR ...)".to_string(),
            ))
        }
    }
}

/// Tell each mutation clause whether the block reads `OLD` / `NEW`, so the
/// executor binds them only when something looks (binding `OLD` costs a read
/// per row, and `NEW` on a bulk UPDATE forces the per-row path).
fn mark_mutation_bindings(query: &mut Query) {
    let has_mutation = query.body_clauses.iter().any(|c| {
        matches!(
            c,
            BodyClause::Insert(_)
                | BodyClause::Update(_)
                | BodyClause::Upsert(_)
                | BodyClause::Remove(_)
        )
    });
    if !has_mutation {
        return;
    }
    let reads_old = query_references_variable(query, "OLD");
    let reads_new = query_references_variable(query, "NEW");
    for clause in &mut query.body_clauses {
        match clause {
            BodyClause::Insert(i) => {
                i.binds_old = reads_old;
                i.binds_new = reads_new;
            }
            BodyClause::Update(u) => {
                u.binds_old = reads_old;
                u.binds_new = reads_new;
            }
            BodyClause::Upsert(u) => u.binds_old = reads_old,
            BodyClause::Remove(r) => r.binds_old = reads_old,
            _ => {}
        }
    }
}

/// True when this token can open a query block.
fn starts_query(token: &Token) -> bool {
    matches!(
        token,
        Token::For
            | Token::Let
            | Token::Return
            | Token::Insert
            | Token::Update
            | Token::Replace
            | Token::Remove
            | Token::Upsert
            | Token::With
            | Token::Create
            | Token::Refresh
    ) || matches!(token, Token::Identifier(id) if id.eq_ignore_ascii_case("EXPLAIN"))
}

/// Append one set operation to a chain, honouring SQL precedence.
///
/// `INTERSECT` binds tighter than `UNION` / `EXCEPT`, so it groups with the
/// operand immediately before it rather than with everything accumulated so
/// far: `a UNION b INTERSECT c` becomes `a UNION (b INTERSECT c)`. Operators of
/// equal precedence chain left to right, which is what a flat list means to the
/// executor.
fn push_set_operation(ops: &mut Vec<SetOperationClause>, op: SetOperator, operand: Query) {
    let is_intersect = op == SetOperator::Intersect;
    let clause = SetOperationClause {
        op,
        query: Box::new(operand),
    };

    if is_intersect {
        if let Some(previous) = ops.last_mut() {
            previous.query.set_operations.push(clause);
            return;
        }
    }

    ops.push(clause);
}

/// Result of parsing a FOR clause - could be regular FOR or graph traversal.
/// `For` is boxed so the enum stays under clippy's `large_enum_variant` limit
/// once `ForClause` carries a `SAMPLE` expression.
pub enum ForOrGraph {
    For(Box<ForClause>),
    GraphTraversal(GraphTraversalClause),
    ShortestPath(ShortestPathClause),
}

impl Parser {
    /// Try to parse FOR as either regular FOR or graph traversal
    /// Syntax detection:
    /// - Regular FOR: FOR v IN collection
    /// - Graph: FOR v[, e] IN [depth..depth] OUTBOUND|INBOUND|ANY start edge_coll
    /// - Shortest Path: FOR v[, e] IN SHORTEST_PATH start TO end OUTBOUND|... edge_coll
    pub fn try_parse_for_or_graph(&mut self) -> DbResult<ForOrGraph> {
        self.expect(Token::For)?;

        // Parse first variable
        let first_var = if let Token::Identifier(name) = self.current_token() {
            let var = name.clone();
            self.advance();
            var
        } else {
            return Err(DbError::ParseError(
                "Expected variable name after FOR".to_string(),
            ));
        };

        // Optional second (edge) and third (path) variables
        let second_var = if matches!(self.current_token(), Token::Comma) {
            self.advance(); // consume comma
            if let Token::Identifier(name) = self.current_token() {
                let var = name.clone();
                self.advance();
                Some(var)
            } else {
                return Err(DbError::ParseError(
                    "Expected variable name after comma".to_string(),
                ));
            }
        } else {
            None
        };
        let path_var = if second_var.is_some() && matches!(self.current_token(), Token::Comma) {
            self.advance();
            if let Token::Identifier(name) = self.current_token() {
                let var = name.clone();
                self.advance();
                Some(var)
            } else {
                return Err(DbError::ParseError(
                    "Expected path variable after second comma".to_string(),
                ));
            }
        } else {
            None
        };

        self.expect(Token::In)?;

        // AQL writes the direction first: `FOR v IN OUTBOUND SHORTEST_PATH
        // a TO b edges` (card #1201). Taken as the same clause as
        // `SHORTEST_PATH a TO b OUTBOUND edges`.
        let path_keyword = |p: &Self, at: usize| {
            matches!(p.peek_token(at), Token::ShortestPath)
                || matches!(p.peek_token(at), Token::Identifier(name)
                    if ["ALL_SHORTEST_PATHS", "K_SHORTEST_PATHS", "K_PATHS"]
                        .contains(&name.to_ascii_uppercase().as_str()))
        };
        if matches!(
            self.current_token(),
            Token::Outbound | Token::Inbound | Token::Any
        ) && path_keyword(self, 1)
        {
            let leading = match self.current_token() {
                Token::Outbound => EdgeDirection::Outbound,
                Token::Inbound => EdgeDirection::Inbound,
                _ => EdgeDirection::Any,
            };
            self.advance();
            let mut sp_clause =
                self.parse_shortest_path_clause_with(first_var, second_var, Some(leading))?;
            sp_clause.path_var = path_var;
            return Ok(ForOrGraph::ShortestPath(sp_clause));
        }

        // Now detect what type of FOR this is
        // If we see SHORTEST_PATH, it's a shortest path query
        if matches!(self.current_token(), Token::ShortestPath)
            || self.ident_eq("ALL_SHORTEST_PATHS")
            || self.ident_eq("K_SHORTEST_PATHS")
            || self.ident_eq("K_PATHS")
        {
            let mut sp_clause = self.parse_shortest_path_clause(first_var, second_var)?;
            sp_clause.path_var = path_var;
            return Ok(ForOrGraph::ShortestPath(sp_clause));
        }

        // If we see a number (depth) or OUTBOUND/INBOUND/ANY, it's a graph traversal
        // If we see a number (depth) or OUTBOUND/INBOUND/ANY, it's a graph traversal
        let is_graph = if matches!(
            self.current_token(),
            Token::Outbound | Token::Inbound | Token::Any
        ) {
            true
        } else if matches!(self.current_token(), Token::Integer(_) | Token::Float(_)) {
            // Check if this is a graph traversal depth or just a range expression
            // Graph traversal: [min..max] OUTBOUND... or [depth] OUTBOUND...
            // Range expression: min..max ...

            // Look ahead to see if we find OUTBOUND/INBOUND/ANY
            if matches!(
                self.peek_token(1),
                Token::Outbound | Token::Inbound | Token::Any
            ) {
                // Case: 1 OUTBOUND ...
                true
            } else if matches!(self.peek_token(1), Token::DotDot) {
                // Case: 1..
                if matches!(self.peek_token(2), Token::Integer(_) | Token::Float(_)) {
                    // Case: 1..2
                    if matches!(
                        self.peek_token(3),
                        Token::Outbound | Token::Inbound | Token::Any
                    ) {
                        // Case: 1..2 OUTBOUND ...
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if is_graph {
            let mut gt_clause = self.parse_graph_traversal_clause(first_var, second_var)?;
            gt_clause.path_var = path_var;
            return Ok(ForOrGraph::GraphTraversal(gt_clause));
        }

        // Otherwise it's a regular FOR clause
        // If we had a second variable, that's an error for regular FOR
        if second_var.is_some() {
            return Err(DbError::ParseError(
                "Second variable only allowed in graph traversals".to_string(),
            ));
        }

        // A bare identifier is a collection or variable — unless the next
        // token continues an expression: `FOR d IN DATE_SERIES(...)`,
        // `FOR t IN doc.tags`, `FOR x IN rows[0]`, `FOR i IN n..10`,
        // `FOR x IN list |> SORTED()`, `FOR x IN maybe ?? []`. Those used to
        // stop after the identifier and fail on the next token.
        let continues_expression = matches!(
            self.peek_token(1),
            Token::LeftParen
                | Token::Dot
                | Token::QuestionDot
                | Token::LeftBracket
                | Token::DotDot
                | Token::PipeRight
                | Token::NullCoalesce
                | Token::DoublePipe
                | Token::Plus
                | Token::Minus
                | Token::Star
                | Token::Slash
                | Token::Percent
                | Token::Question
        );
        if let (Token::Identifier(name), false) = (self.current_token(), continues_expression) {
            let n = name.clone();
            self.advance();

            let system_time = self.parse_system_time_as_of()?;
            let valid_time = self.parse_valid_time()?;
            let sample = self.parse_sample()?;
            let options = self.parse_for_options()?;
            Ok(ForOrGraph::For(Box::new(ForClause {
                variable: first_var,
                collection: n.clone(),
                source_variable: Some(n),
                source_expression: None,
                system_time,
                valid_time,
                options,
                sample,
            })))
        } else {
            // Parse as expression (e.g., 1..5, [1, 2, 3], etc.)
            let expr = self.parse_expression()?;
            let sample = self.parse_sample()?;
            let options = self.parse_for_options()?;
            Ok(ForOrGraph::For(Box::new(ForClause {
                variable: first_var,
                collection: String::new(),
                source_variable: None,
                source_expression: Some(expr),
                system_time: None,
                valid_time: None,
                options,
                sample,
            })))
        }
    }
}

/// Parse an SDBQL query string into an AST
/// An `EXPLAIN` in a block nested in `query`: a set-operation operand, a
/// CTE body or a subquery, at any depth.
fn explains_inside(query: &Query) -> bool {
    /// `q` or a query it is made of without an expression between them (a
    /// set-operation operand, a CTE, a materialized view's query) explains.
    fn explains(q: &Query) -> bool {
        q.explain.is_some()
            || q.set_operations.iter().any(|op| explains(&op.query))
            || q.with_clause
                .as_ref()
                .is_some_and(|with| with.ctes.iter().any(|cte| explains(&cte.query)))
            || q.create_materialized_view_clause
                .as_ref()
                .is_some_and(|c| explains(&c.query))
    }
    // Every subquery once: `query_any_expression` descends into each by
    // itself, so the predicate only looks at the one it is given. It used to
    // walk the subquery again from there, twice the work at each level of
    // nesting: a 4 KB query of nested subqueries took 5 s to parse (a
    // fuzzer timeout, card #1178).
    query.set_operations.iter().any(|op| explains(&op.query))
        || query
            .with_clause
            .as_ref()
            .is_some_and(|with| with.ctes.iter().any(|cte| explains(&cte.query)))
        || query
            .create_materialized_view_clause
            .as_ref()
            .is_some_and(|c| explains(&c.query))
        || crate::sdbql::ast::query_any_expression(
            query,
            &mut |e| matches!(e, Expression::Subquery(q) if explains(q)),
        )
}

pub fn parse(input: &str) -> DbResult<Query> {
    let mut parser = Parser::new(input)?;
    parser.parse()
}
