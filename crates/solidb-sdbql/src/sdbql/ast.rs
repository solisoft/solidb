use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A single Common Table Expression (CTE)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CteClause {
    /// CTE name (e.g., "temp" in "WITH temp AS (...)")
    pub name: String,
    /// Optional column names: WITH temp(col1, col2) AS (...)
    pub columns: Vec<String>,
    /// Whether this is a recursive CTE
    pub recursive: bool,
    /// The CTE body query
    pub query: Box<Query>,
}

/// WITH clause containing one or more CTEs
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithClause {
    pub ctes: Vec<CteClause>,
}

/// Set operation combining two query blocks: `a UNION b`, `a INTERSECT c`, ...
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SetOperator {
    /// UNION - concatenates and removes duplicates
    Union,
    /// UNION ALL - concatenates keeping duplicates
    UnionAll,
    /// INTERSECT - rows present in both sides, duplicates removed
    Intersect,
    /// EXCEPT - rows of the left side not present in the right side, duplicates removed
    Except,
}

/// One operand on the right-hand side of a set operation
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOperationClause {
    pub op: SetOperator,
    pub query: Box<Query>,
}

impl SetOperator {
    /// True for the `ALL` variants, which keep duplicate rows
    pub fn is_all(&self) -> bool {
        matches!(self, SetOperator::UnionAll)
    }
}

thread_local! {
    static SKIP_LEGACY_LISTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn legacy_lists_skipped<T>(_: &T) -> bool {
    SKIP_LEGACY_LISTS.with(|s| s.get())
}

/// Runs `f` with `for_clauses`, `join_clauses` and `filter_clauses` left out
/// of every [`Query`] serialized on this thread. The parser fills them with
/// copies of the body's FORs, JOINs and FILTERs (sharing their subqueries),
/// so a serialization of both repeated a subquery nested in a FILTER twice,
/// and twice again at every level below (card #1363). Only for a tree in
/// which every query that has them also has a body: see
/// [`Query::legacy_lists_only_copy_the_body`].
pub fn serialize_without_legacy_lists<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SKIP_LEGACY_LISTS.with(|s| s.set(self.0));
        }
    }
    let _reset = Reset(SKIP_LEGACY_LISTS.with(|s| s.replace(true)));
    f()
}

/// AST node for a complete SDBQL query
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    /// Optional WITH clause for CTEs (Common Table Expressions)
    pub with_clause: Option<WithClause>,
    /// LET clauses for variable bindings (executed first, before any FOR)
    pub let_clauses: Vec<LetClause>,
    /// Multiple FOR clauses for JOINs (nested loops)
    #[serde(skip_serializing_if = "legacy_lists_skipped")]
    pub for_clauses: Vec<ForClause>,
    /// JOIN clauses for cross-collection queries
    #[serde(skip_serializing_if = "legacy_lists_skipped")]
    pub join_clauses: Vec<JoinClause>,
    /// Multiple FILTER clauses (can reference any FOR variable)
    #[serde(skip_serializing_if = "legacy_lists_skipped")]
    pub filter_clauses: Vec<FilterClause>,
    pub sort_clause: Option<SortClause>,
    pub limit_clause: Option<LimitClause>,
    /// RETURN clause is optional - queries with only mutations (INSERT/UPDATE/REMOVE) don't need it
    pub return_clause: Option<ReturnClause>,
    /// Optional CREATE STREAM clause (wraps the query definition)
    pub create_stream_clause: Option<CreateStreamClause>,
    /// Optional CREATE MATERIALIZED VIEW clause
    pub create_materialized_view_clause: Option<CreateMaterializedViewClause>,
    /// Optional REFRESH MATERIALIZED VIEW clause
    pub refresh_materialized_view_clause: Option<RefreshMaterializedViewClause>,
    /// Optional WINDOW clause for stream processing
    pub window_clause: Option<WindowClause>,

    /// `LET` bindings written *after* `LIMIT`, evaluated on the surviving rows.
    ///
    /// They are kept apart from `body_clauses` because their position is the
    /// whole point: a `LET` before `LIMIT` is computed for every row the query
    /// touches, one after `LIMIT` only for the rows that survive it. Folding
    /// them into the body would accept the syntax and quietly do the expensive
    /// thing — on a page of fifty rows out of five thousand, a correlated
    /// subquery would run a hundred times too often.
    pub post_limit_lets: Vec<LetClause>,

    /// Ordered body clauses (FOR, LET, FILTER) preserving declaration order
    /// This enables correlated subqueries where LET can reference outer FOR variables
    pub body_clauses: Vec<BodyClause>,

    /// Set operations applied after this query block: `q1 UNION q2 INTERSECT q3`
    /// is parsed as `q1` with `set_operations = [UNION q2, INTERSECT q3]`.
    #[serde(default)]
    pub set_operations: Vec<SetOperationClause>,

    /// `EXPLAIN [ANALYZE] <query>`. `None` is an ordinary query. Plan-only
    /// explains do not run, and do not count as writes.
    #[serde(default)]
    pub explain: Option<ExplainMode>,

    /// `QUALIFY` predicate, applied after the body and before `SORT`.
    #[serde(default)]
    pub qualify: Option<Expression>,
}

/// `EXPLAIN` (plan only) or `EXPLAIN ANALYZE` (run the query, return the plan).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ExplainMode {
    /// Build the plan and touch nothing.
    #[default]
    Plan,
    /// A plan with suggestions, without executing the query.
    Advisor,
    /// Run the query. The result is the plan, not the rows.
    Analyze,
}

impl Query {
    /// True if executing this query writes data (INSERT/UPDATE/UPSERT/REMOVE
    /// clauses, stream or materialized-view DDL). Used to decide whether a
    /// principal needs Write rather than Read permission.
    pub fn has_mutations(&self) -> bool {
        // A plan-only EXPLAIN reads nothing and writes nothing, so a reader
        // may ask for the plan of a write. ANALYZE keeps the inner query's
        // classification: it really does run.
        if matches!(self.explain, Some(ExplainMode::Plan | ExplainMode::Advisor)) {
            return false;
        }
        if self.body_clauses.iter().any(|clause| {
            matches!(
                clause,
                BodyClause::Insert(_)
                    | BodyClause::Update(_)
                    | BodyClause::Upsert(_)
                    | BodyClause::Remove(_)
            )
        }) || self.create_stream_clause.is_some()
            || self.create_materialized_view_clause.is_some()
            || self.refresh_materialized_view_clause.is_some()
            || self
                .set_operations
                .iter()
                .any(|op| op.query.has_mutations())
            || self
                .with_clause
                .as_ref()
                .is_some_and(|with| with.ctes.iter().any(|cte| cte.query.has_mutations()))
            || self
                .create_materialized_view_clause
                .as_ref()
                .is_some_and(|c| c.query.has_mutations())
        {
            return true;
        }

        // A mutation can also hide inside an *expression*: a parenthesised
        // subquery (`RETURN (FOR e IN c INSERT {} INTO c)`) is executed by the
        // full body executor, and the catalog builtins below write `_views` /
        // `_graphs` directly. Neither appears in `body_clauses`, so a check
        // that only walked clauses classified them as reads and `/cursor`
        // never upgraded the caller to Write.
        self.expressions().any(expression_mutates)
    }

    /// True when the query writes in a way a transaction cannot stage.
    ///
    /// Inside a transaction the executor stages `INSERT` / `UPDATE` / `REMOVE`
    /// / `UPSERT` (at any depth: subqueries, CTEs and set operations run on the
    /// same executor). Stream and materialized-view statements, and the
    /// state-changing builtins (catalog functions, `ROW_POLICY(c, p)`, …),
    /// write directly whatever executor runs them, so a rollback could not
    /// undo them.
    pub fn has_unstageable_writes(&self) -> bool {
        if matches!(self.explain, Some(ExplainMode::Plan | ExplainMode::Advisor)) {
            return false;
        }
        self.create_stream_clause.is_some()
            || self.create_materialized_view_clause.is_some()
            || self.refresh_materialized_view_clause.is_some()
            || self
                .set_operations
                .iter()
                .any(|op| op.query.has_unstageable_writes())
            || self.with_clause.as_ref().is_some_and(|with| {
                with.ctes
                    .iter()
                    .any(|cte| cte.query.has_unstageable_writes())
            })
            || self.expressions().any(expression_has_unstageable_writes)
    }

