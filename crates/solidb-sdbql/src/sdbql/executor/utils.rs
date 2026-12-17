use chrono::Utc;
use serde_json::Value;

use super::super::ast::*;
use crate::error::{DbError, DbResult};

/// Maximum allowed regex pattern length to prevent DoS attacks
const MAX_REGEX_PATTERN_LEN: usize = 1024;

/// Maximum regex compiled size (1MB) to prevent memory exhaustion
const MAX_REGEX_SIZE: usize = 1 << 20;

/// Create a regex with safety limits to prevent ReDoS attacks.
/// While the Rust regex crate is inherently ReDoS-resistant (uses Thompson NFA),
/// we still limit pattern size and compiled size to prevent memory exhaustion.
pub fn safe_regex(pattern: &str) -> Result<regex::Regex, DbError> {
    if pattern.len() > MAX_REGEX_PATTERN_LEN {
        return Err(DbError::ExecutionError(format!(
            "Regex pattern too long: {} bytes (max {})",
            pattern.len(),
            MAX_REGEX_PATTERN_LEN
        )));
    }

    regex::RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_SIZE)
        .build()
        .map_err(|e| DbError::ExecutionError(format!("Invalid regex pattern: {}", e)))
}

/// Convert f64 to serde_json::Number, returning 0 for NaN/Infinity instead of panicking
pub fn number_from_f64(f: f64) -> serde_json::Number {
    serde_json::Number::from_f64(f).unwrap_or_else(|| serde_json::Number::from(0))
}

pub use solidb_types::datetime::{
    number_to_epoch_ms, parse_date_str, ParsedDate, SECONDS_EPOCH_THRESHOLD,
};

/// Parse a date value into `DateTime<Utc>`.
///
/// Numbers are milliseconds since epoch, unless `|n| < 10_000_000_000`
/// (then seconds — so `DATE_YEAR(1609459200)` is 2021); see
/// [`SECONDS_EPOCH_THRESHOLD`]. Strings go through [`parse_date_str`]; one
/// without an offset is read as UTC.
pub fn parse_datetime(value: &Value) -> DbResult<chrono::DateTime<Utc>> {
    match value {
        Value::Number(n) => {
            let timestamp_ms = number_to_epoch_ms(n)?;
            chrono::DateTime::from_timestamp_millis(timestamp_ms).ok_or_else(|| {
                DbError::ExecutionError(format!("Invalid timestamp: {}", timestamp_ms))
            })
        }
        Value::String(s) => parse_date_str(s)
            .map(ParsedDate::to_utc)
            .ok_or_else(|| DbError::ExecutionError(format!("Invalid date string '{}'", s))),
        _ => Err(DbError::ExecutionError(
            "Date must be a timestamp or date string".to_string(),
        )),
    }
}

/// Like [`parse_datetime`] but keeps a string's wall-clock fields apart from
/// its offset; a number becomes the UTC wall clock of that instant.
pub fn parse_date_value(value: &Value) -> DbResult<ParsedDate> {
    match value {
        Value::String(s) => parse_date_str(s)
            .ok_or_else(|| DbError::ExecutionError(format!("Invalid date string '{}'", s))),
        other => Ok(ParsedDate::Naive(parse_datetime(other)?.naive_utc())),
    }
}

/// How an operator is written in SDBQL.
fn binary_operator_symbol(op: &BinaryOperator) -> &'static str {
    use BinaryOperator::*;
    match op {
        Equal => "==",
        NotEqual => "!=",
        LessThan => "<",
        LessThanOrEqual => "<=",
        GreaterThan => ">",
        GreaterThanOrEqual => ">=",
        Spaceship => "<=>",
        SemanticMatch => "~",
        In => "IN",
        NotIn => "NOT IN",
        And => "AND",
        Or => "OR",
        Add => "+",
        Subtract => "-",
        Multiply => "*",
        Divide => "/",
        Modulus => "%",
        Exponent => "**",
        Like => "LIKE",
        NotLike => "NOT LIKE",
        RegEx => "=~",
        NotRegEx => "!~",
        FuzzyEqual => "~=",
        BitwiseAnd => "&",
        BitwiseOr => "|",
        BitwiseXor => "^",
        LeftShift => "<<",
        RightShift => ">>",
        NullCoalesce => "??",
        LogicalOr => "||",
    }
}

