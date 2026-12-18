//! Clause parsing methods for SDBQL.
//!
//! This module contains methods for parsing SDBQL clauses such as:
//! - LET clauses
//! - FOR clauses
//! - FILTER clauses
//! - JOIN clauses
//! - INSERT/UPDATE/REMOVE/UPSERT clauses
//! - COLLECT clauses
//! - SORT/LIMIT/RETURN clauses
//! - Graph traversal clauses

use super::Parser;
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;
use crate::sdbql::lexer::Token;
use serde_json::Value;

impl Parser {
    /// Parse LET clause with support for multiple comma-separated bindings
    /// e.g., LET a = 1, b = 2, c = 3
    pub fn parse_let_clause(&mut self) -> DbResult<Vec<LetClause>> {
        self.expect(Token::Let)?;

        let mut clauses = Vec::new();

        loop {
            let variable = if let Token::Identifier(name) = self.current_token() {
                let var = name.clone();
                self.advance();
                var
            } else {
                return Err(DbError::ParseError(
                    "Expected variable name after LET".to_string(),
                ));
            };

            self.expect(Token::Assign)?;

            let expression = self.parse_expression()?;

            clauses.push(LetClause {
                variable,
                expression,
            });

            // Check for comma to continue parsing more bindings
            if matches!(self.current_token(), Token::Comma) {
                self.advance(); // consume comma
            } else {
                break;
            }
        }

        Ok(clauses)
    }

    pub fn parse_create_stream_clause(&mut self) -> DbResult<CreateStreamClause> {
        self.expect(Token::Create)?;
        self.expect(Token::Stream)?;

        let name = if let Token::Identifier(n) = self.current_token() {
            let name = n.clone();
            self.advance();
            name
        } else {
            return Err(DbError::ParseError("Expected stream name".to_string()));
        };

        self.expect(Token::As)?;

        Ok(CreateStreamClause { name })
    }

    pub fn parse_create_materialized_view_clause(
        &mut self,
    ) -> DbResult<CreateMaterializedViewClause> {
        self.expect(Token::Create)?;
        self.expect(Token::Materialized)?;
        self.expect(Token::View)?;

        let name = if let Token::Identifier(n) = self.current_token() {
            let name = n.clone();
            self.advance();
            name
        } else {
            return Err(DbError::ParseError("Expected view name".to_string()));
        };

        // Optional auto-refresh: CREATE MATERIALIZED VIEW name REFRESH "5m" AS ...
        let refresh_schedule = if matches!(self.current_token(), Token::Refresh) {
            self.advance();
            match self.current_token() {
                Token::String(s) => {
                    let interval = s.clone();
                    self.advance();
                    Some(interval)
                }
                _ => {
                    return Err(DbError::ParseError(
                        "Expected a refresh interval string after REFRESH, e.g. REFRESH \"5m\""
                            .to_string(),
                    ))
                }
            }
        } else {
            None
        };

        self.expect(Token::As)?;

        // Parse the inner query - false means don't check for trailing tokens (as we might be inside a larger structure, though unlikely for MV)
        // But importantly, we want to parse the Full Query structure.
        let query = self.parse_query(false)?;

        Ok(CreateMaterializedViewClause {
            query_text: self.view_source.take(),
            name,
            query: Box::new(query),
            refresh_schedule,
        })
    }

    pub fn parse_refresh_materialized_view_clause(
        &mut self,
    ) -> DbResult<RefreshMaterializedViewClause> {
        self.expect(Token::Refresh)?;
        self.expect(Token::Materialized)?;
        self.expect(Token::View)?;

        let name = if let Token::Identifier(n) = self.current_token() {
            let name = n.clone();
            self.advance();
            name
        } else {
            return Err(DbError::ParseError("Expected view name".to_string()));
        };

        Ok(RefreshMaterializedViewClause { name })
    }

    pub fn parse_window_clause(&mut self) -> DbResult<WindowClause> {
        self.expect(Token::Window)?;

        let window_type = match self.current_token() {
            Token::Tumbling => {
                self.advance();
                WindowType::Tumbling
            }
            Token::Sliding => {
                self.advance();
                WindowType::Sliding
            }
            _ => {
                return Err(DbError::ParseError(
                    "Expected TUMBLING or SLIDING".to_string(),
                ))
            }
        };

        // Expect (SIZE "duration")
        self.expect(Token::LeftParen)?;
        self.expect(Token::Size)?;

        let duration = if let Token::String(s) = self.current_token() {
            let d = s.clone();
            self.advance();
            d
        } else {
            return Err(DbError::ParseError("Expected duration string".to_string()));
        };

        self.expect(Token::RightParen)?;

        Ok(WindowClause {
            window_type,
            duration,
        })
    }

    pub fn parse_filter_clause(&mut self) -> DbResult<FilterClause> {
        self.expect(Token::Filter)?;
        let expression = self.parse_expression()?;
        Ok(FilterClause { expression })
    }

    /// Parse JOIN clause: [LEFT|RIGHT|FULL [OUTER]] JOIN collection ON condition
    /// Variable is automatically derived from collection name
    pub fn parse_join_clause(&mut self) -> DbResult<JoinClause> {
        // Check for optional join type keyword
        let join_type = if self.ident_eq("SEMI") {
            self.advance();
            JoinType::Semi
        } else if self.ident_eq("ANTI") {
            self.advance();
            JoinType::Anti
        } else if self.ident_eq("ASOF") {
            self.advance();
            JoinType::Asof
        } else if matches!(self.current_token(), Token::Left) {
            self.advance(); // consume LEFT
            JoinType::Left
        } else if matches!(self.current_token(), Token::Right) {
            self.advance(); // consume RIGHT
            JoinType::Right
        } else if matches!(self.current_token(), Token::Full) {
            self.advance(); // consume FULL
                            // Check for optional OUTER keyword
            if matches!(self.current_token(), Token::Outer) {
                self.advance(); // consume OUTER
            }
            JoinType::FullOuter
        } else {
            JoinType::Inner
        };

        // Expect JOIN keyword
        self.expect(Token::Join)?;

        // Parse collection name (variable will be same as collection)
        let collection = if let Token::Identifier(name) = self.current_token() {
            let coll = name.clone();
            self.advance();
            coll
        } else {
            return Err(DbError::ParseError(
                "Expected collection name after JOIN".to_string(),
            ));
        };

        let variable = if matches!(join_type, JoinType::Semi | JoinType::Anti) {
            if let Token::Identifier(alias) = self.current_token() {
                let name = alias.clone();
                self.advance();
                name
            } else {
                collection.clone()
            }
        } else {
            collection.clone()
        };
        // Expect ON keyword
        self.expect(Token::On)?;

        // Parse join condition expression
        let condition = self.parse_expression()?;

        let asof = if matches!(join_type, JoinType::Asof) || self.ident_eq("ASOF") {
            Some(self.parse_asof_spec()?)
        } else {
            None
        };

        Ok(JoinClause {
            join_type,
            variable,
            collection,
            condition,
            asof,
        })
    }

    fn parse_asof_spec(&mut self) -> DbResult<AsofSpec> {
        if self.ident_eq("ASOF") {
            self.advance();
        }
        let left_time = self.parse_expression()?;
        self.expect(Token::Comma)?;
        let right_time = self.parse_expression()?;
        let strategy = if self.ident_eq("BACKWARD") {
            self.advance();
            AsofStrategy::Backward
        } else if self.ident_eq("FORWARD") {
            self.advance();
            AsofStrategy::Forward
        } else if self.ident_eq("NEAREST") {
            self.advance();
            AsofStrategy::Nearest
        } else {
            AsofStrategy::Backward
        };
        let tolerance = if self.ident_eq("TOLERANCE") {
            self.advance();
            Some(self.parse_expression()?)
        } else {
            None
        };
        Ok(AsofSpec {
            left_time,
            right_time,
            strategy,
            tolerance,
        })
    }