    /// Every expression this query block owns directly.
    ///
    /// Not recursive into nested `Query` values — [`expression_mutates`]
    /// handles that by calling [`Self::has_mutations`] on subqueries — but it
    /// must cover every field that can carry an `Expression`, or a mutation
    /// parked in the uncovered one is invisible to authorization.
    /// Whether this query and every query nested in it either has a body or
    /// has no FOR, JOIN or FILTER in the legacy lists: the lists then only
    /// repeat the body, and [`serialize_without_legacy_lists`] loses nothing.
    /// False for a tree built by hand without a body (or stored that way).
    pub fn legacy_lists_only_copy_the_body(&self) -> bool {
        // This query, its set operands and CTEs, without their expressions:
        // `query_any_expression` already reaches every subquery once.
        fn shape(q: &Query) -> bool {
            (!q.body_clauses.is_empty()
                || (q.for_clauses.is_empty()
                    && q.join_clauses.is_empty()
                    && q.filter_clauses.is_empty()))
                && q.set_operations.iter().all(|op| shape(&op.query))
                && q.with_clause
                    .as_ref()
                    .is_none_or(|w| w.ctes.iter().all(|c| shape(&c.query)))
        }
        shape(self)
            && !query_any_expression(self, &mut |e| match e {
                Expression::Subquery(sub) => !shape(sub),
                _ => false,
            })
    }

    fn expressions(&self) -> impl Iterator<Item = &Expression> {
        // `post_limit_lets` belong here too: a mutating subquery written after
        // LIMIT (`... LIMIT 1 LET x = (FOR d IN c REMOVE d IN c) RETURN x`)
        // is still a write.
        let let_exprs = self
            .let_clauses
            .iter()
            .chain(self.post_limit_lets.iter())
            .map(|l| &l.expression);
        // `for_clauses`, `filter_clauses` and `join_clauses` repeat the FORs,
        // FILTERs and JOINs of `body_clauses`, which the parser fills too:
        // read them only for a query built without a body. Read twice, each
        // level of nested subqueries doubled every walk (card #1178; the
        // JOINs were left out of that fix, and a 2.6 KB query took 13 s to
        // parse: fuzz find, sdbql_parse, nightlies of December 2026).
        let legacy = self.body_clauses.is_empty();
        let for_exprs = self
            .for_clauses
            .iter()
            .filter(move |_| legacy)
            .flat_map(|f| {
                f.source_expression
                    .iter()
                    .chain(f.system_time.iter())
                    .chain(sample_expression(&f.sample))
            });
        let qualify = self.qualify.iter();
        let valid_time = self
            .for_clauses
            .iter()
            .filter(move |_| legacy)
            .filter_map(|f| f.valid_time.as_ref());
        let filter_exprs = self
            .filter_clauses
            .iter()
            .filter(move |_| legacy)
            .map(|f| &f.expression);
        let sort_exprs = self
            .sort_clause
            .iter()
            .flat_map(|s| s.fields.iter().map(|(e, _)| e));
        let limit_exprs = self.limit_clause.iter().flat_map(|l| {
            std::iter::once(&l.offset)
                .chain(l.count.iter())
                .chain(l.facet_inputs())
        });
        let return_expr = self.return_clause.iter().map(|r| &r.expression);
        let join_exprs = self
            .join_clauses
            .iter()
            .filter(move |_| legacy)
            .flat_map(join_expressions);
        let body_exprs = self.body_clauses.iter().flat_map(body_clause_expressions);

        let_exprs
            .chain(for_exprs)
            .chain(valid_time.flat_map(valid_time_expressions))
            .chain(filter_exprs)
            .chain(sort_exprs)
            .chain(limit_exprs)
            .chain(return_expr)
            .chain(qualify)
            .chain(join_exprs)
            .chain(body_exprs)
    }

    pub fn paginated(&self) -> bool {
        self.limit_clause.as_ref().is_some_and(|l| l.paginate)
    }

    /// `PAGINATE`, `QUALIFY`, `SAMPLE` or `EXPLAIN` is present. Fast paths that return
    /// a final result, or that stop a scan before every source row is seen,
    /// answer a different query when one of them is present, so they step
    /// aside. For `EXPLAIN` that matters on the driver, which tries its raw
    /// and index-ordered reads before `execute` and would return the rows
    /// instead of the plan.
    pub fn needs_full_pipeline(&self) -> bool {
        self.paginated() || self.requires_full_input()
    }

    pub(crate) fn requires_full_input(&self) -> bool {
        self.explain.is_some()
            || self.qualify.is_some()
            || self.body_clauses.iter().any(|clause| {
                matches!(clause, BodyClause::For(for_clause) if for_clause.sample.is_some())
            })
    }
}

fn sample_expression(sample: &Option<SampleSpec>) -> Option<&Expression> {
    match sample {
        Some(SampleSpec::Count(expr) | SampleSpec::Percent(expr)) => Some(expr),
        None => None,
    }
}

/// SDBQL functions that write server state rather than compute a value.
///
/// These take effect through `executor::catalog`, which edits the `_views` and
/// `_graphs` catalog collections. They are ordinary function calls, so no
/// clause-level check can see them: without this list a read-only principal
/// ran `RETURN DROP_GRAPH("prod")` or replaced a materialized view's
/// definition through `/cursor`, which is classified Read.
pub const MUTATING_FUNCTIONS: [&str; 4] =
    ["CREATE_VIEW", "DROP_VIEW", "CREATE_GRAPH", "DROP_GRAPH"];

/// True when `name` (case-insensitively) is a state-changing builtin.
pub fn is_mutating_function(name: &str) -> bool {
    MUTATING_FUNCTIONS
        .iter()
        .any(|f| name.eq_ignore_ascii_case(f))
}

/// Builtins that dispatch to another function chosen by their first argument.
pub const DYNAMIC_CALL_FUNCTIONS: [&str; 2] = ["APPLY", "CALL"];

fn is_dynamic_call_function(name: &str) -> bool {
    DYNAMIC_CALL_FUNCTIONS
        .iter()
        .any(|f| name.eq_ignore_ascii_case(f))
}

/// True when calling `name` with `args` changes server state.
///
/// Beyond [`MUTATING_FUNCTIONS`]:
/// - `ROW_POLICY(coll, pred)` (the two-argument setter) rewrites the
///   collection's row policy; the one-argument getter is a read (audit C4).
/// - `APPLY` / `CALL` run whatever function their first argument names, so
///   they are writes unless that argument is a string literal naming a
///   function that is itself not a write (audit A11). `ROW_POLICY` and nested
///   dynamic calls through them count as writes, since the arity of the inner
///   call is not visible here.
pub fn function_call_mutates(name: &str, args: &[Expression]) -> bool {
    if is_mutating_function(name) {
        return true;
    }
    if name.eq_ignore_ascii_case("ROW_POLICY") {
        return args.len() >= 2;
    }
    if is_dynamic_call_function(name) {
        return match args.first() {
            Some(Expression::Literal(Value::String(inner))) => {
                is_mutating_function(inner)
                    || is_dynamic_call_function(inner)
                    || inner.eq_ignore_ascii_case("ROW_POLICY")
            }
            _ => true,
        };
    }
    false
}

