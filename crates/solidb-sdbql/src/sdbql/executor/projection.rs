//! Scan projection: the top-level fields of a `FOR` variable a query reads.
//!
//! A plain scan materialises every document whole — its data map plus the
//! five system fields — before the query picks the two or three it uses. On
//! an uncached 50-row `FOR doc IN c RETURN {a: doc.a, b: doc.b}`, building and
//! dropping those maps was the largest cost left in the executor. When the
//! analysis below proves the query only ever reads `var.field`, the scan
//! decodes just those fields.
//!
//! Literal keys in GET, HAS and KEEP also count as field reads.
//! Any use of the variable other than a field access (`RETURN doc`, `HAS(doc, @key)`, `doc[@f]`, `MERGE(doc, …)`), and
//! any construct it does not walk (subqueries, lambdas, inline array
//! operators, window functions, COLLECT, joins, mutations), gives up and the
//! scan returns whole documents as before.

use crate::sdbql::ast::{
    BodyClause, Expression, ForClause, GraphTraversalClause, Query, TemplateStringPart,
};
use crate::storage::raw_rows::{MemberRead, RowProjection, MAX_MEMBER_READS, PATH_SEP};

/// The collection `FOR` whose documents `query` only reads through top-level
/// field accesses, and those fields (sorted, deduplicated). `None` when the
/// query needs whole documents or the analysis cannot tell.
pub fn scan_projection(query: &Query) -> Option<(&ForClause, Vec<String>)> {
    if !query.set_operations.is_empty()
        || !query.join_clauses.is_empty()
        || query.with_clause.is_some()
        || query.window_clause.is_some()
        || query.create_stream_clause.is_some()
        || query.create_materialized_view_clause.is_some()
        || query.refresh_materialized_view_clause.is_some()
    {
        return None;
    }

    let (first, rest) = query.body_clauses.split_first()?;
    let BodyClause::For(for_clause) = first else {
        return None;
    };
    if for_clause.source_expression.is_some()
        || for_clause.system_time.is_some()
        || for_clause.valid_time.is_some()
        || for_clause.options.is_some()
        || for_clause
            .source_variable
            .as_ref()
            .is_some_and(|s| s != &for_clause.collection)
    {
        return None;
    }

    let var = for_clause.variable.as_str();
    // A `` `@x` `` loop variable is what a missing bind var `@x` reads, and
    // the walk below takes a bind variable for a constant.
    if var.starts_with('@') {
        return None;
    }
    let mut fields = Vec::new();
    for clause in rest {
        match clause {
            BodyClause::Filter(f) => collect(&f.expression, var, &mut fields)?,
            // A LET that rebinds the name would make later reads refer to it.
            BodyClause::Let(l) if l.variable != var => collect(&l.expression, var, &mut fields)?,
            _ => return None,
        }
    }
    // QUALIFY reads the rows the scan produced: a field only it names has
    // to be decoded too, or its predicate sees null. A window call in it
    // gives up, as one in RETURN does.
    if let Some(qualify) = &query.qualify {
        collect(qualify, var, &mut fields)?;
    }
    if let Some(sort) = &query.sort_clause {
        for (expr, _) in &sort.fields {
            collect(expr, var, &mut fields)?;
        }
    }
    if let Some(limit) = &query.limit_clause {
        for e in limit.facet_inputs() {
            collect(e, var, &mut fields)?;
        }
        collect(&limit.offset, var, &mut fields)?;
        if let Some(count) = &limit.count {
            collect(count, var, &mut fields)?;
        }
    }
    for l in &query.post_limit_lets {
        if l.variable == var {
            return None;
        }
        collect(&l.expression, var, &mut fields)?;
    }
    collect(&query.return_clause.as_ref()?.expression, var, &mut fields)?;

    fields.sort_unstable();
    fields.dedup();
    Some((for_clause, fields))
}

