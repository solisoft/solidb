//! SQL for SoliDB: a statement is parsed with the `sqlparser` crate and
//! translated into SDBQL text, which the server then runs like any query.
//!
//! The translation keeps the meaning SQL gives to a statement, not only its
//! shape:
//!
//! - a comparison with `NULL` is never true (`age < 18` leaves out the rows
//!   without an age, `NOT (a = b)` too), and arithmetic on `NULL` gives
//!   `NULL`;
//! - `COUNT(col)` counts the values that are not `NULL`, `SUM` of nothing is
//!   `NULL`, an aggregate without `GROUP BY` gives one row, even from no rows;
//! - `LEFT JOIN` keeps the rows without a match, with `NULL` on the right;
//! - positions are counted from 1 (`SUBSTRING`, `POSITION`, `ORDER BY 2`).
//!
//! What it cannot say in SDBQL it refuses with an error that names the
//! construct, rather than run something else.

mod dml;
mod expr;
mod functions;
mod query;
mod scope;
#[cfg(test)]
mod tests;

use solidb_types::error::{DbError, DbResult};
use sqlparser::ast::Statement;
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

pub(crate) use scope::Translator;

/// Deepest nesting of parentheses, subqueries and expressions accepted. The
/// parser counts it, and refuses past it instead of exhausting the stack.
const MAX_DEPTH: usize = 48;

/// Translates one SQL statement into SDBQL.
///
/// Parameters: `?` and `$1` become `@p1`, `@p2`…, numbered in the order
/// they are written; `:name` and `@name` become `@name`.
pub fn translate_sql_to_sdbql(sql: &str) -> DbResult<String> {
    let dialect = GenericDialect {};
    let (positional, tables) = scope::prescan(&dialect, sql)?;
    let statements = Parser::new(&dialect)
        .with_recursion_limit(MAX_DEPTH)
        .try_with_sql(sql)
        .and_then(|mut parser| parser.parse_statements())
        .map_err(|e| DbError::ParseError(e.to_string()))?;
    let statement = match statements.as_slice() {
        [one] => one,
        [] => return Err(err("the request holds no SQL statement")),
        _ => {
            return Err(err(
                "one statement at a time: the request holds several, separated by ';'",
            ))
        }
    };
    let mut translator = Translator::new(positional);
    translator.reserved.extend(tables);
    let translated = translator.statement(statement)?;
    query::check_nesting(&translated)?;
    Ok(translated)
}

impl Translator {
    fn statement(&mut self, statement: &Statement) -> DbResult<String> {
        match statement {
            Statement::Query(query) => self.top_query(query),
            Statement::Insert(insert) => self.insert(insert),
            Statement::Update(update) => self.update(update),
            Statement::Delete(delete) => self.delete(delete),
            Statement::Explain {
                statement,
                analyze: false,
                options: None,
                format: None,
                ..
            } => Ok(format!("EXPLAIN\n{}", self.statement(statement)?)),
            Statement::Explain { .. } => Err(err(
                "EXPLAIN takes no option here: write EXPLAIN followed by the statement",
            )),
            other => Err(err(format!(
                "only SELECT, INSERT, UPDATE, DELETE and EXPLAIN are translated, not `{}`. \
                 Collections and indexes are created with the HTTP API or with SDBQL",
                first_words(&other.to_string())
            ))),
        }
    }
}

/// An error about the SQL, worded for the person who wrote it.
pub(crate) fn err(message: impl Into<String>) -> DbError {
    DbError::ParseError(message.into())
}

/// An error naming a construct this translation does not support.
pub(crate) fn unsupported(what: impl std::fmt::Display) -> DbError {
    err(format!("{what} is not supported"))
}

/// The start of a statement, for an error message.
fn first_words(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().take(3).collect();
    words.join(" ")
}