fn valid_time_expressions(spec: &ValidTimeSpec) -> Vec<&Expression> {
    match spec {
        ValidTimeSpec::AsOf(e) => vec![e],
        ValidTimeSpec::Range { from, to } => vec![from, to],
    }
}

fn join_expressions(join: &JoinClause) -> Vec<&Expression> {
    let mut out = vec![&join.condition];
    if let Some(asof) = &join.asof {
        out.push(&asof.left_time);
        out.push(&asof.right_time);
        out.extend(asof.tolerance.iter());
    }
    out
}

fn body_clause_expressions(clause: &BodyClause) -> Vec<&Expression> {
    match clause {
        BodyClause::For(f) => f
            .source_expression
            .iter()
            .chain(f.system_time.iter())
            .chain(sample_expression(&f.sample))
            .chain(
                f.valid_time
                    .iter()
                    .flat_map(|v| valid_time_expressions(v).into_iter()),
            )
            .collect(),
        BodyClause::Let(l) => vec![&l.expression],
        BodyClause::Filter(f) | BodyClause::Search(f) => vec![&f.expression],
        BodyClause::Insert(i) => vec![&i.document],
        BodyClause::Update(u) => vec![&u.selector, &u.changes],
        BodyClause::Upsert(u) => vec![&u.search, &u.insert, &u.update],
        BodyClause::Remove(r) => vec![&r.selector],
        BodyClause::Join(j) => join_expressions(j),
        BodyClause::GraphTraversal(g) => std::iter::once(&g.start_vertex)
            .chain(g.prune.iter())
            .collect(),
        BodyClause::ShortestPath(s) => vec![&s.start_vertex, &s.end_vertex],
        BodyClause::Collect(c) => c
            .group_vars
            .iter()
            .map(|(_, e)| e)
            .chain(
                c.aggregates
                    .iter()
                    .flat_map(|a| a.argument.iter().chain(&a.options)),
            )
            .chain(c.into_expr.iter())
            .collect(),
        BodyClause::Window(_) => Vec::new(),
    }
}

/// True when evaluating `expr` can write: it contains a mutating subquery or
/// a state-changing builtin, at any depth.
pub fn expression_mutates(expr: &Expression) -> bool {
    match expr {
        Expression::Subquery(q) => q.has_mutations(),
        Expression::FunctionCall { name, args } => {
            function_call_mutates(name, args) || args.iter().any(expression_mutates)
        }
        Expression::WindowFunctionCall {
            function,
            arguments,
            over_clause,
        } => {
            is_mutating_function(function)
                || arguments.iter().any(expression_mutates)
                || over_clause.partition_by.iter().any(expression_mutates)
                || over_clause
                    .order_by
                    .iter()
                    .any(|(e, _)| expression_mutates(e))
        }
        Expression::FieldAccess(base, _)
        | Expression::OptionalFieldAccess(base, _)
        | Expression::ArraySpreadAccess(base, _) => expression_mutates(base),
        Expression::DynamicFieldAccess(a, b)
        | Expression::ArrayAccess(a, b)
        | Expression::Range(a, b)
        | Expression::Pipeline { left: a, right: b } => {
            expression_mutates(a) || expression_mutates(b)
        }
        Expression::BinaryOp { left, right, .. } => {
            expression_mutates(left) || expression_mutates(right)
        }
        Expression::UnaryOp { operand, .. } => expression_mutates(operand),
        Expression::Object(fields) => fields.iter().any(|(_, e)| expression_mutates(e)),
        Expression::Array(items) => items.iter().any(expression_mutates),
        Expression::Ternary {
            condition,
            true_expr,
            false_expr,
        } => {
            expression_mutates(condition)
                || expression_mutates(true_expr)
                || expression_mutates(false_expr)
        }
        Expression::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expression_mutates)
                || when_clauses
                    .iter()
                    .any(|(c, r)| expression_mutates(c) || expression_mutates(r))
                || else_clause.as_deref().is_some_and(expression_mutates)
        }
        Expression::Lambda { body, .. } => expression_mutates(body),
        Expression::TemplateString { parts } => parts.iter().any(|p| match p {
            TemplateStringPart::Expression(e) => expression_mutates(e),
            TemplateStringPart::Literal(_) => false,
        }),
        Expression::ArrayComparison {
            quantifier,
            left,
            right,
            ..
        } => {
            expression_mutates(left)
                || expression_mutates(right)
                || matches!(quantifier, ArrayQuantifier::AtLeast(n) if expression_mutates(n))
        }
        Expression::ArrayInline {
            base,
            filter,
            limit,
            projection,
            ..
        } => {
            expression_mutates(base)
                || filter.as_deref().is_some_and(expression_mutates)
                || limit
                    .as_ref()
                    .is_some_and(|(o, c)| expression_mutates(o) || expression_mutates(c))
                || projection.as_deref().is_some_and(expression_mutates)
        }
        Expression::Variable(_) | Expression::BindVariable(_) | Expression::Literal(_) => false,
    }
}

/// See [`Query::has_unstageable_writes`].
fn expression_has_unstageable_writes(expr: &Expression) -> bool {
    match expr {
        Expression::Subquery(q) => q.has_unstageable_writes(),
        Expression::FunctionCall { name, args } if function_call_mutates(name, args) => true,
        Expression::WindowFunctionCall { function, .. } if is_mutating_function(function) => true,
        other => {
            let mut found = false;
            other.for_each_child(&mut |child| {
                found = found || expression_has_unstageable_writes(child);
            });
            found
        }
    }
}

/// True when `name` is read as a variable anywhere in `query`, subqueries,
/// CTE bodies and set-operation operands included.
///
/// The parser uses it to decide whether a mutation must bind `OLD` / `NEW`:
/// binding `OLD` costs an extra document read per row, and `NEW` on a bulk
/// write forces the per-row path, so neither is paid for when nothing reads
/// it. Shadowing is ignored, which can only over-report.
pub fn query_references_variable(query: &Query, name: &str) -> bool {
    query
        .expressions()
        .any(|e| expression_references_variable(e, name))
        || query
            .set_operations
            .iter()
            .any(|op| query_references_variable(&op.query, name))
        || query.with_clause.as_ref().is_some_and(|with| {
            with.ctes
                .iter()
                .any(|cte| query_references_variable(&cte.query, name))
        })
}

/// True when `expr` reads the variable `name` at any depth.
pub fn expression_references_variable(expr: &Expression, name: &str) -> bool {
    match expr {
        Expression::Variable(v) => v == name,
        Expression::Subquery(q) => query_references_variable(q, name),
        other => {
            let mut found = false;
            other.for_each_child(&mut |child| {
                found = found || expression_references_variable(child, name);
            });
            found
        }
    }
}

/// True when `pred` holds for some expression node anywhere in `query`,
/// subqueries, CTE bodies and set-operation operands included.
pub fn query_any_expression(query: &Query, pred: &mut dyn FnMut(&Expression) -> bool) -> bool {
    query.expressions().any(|e| expression_any(e, pred))
        || query
            .set_operations
            .iter()
            .any(|op| query_any_expression(&op.query, pred))
        || query.with_clause.as_ref().is_some_and(|with| {
            with.ctes
                .iter()
                .any(|cte| query_any_expression(&cte.query, pred))
        })
}

/// True when `pred` holds for `expr` or any node below it, descending into
/// subqueries.
pub fn expression_any(expr: &Expression, pred: &mut dyn FnMut(&Expression) -> bool) -> bool {
    if pred(expr) {
        return true;
    }
    match expr {
        Expression::Subquery(q) => query_any_expression(q, pred),
        other => {
            let mut found = false;
            other.for_each_child(&mut |child| {
                found = found || expression_any(child, pred);
            });
            found
        }
    }
}

