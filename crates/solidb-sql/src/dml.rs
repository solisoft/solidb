//! INSERT, UPDATE and DELETE.
//!
//! Without RETURNING, a write returns the documents it wrote (`NEW`, or
//! `OLD` for DELETE), as it always has. RETURNING chooses the columns.

use crate::query::Projection;
use crate::scope::{name_text, object_key, Block, Frame, Rel, Shape};
use crate::{err, unsupported, DbResult, Translator};
use sqlparser::ast::{
    Assignment, AssignmentTarget, ConflictTarget, Delete, Expr, FromTable, Insert, ObjectName,
    OnConflictAction, OnInsert, SelectItem, SetExpr, TableFactor, TableObject, TableWithJoins,
    Update, UpdateTableFromKind,
};

/// A document built from column paths: `address.city` nests.
#[derive(Debug)]
enum Node {
    Leaf(String),
    Object(Vec<(String, Node)>),
}

fn insert_path(fields: &mut Vec<(String, Node)>, path: &[String], value: String) -> DbResult<()> {
    let Some((head, rest)) = path.split_first() else {
        return Err(err("internal: empty column path"));
    };
    let position = fields.iter().position(|(k, _)| k == head);
    if rest.is_empty() {
        if position.is_some() {
            return Err(err(format!("the column {head} is given twice")));
        }
        fields.push((head.clone(), Node::Leaf(value)));
        return Ok(());
    }
    let index = match position {
        Some(i) => i,
        None => {
            fields.push((head.clone(), Node::Object(Vec::new())));
            fields.len() - 1
        }
    };
    match &mut fields[index].1 {
        Node::Object(children) => insert_path(children, rest, value),
        Node::Leaf(_) => Err(err(format!("the column {head} is given twice"))),
    }
}

/// The object text. With `base`, a nested object is merged into the field
/// it replaces (`MERGE(doc.address, { city: … })`): SDBQL's UPDATE merges
/// the top-level fields only.
fn node_text(fields: &[(String, Node)], base: Option<&str>) -> DbResult<String> {
    let mut parts = Vec::new();
    for (key, node) in fields {
        let value = match node {
            Node::Leaf(v) => v.clone(),
            Node::Object(children) => match base {
                Some(b) => {
                    let inner_base = format!("{b}{}", crate::scope::field_access(key)?);
                    format!(
                        "MERGE({inner_base}, {})",
                        node_text(children, Some(&inner_base))?
                    )
                }
                None => node_text(children, None)?,
            },
        };
        parts.push(format!("{}: {value}", object_key(key)));
    }
    Ok(format!("{{ {} }}", parts.join(", ")))
}

/// The parts of a column name, without a leading table name or alias.
fn column_path(name: &ObjectName, table: &str, alias: Option<&str>) -> DbResult<Vec<String>> {
    let mut parts: Vec<String> = name
        .0
        .iter()
        .map(|p| match p {
            sqlparser::ast::ObjectNamePart::Identifier(id) => Ok(id.value.clone()),
            other => Err(unsupported(format!("the column name `{other}`"))),
        })
        .collect::<DbResult<_>>()?;
    if parts.len() > 1 {
        let first = &parts[0];
        if first.eq_ignore_ascii_case(table) || alias.is_some_and(|a| first.eq_ignore_ascii_case(a))
        {
            parts.remove(0);
        }
    }
    Ok(parts)
}

/// The collection a write goes to, and its alias.
fn target(factor: &TableFactor) -> DbResult<(String, Option<String>)> {
    match factor {
        TableFactor::Table {
            name, alias, args, ..
        } if args.is_none() => {
            let table = match name.0.as_slice() {
                [sqlparser::ast::ObjectNamePart::Identifier(id)] => id.value.clone(),
                _ => {
                    return Err(err(format!(
                        "`{name}`: write the collection's name alone, without a schema"
                    )))
                }
            };
            Ok((table, alias.as_ref().map(|a| a.name.value.clone())))
        }
        other => Err(err(format!("`{other}`: a write goes to one collection"))),
    }
}