/// Binding strength, for the parentheses `format_expression` adds.
fn binary_precedence(op: &BinaryOperator) -> u8 {
    use BinaryOperator::*;
    match op {
        Or | LogicalOr | NullCoalesce => 1,
        And => 2,
        Equal | NotEqual | LessThan | LessThanOrEqual | GreaterThan | GreaterThanOrEqual
        | Spaceship | SemanticMatch | In | NotIn | Like | NotLike | RegEx | NotRegEx
        | FuzzyEqual => 3,
        BitwiseOr | BitwiseXor | BitwiseAnd => 4,
        LeftShift | RightShift => 5,
        Add | Subtract => 6,
        Multiply | Divide | Modulus => 7,
        Exponent => 8,
    }
}

/// Format an Expression as a human-readable string
pub fn format_expression(expr: &Expression) -> String {
    match expr {
        Expression::BinaryOp { left, op, right } => {
            // A looser operand gets parentheses: `a AND (b OR c)`.
            let side = |e: &Expression| match e {
                Expression::BinaryOp { op: inner, .. }
                    if binary_precedence(inner) < binary_precedence(op) =>
                {
                    format!("({})", format_expression(e))
                }
                _ => format_expression(e),
            };
            format!(
                "{} {} {}",
                side(left),
                binary_operator_symbol(op),
                side(right)
            )
        }
        Expression::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(format_expression)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expression::Object(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(k, v)| format!("{}: {}", k, format_expression(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expression::UnaryOp { op, operand } => {
            let inner = match operand.as_ref() {
                Expression::BinaryOp { .. } => format!("({})", format_expression(operand)),
                _ => format_expression(operand),
            };
            match op {
                UnaryOperator::Nulls { first } => {
                    format!("{} NULLS {}", inner, if *first { "FIRST" } else { "LAST" })
                }
                UnaryOperator::Not => format!("NOT {}", inner),
                UnaryOperator::Negate => format!("-{}", inner),
                UnaryOperator::BitwiseNot => format!("~{}", inner),
            }
        }
        Expression::Variable(name) => name.clone(),
        Expression::BindVariable(name) => format!("@{}", name),
        Expression::FieldAccess(base, field) => {
            format!("{}.{}", format_expression(base), field)
        }
        Expression::OptionalFieldAccess(base, field) => {
            format!("{}?.{}", format_expression(base), field)
        }
        Expression::DynamicFieldAccess(base, field_expr) => {
            format!(
                "{}[{}]",
                format_expression(base),
                format_expression(field_expr)
            )
        }
        Expression::ArrayAccess(base, index) => {
            format!("{}[{}]", format_expression(base), format_expression(index))
        }
        Expression::ArraySpreadAccess(base, field_path) => {
            let base_str = format_expression(base);
            match field_path {
                Some(path) => format!("{}[*].{}", base_str, path),
                None => format!("{}[*]", base_str),
            }
        }
        Expression::Literal(value) => format!("{}", value),
        Expression::FunctionCall { name, args } => {
            let args_str = args
                .iter()
                .map(format_expression)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({})", name, args_str)
        }
        Expression::Pipeline { left, right } => {
            format!(
                "{} |> {}",
                format_expression(left),
                format_expression(right)
            )
        }
        Expression::Lambda { params, body } => {
            if params.len() == 1 {
                format!("{} -> {}", params[0], format_expression(body))
            } else {
                format!("({}) -> {}", params.join(", "), format_expression(body))
            }
        }
        _ => format!("{:?}", expr), // Fallback to debug for complex expressions
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    /// EXPLAIN shows FILTERs as SDBQL, not as the parsed tree.
    #[test]
    fn format_expression_writes_operators_as_sdbql() {
        let q = crate::sdbql::parse(
            "FOR d IN c FILTER d.a == 1 AND (d.b != \"x\" OR NOT (d.c IN [1, 2])) \
             AND d.n * (2 + 3) >= -d.m RETURN d",
        )
        .unwrap();
        let Some(BodyClause::Filter(f)) = q.body_clauses.get(1) else {
            panic!("no filter");
        };
        assert_eq!(
            format_expression(&f.expression),
            "d.a == 1 AND (d.b != \"x\" OR NOT (d.c IN [1, 2])) AND d.n * (2 + 3) >= -d.m"
        );
    }
}