    pub fn parse_system_time_as_of(&mut self) -> DbResult<Option<Expression>> {
        if !self.ident_eq("SYSTEM_TIME") {
            return Ok(None);
        }
        self.advance();
        if !self.ident_eq("AS") && !matches!(self.current_token(), Token::As) {
            return Err(DbError::ParseError(
                "Expected AS OF after SYSTEM_TIME".to_string(),
            ));
        }
        self.advance();
        if !self.ident_eq("OF") {
            return Err(DbError::ParseError(
                "Expected OF after SYSTEM_TIME AS".to_string(),
            ));
        }
        self.advance();
        Ok(Some(self.parse_expression()?))
    }

    /// `INSERT doc INTO|IN collection [OPTIONS {...}]`. AQL accepts both
    /// `INTO` and `IN`; the document stops before a clause `IN`.
    pub fn parse_insert_clause(&mut self) -> DbResult<InsertClause> {
        self.expect(Token::Insert)?;
        let document = self.parse_expression_no_in()?;
        if matches!(self.current_token(), Token::Into | Token::In) {
            self.advance();
        } else {
            return Err(DbError::ParseError(format!(
                "Expected INTO or IN after the INSERT document, got {:?}",
                self.current_token()
            )));
        }

        let collection = self.parse_mutation_collection("INTO")?;
        let options = self.parse_mutation_options("INSERT")?;

        Ok(InsertClause {
            document,
            collection,
            options,
            binds_new: false,
            binds_old: false,
        })
    }

    /// `UPDATE doc [WITH changes] IN coll [OPTIONS {...}]` and the same shape
    /// for `REPLACE`. Without `WITH`, the document is both the selector (its
    /// `_key`) and the patch / replacement.
    pub fn parse_update_clause(&mut self) -> DbResult<UpdateClause> {
        let replace = matches!(self.current_token(), Token::Replace);
        let keyword = if replace { "REPLACE" } else { "UPDATE" };
        self.advance(); // UPDATE / REPLACE

        // The selector stops before `IN` for the WITH-less form.
        let selector = self.parse_expression_no_in()?;

        let changes = if matches!(self.current_token(), Token::With) {
            self.advance();
            self.parse_expression_no_in()?
        } else {
            selector.clone()
        };

        if !matches!(self.current_token(), Token::In | Token::Into) {
            return Err(DbError::ParseError(format!(
                "Expected WITH or IN after the {} document, got {:?}",
                keyword,
                self.current_token()
            )));
        }
        self.advance();

        let collection = self.parse_mutation_collection("IN")?;
        let options = self.parse_mutation_options(keyword)?;

        Ok(UpdateClause {
            selector,
            changes,
            collection,
            replace,
            options,
            binds_old: false,
            binds_new: false,
        })
    }

    pub fn parse_remove_clause(&mut self) -> DbResult<RemoveClause> {
        self.expect(Token::Remove)?;

        // The selector stops before the clause's `IN collection`.
        let selector = self.parse_expression_no_in()?;

        self.expect_in_or_into("REMOVE")?;
        let collection = self.parse_mutation_collection("IN")?;
        let options = self.parse_mutation_options("REMOVE")?;

        Ok(RemoveClause {
            selector,
            collection,
            options,
            binds_old: false,
        })
    }

    pub fn parse_upsert_clause(&mut self) -> DbResult<UpsertClause> {
        self.expect(Token::Upsert)?;

        let search = self.parse_expression_no_in()?;

        self.expect(Token::Insert)?;

        let insert = self.parse_expression_no_in()?;

        // Expect UPDATE or REPLACE
        let replace = if matches!(self.current_token(), Token::Replace) {
            self.advance();
            true
        } else {
            self.expect(Token::Update)?;
            false
        };

        let update = self.parse_expression_no_in()?;

        self.expect_in_or_into("UPSERT")?;
        let collection = self.parse_mutation_collection("IN")?;
        let options = self.parse_mutation_options("UPSERT")?;

        Ok(UpsertClause {
            search,
            insert,
            update,
            collection,
            replace,
            options,
            binds_old: false,
        })
    }

    /// Consume the `IN` (or AQL's alternative `INTO`) before a collection.
    fn expect_in_or_into(&mut self, statement: &str) -> DbResult<()> {
        if matches!(self.current_token(), Token::In | Token::Into) {
            self.advance();
            Ok(())
        } else {
            Err(DbError::ParseError(format!(
                "Expected IN after the {} expression, got {:?}",
                statement,
                self.current_token()
            )))
        }
    }

    /// The collection name after a mutation's `INTO` / `IN`.
    fn parse_mutation_collection(&mut self, after: &str) -> DbResult<String> {
        if let Token::Identifier(name) = self.current_token() {
            let coll = name.clone();
            self.advance();
            Ok(coll)
        } else {
            Err(DbError::ParseError(format!(
                "Expected collection name after {}",
                after
            )))
        }
    }