fn single_table(tables: &[TableWithJoins], what: &str) -> DbResult<(String, Option<String>)> {
    match tables {
        [one] if one.joins.is_empty() => target(&one.relation),
        _ => Err(err(format!(
            "{what} writes to one collection; read the others in FROM or USING"
        ))),
    }
}

impl Translator {
    pub fn insert(&mut self, ins: &Insert) -> DbResult<String> {
        if ins.or.is_some()
            || ins.ignore
            || ins.overwrite
            || ins.partitioned.is_some()
            || !ins.after_columns.is_empty()
            || ins.overriding.is_some()
            || ins.priority.is_some()
            || ins.insert_alias.is_some()
            || ins.settings.is_some()
            || ins.format_clause.is_some()
            || ins.multi_table_insert_type.is_some()
            || ins.output.is_some()
            || ins.replace_into
        {
            return Err(unsupported(format!(
                "`{}`: INSERT OR, IGNORE, REPLACE INTO and dialect forms",
                crate::first_words(&ins.to_string())
            )));
        }
        let table = match &ins.table {
            TableObject::TableName(name) => match name.0.as_slice() {
                [sqlparser::ast::ObjectNamePart::Identifier(id)] => id.value.clone(),
                _ => return Err(err(format!("`{name}`: write the collection's name alone"))),
            },
            _ => return Err(unsupported("INSERT INTO a table function")),
        };
        let alias = ins.table_alias.as_ref().map(|a| a.alias.value.clone());
        let collection = name_text(&table)?;
        let columns: Vec<Vec<String>> = ins
            .columns
            .iter()
            .map(|c| column_path(c, &table, alias.as_deref()))
            .collect::<DbResult<_>>()?;

        let block = self.rooted(0, |t| {
            t.frames.push(Frame::default());
            let out = t.insert_body(ins, &table, alias.as_deref(), &collection, &columns);
            t.frames.pop();
            out.map(|b| (b, 0))
        })?;
        Ok(block.multiline())
    }

    fn insert_body(
        &mut self,
        ins: &Insert,
        table: &str,
        alias: Option<&str>,
        collection: &str,
        columns: &[Vec<String>],
    ) -> DbResult<Block> {
        // The documents: a list of objects, or the rows of a query.
        let mut literal_rows: Option<Vec<String>> = None;
        let mut source = String::new();
        if !ins.assignments.is_empty() {
            // MySQL's INSERT INTO t SET a = 1, b = 2.
            let mut fields = Vec::new();
            for a in &ins.assignments {
                let path = self.assignment_path(a, table, alias)?;
                let value = self.expr(&a.value)?.s;
                insert_path(&mut fields, &path, value)?;
            }
            literal_rows = Some(vec![node_text(&fields, None)?]);
        } else {
            let Some(query) = &ins.source else {
                return Err(err("INSERT needs VALUES or a SELECT"));
            };
            match query.body.as_ref() {
                SetExpr::Values(values)
                    if query.with.is_none()
                        && query.order_by.is_none()
                        && query.limit_clause.is_none() =>
                {
                    if columns.is_empty() {
                        return Err(err(
                            "INSERT … VALUES needs the column list: documents have no column \
                             order. Write INSERT INTO t (a, b) VALUES (…)",
                        ));
                    }
                    let mut rows = Vec::new();
                    for row in &values.rows {
                        if row.content.len() != columns.len() {
                            return Err(err(format!(
                                "a VALUES row has {} values for {} columns",
                                row.content.len(),
                                columns.len()
                            )));
                        }
                        let mut fields = Vec::new();
                        for (path, e) in columns.iter().zip(&row.content) {
                            let value = self.expr(e)?.s;
                            insert_path(&mut fields, path, value)?;
                        }
                        rows.push(node_text(&fields, None)?);
                    }
                    literal_rows = Some(rows);
                }
                _ => {
                    if columns.iter().any(|c| c.len() > 1) {
                        return Err(unsupported("nested column names in INSERT … SELECT"));
                    }
                    let shape = if columns.is_empty() {
                        Shape::Rows
                    } else {
                        Shape::Named(columns.iter().map(|c| c[0].clone()).collect())
                    };
                    let (block, _) = self.query(query, shape, false)?;
                    source = format!("({})", block.inline());
                }
            }
        }

        let mut b = Block::default();
        let r = self.hidden("r");
        let upsert = match &ins.on {
            None => None,
            Some(OnInsert::OnConflict(conflict)) => Some(conflict),
            Some(OnInsert::DuplicateKeyUpdate(_)) => {
                return Err(err(
                    "ON DUPLICATE KEY UPDATE is not supported: write ON CONFLICT (_key) DO UPDATE SET …",
                ))
            }
            Some(other) => return Err(unsupported(format!("`{other}`"))),
        };
        match (&literal_rows, upsert) {
            (Some(rows), None) if rows.len() == 1 => {
                b.push(0, format!("INSERT {} INTO {collection}", rows[0]));
            }
            _ => {
                let list = match &literal_rows {
                    Some(rows) => format!("[{}]", rows.join(", ")),
                    None => source,
                };
                b.push(0, format!("FOR {r} IN {list}"));
                match upsert {
                    None => b.push(1, format!("INSERT {r} INTO {collection}")),
                    Some(conflict) => {
                        for line in self.upsert_lines(conflict, &r, table, alias, collection)? {
                            b.push(1, line);
                        }
                    }
                }
            }
        }
        let depth = if b.lines.len() > 1 { 1 } else { 0 };
        let returning = self.returning(ins.returning.as_deref(), table, alias, "NEW")?;
        b.push(depth, returning);
        Ok(b)
    }