/// A clause that can appear in the query body (preserves order for correlated subqueries)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BodyClause {
    For(ForClause),
    Let(LetClause),
    Filter(FilterClause),
    Insert(InsertClause),
    Update(UpdateClause),
    Upsert(UpsertClause),
    Remove(RemoveClause),
    Join(JoinClause),
    GraphTraversal(GraphTraversalClause),
    ShortestPath(ShortestPathClause),
    Collect(CollectClause),
    Window(WindowClause),
    /// Scored filter (`SEARCH expr`); numeric scores are stored as `__search_score`.
    Search(FilterClause),
}

/// Edge direction for graph traversals
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeDirection {
    /// Follow edges where start_vertex == _from
    Outbound,
    /// Follow edges where start_vertex == _to
    Inbound,
    /// Follow edges in both directions
    Any,
}

/// FOR vertex[, edge] IN [depth..depth] OUTBOUND|INBOUND|ANY start_vertex edge_collection
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphTraversalClause {
    /// Variable for the visited vertices
    pub vertex_var: String,
    /// Optional variable for the edges (can be omitted)
    pub edge_var: Option<String>,
    /// Direction of traversal
    pub direction: EdgeDirection,
    /// Starting vertex (expression like "users/alice" or @start)
    pub start_vertex: Expression,
    /// Edge collection to traverse
    pub edge_collection: String,
    /// Minimum traversal depth (default 1)
    pub min_depth: usize,
    /// Maximum traversal depth (default 1)
    pub max_depth: usize,
    /// Optional path variable `FOR v, e, p`
    #[serde(default)]
    pub path_var: Option<String>,
    /// Stop expanding when this expression is true
    #[serde(default)]
    pub prune: Option<Expression>,
    /// `OPTIONS { uniqueVertices, uniqueEdges, order }`
    #[serde(default)]
    pub options: TraversalOptions,
}

/// Vertex uniqueness during a traversal (`OPTIONS { uniqueVertices: ... }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UniqueVertices {
    /// A vertex may be visited again on another path, or even on the same one
    /// (only `uniqueEdges` and the depth bound stop the walk).
    None,
    /// A vertex appears at most once on any single path.
    Path,
    /// A vertex is visited at most once per start vertex. The historical
    /// SoliDB behaviour, and the default when no `order: "dfs"` is asked for.
    #[default]
    Global,
}

/// Edge uniqueness during a traversal (`OPTIONS { uniqueEdges: ... }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UniqueEdges {
    None,
    /// An edge appears at most once on any single path (AQL's default).
    #[default]
    Path,
}

/// Visit order of a traversal (`OPTIONS { order: "bfs" | "dfs" }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TraversalOrder {
    #[default]
    Bfs,
    Dfs,
}

/// Traversal `OPTIONS`. The default reproduces the pre-OPTIONS behaviour:
/// breadth-first with global vertex uniqueness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TraversalOptions {
    pub unique_vertices: UniqueVertices,
    pub unique_edges: UniqueEdges,
    pub order: TraversalOrder,
}

/// FOR vertex[, edge] IN SHORTEST_PATH start_vertex TO end_vertex OUTBOUND|INBOUND|ANY edge_collection
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortestPathClause {
    /// Variable for the vertices in the path
    pub vertex_var: String,
    /// Optional variable for the edges in the path
    pub edge_var: Option<String>,
    /// Starting vertex
    pub start_vertex: Expression,
    /// Target vertex
    pub end_vertex: Expression,
    /// Direction of traversal
    pub direction: EdgeDirection,
    /// Edge collection to traverse
    pub edge_collection: String,
    /// Optional numeric edge field used as Dijkstra weight
    #[serde(default)]
    pub weight: Option<String>,
    #[serde(default)]
    pub path_var: Option<String>,
    #[serde(default)]
    pub mode: PathFindMode,
    #[serde(default)]
    pub k: Option<usize>,
    #[serde(default)]
    pub min_len: Option<usize>,
    #[serde(default)]
    pub max_len: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PathFindMode {
    #[default]
    Shortest,
    AllShortest,
    KShortest,
    KPaths,
}

/// CREATE STREAM name AS ...
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateStreamClause {
    pub name: String,
}

/// CREATE MATERIALIZED VIEW name [REFRESH "<interval>"] AS ...
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateMaterializedViewClause {
    /// Display only. Refresh always executes the stored query tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_text: Option<String>,
    pub name: String,
    /// The query definition
    pub query: Box<Query>,
    /// Optional automatic refresh interval (e.g. "30s", "5m", "1h", "2d", or a
    /// plain number of seconds). When set, a background worker re-runs the view
    /// query on that cadence. `None` = manual `REFRESH MATERIALIZED VIEW` only.
    #[serde(default)]
    pub refresh_schedule: Option<String>,
}

/// REFRESH MATERIALIZED VIEW name
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshMaterializedViewClause {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowType {
    /// TUMBLING (SIZE "1m") - Fixed non-overlapping windows
    Tumbling,
    /// SLIDING (SIZE "1m") - Sliding windows (hopping)
    Sliding,
}

/// WINDOW TUMBLING (SIZE "1m")
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowClause {
    pub window_type: WindowType,
    /// Duration string (e.g., "1m", "30s", "1h")
    pub duration: String,
}

/// LET variable = expression (can be a subquery)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetClause {
    pub variable: String,
    pub expression: Expression,
}

/// FOR variable IN collection/expression
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForClause {
    pub variable: String,
    pub collection: String,
    /// Optional: iterate over a variable (e.g., FOR x IN someLetVar)
    pub source_variable: Option<String>,
    /// Optional: iterate over an expression (e.g., FOR i IN 1..5)
    pub source_expression: Option<Expression>,
    /// `SYSTEM_TIME AS OF` timestamp expression (epoch ms or RFC3339)
    #[serde(default)]
    pub system_time: Option<Expression>,
    /// Application valid-time filter (`valid_from` / `valid_to` fields)
    #[serde(default)]
    pub valid_time: Option<ValidTimeSpec>,
    /// `FOR ... OPTIONS { indexHint, forceIndexHint }`, for the optimizer.
    #[serde(default)]
    pub options: Option<ForOptions>,
    /// `SAMPLE n` or `SAMPLE p PERCENT`, applied to this loop's source
    /// before the clauses that follow it.
    #[serde(default)]
    pub sample: Option<SampleSpec>,
}

/// How many rows of a `FOR` source to keep.
///
/// `Count` is a uniform sample of at most that many distinct rows.
/// `Percent` keeps each row independently with that probability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SampleSpec {
    Count(Expression),
    Percent(Expression),
}

/// `FOR doc IN coll OPTIONS { indexHint: "idx" | ["a", "b"], forceIndexHint: bool }`.
///
/// Parsed here and consumed by the index selector (`executor::index_opt`):
/// when `index_hint` is non-empty the selector should prefer the named
/// indexes, in order, over its own choice; with `force_index_hint` it should
/// fail the query instead of falling back when none of them can serve the
/// FILTER.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ForOptions {
    /// Index names, in order of preference. Empty = no hint.
    #[serde(default)]
    pub index_hint: Vec<String>,
    #[serde(default)]
    pub force_index_hint: bool,
    /// `tag: "q3"`: read a columnar collection as its tag `q3` holds it
    /// (card #981).
    #[serde(default)]
    pub tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValidTimeSpec {
    AsOf(Expression),
    Range { from: Expression, to: Expression },
}

/// FILTER expression
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterClause {
    pub expression: Expression,
}

/// `INSERT` behaviour when the document's `_key` already exists
/// (`OPTIONS { overwriteMode: ... }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverwriteMode {
    /// Keep the stored document; the row's `NEW` is null.
    Ignore,
    /// Replace the stored document wholesale.
    Replace,
    /// Merge into the stored document, like `UPDATE`.
    Update,
    /// Fail with a conflict (the default).
    Conflict,
}