/// The graph traversal that opens `query`'s body, when the query reads its
/// vertices only through top-level field accesses, and those fields (sorted,
/// deduplicated; none when it reads nothing of them). `None` when the query
/// needs whole vertices or the analysis cannot tell.
///
/// The vertex variable goes out of scope at a `COLLECT` without `INTO`, so
/// the walk stops there; with a path variable the path holds the vertices
/// themselves.
pub fn traversal_projection(query: &Query) -> Option<(&GraphTraversalClause, Vec<String>)> {
    let traversal = opening_traversal(query)?;
    let fields = traversal_fields(query, traversal, traversal.vertex_var.as_str())?;
    Some((traversal, fields))
}

/// [`traversal_projection`] for the edge variable: the fields of the edges
/// the query reads, when it binds them and reads them only that way.
pub fn traversal_edge_projection(query: &Query) -> Option<(&GraphTraversalClause, Vec<String>)> {
    let traversal = opening_traversal(query)?;
    let fields = traversal_fields(query, traversal, traversal.edge_var.as_deref()?)?;
    Some((traversal, fields))
}

/// The traversal that opens `query`'s body, when the query is plain enough
/// for the walk of [`traversal_fields`].
fn opening_traversal(query: &Query) -> Option<&GraphTraversalClause> {
    if !query.set_operations.is_empty()
        || !query.join_clauses.is_empty()
        || query.with_clause.is_some()
        || query.window_clause.is_some()
        || query.create_stream_clause.is_some()
        || query.create_materialized_view_clause.is_some()
        || query.refresh_materialized_view_clause.is_some()
    {
        return None;
    }
    let BodyClause::GraphTraversal(traversal) = query.body_clauses.first()? else {
        return None;
    };
    // A path holds the vertices and edges themselves.
    if traversal.path_var.is_some()
        || traversal.edge_var.as_deref() == Some(traversal.vertex_var.as_str())
    {
        return None;
    }
    Some(traversal)
}

/// The fields of `var` (the traversal's vertex or edge variable) that
/// `query` reads, sorted and deduplicated; `None` when it reads `var` any
/// other way.
fn traversal_fields(
    query: &Query,
    traversal: &GraphTraversalClause,
    var: &str,
) -> Option<Vec<String>> {
    if var.starts_with('@') {
        return None;
    }
    let mut fields = Vec::new();
    if let Some(prune) = &traversal.prune {
        collect(prune, var, &mut fields)?;
    }
    let done = |mut fields: Vec<String>| {
        fields.sort_unstable();
        fields.dedup();
        Some(fields)
    };
    for clause in &query.body_clauses[1..] {
        match clause {
            BodyClause::Filter(f) => collect(&f.expression, var, &mut fields)?,
            BodyClause::Let(l) if l.variable != var => collect(&l.expression, var, &mut fields)?,
            BodyClause::Collect(c) if c.into_var.is_none() => {
                for (_, expr) in &c.group_vars {
                    collect(expr, var, &mut fields)?;
                }
                for aggregate in &c.aggregates {
                    if let Some(argument) = &aggregate.argument {
                        collect(argument, var, &mut fields)?;
                    }
                }
                // Nothing after it can read the variable.
                return done(fields);
            }
            _ => return None,
        }
    }
    // As for a scan: QUALIFY reads the vertices and edges before RETURN.
    if let Some(qualify) = &query.qualify {
        collect(qualify, var, &mut fields)?;
    }
    if let Some(sort) = &query.sort_clause {
        for (expr, _) in &sort.fields {
            collect(expr, var, &mut fields)?;
        }
    }
    if let Some(limit) = &query.limit_clause {
        for e in limit.facet_inputs() {
            collect(e, var, &mut fields)?;
        }
        collect(&limit.offset, var, &mut fields)?;
        if let Some(count) = &limit.count {
            collect(count, var, &mut fields)?;
        }
    }
    for l in &query.post_limit_lets {
        if l.variable == var {
            return None;
        }
        collect(&l.expression, var, &mut fields)?;
    }
    collect(&query.return_clause.as_ref()?.expression, var, &mut fields)?;
    done(fields)
}

/// Record the fields of `var` read by `expr`; `None` if `expr` uses `var` in
/// any other way, or contains something this walk does not understand.
pub(super) fn collect(expr: &Expression, var: &str, out: &mut Vec<String>) -> Option<()> {
    let mut reads = Reads::default();
    reads.record(expr, var)?;
    out.extend(
        reads
            .paths
            .into_iter()
            .filter_map(|path| path.into_iter().next()),
    );
    out.extend(reads.members.into_iter().map(|read| read.object));
    Some(())
}