    /// `ON CONFLICT (k) DO UPDATE SET …` as an UPSERT on `k`; `DO NOTHING`
    /// as an INSERT of the rows no document matches, so that RETURNING
    /// gives the rows inserted only.
    fn upsert_lines(
        &mut self,
        conflict: &sqlparser::ast::OnConflict,
        r: &str,
        table: &str,
        alias: Option<&str>,
        collection: &str,
    ) -> DbResult<Vec<String>> {
        let keys = match &conflict.conflict_target {
            Some(ConflictTarget::Columns {
                columns,
                predicate: None,
            }) if !columns.is_empty() => columns,
            Some(ConflictTarget::Columns { .. }) => {
                return Err(unsupported("ON CONFLICT (…) WHERE"))
            }
            Some(ConflictTarget::OnConstraint(_)) => return Err(err(
                "ON CONFLICT ON CONSTRAINT is not supported: name the columns, ON CONFLICT (_key)",
            )),
            None => {
                return Err(err(
                    "ON CONFLICT needs the columns that find the document: ON CONFLICT (_key)",
                ))
            }
        };
        let mut search = Vec::new();
        for k in keys {
            let field = crate::scope::field_access(&k.value)?;
            search.push(format!("{}: {r}{field}", object_key(&k.value)));
        }
        let update = match &conflict.action {
            OnConflictAction::DoNothing => {
                let d = self.hidden("d");
                let mut tests = Vec::new();
                for k in keys {
                    let field = crate::scope::field_access(&k.value)?;
                    tests.push(format!("{d}{field} == {r}{field}"));
                }
                return Ok(vec![
                    format!(
                        "FILTER FIRST((FOR {d} IN {collection} FILTER {} LIMIT 1 RETURN true)) == null",
                        tests.join(" AND ")
                    ),
                    format!("INSERT {r} INTO {collection}"),
                ]);
            }
            OnConflictAction::DoUpdate(du) => {
                if du.selection.is_some() {
                    return Err(unsupported("ON CONFLICT … DO UPDATE … WHERE"));
                }
                // EXCLUDED is the row proposed; the table's own name, or a
                // bare column, is the document already there.
                self.frames.push(Frame {
                    rels: vec![Rel {
                        name: "excluded".into(),
                        var: r.to_string(),
                        order: 0,
                    }],
                    ..Default::default()
                });
                let mut frame = Frame::default();
                frame.rels.push(Rel {
                    name: alias.unwrap_or(table).to_string(),
                    var: "OLD".into(),
                    order: 0,
                });
                self.frames.push(frame);
                let out = self.assignments_object(&du.assignments, table, alias, "OLD");
                self.frames.pop();
                self.frames.pop();
                out?
            }
        };
        Ok(vec![format!(
            "UPSERT {{ {} }} INSERT {r} UPDATE {update} IN {collection}",
            search.join(", ")
        )])
    }