/// `OPTIONS { ... }` on INSERT / UPDATE / REPLACE / UPSERT / REMOVE.
///
/// Every field defaults to the behaviour the statement has without OPTIONS,
/// so `MutationOptions::default()` changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MutationOptions {
    /// Skip rows whose document-level write fails (missing document, key or
    /// unique conflict, invalid document) instead of failing the query. The
    /// skipped row produces no output.
    #[serde(default)]
    pub ignore_errors: bool,
    /// `keepNull: false` removes attributes the patch sets to `null`
    /// (UPDATE, UPSERT's update branch, INSERT with overwriteMode "update").
    /// `None` = keep them (store `null`), the default.
    #[serde(default)]
    pub keep_null: Option<bool>,
    /// `mergeObjects: true` merges nested objects recursively; `false` (and
    /// `None`, SoliDB's default) replaces a top-level attribute wholesale.
    #[serde(default)]
    pub merge_objects: Option<bool>,
    /// INSERT only. `None` = conflict.
    #[serde(default)]
    pub overwrite_mode: Option<OverwriteMode>,
}

impl MutationOptions {
    /// True when UPDATE must compute the merged document itself instead of
    /// handing the patch to the storage layer's shallow merge.
    pub fn needs_custom_merge(&self) -> bool {
        self.keep_null == Some(false) || self.merge_objects == Some(true)
    }
}

/// INSERT document INTO|IN collection [OPTIONS {...}]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertClause {
    pub document: Expression,
    pub collection: String,
    #[serde(default)]
    pub options: MutationOptions,
    /// Something in the query block reads `NEW` / `OLD`: bind them per row.
    /// Set by the parser (see [`query_references_variable`]).
    #[serde(default)]
    pub binds_new: bool,
    #[serde(default)]
    pub binds_old: bool,
}

/// `UPDATE doc [WITH changes] IN collection [OPTIONS {...}]`, and
/// `REPLACE doc [WITH replacement] IN collection` (`replace = true`).
///
/// Without `WITH`, `changes` is a copy of `selector`: the document names its
/// own `_key` and is the patch (or the replacement).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateClause {
    /// The document or key to update (usually a variable like `doc` or `doc._key`)
    pub selector: Expression,
    /// The changes to apply (object expression)
    pub changes: Expression,
    /// The collection to update in
    pub collection: String,
    /// `REPLACE`: the stored document becomes `changes` (system attributes
    /// aside) instead of having `changes` merged into it.
    #[serde(default)]
    pub replace: bool,
    #[serde(default)]
    pub options: MutationOptions,
    /// See [`InsertClause::binds_new`].
    #[serde(default)]
    pub binds_old: bool,
    #[serde(default)]
    pub binds_new: bool,
}

/// UPSERT search INSERT insert UPDATE|REPLACE update IN collection [OPTIONS {...}]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertClause {
    pub search: Expression,
    pub insert: Expression,
    pub update: Expression,
    pub collection: String,
    pub replace: bool,
    #[serde(default)]
    pub options: MutationOptions,
    /// See [`InsertClause::binds_new`]. `NEW` is always bound for UPSERT.
    #[serde(default)]
    pub binds_old: bool,
}

/// REMOVE document IN collection [OPTIONS {...}]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveClause {
    /// The document or key to remove (usually a variable like `doc` or `doc._key`)
    pub selector: Expression,
    /// The collection to remove from
    pub collection: String,
    #[serde(default)]
    pub options: MutationOptions,
    /// See [`InsertClause::binds_new`].
    #[serde(default)]
    pub binds_old: bool,
}

/// JOIN type (INNER vs LEFT/RIGHT/FULL)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    FullOuter,
    Asof,
    Semi,
    Anti,
}

/// As-of join time alignment
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AsofStrategy {
    Backward,
    Forward,
    Nearest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsofSpec {
    pub left_time: Expression,
    pub right_time: Expression,
    pub strategy: AsofStrategy,
    pub tolerance: Option<Expression>,
}

/// JOIN variable IN collection ON condition
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinClause {
    /// Type of join (INNER, LEFT, etc.)
    pub join_type: JoinType,
    /// Variable to bind joined documents to
    pub variable: String,
    /// Collection to join with
    pub collection: String,
    /// Join condition (e.g., user._key == orders.user_key)
    pub condition: Expression,
    #[serde(default)]
    pub asof: Option<AsofSpec>,
}

/// COLLECT var = expr [INTO group [KEEP var1, var2]] [WITH COUNT INTO count] [AGGREGATE ...]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectClause {
    /// Group variables: (variable_name, expression) pairs
    pub group_vars: Vec<(String, Expression)>,
    /// INTO variable (collects grouped documents into an array)
    pub into_var: Option<String>,
    /// Optional KEEP restriction on the variables stored in the INTO array.
    /// Empty = keep every variable currently in scope (default).
    #[serde(default)]
    pub keep_vars: Vec<String>,
    /// WITH COUNT INTO variable
    pub count_var: Option<String>,
    /// AGGREGATE expressions
    pub aggregates: Vec<AggregateExpr>,
    /// `INTO g = expr`: each group member is `expr` evaluated on the row,
    /// instead of the object of every variable in scope. Exclusive with
    /// `keep_vars`. Only meaningful with `into_var`.
    #[serde(default)]
    pub into_expr: Option<Expression>,
    /// `OPTIONS { method: "hash" | "sorted" }`. `None` behaves as `Sorted`.
    #[serde(default)]
    pub method: Option<CollectMethod>,
    /// `ROLLUP` or `CUBE`, written after the group variables.
    #[serde(default)]
    pub grouping: Grouping,
}

/// Extra groupings a `COLLECT` emits beyond one row per distinct key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Grouping {
    /// One row per distinct group key.
    #[default]
    None,
    /// One row per prefix of the group variables, then a grand total.
    Rollup,
    /// One row per subset of the group variables.
    Cube,
    /// Explicit masks, one bit per omitted group variable.
    Sets(Vec<u32>),
}

/// COLLECT grouping method (`OPTIONS { method: ... }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollectMethod {
    /// Groups come out in no particular order.
    Hash,
    /// Groups come out sorted by their group values, in `group_vars` order
    /// (AQL's default).
    Sorted,
}

/// Aggregate expression: var = FUNC(expr)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregateExpr {
    /// Variable to store the result
    pub variable: String,
    /// Aggregate function name (SUM, AVG, MIN, MAX, COUNT, LENGTH, etc.)
    pub function: String,
    /// Argument expression
    pub argument: Option<Expression>,
    /// What follows the argument, for the functions that take more
    /// (`PERCENTILE(doc.x, 95)`): constants, read once per query and not
    /// per row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<Expression>,
    /// `ORDER BY k1 [DESC], …` inside the call (card #1136): per key,
    /// whether it is descending. The keys themselves are in `argument`,
    /// which is then `[expr, [k1, …]]`, read on every row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<bool>,
    /// `LIMIT n` inside the call: the first `n` values in that order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

impl AggregateExpr {
    /// The aggregates that take `ORDER BY … [LIMIT n]` inside their call.
    pub fn takes_an_order(function: &str) -> bool {
        matches!(
            function.to_ascii_uppercase().as_str(),
            "ARRAY_AGG" | "COLLECT_LIST" | "PUSH" | "STRING_AGG" | "GROUP_CONCAT"
        )
    }

    /// The functions whose `argument`, as the parser builds it, is the array
    /// `[expr, second]` of their two arguments, both read on every row:
    /// `ARG_MAX(v, by)` is folded from `[v, by]`, `SUM_IF(x, c)` from
    /// `[x, c]`. Any path that evaluates the argument as an expression is
    /// right for them; one that only reads a field steps aside.
    pub fn takes_a_pair(function: &str) -> bool {
        matches!(
            function.to_ascii_uppercase().as_str(),
            "ARG_MIN"
                | "WEIGHTED_AVG"
                | "ARRAY_AGG_IF"
                | "SUM_PRODUCT"
                | "MIN_BY"
                | "ARG_MAX"
                | "MAX_BY"
                | "SUM_IF"
                | "AVG_IF"
                | "AVERAGE_IF"
                | "MIN_IF"
                | "MAX_IF"
                | "COUNT_DISTINCT_IF"
                | "APPROX_COUNT_DISTINCT_IF"
                | "DEC_SUM_IF"
                | "SUM_BY_KEY"
                | "TOP_SUM_BY"
                | "OBJECT_AGG"
                | "CORR"
                | "COVAR_POP"
                | "COVAR_SAMP"
                | "REGR_SLOPE"
                | "REGR_INTERCEPT"
                | "REGR_R2"
        )
    }
}