/// Separate field reads from lookups whose key comes from the same row.
/// Resolve them only after all clauses have contributed their reads.
#[derive(Default)]
pub(super) struct Reads {
    paths: Vec<Vec<String>>,
    members: Vec<MemberRead>,
}

impl Reads {
    pub(super) fn record(&mut self, expr: &Expression, var: &str) -> Option<()> {
        collect_paths(expr, var, &Aliases::new(), self)
    }

    fn extend(&mut self, other: Self) {
        self.paths.extend(other.paths);
        self.members.extend(other.members);
    }

    pub(super) fn finish(mut self) -> RowProjection {
        self.members.sort_unstable();
        self.members.dedup();
        // Another use of the object (including a default argument) needs
        // its own projection. Never truncate a value observed elsewhere.
        let project = self.members.len() <= MAX_MEMBER_READS
            && self
                .members
                .iter()
                .all(|read| !self.paths.iter().any(|p| p.first() == Some(&read.object)));
        for read in &self.members {
            self.paths.push(vec![read.object.clone()]);
        }
        if !project {
            self.members.clear();
        }
        self.paths.sort_unstable();
        let sep = PATH_SEP.to_string();
        let mut fields = Vec::new();
        let mut last: Option<Vec<String>> = None;
        for path in self.paths {
            // Sorted paths sharing a prefix are contiguous.
            if last.as_ref().is_some_and(|p| path.starts_with(p)) {
                continue;
            }
            fields.push(path.join(&sep));
            last = Some(path);
        }
        RowProjection {
            fields: fields.into(),
            members: self.members,
        }
    }
}

/// The names that stand for a path of the scanned document: `f` after
/// `LET f = d.listing ?? {}` is `["listing"]`.
type Aliases = std::collections::HashMap<String, Vec<String>>;

/// A plain field chain has one unambiguous source. In particular,
/// `GET(d, "x").a` is a computed result, not an alias for `d.x`.
fn field_chain(expr: &Expression, var: &str, aliases: &Aliases) -> Option<Vec<String>> {
    use Expression as E;
    let mut base = expr;
    let mut tail = Vec::new();
    while let E::FieldAccess(inner, field) | E::OptionalFieldAccess(inner, field) = base {
        if field.contains(['.', PATH_SEP]) {
            return None;
        }
        tail.push(field.clone());
        base = inner;
    }
    let E::Variable(name) = base else { return None };
    let mut path = if name == var {
        Vec::new()
    } else {
        aliases.get(name)?.clone()
    };
    path.extend(tail.into_iter().rev());
    Some(path)
}

/// Recognize a single sibling field with optional literal affixes. The
/// evaluator still runs CONCAT, including its coercions on fallback rows.
fn member_read(object: &Expression, key: &Expression, var: &str) -> Option<MemberRead> {
    use Expression as E;
    let direct = |expr: &E| {
        let E::FieldAccess(base, name) = expr else {
            return None;
        };
        (matches!(base.as_ref(), E::Variable(v) if v == var) && !name.contains(['.', PATH_SEP]))
            .then(|| name.clone())
    };
    let object = direct(object)?;
    let parts = match key {
        E::FunctionCall { name, args } if name == "CONCAT" => args.as_slice(),
        _ => std::slice::from_ref(key),
    };
    let mut selector = None;
    let mut prefix = String::new();
    let mut suffix = String::new();
    for part in parts {
        match part {
            E::Literal(serde_json::Value::String(text)) => {
                if selector.is_some() {
                    suffix.push_str(text)
                } else {
                    prefix.push_str(text)
                }
            }
            _ if selector.is_none() => selector = Some(direct(part)?),
            _ => return None,
        }
    }
    Some(MemberRead {
        object,
        selector: selector?,
        prefix,
        suffix,
    })
}