    fn assignment_path(
        &self,
        a: &Assignment,
        table: &str,
        alias: Option<&str>,
    ) -> DbResult<Vec<String>> {
        match &a.target {
            AssignmentTarget::ColumnName(name) => column_path(name, table, alias),
            AssignmentTarget::Tuple(_) => Err(unsupported("SET (a, b) = …")),
        }
    }

    /// `{ a: …, b: MERGE(doc.b, { c: … }) }` from SET assignments.
    fn assignments_object(
        &mut self,
        assignments: &[Assignment],
        table: &str,
        alias: Option<&str>,
        var: &str,
    ) -> DbResult<String> {
        let mut fields = Vec::new();
        for a in assignments {
            let path = self.assignment_path(a, table, alias)?;
            if path.first().is_some_and(|p| {
                p.starts_with('_') && matches!(p.as_str(), "_key" | "_id" | "_rev")
            }) {
                return Err(err(format!(
                    "{} is set by the server and cannot be changed",
                    path[0]
                )));
            }
            let value = self.expr(&a.value)?.s;
            insert_path(&mut fields, &path, value)?;
        }
        node_text(&fields, Some(var))
    }

    /// RETURNING, read on `NEW` or `OLD`; without it, the whole document.
    fn returning(
        &mut self,
        items: Option<&[SelectItem]>,
        table: &str,
        alias: Option<&str>,
        var: &str,
    ) -> DbResult<String> {
        let Some(items) = items else {
            return Ok(format!("RETURN {var}"));
        };
        self.frames.push(Frame {
            rels: vec![Rel {
                name: alias.unwrap_or(table).to_string(),
                var: var.to_string(),
                order: 0,
            }],
            ..Default::default()
        });
        let out = (|| {
            let items = self.items(items)?;
            let value = match self.project(&items, &Shape::Rows)? {
                Projection::Whole(v) => v,
                Projection::Fields(fields) => format!(
                    "{{ {} }}",
                    fields
                        .iter()
                        .map(|(name, tx)| format!("{}: {}", object_key(name), tx.s))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            Ok(format!("RETURN {value}"))
        })();
        self.frames.pop();
        out
    }

    pub fn update(&mut self, up: &Update) -> DbResult<String> {
        if up.on_cluster.is_some()
            || up.output.is_some()
            || up.or.is_some()
            || up.settings.is_some()
        {
            return Err(unsupported("UPDATE OR, OUTPUT and dialect clauses"));
        }
        let (table, alias) = single_table(std::slice::from_ref(&up.table), "UPDATE")?;
        let collection = name_text(&table)?;
        let block = self.rooted(0, |t| {
            t.frames.push(Frame::default());
            let out = t.update_body(up, &table, alias.as_deref(), &collection);
            t.frames.pop();
            out.map(|b| (b, 0))
        })?;
        Ok(block.multiline())
    }

    fn update_body(
        &mut self,
        up: &Update,
        table: &str,
        alias: Option<&str>,
        collection: &str,
    ) -> DbResult<Block> {
        let mut b = Block::default();
        let mut depth = 0;
        let var = self.write_loop(table, alias, collection, &mut b, &mut depth)?;
        if let Some(from) = &up.from {
            let tables = match from {
                UpdateTableFromKind::BeforeSet(t) | UpdateTableFromKind::AfterSet(t) => t,
            };
            for item in tables {
                self.write_source(item, &mut b, &mut depth)?;
            }
        }
        self.write_filter(
            up.selection.as_ref(),
            &up.order_by,
            up.limit.as_ref(),
            &mut b,
            depth,
        )?;
        let changes = self.assignments_object(&up.assignments, table, alias, &var)?;
        b.push(
            depth,
            format!("UPDATE {var} WITH {changes} IN {collection}"),
        );
        let returning = self.returning(up.returning.as_deref(), table, alias, "NEW")?;
        b.push(depth, returning);
        Ok(b)
    }

    pub fn delete(&mut self, del: &Delete) -> DbResult<String> {
        if !del.tables.is_empty()
            || del.on_cluster.is_some()
            || del.output.is_some()
            || del.settings.is_some()
        {
            return Err(unsupported(
                "DELETE of several tables, OUTPUT and dialect clauses",
            ));
        }
        let tables = match &del.from {
            FromTable::WithFromKeyword(t) | FromTable::WithoutKeyword(t) => t,
        };
        let (table, alias) = single_table(tables, "DELETE")?;
        let collection = name_text(&table)?;
        let block = self.rooted(0, |t| {
            t.frames.push(Frame::default());
            let out = t.delete_body(del, &table, alias.as_deref(), &collection);
            t.frames.pop();
            out.map(|b| (b, 0))
        })?;
        Ok(block.multiline())
    }

    fn delete_body(
        &mut self,
        del: &Delete,
        table: &str,
        alias: Option<&str>,
        collection: &str,
    ) -> DbResult<Block> {
        let mut b = Block::default();
        let mut depth = 0;
        let var = self.write_loop(table, alias, collection, &mut b, &mut depth)?;
        if let Some(using) = &del.using {
            for item in using {
                self.write_source(item, &mut b, &mut depth)?;
            }
        }
        self.write_filter(
            del.selection.as_ref(),
            &del.order_by,
            del.limit.as_ref(),
            &mut b,
            depth,
        )?;
        b.push(depth, format!("REMOVE {var} IN {collection}"));
        let returning = self.returning(del.returning.as_deref(), table, alias, "OLD")?;
        b.push(depth, returning);
        Ok(b)
    }

    /// `FOR var IN collection` for the document a write changes.
    fn write_loop(
        &mut self,
        table: &str,
        alias: Option<&str>,
        collection: &str,
        b: &mut Block,
        depth: &mut usize,
    ) -> DbResult<String> {
        let var = match alias {
            Some(a) => self.fresh_var(a),
            None => {
                let short: String = table
                    .chars()
                    .find(|c| c.is_ascii_alphabetic())
                    .map(|c| c.to_ascii_lowercase().to_string())
                    .unwrap_or_else(|| "t".into());
                self.fresh_var(&short)
            }
        };
        b.push(*depth, format!("FOR {var} IN {collection}"));
        *depth += 1;
        self.top()?.rels.push(Rel {
            name: alias.unwrap_or(table).to_string(),
            var: var.clone(),
            order: 0,
        });
        Ok(var)
    }

    /// WHERE, ORDER BY and LIMIT of an UPDATE or DELETE.
    fn write_filter(
        &mut self,
        selection: Option<&Expr>,
        order: &[sqlparser::ast::OrderByExpr],
        limit: Option<&Expr>,
        b: &mut Block,
        depth: usize,
    ) -> DbResult<()> {
        if let Some(w) = selection {
            if crate::functions::has_aggregate(w) {
                return Err(err("an aggregate cannot be used in WHERE"));
            }
            let c = self.cond(w, false)?;
            b.push(
                depth,
                format!("FILTER {}", crate::query::strip_parens(&c.s)),
            );
        }
        if !order.is_empty() {
            let keys = self.sort_keys(order, &mut |t, e| t.expr(e))?;
            b.push(depth, format!("SORT {}", keys.join(", ")));
        }
        if let Some(l) = limit {
            let n = self.expr(l)?;
            b.push(depth, format!("LIMIT {}", n.s));
        }
        Ok(())
    }
}