/// SORT expression [ASC|DESC]
/// Supports both field-based sorting (SORT doc.age) and function-based sorting (SORT BM25(doc.content, "query"))
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortClause {
    pub fields: Vec<(Expression, bool)>, // (expression, ascending)
    /// `SORT expr @dir`: the field's position and the bind variable naming
    /// its direction (`"ASC"` or `"DESC"`, any case). The parsed tree is
    /// shared by every request whatever its bind variables, so the field
    /// holds `true` until the executor resolves it on its own copy, before
    /// planning (`const_fold.rs`, `resolve_sort_directions`), and empties
    /// this list there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bound_directions: Vec<(usize, String)>,
}

/// LIMIT [offset,] count -- or a standalone OFFSET, which has no count
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitClause {
    pub offset: Expression,
    /// Row count. `None` means "no upper bound" (`OFFSET n` without `LIMIT`):
    /// callers must not substitute a sentinel maximum, because the count is
    /// pushed down into storage scans and index lookups as an allocation hint.
    pub count: Option<Expression>,
    /// PAGINATE uses a one-based page number and returns a single envelope.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paginate: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facets: Vec<(String, Expression)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_filter: Option<Box<Expression>>,
}
impl LimitClause {
    pub fn facet_inputs(&self) -> impl Iterator<Item = &Expression> {
        self.facets
            .iter()
            .map(|(_, e)| e)
            .chain(self.page_filter.as_deref())
    }
}

/// RETURN [DISTINCT] expression
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnClause {
    pub expression: Expression,
    /// RETURN DISTINCT - remove duplicate result rows (first occurrence wins)
    #[serde(default)]
    pub distinct: bool,
}

/// Part of a template string (used in AST after parsing)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TemplateStringPart {
    /// Static text between interpolations
    Literal(String),
    /// Parsed expression inside ${...}
    Expression(Box<Expression>),
}

/// Expression types
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expression {
    /// Variable reference (e.g., doc)
    Variable(String),

    /// Bind variable reference (e.g., @name) - for parameterized queries
    BindVariable(String),

    /// Field access (e.g., doc.name)
    FieldAccess(Box<Expression>, String),

    /// Optional field access (e.g., doc?.name) - returns null if base is null
    OptionalFieldAccess(Box<Expression>, String),

    /// Dynamic field access (e.g., doc[@fieldName] or doc["name"])
    DynamicFieldAccess(Box<Expression>, Box<Expression>),

    /// Array element access (e.g., arr[0], arr[i])
    ArrayAccess(Box<Expression>, Box<Expression>),

    /// Array spread access (e.g., arr[*].field extracts field from all elements)
    /// field_path is None for bare [*], Some("field.nested") for chained access
    ArraySpreadAccess(Box<Expression>, Option<String>),

    /// Literal value
    Literal(Value),

    /// Binary operation
    BinaryOp {
        left: Box<Expression>,
        op: BinaryOperator,
        right: Box<Expression>,
    },

    /// Unary operation
    UnaryOp {
        op: UnaryOperator,
        operand: Box<Expression>,
    },

    /// Object construction
    Object(Vec<(String, Expression)>),

    /// Array construction
    Array(Vec<Expression>),

    /// Range expression (e.g., 1..5 produces [1, 2, 3, 4, 5])
    Range(Box<Expression>, Box<Expression>),

    /// Function call (e.g., DISTANCE(lat1, lon1, lat2, lon2))
    FunctionCall { name: String, args: Vec<Expression> },

    /// Subquery (FOR ... RETURN ...) wrapped in parentheses. Shared, not
    /// boxed: the parser keeps each FOR and FILTER twice (`for_clauses`,
    /// `filter_clauses` beside `body_clauses`), and a deep copy of a
    /// subquery at every level of nesting doubled the tree each time: a
    /// 1.2 KB query took 4 GB to parse (a fuzzer find, card #1178).
    Subquery(std::sync::Arc<Query>),

    /// Ternary conditional (condition ? true_expr : false_expr)
    Ternary {
        condition: Box<Expression>,
        true_expr: Box<Expression>,
        false_expr: Box<Expression>,
    },

    /// CASE expression - SQL-style conditional
    /// Simple form: CASE expr WHEN val1 THEN res1 WHEN val2 THEN res2 ELSE default END
    /// Searched form: CASE WHEN cond1 THEN res1 WHEN cond2 THEN res2 ELSE default END
    Case {
        /// Optional operand for simple CASE (None for searched CASE)
        operand: Option<Box<Expression>>,
        /// List of (condition/value, result) pairs
        when_clauses: Vec<(Expression, Expression)>,
        /// Optional ELSE result
        else_clause: Option<Box<Expression>>,
    },

    /// Pipeline operation (value |> FUNC(args))
    /// Left value becomes first argument to right-side function call
    Pipeline {
        left: Box<Expression>,
        right: Box<Expression>,
    },

    /// Lambda expression (x -> expr) or ((a, b) -> expr)
    /// Used as arguments to higher-order functions like FILTER, MAP
    Lambda {
        params: Vec<String>,
        body: Box<Expression>,
    },

    /// Window function call with OVER clause
    /// Example: ROW_NUMBER() OVER (PARTITION BY doc.region ORDER BY doc.amount DESC)
    WindowFunctionCall {
        function: String,
        arguments: Vec<Expression>,
        over_clause: WindowSpec,
    },

    /// Template string with interpolated expressions: $"Hello ${name}!"
    /// Syntax: $"text ${expression} more text"
    TemplateString { parts: Vec<TemplateStringPart> },

    /// Array comparison operator (AQL): `arr ANY == x`, `arr ALL IN list`,
    /// `arr NONE > 3`, `arr AT LEAST (2) == "a"`.
    ///
    /// `op` is applied between every element of `left` and `right`. A
    /// non-array `left` is `false`; for `IN` / `NOT IN` a non-array `right`
    /// is `false` too. Empty arrays: `ALL` and `NONE` are true, `ANY` false,
    /// `AT LEAST (n)` true only for `n <= 0`.
    ArrayComparison {
        quantifier: ArrayQuantifier,
        left: Box<Expression>,
        /// One of `==`, `!=`, `<`, `<=`, `>`, `>=`, `IN`, `NOT IN`.
        op: BinaryOperator,
        /// Cloned plans share the same immutable right operand. The executor
        /// can identify a literal by allocation without hashing it per row.
        right: std::sync::Arc<Expression>,
    },

    /// Inline array expression (AQL):
    /// `arr[* FILTER cond LIMIT off, n RETURN proj].path`, and `arr[**]`.
    ///
    /// Inside `filter` / `limit` / `projection`, `CURRENT` is the element.
    /// Plain `arr[*]` / `arr[*].path` stay [`Expression::ArraySpreadAccess`].
    ArrayInline {
        base: Box<Expression>,
        /// Number of `*` in the brackets. `2` (`[**]`) flattens the operand
        /// one level before expanding it, `3` two levels, and so on.
        depth: usize,
        filter: Option<Box<Expression>>,
        /// `LIMIT [offset,] count`, as `(offset, count)`.
        limit: Option<(Box<Expression>, Box<Expression>)>,
        projection: Option<Box<Expression>>,
        /// Attribute path written after `]`, read from every result.
        field_path: Option<String>,
    },
}