/// Narrow object reads only when all keys are statically known. Leave the
/// function itself in place to distinguish missing, null and non-object values.
fn object_paths(
    name: &str,
    args: &[Expression],
    var: &str,
    aliases: &Aliases,
) -> Option<Vec<Vec<String>>> {
    use serde_json::Value;
    use Expression as E;
    // Keep path expansion bounded for long user-supplied paths and key lists.
    const MAX_PARTS: usize = 64;
    let (base, keys) = args.split_first()?;
    let key = |expr: &Expression| match expr {
        E::Literal(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let mut suffixes = Vec::new();
    match name {
        "GET" if (1..=2).contains(&keys.len()) => {
            let path = key(&keys[0])?;
            if path.contains('.') {
                let parts: Vec<_> = path
                    .split('.')
                    .filter(|s| !s.is_empty())
                    .take(MAX_PARTS + 1)
                    .map(str::to_owned)
                    .collect();
                // An all-dot path returns the entire input.
                if parts.is_empty() || parts.len() > MAX_PARTS {
                    return None;
                }
                suffixes.push(parts);
            } else {
                suffixes.push(vec![path]);
            }
        }
        "HAS" if keys.len() == 1 => {
            let name = key(&keys[0])?;
            // A dotted key has precedence over a path of the same spelling.
            if name.contains('.') {
                return None;
            }
            suffixes.push(vec![name]);
        }
        "KEEP" if !keys.is_empty() => {
            for arg in keys {
                let added = match arg {
                    E::Array(items) => items.len(),
                    E::Literal(Value::Array(items)) => items.len(),
                    _ => 1,
                };
                if suffixes.len() + added > MAX_PARTS {
                    return None;
                }
                match arg {
                    E::Array(items) => {
                        for item in items {
                            suffixes.push(vec![key(item)?]);
                        }
                    }
                    E::Literal(Value::Array(items)) => {
                        for item in items {
                            suffixes.push(vec![item.as_str()?.to_owned()]);
                        }
                    }
                    _ => suffixes.push(vec![key(arg)?]),
                }
            }
        }
        _ => return None,
    }
    let prefix = field_chain(base, var, aliases)?;
    if suffixes.is_empty() || suffixes.iter().flatten().any(|k| k.contains(PATH_SEP)) {
        return None;
    }
    Some(
        suffixes
            .into_iter()
            .map(|parts| {
                let mut path = prefix.clone();
                path.extend(parts);
                path
            })
            .collect(),
    )
}

/// [`collect`] keeping the whole path of each read: `d.listing.kind` reads
/// `["listing", "kind"]`, `d.listing` alone `["listing"]`, and a name of
/// `aliases` reads the path it stands for. The steps of a path are field
/// names; a step holding a dot ends the path before it (the parent is read
/// whole, `get_field_ref` deciding what the dotted name means), and a name
/// holding [`PATH_SEP`] gives up.
fn collect_paths(expr: &Expression, var: &str, aliases: &Aliases, out: &mut Reads) -> Option<()> {
    use Expression as E;
    let mut walk = |e: &Expression| collect_paths(e, var, aliases, out);
    match expr {
        E::Variable(name) if name == var => None,
        E::Variable(name) => {
            if let Some(path) = aliases.get(name) {
                out.paths.push(path.clone());
            }
            Some(())
        }
        E::FieldAccess(..) | E::OptionalFieldAccess(..) => {
            // The chain of names down to what it starts from.
            let mut names = Vec::new();
            let mut base = expr;
            while let E::FieldAccess(inner, field) | E::OptionalFieldAccess(inner, field) = base {
                names.push(field.as_str());
                base = inner;
            }
            names.reverse();
            if names.iter().any(|n| n.contains(PATH_SEP)) {
                return None;
            }
            let prefix: Vec<String> = match base {
                E::Variable(name) if name == var => {
                    // `doc["a.b"]` reads the key "a.b" when the document has
                    // it and the path `a` → `b` when it does not: both whole.
                    if let Some((head, _)) = names[0].split_once('.') {
                        out.paths.push(vec![names[0].to_string()]);
                        out.paths.push(vec![head.to_string()]);
                        return Some(());
                    }
                    Vec::new()
                }
                E::Variable(name) if aliases.contains_key(name) => aliases[name].clone(),
                _ => return walk(base),
            };
            let mut path = prefix;
            for name in names {
                if name.contains('.') {
                    break;
                }
                path.push(name.to_string());
            }
            if path.is_empty() {
                // An alias read through a dotted name: the alias whole.
                return None;
            }
            out.paths.push(path);
            Some(())
        }
        E::BindVariable(_) | E::Literal(_) => Some(()),
        E::DynamicFieldAccess(a, b) | E::ArrayAccess(a, b) | E::Range(a, b) => {
            walk(a)?;
            walk(b)
        }
        E::Pipeline { left, right } | E::BinaryOp { left, right, .. } => {
            walk(left)?;
            walk(right)
        }
        E::ArrayComparison { left, right, .. } => {
            walk(left)?;
            walk(right)
        }
        E::ArraySpreadAccess(base, _) => walk(base),
        E::UnaryOp { operand, .. } => walk(operand),
        E::Object(pairs) => pairs.iter().try_for_each(|(_, e)| walk(e)),
        E::FunctionCall { name, args } => {
            // KEEP accepts separate keys or an array. Only narrow when
            // every key is understood, otherwise walk the full argument list.
            if name == "KEEP" && args.len() >= 2 {
                let keys = match &args[1..] {
                    [E::Array(items)] => items.as_slice(),
                    keys => keys,
                };
                if (1..=MAX_MEMBER_READS).contains(&keys.len()) {
                    if let Some(reads) = keys
                        .iter()
                        .map(|k| member_read(&args[0], k, var))
                        .collect::<Option<Vec<_>>>()
                    {
                        for read in reads {
                            out.paths.push(vec![read.selector.clone()]);
                            out.members.push(read);
                        }
                        return Some(());
                    }
                }
            }
            if matches!(name.as_str(), "GET" | "HAS")
                && (args.len() == 2 || (name == "GET" && args.len() == 3))
            {
                if let Some(read) = member_read(&args[0], &args[1], var) {
                    if args.len() == 3 {
                        walk(&args[2])?;
                    }
                    out.paths.push(vec![read.selector.clone()]);
                    out.members.push(read);
                    return Some(());
                }
            }
            if let Some(paths) = object_paths(name, args, var, aliases) {
                // GET evaluates its default even when the path exists.
                if name == "GET" && args.len() == 3 {
                    walk(&args[2])?;
                }
                out.paths.extend(paths);
                return Some(());
            }
            let mut read = Reads::default();
            for arg in args {
                collect_paths(arg, var, aliases, &mut read)?;
            }
            // BM25 finds its corpus through the document's `_id` (card #1199).
            if name.eq_ignore_ascii_case("BM25") && !read.paths.is_empty() {
                read.paths.push(vec!["_id".to_string()]);
            }
            out.extend(read);
            Some(())
        }
        E::Array(items) => items.iter().try_for_each(walk),
        E::Ternary {
            condition,
            true_expr,
            false_expr,
        } => {
            walk(condition)?;
            walk(true_expr)?;
            walk(false_expr)
        }
        E::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(op) = operand {
                walk(op)?;
            }
            for (when, then) in when_clauses {
                walk(when)?;
                walk(then)?;
            }
            match else_clause {
                Some(e) => walk(e),
                None => Some(()),
            }
        }
        E::TemplateString { parts } => parts.iter().try_for_each(|p| match p {
            TemplateStringPart::Literal(_) => Some(()),
            TemplateStringPart::Expression(e) => walk(e),
        }),
        E::Subquery(_)
        | E::Lambda { .. }
        | E::WindowFunctionCall { .. }
        | E::ArrayInline { .. } => None,
    }
}

/// The path `expr` stands for when a LET binds it to a name: a chain of
/// field names from `var` or from an alias, optionally `?? <fallback>` (the
/// fallback's own reads are recorded in `out`). Reading the name through
/// further fields then reads only those of the path. `??` keeps its left
/// side unless it is null, and a projected object is null exactly when the
/// stored one is.
fn alias_path(
    expr: &Expression,
    var: &str,
    aliases: &Aliases,
    out: &mut Reads,
) -> Option<Vec<String>> {
    use Expression as E;
    if let E::BinaryOp {
        left,
        op: crate::sdbql::ast::BinaryOperator::NullCoalesce,
        right,
    } = expr
    {
        let path = alias_path(left, var, aliases, out)?;
        let mut fallback = Reads::default();
        collect_paths(right, var, aliases, &mut fallback)?;
        out.extend(fallback);
        return Some(path);
    }
    if !matches!(expr, E::FieldAccess(..) | E::OptionalFieldAccess(..)) {
        return None;
    }
    field_chain(expr, var, aliases)
}

/// [`scan_projection`] with paths: the fields of the scanned documents the
/// query reads, each as a path whose steps are joined by [`PATH_SEP`] when
/// only some members of a top-level object are read (`d.listing.kind`, or
/// `f.kind` after `LET f = d.listing ?? {}`). Only what decodes documents
/// takes these (`deserialize_doc_projected`); what reads columns by name
/// keeps [`scan_projection`]. `None` when it would read the same as
/// [`scan_projection`], or the walk cannot tell.
///
/// Every LET still runs: one whose name is never read is evaluated on a
/// document that lacks what it reads, which nothing can see.
pub(super) fn scan_paths(query: &Query) -> Option<(&ForClause, RowProjection)> {
    let (for_clause, fields) = scan_projection(query)?;
    let var = for_clause.variable.as_str();
    let mut aliases = Aliases::new();
    let mut paths = Reads::default();
    let bind =
        |name: &str, expr: &Expression, aliases: &mut Aliases, paths: &mut Reads| -> Option<()> {
            if name == var {
                return None;
            }
            match alias_path(expr, var, aliases, paths) {
                Some(path) => {
                    aliases.insert(name.to_string(), path);
                }
                None => {
                    collect_paths(expr, var, aliases, paths)?;
                    aliases.remove(name);
                }
            }
            Some(())
        };
    for clause in &query.body_clauses[1..] {
        match clause {
            BodyClause::Filter(f) => collect_paths(&f.expression, var, &aliases, &mut paths)?,
            BodyClause::Let(l) => bind(&l.variable, &l.expression, &mut aliases, &mut paths)?,
            _ => return None,
        }
    }
    let mut reads: Vec<&Expression> = Vec::new();
    if let Some(qualify) = &query.qualify {
        reads.push(qualify);
    }
    if let Some(sort) = &query.sort_clause {
        reads.extend(sort.fields.iter().map(|(e, _)| e));
    }
    if let Some(limit) = &query.limit_clause {
        reads.extend(limit.facet_inputs());
        reads.push(&limit.offset);
        reads.extend(limit.count.as_ref());
    }
    for expr in reads {
        collect_paths(expr, var, &aliases, &mut paths)?;
    }
    for l in &query.post_limit_lets {
        bind(&l.variable, &l.expression, &mut aliases, &mut paths)?;
    }
    collect_paths(
        &query.return_clause.as_ref()?.expression,
        var,
        &aliases,
        &mut paths,
    )?;

    let reads = paths.finish();
    (!reads.members.is_empty() || reads.fields.as_ref() != fields).then_some((for_clause, reads))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdbql::parser::parse;

    fn fields(q: &str) -> Option<Vec<String>> {
        let query = parse(q).unwrap();
        scan_projection(&query).map(|(_, f)| f)
    }

    #[test]
    fn field_reads_are_projected() {
        assert_eq!(
            fields("FOR doc IN posts RETURN {id: doc.id, title: doc.title, views: doc.views}"),
            Some(vec!["id".into(), "title".into(), "views".into()])
        );
        assert_eq!(
            fields(
                "FOR d IN c FILTER d.a > 1 SORT d.b DESC LIMIT 5 \
                 RETURN CONCAT(d.c.x, $\"k=${d._key}\")"
            ),
            Some(vec!["_key".into(), "a".into(), "b".into(), "c".into()])
        );
    }

    #[test]
    fn qualify_reads_are_projected() {
        assert_eq!(
            fields("FOR e IN emp QUALIFY e.salary >= 80 RETURN e._key"),
            Some(vec!["_key".into(), "salary".into()])
        );
        // A window call gives up, in QUALIFY as in RETURN.
        assert_eq!(
            fields(
                "FOR e IN emp QUALIFY ROW_NUMBER() OVER (ORDER BY e.salary DESC) <= 3 \
                 RETURN e._key"
            ),
            None
        );
        let query = parse(
            "FOR v, e IN 1..1 OUTBOUND \"people/a\" knows QUALIFY v.age > 1 AND e.since > 2 \
             RETURN v._key",
        )
        .unwrap();
        assert_eq!(
            traversal_projection(&query).map(|(_, f)| f),
            Some(vec!["_key".into(), "age".into()])
        );
        assert_eq!(
            traversal_edge_projection(&query).map(|(_, f)| f),
            Some(vec!["since".into()])
        );
    }

    #[test]
    fn a_dotted_key_also_decodes_its_first_segment() {
        assert_eq!(
            fields("FOR d IN c FILTER d[\"a.b\"] == 1 RETURN d.x"),
            Some(vec!["a".into(), "a.b".into(), "x".into()])
        );
    }

    #[test]
    fn whole_document_uses_give_up() {
        for q in [
            "FOR doc IN posts RETURN doc",
            "FOR doc IN posts RETURN MERGE(doc, {x: 1})",
            "FOR doc IN posts RETURN doc[@f]",
            "FOR doc IN posts FILTER HAS(doc, @key) RETURN doc.a",
            "FOR doc IN posts RETURN (FOR x IN other RETURN doc.a)",
            "FOR doc IN posts COLLECT a = doc.a RETURN a",
            "FOR doc IN posts UPDATE doc WITH {a: 1} IN posts",
            "FOR doc IN posts FOR o IN other RETURN [doc.a, o.b]",
            "FOR doc IN 1..3 RETURN doc",
            "FOR doc IN posts LET doc = 1 RETURN doc",
        ] {
            assert_eq!(fields(q), None, "{q}");
        }
    }

    fn paths(q: &str) -> Option<Vec<String>> {
        let query = parse(q).unwrap();
        scan_paths(&query).map(|(_, p)| p.fields.iter().map(|p| p.replace(PATH_SEP, ">")).collect())
    }

    #[test]
    fn member_selection_requires_exclusive_use_of_the_object() {
        let member = |body: &str| {
            let query = parse(&format!("FOR d IN c RETURN {body}")).unwrap();
            scan_paths(&query)
                .map(|(_, r)| r.members)
                .unwrap_or_default()
        };
        for body in [
            "GET(d.o,d.k,d.f)",
            "KEEP(d.o,d.k)",
            "[HAS(d.o,d.k),GET(d.o,d.k)]",
        ] {
            assert_eq!(
                member(body),
                vec![MemberRead {
                    object: "o".into(),
                    selector: "k".into(),
                    ..Default::default()
                }],
                "{body}"
            );
        }
        let read = member("GET(d.o,CONCAT('p','_',d.k,'_fr'))").pop().unwrap();
        assert_eq!(read.prefix, "p_");
        assert_eq!(read.suffix, "_fr");
        for body in [
            "[GET(d.o,CONCAT('a',d.k)),HAS(d.o,CONCAT('b',d.k))]",
            "[HAS(d.o,d.k),KEEP(d.o,d.k2)]",
            "KEEP(d.o,d.k,d.k2)",
            "KEEP(d.o,[d.k,d.k2])",
        ] {
            assert_eq!(member(body).len(), 2, "{body}");
        }
        for body in [
            "KEEP(d.o,d.k,d.k2,d.k3,d.k4,d.k5,d.k6,d.k7,d.k8,d.k9)",
            "KEEP(d.o,CONCAT(d.k,d.second))",
            "[d.o,GET(d.o,d.k)]",
            "GET(d.o,d.k,d.o.f)",
            "GET(d.o,d.o)",
            "GET(d.o,@k)",
            "GET(d.o,d.keys.k)",
        ] {
            assert!(member(body).is_empty(), "{body}");
        }
    }

    #[test]
    fn object_functions_read_only_known_keys() {
        assert_eq!(
            fields("FOR d IN c RETURN HAS(d,'a')"),
            Some(vec!["a".into()])
        );
        assert_eq!(
            paths(
                "FOR d IN c LET o = d.o RETURN [GET(o,'x.y',d.f), HAS(o,'z'), KEEP(o,['a','b'])]"
            ),
            Some(vec![
                "f".into(),
                "o>a".into(),
                "o>b".into(),
                "o>x>y".into(),
                "o>z".into()
            ])
        );
        assert_eq!(
            paths("FOR d IN c RETURN GET(d,'a.b')"),
            Some(vec!["a>b".into()])
        );
        for body in [
            "GET(d.o,@key)",
            "GET(d.o,'...')",
            "HAS(d.o,'a.b')",
            "KEEP(d.o,CONCAT(d.k,d.second))",
            "GET(d.o,'a',d.o)",
        ] {
            assert_eq!(paths(&format!("FOR d IN c RETURN {body}")), None, "{body}");
        }
    }

    #[test]
    fn nested_reads_are_projected_by_path() {
        assert_eq!(
            paths("FOR d IN c FILTER d.c == 1 RETURN {k: d._key, t: d.listing.sort_identifier}"),
            Some(vec![
                "_key".into(),
                "c".into(),
                "listing>sort_identifier".into()
            ])
        );
        // Deeper, and two members of one object.
        assert_eq!(
            paths("FOR d IN c RETURN [d.a.b.c, d.a.x]"),
            Some(vec!["a>b>c".into(), "a>x".into()])
        );
        // Nothing nested: the plain projection already says it.
        assert_eq!(paths("FOR d IN c RETURN [d.a, d.b]"), None);
    }

    #[test]
    fn a_read_of_the_object_itself_reads_it_whole() {
        assert_eq!(
            paths("FOR d IN c RETURN [d.listing.kind, d.listing, d.x.y]"),
            Some(vec!["listing".into(), "x>y".into()])
        );
        assert_eq!(
            paths("FOR d IN c RETURN [d.listing.kind, LENGTH(d.listing)]"),
            None
        );
    }

    #[test]
    fn an_alias_reads_the_path_it_stands_for() {
        assert_eq!(
            paths(
                "FOR d IN c LET f = d.listing ?? {} LET v = f.sort_identifier \
                 RETURN {k: f.kind, v, s: d.status}"
            ),
            Some(vec![
                "listing>kind".into(),
                "listing>sort_identifier".into(),
                "status".into()
            ])
        );
        // An alias of an alias.
        assert_eq!(
            paths("FOR d IN c LET l = d.listing LET n = l.names RETURN n.fr"),
            Some(vec!["listing>names>fr".into()])
        );
        // The alias read as a value: its path whole.
        assert_eq!(
            paths("FOR d IN c LET f = d.listing RETURN {f, s: d.x.y}"),
            Some(vec!["listing".into(), "x>y".into()])
        );
        // The fallback's own reads count.
        assert_eq!(
            paths("FOR d IN c LET f = d.a.b ?? d.c.e RETURN f.z"),
            Some(vec!["a>b>z".into(), "c>e".into()])
        );
        // An alias never read: its object is not decoded at all.
        assert_eq!(
            paths("FOR d IN c LET f = d.listing.kind RETURN d._key"),
            Some(vec!["_key".into()])
        );
        // A LET that rebinds the name ends the alias.
        assert_eq!(
            paths("FOR d IN c LET f = d.l LET f = 1 RETURN [f, d.m.n]"),
            Some(vec!["m>n".into()])
        );
    }

    #[test]
    fn dotted_names_and_odd_shapes_stop_the_path() {
        // A dotted step reads its parent whole.
        assert_eq!(
            paths("FOR d IN c RETURN [d.a[\"x.y\"], d.b.c]"),
            Some(vec!["a".into(), "b>c".into()])
        );
        // An index or a spread reads what it starts from whole.
        assert_eq!(
            paths("FOR d IN c RETURN [d.t[0].name, d.u[*].v, d.w.z]"),
            Some(vec!["t".into(), "u".into(), "w>z".into()])
        );
        // A name holding the separator gives up.
        let query = format!("FOR d IN c RETURN d.a[\"x{PATH_SEP}y\"]");
        assert_eq!(paths(&query), None);
    }
}