    /// Parse an optional `OPTIONS { key: literal, ... }` object.
    ///
    /// Values must be literals (bind parameters are not resolved at parse
    /// time). Returns the pairs in source order, or `None` without OPTIONS.
    pub fn parse_literal_options(
        &mut self,
        context: &str,
    ) -> DbResult<Option<Vec<(String, Value)>>> {
        if !self.ident_eq("OPTIONS") {
            return Ok(None);
        }
        self.advance();
        if !matches!(self.current_token(), Token::LeftBrace) {
            return Err(DbError::ParseError(format!(
                "Expected an object literal after OPTIONS in {}",
                context
            )));
        }
        let Expression::Object(pairs) = self.parse_object_expression()? else {
            unreachable!("parse_object_expression returns an Object");
        };
        let mut out = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            match value {
                Expression::Literal(v) => out.push((key, v)),
                Expression::Array(items) => {
                    // `["a", "b"]` parses as an Array of literals.
                    let mut values = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            Expression::Literal(v) => values.push(v),
                            _ => return Err(options_literal_error(context, &key)),
                        }
                    }
                    out.push((key, Value::Array(values)));
                }
                _ => return Err(options_literal_error(context, &key)),
            }
        }
        Ok(Some(out))
    }

    /// `OPTIONS { ignoreErrors, keepNull, mergeObjects, overwriteMode }` on a
    /// mutation. AQL options that have no meaning here (`waitForSync`,
    /// `ignoreRevs`, `exclusive`, `refillIndexCaches`, `ignoreErrors` on a
    /// statement where nothing fails, ...) are accepted and ignored so AQL
    /// queries port unchanged; an unknown key is an error, since it is almost
    /// always a typo.
    fn parse_mutation_options(&mut self, statement: &str) -> DbResult<MutationOptions> {
        let mut options = MutationOptions::default();
        let Some(pairs) = self.parse_literal_options(statement)? else {
            return Ok(options);
        };
        for (key, value) in pairs {
            match key.as_str() {
                "ignoreErrors" => options.ignore_errors = option_bool(statement, &key, &value)?,
                "keepNull" => options.keep_null = Some(option_bool(statement, &key, &value)?),
                "mergeObjects" => {
                    options.merge_objects = Some(option_bool(statement, &key, &value)?)
                }
                "overwriteMode" if statement == "INSERT" => {
                    let mode = value.as_str().unwrap_or_default().to_ascii_lowercase();
                    options.overwrite_mode = Some(match mode.as_str() {
                        "ignore" => OverwriteMode::Ignore,
                        "replace" => OverwriteMode::Replace,
                        "update" => OverwriteMode::Update,
                        "conflict" => OverwriteMode::Conflict,
                        _ => {
                            return Err(DbError::ParseError(format!(
                                "INSERT OPTIONS overwriteMode must be \"ignore\", \"replace\", \"update\" or \"conflict\", got {}",
                                value
                            )))
                        }
                    });
                }
                // Legacy AQL spelling: `overwrite: true` is overwriteMode "replace".
                "overwrite" if statement == "INSERT" => {
                    if option_bool(statement, &key, &value)? && options.overwrite_mode.is_none() {
                        options.overwrite_mode = Some(OverwriteMode::Replace);
                    }
                }
                "waitForSync" | "ignoreRevs" | "exclusive" | "refillIndexCaches"
                | "readOwnWrites" | "indexHint" | "forceIndexHint" => {}
                _ => {
                    return Err(DbError::ParseError(format!(
                        "Unknown {} option '{}'. Supported: ignoreErrors, keepNull, mergeObjects{}",
                        statement,
                        key,
                        if statement == "INSERT" {
                            ", overwriteMode"
                        } else {
                            ""
                        }
                    )))
                }
            }
        }
        Ok(options)
    }

    /// `FOR v IN coll OPTIONS { indexHint: "name" | ["a", "b"], forceIndexHint: bool }`.
    pub fn parse_for_options(&mut self) -> DbResult<Option<ForOptions>> {
        let Some(pairs) = self.parse_literal_options("FOR")? else {
            return Ok(None);
        };
        let mut options = ForOptions::default();
        for (key, value) in pairs {
            match key.as_str() {
                "indexHint" => {
                    options.index_hint = match value {
                        Value::String(s) => vec![s],
                        Value::Array(items) => items
                            .into_iter()
                            .map(|v| match v {
                                Value::String(s) => Ok(s),
                                other => Err(DbError::ParseError(format!(
                                    "FOR OPTIONS indexHint entries must be strings, got {}",
                                    other
                                ))),
                            })
                            .collect::<DbResult<Vec<_>>>()?,
                        other => {
                            return Err(DbError::ParseError(format!(
                            "FOR OPTIONS indexHint must be a string or an array of strings, got {}",
                            other
                        )))
                        }
                    };
                }
                "forceIndexHint" => options.force_index_hint = option_bool("FOR", &key, &value)?,
                "tag" => match value {
                    Value::String(tag) => options.tag = Some(tag),
                    other => {
                        return Err(DbError::ParseError(format!(
                            "FOR OPTIONS tag must be a string, got {}",
                            other
                        )))
                    }
                },
                // AQL knobs with no SoliDB equivalent.
                "useCache" | "lookahead" | "maxProjections" | "disableIndex"
                | "useIndexForSort" => {}
                _ => {
                    return Err(DbError::ParseError(format!(
                        "Unknown FOR option '{}'. Supported: indexHint, forceIndexHint, tag",
                        key
                    )))
                }
            }
        }
        Ok(Some(options))
    }

    /// Traversal `OPTIONS { uniqueVertices, uniqueEdges, order }`.
    fn parse_traversal_options(&mut self) -> DbResult<Option<TraversalOptions>> {
        let Some(pairs) = self.parse_literal_options("graph traversal")? else {
            return Ok(None);
        };
        let mut unique_vertices = None;
        let mut unique_edges = UniqueEdges::Path;
        let mut order = TraversalOrder::Bfs;
        for (key, value) in pairs {
            let text = value.as_str().map(|s| s.to_ascii_lowercase());
            match (key.as_str(), text.as_deref()) {
                ("uniqueVertices", Some("none")) => unique_vertices = Some(UniqueVertices::None),
                ("uniqueVertices", Some("path")) => unique_vertices = Some(UniqueVertices::Path),
                ("uniqueVertices", Some("global")) => {
                    unique_vertices = Some(UniqueVertices::Global)
                }
                ("uniqueEdges", Some("none")) => unique_edges = UniqueEdges::None,
                ("uniqueEdges", Some("path")) => unique_edges = UniqueEdges::Path,
                ("order", Some("bfs")) => order = TraversalOrder::Bfs,
                ("order", Some("dfs")) => order = TraversalOrder::Dfs,
                // Legacy AQL spelling of order.
                ("bfs", _) => {
                    order = if option_bool("graph traversal", &key, &value)? {
                        TraversalOrder::Bfs
                    } else {
                        TraversalOrder::Dfs
                    }
                }
                ("uniqueVertices", _) => {
                    return Err(DbError::ParseError(format!(
                        "Traversal OPTIONS uniqueVertices must be \"none\", \"path\" or \"global\", got {}",
                        value
                    )))
                }
                ("uniqueEdges", _) => {
                    return Err(DbError::ParseError(format!(
                        "Traversal OPTIONS uniqueEdges must be \"none\" or \"path\", got {}",
                        value
                    )))
                }
                ("order", _) => {
                    return Err(DbError::ParseError(format!(
                        "Traversal OPTIONS order must be \"bfs\" or \"dfs\", got {}",
                        value
                    )))
                }
                _ => {
                    return Err(DbError::ParseError(format!(
                        "Unknown traversal option '{}'. Supported: uniqueVertices, uniqueEdges, order",
                        key
                    )))
                }
            }
        }
        // Unspecified vertex uniqueness: global for BFS (SoliDB's historical
        // behaviour), none for DFS (AQL's default). Global uniqueness under
        // DFS would depend on visit order, which is why AQL rejects it.
        let unique_vertices = match (unique_vertices, order) {
            (Some(UniqueVertices::Global), TraversalOrder::Dfs) => {
                return Err(DbError::ParseError(
                    "Traversal OPTIONS uniqueVertices: \"global\" requires order: \"bfs\""
                        .to_string(),
                ))
            }
            (Some(u), _) => u,
            (None, TraversalOrder::Bfs) => UniqueVertices::Global,
            (None, TraversalOrder::Dfs) => UniqueVertices::None,
        };
        Ok(Some(TraversalOptions {
            unique_vertices,
            unique_edges,
            order,
        }))
    }

    /// Parse COLLECT clause: COLLECT var = expr [, var = expr]* [INTO var] [WITH COUNT INTO var] [AGGREGATE var = FUNC(expr), ...]
    pub fn parse_collect_clause(&mut self) -> DbResult<CollectClause> {
        self.expect(Token::Collect)?;

        let mut group_vars = Vec::new();
        let mut into_var = None;
        let mut keep_vars = Vec::new();
        let mut count_var = None;
        let mut aggregates = Vec::new();

        // Parse group variables: var = expr [, var = expr]*
        // Note: Can't use while let here - need peek-ahead logic to check for assignment token
        #[allow(clippy::while_let_loop)]
        loop {
            // Check if we have a variable name followed by =
            // Need to peek ahead to not consume tokens meant for other clauses
            if let Token::Identifier(var_name) = self.current_token() {
                // Peek: check if next token is = (assignment)
                if let Some(next) = self.tokens.get(self.position + 1) {
                    if !matches!(next, Token::Assign) {
                        // Not a group variable assignment, stop parsing group vars
                        break;
                    }
                } else {
                    break;
                }

                let name = var_name.clone();
                self.advance(); // consume identifier
                self.advance(); // consume =

                // Parse the grouping expression
                let expr = self.parse_expression()?;
                group_vars.push((name, expr));

                // Check for comma for more group variables
                if matches!(self.current_token(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        // ROLLUP / CUBE follow the group variables and precede INTO,
        // WITH COUNT, AGGREGATE and OPTIONS. The two are mutually exclusive.
        let grouping =
            if self.ident_eq("ROLLUP") {
                self.advance();
                Grouping::Rollup
            } else if self.ident_eq("CUBE") {
                self.advance();
                Grouping::Cube
            } else if self.ident_eq("GROUPING") {
                self.advance();
                if !self.ident_eq("SETS") || !(1..=31).contains(&group_vars.len()) {
                    return Err(DbError::ParseError(
                        "Expected GROUPING SETS with 1..31 variables".into(),
                    ));
                }
                self.advance();
                self.expect(Token::LeftParen)?;
                let mut sets = Vec::new();
                let mut seen = std::collections::HashSet::new();
                loop {
                    self.expect(Token::LeftParen)?;
                    let mut mask = (1u32 << group_vars.len()) - 1;
                    if !matches!(self.current_token(), Token::RightParen) {
                        loop {
                            let Token::Identifier(name) = self.current_token() else {
                                return Err(DbError::ParseError(
                                    "Expected a group variable".into(),
                                ));
                            };
                            let idx = group_vars.iter().position(|(v, _)| v == name).ok_or_else(
                                || DbError::ParseError(format!("Unknown group variable {name}")),
                            )?;
                            if mask & (1 << idx) == 0 {
                                return Err(DbError::ParseError(format!(
                                    "Repeated group variable {name}"
                                )));
                            }
                            mask &= !(1 << idx);
                            self.advance();
                            if !matches!(self.current_token(), Token::Comma) {
                                break;
                            }
                            self.advance();
                        }
                    }
                    self.expect(Token::RightParen)?;
                    if !seen.insert(mask) {
                        return Err(DbError::ParseError("Duplicate grouping set".into()));
                    }
                    sets.push(mask);
                    if !matches!(self.current_token(), Token::Comma) {
                        break;
                    }
                    self.advance();
                }
                self.expect(Token::RightParen)?;
                Grouping::Sets(sets)
            } else {
                Grouping::None
            };
        if self.ident_eq("ROLLUP") || self.ident_eq("CUBE") {
            return Err(DbError::ParseError(
                "ROLLUP and CUBE each appear once, after the group variables, and not together"
                    .to_string(),
            ));
        }

        // The remaining sections may come in AQL order (AGGREGATE before
        // INTO) or SoliDB's historical order (INTO, WITH COUNT, AGGREGATE);
        // each appears at most once, OPTIONS last.
        let mut into_expr = None;
        let mut method = None;
        let mut seen_into = false;
        let mut seen_count = false;
        let mut seen_aggregate = false;
        loop {
            if matches!(self.current_token(), Token::Into) && !seen_into {
                seen_into = true;
                self.advance(); // consume INTO
                if let Token::Identifier(var_name) = self.current_token() {
                    into_var = Some(var_name.clone());
                    self.advance();
                } else {
                    return Err(DbError::ParseError(
                        "Expected variable name after INTO".to_string(),
                    ));
                }

                // INTO g = expr: project each member through expr.
                if matches!(self.current_token(), Token::Assign) {
                    self.advance();
                    into_expr = Some(self.parse_expression()?);
                }

                // Optional KEEP restriction: only listed variables are stored in
                // the group arrays.
                if self.ident_eq("KEEP") {
                    if into_expr.is_some() {
                        return Err(DbError::ParseError(
                            "COLLECT ... INTO var = expr cannot be combined with KEEP".to_string(),
                        ));
                    }
                    self.advance();
                    loop {
                        if let Token::Identifier(var_name) = self.current_token() {
                            keep_vars.push(var_name.clone());
                            self.advance();
                        } else {
                            return Err(DbError::ParseError(
                                "Expected variable name after KEEP".to_string(),
                            ));
                        }
                        if matches!(self.current_token(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
            } else if matches!(self.current_token(), Token::With) && !seen_count {
                seen_count = true;
                self.advance(); // consume WITH
                                // The lexer hands `COUNT` over as an identifier (it is also the
                                // aggregate function name), never as `Token::Count`.
                if !matches!(self.current_token(), Token::Count) && !self.ident_eq("COUNT") {
                    return Err(DbError::ParseError(
                        "Expected COUNT after WITH in COLLECT".to_string(),
                    ));
                }
                self.advance(); // consume COUNT

                if !matches!(self.current_token(), Token::Into) {
                    return Err(DbError::ParseError(
                        "Expected INTO after WITH COUNT".to_string(),
                    ));
                }
                self.advance(); // consume INTO

                if let Token::Identifier(var_name) = self.current_token() {
                    count_var = Some(var_name.clone());
                    self.advance();
                } else {
                    return Err(DbError::ParseError(
                        "Expected variable name after WITH COUNT INTO".to_string(),
                    ));
                }
            } else if matches!(self.current_token(), Token::Aggregate) && !seen_aggregate {
                seen_aggregate = true;
                self.advance(); // consume AGGREGATE
                self.parse_collect_aggregates(&mut aggregates)?;
            } else {
                break;
            }
        }

        if let Some(pairs) = self.parse_literal_options("COLLECT")? {
            for (key, value) in pairs {
                match (key.as_str(), value.as_str().map(|s| s.to_ascii_lowercase())) {
                    ("method", Some(m)) if m == "hash" => method = Some(CollectMethod::Hash),
                    ("method", Some(m)) if m == "sorted" => method = Some(CollectMethod::Sorted),
                    ("method", _) => {
                        return Err(DbError::ParseError(format!(
                            "COLLECT OPTIONS method must be \"hash\" or \"sorted\", got {}",
                            value
                        )))
                    }
                    _ => {
                        return Err(DbError::ParseError(format!(
                            "Unknown COLLECT option '{}'. Supported: method",
                            key
                        )))
                    }
                }
            }
        }

        Ok(CollectClause {
            group_vars,
            into_var,
            keep_vars,
            count_var,
            aggregates,
            into_expr,
            method,
            grouping,
        })
    }

    /// `var = FUNC(expr) [, ...]` after `AGGREGATE`.
    fn parse_collect_aggregates(&mut self, aggregates: &mut Vec<AggregateExpr>) -> DbResult<()> {
        // Note: Can't use while let here - need complex nested parsing logic
        #[allow(clippy::while_let_loop)]
        loop {
            // Parse var = FUNC(expr)
            if let Token::Identifier(var_name) = self.current_token() {
                let var = var_name.clone();
                self.advance();

                self.expect(Token::Assign)?;

                // Parse function call: FUNC(expr)
                // Note: COUNT is handled as Identifier with uppercase conversion
                let func = match self.current_token() {
                    Token::Identifier(name) => {
                        let func = name.to_uppercase();
                        self.advance();
                        func
                    }
                    _ => {
                        return Err(DbError::ParseError(
                            "Expected aggregate function name".to_string(),
                        ));
                    }
                };

                self.expect(Token::LeftParen)?;

                // Parse optional argument
                let arg = if matches!(self.current_token(), Token::RightParen) {
                    None
                } else {
                    Some(self.with_in_allowed(|p| p.parse_expression())?)
                };

                // Keep metric arguments in the expression tree so projection,
                // bind substitution and dependency checks see every input.
                if matches!(func.as_str(), "AGGREGATE_BY" | "AGGREGATE_EACH") {
                    let invalid = || {
                        DbError::ParseError("AGGREGATE_BY expects a key and named COUNT, COUNT_IF, SUM, AVG, MIN or MAX metrics".into())
                    };
                    let first = arg.ok_or_else(invalid)?;
                    self.expect(Token::Comma)?;
                    let second = self.with_in_allowed(|p| p.parse_expression())?;
                    let (key, spec, each) = if func == "AGGREGATE_EACH" {
                        let bad = || {
                            DbError::ParseError(
                                "AGGREGATE_EACH expects an array and two single-parameter lambdas"
                                    .into(),
                            )
                        };
                        self.expect(Token::Comma)?;
                        let third = self.with_in_allowed(|p| p.parse_expression())?;
                        let (
                            Expression::Lambda {
                                params: key_params,
                                body: key,
                            },
                            Expression::Lambda { params, body: spec },
                        ) = (second, third)
                        else {
                            return Err(bad());
                        };
                        if params.len() != 1 || key_params.len() != 1 {
                            return Err(bad());
                        }
                        (*key, *spec, Some((first, key_params, params)))
                    } else {
                        (first, second, None)
                    };
                    let Expression::Object(spec) = spec else {
                        return Err(invalid());
                    };
                    self.expect(Token::RightParen)?;
                    if spec.is_empty() {
                        return Err(invalid());
                    }
                    let mut inputs = Vec::new();
                    let mut options = Vec::new();
                    let mut names = std::collections::HashSet::new();
                    for (field, metric) in spec {
                        let Expression::FunctionCall { name, mut args } = metric else {
                            return Err(invalid());
                        };
                        let name = name.to_ascii_uppercase();
                        if field == "key"
                            || !names.insert(field.clone())
                            || !matches!(
                                (name.as_str(), args.len()),
                                ("COUNT", 0 | 1) | ("COUNT_IF" | "SUM" | "AVG" | "MIN" | "MAX", 1)
                            )
                        {
                            return Err(invalid());
                        }
                        options.push(Expression::Literal(serde_json::json!([
                            field,
                            name,
                            !args.is_empty()
                        ])));
                        inputs.push(
                            args.pop()
                                .unwrap_or(Expression::Literal(serde_json::Value::Null)),
                        );
                    }
                    let values = Expression::Array(inputs);
                    let argument = if let Some((source, key_params, params)) = each {
                        Expression::Array(vec![
                            source,
                            Expression::Lambda {
                                params: key_params,
                                body: Box::new(key),
                            },
                            Expression::Lambda {
                                params,
                                body: Box::new(values),
                            },
                        ])
                    } else {
                        Expression::Array(vec![key, values])
                    };
                    aggregates.push(AggregateExpr {
                        variable: var,
                        function: func,
                        argument: Some(argument),
                        options,
                        order: Vec::new(),
                        limit: None,
                    });
                    if matches!(self.current_token(), Token::Comma) {
                        self.advance();
                        continue;
                    }
                    break;
                }
                // Lower TOP_K_BY(value, key, k) to the bounded ordered
                // aggregate, retaining its input-order tie breaking.
                if func == "TOP_K_BY" {
                    let value = arg.ok_or_else(|| {
                        DbError::ParseError("TOP_K_BY needs a value, a key and k".into())
                    })?;
                    self.expect(Token::Comma)?;
                    let key = self.with_in_allowed(|p| p.parse_expression())?;
                    self.expect(Token::Comma)?;
                    let limit = match self.current_token() {
                        Token::Integer(k) if *k > 0 => *k as u64,
                        _ => {
                            return Err(DbError::ParseError(
                                "TOP_K_BY requires a positive integer limit".into(),
                            ))
                        }
                    };
                    self.advance();
                    self.expect(Token::RightParen)?;
                    aggregates.push(AggregateExpr {
                        variable: var,
                        function: "ARRAY_AGG".into(),
                        argument: Some(Expression::Array(vec![
                            value,
                            Expression::Array(vec![key]),
                        ])),
                        options: Vec::new(),
                        order: vec![true],
                        limit: Some(limit),
                    });
                    if matches!(self.current_token(), Token::Comma) {
                        self.advance();
                        continue;
                    }
                    break;
                }
                // Two arguments read on every row (`ARG_MAX(v, by)`,
                // `SUM_IF(x, cond)`): folded as the array of the two, which
                // every path evaluates as any other argument.
                // Compile FACET_IF into a lazy conditional. Ineligible
                // labels are neither evaluated nor retained.
                let (func, arg) = if func == "FACET_IF" {
                    let value = arg.ok_or_else(|| {
                        DbError::ParseError("FACET_IF requires a value and a condition".into())
                    })?;
                    self.expect(Token::Comma)?;
                    let condition = self.with_in_allowed(|p| p.parse_expression())?;
                    (
                        "FACET".to_owned(),
                        Some(Expression::Ternary {
                            condition: Box::new(condition),
                            true_expr: Box::new(value),
                            false_expr: Box::new(Expression::Literal(serde_json::Value::Null)),
                        }),
                    )
                } else {
                    (func, arg)
                };
                let arg = if func == "SPREAD_SUM" {
                    let start = arg.ok_or_else(|| {
                        DbError::ParseError("SPREAD_SUM needs four arguments".into())
                    })?;
                    self.expect(Token::Comma)?;
                    let end = self.with_in_allowed(|p| p.parse_expression())?;
                    self.expect(Token::Comma)?;
                    let amount = self.with_in_allowed(|p| p.parse_expression())?;
                    Some(Expression::Array(vec![start, end, amount]))
                } else if matches!(
                    func.as_str(),
                    "ARG_MIN_IF" | "ARG_MAX_IF" | "WEIGHTED_AVG_IF" | "OBJECT_AGG_IF"
                ) {
                    let value = arg.ok_or_else(|| {
                        DbError::ParseError(format!("{func} requires three arguments"))
                    })?;
                    self.expect(Token::Comma)?;
                    let key = self.with_in_allowed(|p| p.parse_expression())?;
                    self.expect(Token::Comma)?;
                    let cond = self.with_in_allowed(|p| p.parse_expression())?;
                    Some(Expression::Array(vec![
                        Expression::Array(vec![value, key]),
                        cond,
                    ]))
                } else if AggregateExpr::takes_a_pair(&func) {
                    let Some(first) = arg else {
                        return Err(DbError::ParseError(format!(
                            "The aggregate {} takes two arguments",
                            func
                        )));
                    };
                    if !matches!(self.current_token(), Token::Comma) {
                        return Err(DbError::ParseError(format!(
                            "The aggregate {} takes two arguments",
                            func
                        )));
                    }
                    self.advance();
                    let second = self.with_in_allowed(|p| p.parse_expression())?;
                    Some(Expression::Array(vec![first, second]))
                } else {
                    arg
                };

                // What some functions take after their argument: a number,
                // a string or a bind variable, the same for every row.
                let mut options = Vec::new();
                let arg = if matches!(
                    func.as_str(),
                    "PERCENTILE_IF" | "PERCENTILES_IF" | "APPROX_PERCENTILES_IF"
                ) {
                    let value = arg.ok_or_else(|| {
                        DbError::ParseError(format!("{func} needs a value, rank(s) and condition"))
                    })?;
                    self.expect(Token::Comma)?;
                    let ranks = self.with_in_allowed(|p| p.parse_expression())?;
                    let constant = |e: &Expression| {
                        matches!(e, Expression::Literal(_) | Expression::BindVariable(_))
                    };
                    if !constant(&ranks)
                        && !matches!(&ranks, Expression::Array(a) if a.iter().all(constant))
                    {
                        return Err(DbError::ParseError(format!(
                            "{func} requires constant or bound ranks"
                        )));
                    }
                    options.push(ranks);
                    self.expect(Token::Comma)?;
                    let cond = self.with_in_allowed(|p| p.parse_expression())?;
                    Some(Expression::Array(vec![value, cond]))
                } else {
                    arg
                };
                while arg.is_some() && matches!(self.current_token(), Token::Comma) {
                    let most = match func.as_str() {
                        "PERCENTILE" | "QUANTILE" | "PERCENTILES" | "PERCENTILE_IF"
                        | "PERCENTILES_IF" => 2,
                        "HISTOGRAM" | "TOP_SUM_BY" => 1,
                        "SPREAD_SUM" => 4,
                        "APPROX_PERCENTILES_IF" => 1,
                        "STRING_AGG" | "GROUP_CONCAT" => 2,
                        "DEC_AVG" => 2,
                        "APPROX_PERCENTILE" | "APPROX_PERCENTILES" => 1,
                        _ => 0,
                    };
                    if options.len() == most {
                        return Err(DbError::ParseError(match most {
                            0 if AggregateExpr::takes_a_pair(&func) => {
                                format!("The aggregate {} takes two arguments", func)
                            }
                            0 => format!("The aggregate {} takes one argument", func),
                            _ if func == "TOP_SUM_BY" => {
                                "TOP_SUM_BY takes a key, amount and positive limit".into()
                            }
                            _ if func == "STRING_AGG" || func == "GROUP_CONCAT" => format!(
                                "The aggregate {} takes an expression, optionally a \
                                 separator and whether to keep distinct values only",
                                func
                            ),
                            _ if func == "DEC_AVG" => format!(
                                "The aggregate {} takes an expression, optionally a scale \
                                 and a rounding mode",
                                func
                            ),
                            _ if func == "PERCENTILES" => format!(
                                "The aggregate {} takes an expression, the ranks (like \
                                 [50, 95, 99]) and optionally a method",
                                func
                            ),
                            _ => format!(
                                "The aggregate {} takes an expression, a rank from 0 to 100 \
                                 and optionally a method",
                                func
                            ),
                        }));
                    }
                    self.advance();
                    let option = self.with_in_allowed(|p| p.parse_expression())?;
                    let constant = |e: &Expression| {
                        matches!(e, Expression::Literal(_) | Expression::BindVariable(_))
                    };
                    let constant = constant(&option)
                        || matches!(&option, Expression::Array(items) if items.iter().all(constant));
                    if !constant {
                        return Err(DbError::ParseError(format!(
                            "The aggregate {} takes a constant or a bind variable after its \
                             first argument",
                            func
                        )));
                    }
                    options.push(option);
                }

                if (func == "TOP_SUM_BY" && options.len() != 1)
                    || (func == "SPREAD_SUM" && !matches!(options.len(), 1 | 3 | 4))
                    || (func == "FACET" && arg.is_none())
                {
                    return Err(DbError::ParseError(format!("Invalid arguments for {func}")));
                }
                // `ORDER BY k [DESC], … [LIMIT n]` (card #1136): the keys are
                // read on every row with the value, as `[expr, [k, …]]`.
                let mut order = Vec::new();
                let mut keys = Vec::new();
                let mut limit = None;
                if arg.is_some() && matches!(self.current_token(), Token::Sort) {
                    if !AggregateExpr::takes_an_order(&func) {
                        return Err(DbError::ParseError(format!(
                            "The aggregate {func} takes no ORDER BY (ARRAY_AGG, COLLECT_LIST and \
                             STRING_AGG do)"
                        )));
                    }
                    self.advance();
                    if matches!(self.current_token(), Token::Identifier(w) if w.eq_ignore_ascii_case("BY"))
                    {
                        self.advance();
                    }
                    loop {
                        keys.push(self.with_in_allowed(|p| p.parse_expression())?);
                        order.push(match self.current_token() {
                            Token::Desc => {
                                self.advance();
                                true
                            }
                            Token::Asc => {
                                self.advance();
                                false
                            }
                            _ => false,
                        });
                        if matches!(self.current_token(), Token::Comma) {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                }
                if arg.is_some() && matches!(self.current_token(), Token::Limit) {
                    if order.is_empty() {
                        return Err(DbError::ParseError(format!(
                            "The LIMIT of the aggregate {func} needs an ORDER BY before it"
                        )));
                    }
                    self.advance();
                    match self.current_token() {
                        Token::Integer(n) if *n >= 1 => {
                            limit = Some(*n as u64);
                            self.advance();
                        }
                        _ => {
                            return Err(DbError::ParseError(format!(
                                "The LIMIT of the aggregate {func} is a whole number from 1"
                            )))
                        }
                    }
                }
                let arg = match arg {
                    Some(value) if !keys.is_empty() => {
                        Some(Expression::Array(vec![value, Expression::Array(keys)]))
                    }
                    other => other,
                };

                self.expect(Token::RightParen)?;

                aggregates.push(AggregateExpr {
                    variable: var,
                    function: func,
                    argument: arg,
                    options,
                    order,
                    limit,
                });

                // Check for comma for more aggregates
                if matches!(self.current_token(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Parse WITH clause for CTEs:
    /// `WITH [RECURSIVE] cte_name [(col1, col2, ...)] AS (query) [, cte_name AS (query)]*`
    ///
    /// When RECURSIVE is present it applies to every CTE in the list (standard SQL
    /// semantics). A recursive CTE body must be `anchor UNION ALL step` where the
    /// step query references the CTE name to see the rows produced by the previous
    /// iteration.
    pub fn parse_with_clause(&mut self) -> DbResult<WithClause> {
        self.expect(Token::With)?;

        let recursive = if matches!(self.current_token(), Token::Recursive) {
            self.advance();
            true
        } else {
            false
        };

        let mut ctes = Vec::new();

        loop {
            // Parse CTE name
            let cte_name = if let Token::Identifier(name) = self.current_token() {
                let name = name.clone();
                self.advance();
                name
            } else {
                return Err(DbError::ParseError(
                    "Expected CTE name after WITH".to_string(),
                ));
            };

            // Parse optional column list: WITH temp(col1, col2) AS (...)
            let mut columns = Vec::new();
            if matches!(self.current_token(), Token::LeftParen) {
                self.advance(); // consume '('
                while !matches!(self.current_token(), Token::RightParen) {
                    if let Token::Identifier(name) = self.current_token() {
                        columns.push(name.clone());
                        self.advance();
                    } else {
                        return Err(DbError::ParseError(
                            "Expected column name in CTE column list".to_string(),
                        ));
                    }
                    if matches!(self.current_token(), Token::Comma) {
                        self.advance();
                    }
                }
                self.expect(Token::RightParen)?;
            }

            // Parse AS (query)
            self.expect(Token::As)?;
            self.expect(Token::LeftParen)?;

            // Parse the CTE query - this can reference earlier CTEs in the same WITH clause
            let cte_query = self.parse_query(false)?;

            self.expect(Token::RightParen)?;

            ctes.push(CteClause {
                name: cte_name,
                columns,
                recursive,
                query: Box::new(cte_query),
            });

            // Check for comma (multiple CTEs)
            if matches!(self.current_token(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        Ok(WithClause { ctes })
    }

    /// Parse graph traversal: FOR v[, e] IN [min..max] OUTBOUND|INBOUND|ANY start_vertex edge_collection
    pub fn parse_graph_traversal_clause(
        &mut self,
        vertex_var: String,
        edge_var: Option<String>,
    ) -> DbResult<GraphTraversalClause> {
        // Already consumed FOR v[, e] IN

        // Parse optional depth range (e.g., 1..3)
        let (min_depth, max_depth) = if let Token::Integer(n) = self.current_token() {
            let min = *n as usize;
            self.advance();
            if matches!(self.current_token(), Token::DotDot) {
                self.advance();
                if let Token::Integer(m) = self.current_token() {
                    let max = *m as usize;
                    self.advance();
                    (min, max)
                } else {
                    return Err(DbError::ParseError(
                        "Expected integer after '..' in depth range".to_string(),
                    ));
                }
            } else {
                // Single depth value means min and max are the same
                (min, min)
            }
        } else {
            // Default depth is 1..1
            (1, 1)
        };

        // Parse direction (OUTBOUND, INBOUND, ANY)
        let direction = match self.current_token() {
            Token::Outbound => {
                self.advance();
                EdgeDirection::Outbound
            }
            Token::Inbound => {
                self.advance();
                EdgeDirection::Inbound
            }
            Token::Any => {
                self.advance();
                EdgeDirection::Any
            }
            _ => {
                return Err(DbError::ParseError(
                    "Expected OUTBOUND, INBOUND, or ANY after depth range".to_string(),
                ));
            }
        };

        // Parse start vertex (string literal or bind variable)
        let start_vertex = self.parse_expression()?;

        let edge_collection = self.parse_edge_or_graph_name()?;

        // AQL writes PRUNE before OPTIONS; accept either order.
        let mut prune = None;
        let mut options = None;
        loop {
            if prune.is_none() && self.ident_eq("PRUNE") {
                self.advance();
                prune = Some(self.parse_expression()?);
            } else if options.is_none() && self.ident_eq("OPTIONS") {
                options = self.parse_traversal_options()?;
            } else {
                break;
            }
        }

        Ok(GraphTraversalClause {
            vertex_var,
            edge_var,
            direction,
            start_vertex,
            edge_collection,
            min_depth,
            max_depth,
            path_var: None,
            prune,
            options: options.unwrap_or_default(),
        })
    }

    /// Parse shortest path: FOR v[, e] IN SHORTEST_PATH start_vertex TO end_vertex OUTBOUND|INBOUND|ANY edge_collection
    pub fn parse_shortest_path_clause(
        &mut self,
        vertex_var: String,
        edge_var: Option<String>,
    ) -> DbResult<ShortestPathClause> {
        self.parse_shortest_path_clause_with(vertex_var, edge_var, None)
    }

    /// [`Self::parse_shortest_path_clause`], the direction possibly given
    /// before the keyword (`OUTBOUND SHORTEST_PATH a TO b edges`, as AQL
    /// writes it): it is then not written again after `TO`.
    pub fn parse_shortest_path_clause_with(
        &mut self,
        vertex_var: String,
        edge_var: Option<String>,
        leading: Option<EdgeDirection>,
    ) -> DbResult<ShortestPathClause> {
        let mode = if matches!(self.current_token(), Token::ShortestPath) {
            self.advance();
            PathFindMode::Shortest
        } else if self.ident_eq("ALL_SHORTEST_PATHS") {
            self.advance();
            PathFindMode::AllShortest
        } else if self.ident_eq("K_SHORTEST_PATHS") {
            self.advance();
            PathFindMode::KShortest
        } else if self.ident_eq("K_PATHS") {
            self.advance();
            PathFindMode::KPaths
        } else {
            self.expect(Token::ShortestPath)?;
            PathFindMode::Shortest
        };

        // Parse start vertex
        let start_vertex = self.parse_expression()?;

        // Expect TO
        self.expect(Token::To)?;

        // Parse end vertex
        let end_vertex = self.parse_expression()?;

        // Parse direction (OUTBOUND, INBOUND, ANY), unless written first.
        let direction = match (leading, self.current_token()) {
            (Some(_), Token::Outbound | Token::Inbound | Token::Any) => {
                return Err(DbError::ParseError(
                    "The direction is written once: before SHORTEST_PATH or after the target vertex"
                        .to_string(),
                ));
            }
            (Some(direction), _) => direction,
            (None, Token::Outbound) => {
                self.advance();
                EdgeDirection::Outbound
            }
            (None, Token::Inbound) => {
                self.advance();
                EdgeDirection::Inbound
            }
            (None, Token::Any) => {
                self.advance();
                EdgeDirection::Any
            }
            (None, _) => {
                return Err(DbError::ParseError(
                    "Expected OUTBOUND, INBOUND, or ANY after target vertex".to_string(),
                ));
            }
        };

        let edge_collection = self.parse_edge_or_graph_name()?;

        let mut weight = None;
        let mut k = None;
        let mut min_len = None;
        let mut max_len = None;
        let mut limit = None;
        if self.ident_eq("OPTIONS") {
            self.advance();
            let opts = self.parse_expression()?;
            if let Expression::Object(pairs) = opts {
                for (key, v) in pairs {
                    match key.as_str() {
                        "weight" => {
                            weight = match v {
                                Expression::Literal(serde_json::Value::String(s)) => Some(s),
                                Expression::Variable(s) => Some(s),
                                _ => None,
                            };
                        }
                        "k" => {
                            if let Expression::Literal(serde_json::Value::Number(n)) = v {
                                k = n.as_u64().map(|x| x as usize);
                            }
                        }
                        "min" => {
                            if let Expression::Literal(serde_json::Value::Number(n)) = v {
                                min_len = n.as_u64().map(|x| x as usize);
                            }
                        }
                        "max" => {
                            if let Expression::Literal(serde_json::Value::Number(n)) = v {
                                max_len = n.as_u64().map(|x| x as usize);
                            }
                        }
                        "limit" => {
                            if let Expression::Literal(serde_json::Value::Number(n)) = v {
                                limit = n.as_u64().map(|x| x as usize);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        Ok(ShortestPathClause {
            vertex_var,
            edge_var,
            start_vertex,
            end_vertex,
            direction,
            edge_collection,
            weight,
            path_var: None,
            mode,
            k,
            min_len,
            max_len,
            limit,
        })
    }

    fn parse_edge_or_graph_name(&mut self) -> DbResult<String> {
        if matches!(self.current_token(), Token::Graph) {
            self.advance();
        }
        match self.current_token() {
            Token::Identifier(name) => {
                let c = name.clone();
                self.advance();
                Ok(c)
            }
            Token::String(s) => {
                let c = s.clone();
                self.advance();
                Ok(c)
            }
            _ => Err(DbError::ParseError(
                "Expected edge collection or GRAPH name".to_string(),
            )),
        }
    }

    pub fn parse_valid_time(&mut self) -> DbResult<Option<ValidTimeSpec>> {
        if !self.ident_eq("VALID_TIME") {
            return Ok(None);
        }
        self.advance();
        if self.ident_eq("AS") || matches!(self.current_token(), Token::As) {
            self.advance();
            if !self.ident_eq("OF") {
                return Err(DbError::ParseError(
                    "Expected OF after VALID_TIME AS".to_string(),
                ));
            }
            self.advance();
            return Ok(Some(ValidTimeSpec::AsOf(self.parse_expression()?)));
        }
        if self.ident_eq("FROM") {
            self.advance();
            let from = self.parse_expression()?;
            if !self.ident_eq("TO") && !matches!(self.current_token(), Token::To) {
                return Err(DbError::ParseError(
                    "Expected TO after VALID_TIME FROM".to_string(),
                ));
            }
            self.advance();
            return Ok(Some(ValidTimeSpec::Range {
                from,
                to: self.parse_expression()?,
            }));
        }
        Err(DbError::ParseError(
            "Expected AS OF or FROM after VALID_TIME".to_string(),
        ))
    }

    /// MATCH (a:coll {_key: expr})-[:edge*min..max]->(b)
    pub fn parse_match_clause(&mut self) -> DbResult<GraphTraversalClause> {
        if !self.ident_eq("MATCH") {
            return Err(DbError::ParseError("Expected MATCH".to_string()));
        }
        self.advance();
        self.expect(Token::LeftParen)?;
        // start alias (optional ident)
        if let Token::Identifier(_) = self.current_token() {
            self.advance();
        }
        let start_coll = if matches!(self.current_token(), Token::Colon) {
            self.advance();
            match self.current_token() {
                Token::Identifier(n) => {
                    let s = n.clone();
                    self.advance();
                    s
                }
                _ => {
                    return Err(DbError::ParseError(
                        "Expected collection after ':' in MATCH".to_string(),
                    ))
                }
            }
        } else {
            return Err(DbError::ParseError(
                "MATCH start node must be (alias:collection {_key: ...})".to_string(),
            ));
        };
        let start_key = if matches!(self.current_token(), Token::LeftBrace) {
            let obj = self.parse_object_expression()?;
            match obj {
                Expression::Object(pairs) => {
                    pairs
                        .into_iter()
                        .find_map(|(k, v)| if k == "_key" { Some(v) } else { None })
                }
                _ => None,
            }
        } else {
            None
        };
        self.expect(Token::RightParen)?;

        let inbound = if matches!(self.current_token(), Token::LessThan) {
            self.advance();
            true
        } else {
            false
        };
        self.expect(Token::Minus)?;
        self.expect(Token::LeftBracket)?;
        self.expect(Token::Colon)?;
        let edge_collection = if let Token::Identifier(n) = self.current_token() {
            let s = n.clone();
            self.advance();
            s
        } else {
            return Err(DbError::ParseError(
                "Expected edge collection after [:".to_string(),
            ));
        };
        let (min_depth, max_depth) = if matches!(self.current_token(), Token::Star) {
            self.advance();
            if let Token::Integer(n) = self.current_token() {
                let min = *n as usize;
                self.advance();
                if matches!(self.current_token(), Token::DotDot) {
                    self.advance();
                    if let Token::Integer(m) = self.current_token() {
                        let max = *m as usize;
                        self.advance();
                        (min, max)
                    } else {
                        (min, min)
                    }
                } else {
                    (min, min)
                }
            } else {
                (1, 1)
            }
        } else {
            (1, 1)
        };
        self.expect(Token::RightBracket)?;
        if !inbound {
            if matches!(self.current_token(), Token::Arrow) {
                self.advance();
            } else {
                self.expect(Token::Minus)?;
                if matches!(self.current_token(), Token::GreaterThan) {
                    self.advance();
                }
            }
        } else if matches!(self.current_token(), Token::Minus) {
            self.advance();
        }
        self.expect(Token::LeftParen)?;
        let end_var = if let Token::Identifier(n) = self.current_token() {
            let s = n.clone();
            self.advance();
            s
        } else {
            return Err(DbError::ParseError(
                "Expected end alias in MATCH".to_string(),
            ));
        };
        self.expect(Token::RightParen)?;

        let start_vertex = if let Some(key_expr) = start_key {
            Expression::BinaryOp {
                left: Box::new(Expression::Literal(serde_json::Value::String(format!(
                    "{start_coll}/"
                )))),
                op: BinaryOperator::Add,
                right: Box::new(key_expr),
            }
        } else {
            return Err(DbError::ParseError(
                "MATCH start node requires {_key: ...}".to_string(),
            ));
        };

        Ok(GraphTraversalClause {
            vertex_var: end_var,
            edge_var: Some("_e".into()),
            direction: if inbound {
                EdgeDirection::Inbound
            } else {
                EdgeDirection::Outbound
            },
            start_vertex,
            edge_collection,
            min_depth,
            max_depth,
            path_var: Some("_p".into()),
            prune: None,
            options: TraversalOptions::default(),
        })
    }

    pub fn parse_sort_clause(&mut self) -> DbResult<SortClause> {
        self.expect(Token::Sort)?;

        let mut fields = Vec::new();
        let mut bound_directions = Vec::new();

        loop {
            // Parse expression (could be field path, function call like BM25(...), etc.)
            let expression = self.parse_expression()?;

            let ascending = match self.current_token() {
                Token::Desc => {
                    self.advance();
                    false
                }
                Token::Asc => {
                    self.advance();
                    true
                }
                // `SORT expr @dir`: an expression cannot be followed by a
                // bind variable, so this is the direction, read at run time.
                Token::BindVar(name) => {
                    bound_directions.push((fields.len(), name.clone()));
                    self.advance();
                    true
                }
                _ => true, // Default to ascending
            };

            let expression = if self.ident_eq("NULLS") {
                self.advance();
                let first = self.ident_eq("FIRST");
                if !first && !self.ident_eq("LAST") {
                    return Err(DbError::ParseError(
                        "Expected FIRST or LAST after NULLS".into(),
                    ));
                }
                self.advance();
                let bound = bound_directions
                    .last()
                    .is_some_and(|(i, _)| *i == fields.len());
                if !bound && first == ascending {
                    expression
                } else {
                    Expression::UnaryOp {
                        op: UnaryOperator::Nulls { first },
                        operand: Box::new(expression),
                    }
                }
            } else {
                expression
            };
            fields.push((expression, ascending));

            if matches!(self.current_token(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        Ok(SortClause {
            fields,
            bound_directions,
        })
    }

    pub fn parse_limit_clause(&mut self) -> DbResult<LimitClause> {
        self.expect(Token::Limit)?;

        let first = self.parse_expression()?;

        // Check for offset, count syntax
        if matches!(self.current_token(), Token::Comma) {
            self.advance();

            let count = self.parse_expression()?;

            Ok(LimitClause {
                paginate: false,
                facets: Vec::new(),
                page_filter: None,
                offset: first,
                count: Some(count),
            })
        } else {
            Ok(LimitClause {
                paginate: false,
                facets: Vec::new(),
                page_filter: None,
                offset: Expression::Literal(Value::Number(serde_json::Number::from(0))),
                count: Some(first),
            })
        }
    }

    pub fn parse_return_clause(&mut self) -> DbResult<ReturnClause> {
        if self.ident_eq("RETURNING") {
            self.advance()
        } else {
            self.expect(Token::Return)?;
        }

        // Optional DISTINCT: RETURN DISTINCT expr
        let distinct = if self.ident_eq("DISTINCT") {
            self.advance();
            true
        } else {
            false
        };

        let expression = self.parse_expression()?;
        Ok(ReturnClause {
            expression,
            distinct,
        })
    }
}

fn options_literal_error(context: &str, key: &str) -> DbError {
    DbError::ParseError(format!(
        "{} OPTIONS value for '{}' must be a literal",
        context, key
    ))
}

fn option_bool(context: &str, key: &str, value: &Value) -> DbResult<bool> {
    value.as_bool().ok_or_else(|| {
        DbError::ParseError(format!(
            "{} OPTIONS '{}' must be true or false, got {}",
            context, key, value
        ))
    })
}