/// Quantifier of an [`Expression::ArrayComparison`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArrayQuantifier {
    Any,
    All,
    None,
    /// `AT LEAST (n)`: at least `n` elements satisfy the comparison.
    AtLeast(Box<Expression>),
}

impl Expression {
    /// Call `f` on every direct sub-expression. Subquery bodies are not
    /// descended into — they are queries, not expressions.
    pub fn for_each_child(&self, f: &mut dyn FnMut(&Expression)) {
        match self {
            Expression::Variable(_)
            | Expression::BindVariable(_)
            | Expression::Literal(_)
            | Expression::Subquery(_) => {}
            Expression::FieldAccess(base, _)
            | Expression::OptionalFieldAccess(base, _)
            | Expression::ArraySpreadAccess(base, _) => f(base),
            Expression::DynamicFieldAccess(a, b)
            | Expression::ArrayAccess(a, b)
            | Expression::Range(a, b) => {
                f(a);
                f(b);
            }
            Expression::BinaryOp { left, right, .. } => {
                f(left);
                f(right);
            }
            Expression::UnaryOp { operand, .. } => f(operand),
            Expression::Object(fields) => fields.iter().for_each(|(_, e)| f(e)),
            Expression::Array(items) => items.iter().for_each(&mut *f),
            Expression::FunctionCall { args, .. } => args.iter().for_each(&mut *f),
            Expression::Ternary {
                condition,
                true_expr,
                false_expr,
            } => {
                f(condition);
                f(true_expr);
                f(false_expr);
            }
            Expression::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(o) = operand {
                    f(o);
                }
                for (w, t) in when_clauses {
                    f(w);
                    f(t);
                }
                if let Some(e) = else_clause {
                    f(e);
                }
            }
            Expression::Pipeline { left, right } => {
                f(left);
                f(right);
            }
            Expression::Lambda { body, .. } => f(body),
            Expression::WindowFunctionCall {
                arguments,
                over_clause,
                ..
            } => {
                arguments.iter().for_each(&mut *f);
                over_clause.partition_by.iter().for_each(&mut *f);
                over_clause.order_by.iter().for_each(|(e, _)| f(e));
                if let Some(frame) = &over_clause.frame {
                    frame.start.offset().into_iter().for_each(&mut *f);
                    frame.end.offset().into_iter().for_each(&mut *f);
                }
            }
            Expression::TemplateString { parts } => {
                for p in parts {
                    if let TemplateStringPart::Expression(e) = p {
                        f(e);
                    }
                }
            }
            Expression::ArrayComparison {
                quantifier,
                left,
                right,
                ..
            } => {
                f(left);
                if let ArrayQuantifier::AtLeast(n) = quantifier {
                    f(n);
                }
                f(right);
            }
            Expression::ArrayInline {
                base,
                filter,
                limit,
                projection,
                ..
            } => {
                f(base);
                if let Some(e) = filter {
                    f(e);
                }
                if let Some((o, c)) = limit {
                    f(o);
                    f(c);
                }
                if let Some(e) = projection {
                    f(e);
                }
            }
        }
    }
}

/// Window specification (the OVER clause)
/// Example: OVER (PARTITION BY doc.region ORDER BY doc.date ASC)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSpec {
    /// PARTITION BY expressions (optional) - groups rows into partitions
    pub partition_by: Vec<Expression>,
    /// ORDER BY within the window (optional) - defines row ordering within each partition
    /// Each tuple is (expression, ascending)
    pub order_by: Vec<(Expression, bool)>,
    /// `ROWS | RANGE BETWEEN … AND …` (card #1141). Without one, an
    /// aggregate runs from the partition start to the current row when
    /// there is an ORDER BY, over the whole partition when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Box<WindowFrame>>,
}

/// The rows a window aggregate reads for each row (card #1141).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowFrame {
    /// `RANGE`: bounds are distances on the (single) ORDER BY key, a number
    /// or a date (an interval like `"7d"` for a date); `ROWS`: counts of
    /// rows.
    pub range: bool,
    pub start: FrameBound,
    pub end: FrameBound,
}

/// One end of a [`WindowFrame`]. The offsets are constants (a literal or a
/// bind variable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expression>),
    CurrentRow,
    Following(Box<Expression>),
    UnboundedFollowing,
}

impl FrameBound {
    /// Its place in SQL's order of bounds: a frame may not start at a later
    /// kind of bound than it ends at.
    pub fn rank(&self) -> u8 {
        match self {
            Self::UnboundedPreceding => 0,
            Self::Preceding(_) => 1,
            Self::CurrentRow => 2,
            Self::Following(_) => 3,
            Self::UnboundedFollowing => 4,
        }
    }

    pub fn offset(&self) -> Option<&Expression> {
        match self {
            Self::Preceding(e) | Self::Following(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOperator {
    // Comparison
    Equal,
    NotEqual,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    /// Vector cosine distance, or three-way compare (−1/0/1).
    Spaceship,
    /// Semantic / trigram match (`a ~ b`). Unary `~` stays bitwise NOT.
    SemanticMatch,
    In,
    NotIn,

    // Logical
    And,
    Or,

    // Arithmetic
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulus, // Adding modulo strictly if needed, but standard request is just ops. Adding LIKE/REGEX first.
    Exponent, // For POW operator ^ or ** if we support it as operator

    // String matching
    Like,
    NotLike,
    RegEx,
    NotRegEx,
    FuzzyEqual, // ~= (fuzzy string matching)

    // Bitwise
    BitwiseAnd,
    BitwiseOr,
    BitwiseXor,
    LeftShift,
    RightShift,

    // Null coalescing
    NullCoalesce,

    // Logical OR (||) - returns left if truthy, otherwise right
    LogicalOr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOperator {
    Not,
    Negate,
    BitwiseNot,
    /// Sort-only modifier. Kept on the expression for visitors and to
    /// prevent plans that assume the index's native null placement.
    Nulls {
        first: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unstageable_writes_are_found_at_any_depth() {
        let q = |text: &str| crate::sdbql::parse(text).expect(text);
        for staged in [
            "INSERT {a: 1} INTO c",
            "FOR d IN c UPDATE d WITH {x: 1} IN c",
            "LET n = (FOR i IN 1..2 INSERT {i} INTO c RETURN 1) RETURN n",
            "FOR o IN c COLLECT k = o.k INSERT {k} INTO t",
        ] {
            assert!(!q(staged).has_unstageable_writes(), "{}", staged);
        }
        for direct in [
            "CREATE MATERIALIZED VIEW v AS FOR d IN c RETURN d",
            "REFRESH MATERIALIZED VIEW v",
            r#"RETURN CREATE_VIEW("v", {collection: "c"})"#,
            r#"RETURN (FOR i IN 1..1 RETURN DROP_GRAPH("g"))"#,
            r#"FOR d IN c FILTER ROW_POLICY("c", "true") RETURN d"#,
            r#"RETURN CALL("CREATE_GRAPH", "g", {})"#,
        ] {
            assert!(q(direct).has_unstageable_writes(), "{}", direct);
        }
    }
    use serde_json::json;

    #[test]
    fn test_expression_literal() {
        let expr = Expression::Literal(json!(42));
        assert_eq!(expr, Expression::Literal(json!(42)));
    }

    #[test]
    fn test_expression_variable() {
        let expr = Expression::Variable("doc".to_string());
        if let Expression::Variable(name) = expr {
            assert_eq!(name, "doc");
        } else {
            panic!("Expected Variable");
        }
    }

    #[test]
    fn test_expression_field_access() {
        let expr = Expression::FieldAccess(
            Box::new(Expression::Variable("doc".to_string())),
            "name".to_string(),
        );

        if let Expression::FieldAccess(base, field) = expr {
            assert_eq!(*base, Expression::Variable("doc".to_string()));
            assert_eq!(field, "name");
        } else {
            panic!("Expected FieldAccess");
        }
    }

    #[test]
    fn test_expression_binary_op() {
        let expr = Expression::BinaryOp {
            left: Box::new(Expression::Variable("a".to_string())),
            op: BinaryOperator::Add,
            right: Box::new(Expression::Literal(json!(1))),
        };

        if let Expression::BinaryOp { left, op, right } = expr {
            assert_eq!(*left, Expression::Variable("a".to_string()));
            assert_eq!(op, BinaryOperator::Add);
            assert_eq!(*right, Expression::Literal(json!(1)));
        } else {
            panic!("Expected BinaryOp");
        }
    }

    #[test]
    fn test_for_clause() {
        let clause = ForClause {
            variable: "doc".to_string(),
            collection: "users".to_string(),
            source_variable: None,
            source_expression: None,
            system_time: None,
            valid_time: None,
            options: None,
            sample: None,
        };

        assert_eq!(clause.variable, "doc");
        assert_eq!(clause.collection, "users");
    }

    #[test]
    fn test_filter_clause() {
        let clause = FilterClause {
            expression: Expression::Literal(json!(true)),
        };

        assert_eq!(clause.expression, Expression::Literal(json!(true)));
    }

    #[test]
    fn test_limit_clause() {
        let clause = LimitClause {
            paginate: false,
            facets: Vec::new(),
            page_filter: None,
            offset: Expression::Literal(json!(0)),
            count: Some(Expression::Literal(json!(10))),
        };

        assert_eq!(clause.offset, Expression::Literal(json!(0)));
        assert_eq!(clause.count, Some(Expression::Literal(json!(10))));

        // A standalone OFFSET has no count at all
        let unbounded = LimitClause {
            paginate: false,
            facets: Vec::new(),
            page_filter: None,
            offset: Expression::Literal(json!(5)),
            count: None,
        };
        assert!(unbounded.count.is_none());
    }

    #[test]
    fn test_sort_clause() {
        let clause = SortClause {
            fields: vec![(
                Expression::FieldAccess(
                    Box::new(Expression::Variable("doc".to_string())),
                    "age".to_string(),
                ),
                true,
            )],
            bound_directions: Vec::new(),
        };

        assert_eq!(clause.fields.len(), 1);
        assert!(clause.fields[0].1); // ascending
    }

    #[test]
    fn test_let_clause() {
        let clause = LetClause {
            variable: "x".to_string(),
            expression: Expression::Literal(json!(42)),
        };

        assert_eq!(clause.variable, "x");
    }

    #[test]
    fn test_insert_clause() {
        let clause = InsertClause {
            document: Expression::Object(vec![]),
            collection: "users".to_string(),
            options: MutationOptions::default(),
            binds_new: false,
            binds_old: false,
        };

        assert_eq!(clause.collection, "users");
    }

    #[test]
    fn test_edge_direction() {
        assert_ne!(EdgeDirection::Inbound, EdgeDirection::Outbound);
        assert_ne!(EdgeDirection::Any, EdgeDirection::Inbound);
    }

    #[test]
    fn test_binary_operators() {
        assert_eq!(BinaryOperator::Equal.clone(), BinaryOperator::Equal);
        assert_ne!(BinaryOperator::Equal, BinaryOperator::NotEqual);
        assert_ne!(BinaryOperator::Add, BinaryOperator::Subtract);
    }

    #[test]
    fn test_unary_operators() {
        assert_eq!(UnaryOperator::Not.clone(), UnaryOperator::Not);
        assert_ne!(UnaryOperator::Not, UnaryOperator::Negate);
    }

    #[test]
    fn test_expression_clone() {
        let expr = Expression::Variable("test".to_string());
        let cloned = expr.clone();
        assert_eq!(expr, cloned);
    }

    #[test]
    fn test_query_default() {
        let query = Query {
            with_clause: None,
            let_clauses: vec![],
            for_clauses: vec![],
            join_clauses: vec![],
            filter_clauses: vec![],
            sort_clause: None,
            limit_clause: None,
            return_clause: None,
            create_stream_clause: None,
            create_materialized_view_clause: None,
            refresh_materialized_view_clause: None,
            window_clause: None,
            post_limit_lets: vec![],
            body_clauses: vec![],
            set_operations: vec![],
            explain: None,
            qualify: None,
        };

        assert!(query.for_clauses.is_empty());
        assert!(query.return_clause.is_none());
    }

    #[test]
    fn test_collect_clause() {
        let clause = CollectClause {
            group_vars: vec![(
                "category".to_string(),
                Expression::FieldAccess(
                    Box::new(Expression::Variable("doc".to_string())),
                    "cat".to_string(),
                ),
            )],
            into_var: Some("items".to_string()),
            keep_vars: vec![],
            count_var: Some("cnt".to_string()),
            aggregates: vec![],
            into_expr: None,
            method: None,
            grouping: Grouping::None,
        };

        assert_eq!(clause.group_vars.len(), 1);
        assert_eq!(clause.into_var, Some("items".to_string()));
        assert_eq!(clause.count_var, Some("cnt".to_string()));
    }

    #[test]
    fn test_aggregate_expr() {
        let agg = AggregateExpr {
            variable: "total".to_string(),
            function: "SUM".to_string(),
            argument: Some(Expression::FieldAccess(
                Box::new(Expression::Variable("doc".to_string())),
                "price".to_string(),
            )),
            options: Vec::new(),
            order: Vec::new(),
            limit: None,
        };

        assert_eq!(agg.variable, "total");
        assert_eq!(agg.function, "SUM");
        assert!(agg.argument.is_some());
    }

    #[test]
    fn test_expression_array() {
        let expr = Expression::Array(vec![
            Expression::Literal(json!(1)),
            Expression::Literal(json!(2)),
            Expression::Literal(json!(3)),
        ]);

        if let Expression::Array(items) = expr {
            assert_eq!(items.len(), 3);
        } else {
            panic!("Expected Array");
        }
    }

    #[test]
    fn test_expression_object() {
        let expr = Expression::Object(vec![
            ("name".to_string(), Expression::Literal(json!("test"))),
            ("value".to_string(), Expression::Literal(json!(42))),
        ]);

        if let Expression::Object(fields) = expr {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].0, "name");
        } else {
            panic!("Expected Object");
        }
    }

    #[test]
    fn test_expression_range() {
        let expr = Expression::Range(
            Box::new(Expression::Literal(json!(1))),
            Box::new(Expression::Literal(json!(5))),
        );

        if let Expression::Range(start, end) = expr {
            assert_eq!(*start, Expression::Literal(json!(1)));
            assert_eq!(*end, Expression::Literal(json!(5)));
        } else {
            panic!("Expected Range");
        }
    }

    #[test]
    fn test_expression_function_call() {
        let expr = Expression::FunctionCall {
            name: "LENGTH".to_string(),
            args: vec![Expression::Variable("arr".to_string())],
        };

        if let Expression::FunctionCall { name, args } = expr {
            assert_eq!(name, "LENGTH");
            assert_eq!(args.len(), 1);
        } else {
            panic!("Expected FunctionCall");
        }
    }

    #[test]
    fn test_expression_ternary() {
        let expr = Expression::Ternary {
            condition: Box::new(Expression::Variable("flag".to_string())),
            true_expr: Box::new(Expression::Literal(json!(1))),
            false_expr: Box::new(Expression::Literal(json!(0))),
        };

        if let Expression::Ternary {
            condition,
            true_expr,
            false_expr,
        } = expr
        {
            assert_eq!(*condition, Expression::Variable("flag".to_string()));
            assert_eq!(*true_expr, Expression::Literal(json!(1)));
            assert_eq!(*false_expr, Expression::Literal(json!(0)));
        } else {
            panic!("Expected Ternary");
        }
    }
}
