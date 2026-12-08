//! JSON functions for SDBQL.
//!
//! JSON_PARSE, JSON_STRINGIFY, etc.

use crate::error::{DbError, DbResult};
use serde_json::Value;

/// Evaluate JSON functions
pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "JSON_SCHEMA_VALID" | "JSON_SCHEMA_ERRORS" => json_schema(name, args).map(Some),
        "JSON_PARSE" | "PARSE_JSON" => {
            check_args(name, args, 1)?;
            // Documented: null for null / non-string input and for invalid
            // JSON, so one malformed row does not abort the whole query.
            let parsed = args[0]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);
            Ok(Some(parsed))
        }
        "JSON_STRINGIFY" | "TO_JSON" => {
            check_args(name, args, 1)?;
            let s = serde_json::to_string(&args[0])
                .map_err(|e| DbError::ExecutionError(format!("JSON_STRINGIFY: {}", e)))?;
            Ok(Some(Value::String(s)))
        }
        "JSON_STRINGIFY_PRETTY" => {
            check_args(name, args, 1)?;
            let s = serde_json::to_string_pretty(&args[0])
                .map_err(|e| DbError::ExecutionError(format!("JSON_STRINGIFY_PRETTY: {}", e)))?;
            Ok(Some(Value::String(s)))
        }
        "JSON_POINTER" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "JSON_POINTER requires 2-3 arguments: value, pointer, [default]".to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(args.get(2).cloned().unwrap_or(Value::Null)));
            }
            let pointer = args[1].as_str().ok_or_else(|| {
                DbError::ExecutionError("JSON_POINTER: pointer must be a string".to_string())
            })?;
            match args[0].pointer(pointer) {
                Some(v) => Ok(Some(v.clone())),
                None => Ok(Some(args.get(2).cloned().unwrap_or(Value::Null))),
            }
        }
        _ => Ok(None),
    }
}

fn check_args(name: &str, args: &[Value], expected: usize) -> DbResult<()> {
    if args.len() != expected {
        return Err(DbError::ExecutionError(format!(
            "{} requires {} argument(s)",
            name, expected
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON Schema
// ---------------------------------------------------------------------------

/// A retriever that fetches nothing: a schema given in a query may only
/// refer to itself (`#/$defs/…`) and to the meta-schemas the library holds.
/// Fetching a `$ref` would let any query make the server open URLs and read
/// files.
struct NoRetrieval;

impl jsonschema::Retrieve for NoRetrieval {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err(format!("'{uri}' is outside the schema: a $ref may only point inside it").into())
    }
}

/// How many compiled schemas are kept, keyed by their text.
const SCHEMA_CACHE: usize = 64;
/// The most errors JSON_SCHEMA_ERRORS lists.
const MAX_SCHEMA_ERRORS: usize = 100;

type SchemaCache = std::collections::HashMap<String, std::sync::Arc<jsonschema::Validator>>;

static SCHEMAS: once_cell::sync::Lazy<std::sync::Mutex<SchemaCache>> =
    once_cell::sync::Lazy::new(Default::default);

/// The schema compiled once: a query that checks every document of a
/// collection compiles it for the first only.
fn compiled(name: &str, schema: &Value) -> DbResult<std::sync::Arc<jsonschema::Validator>> {
    let key = schema.to_string();
    if let Some(v) = SCHEMAS.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Ok(v);
    }
    if let Some(target) = outside_ref(schema) {
        return Err(DbError::ExecutionError(format!(
            "{name}: the $ref '{target}' points outside the schema; only references inside \
             it (\"#/$defs/…\") are followed, nothing is fetched"
        )));
    }
    let validator = jsonschema::options()
        .with_retriever(NoRetrieval)
        // `format` is checked (`email`, `date`, `uri`…), as a user of a
        // validation function expects; the specification leaves it off.
        .should_validate_formats(true)
        // Patterns run on the linear-time engine: a schema cannot make a
        // query backtrack for ever.
        .with_pattern_options(jsonschema::PatternOptions::regex())
        .build(schema)
        .map_err(|e| DbError::ExecutionError(format!("{name}: the schema is not valid: {e}")))?;
    let validator = std::sync::Arc::new(validator);
    if let Ok(mut cache) = SCHEMAS.lock() {
        if cache.len() >= SCHEMA_CACHE {
            cache.clear();
        }
        cache.insert(key, validator.clone());
    }
    Ok(validator)
}

/// The specification's own meta-schemas, which the library holds and
/// resolves without fetching anything.
fn is_meta_schema(target: &str) -> bool {
    target.starts_with("https://json-schema.org/") || target.starts_with("http://json-schema.org/")
}

/// The first `$ref` or `$dynamicRef` of the schema that does not point
/// inside it. A schema with an `$id` may use relative references the
/// retriever still refuses; this only gives the common case a clear message.
fn outside_ref(schema: &Value) -> Option<&str> {
    match schema {
        Value::Object(o) => o.iter().find_map(|(key, v)| match (key.as_str(), v) {
            ("$ref" | "$dynamicRef", Value::String(target))
                if !target.starts_with('#') && !is_meta_schema(target) =>
            {
                Some(target.as_str())
            }
            // An enum or a const holds data, not schemas.
            ("enum" | "const" | "examples" | "default", _) => None,
            _ => outside_ref(v),
        }),
        Value::Array(items) => items.iter().find_map(outside_ref),
        _ => None,
    }
}

/// `JSON_SCHEMA_VALID(value, schema)`: whether the value follows the
/// schema. `JSON_SCHEMA_ERRORS(value, schema)`: what does not, as
/// `[{path, message}]` (`path` a JSON Pointer into the value; `[]` when it
/// is valid), the first 100 at most.
fn json_schema(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(DbError::ExecutionError(format!(
            "{name} requires 2 arguments: value, schema"
        )));
    }
    let schema = &args[1];
    match schema {
        Value::Null => return Ok(Value::Null),
        Value::Object(_) | Value::Bool(_) => {}
        _ => {
            return Err(DbError::ExecutionError(format!(
                "{name}: the schema is an object (or true or false)"
            )))
        }
    }
    let validator = compiled(name, schema)?;
    let value = &args[0];
    if name == "JSON_SCHEMA_VALID" {
        return Ok(Value::Bool(validator.is_valid(value)));
    }
    Ok(Value::Array(
        validator
            .iter_errors(value)
            .take(MAX_SCHEMA_ERRORS)
            .map(|e| {
                serde_json::json!({
                    "path": e.instance_path().to_string(),
                    "message": e.to_string(),
                })
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_parse_returns_null_on_error_or_null() {
        let parse = |v: Value| evaluate("JSON_PARSE", &[v]).unwrap().unwrap();
        assert_eq!(parse(json!("{\"a\":1}")), json!({"a": 1}));
        assert_eq!(parse(json!("{not json")), Value::Null);
        assert_eq!(parse(Value::Null), Value::Null);
        assert_eq!(parse(json!(42)), Value::Null);
        assert_eq!(parse(json!("null")), Value::Null);
    }

    #[test]
    fn json_schema_checks() {
        let call = |name: &str, args: &[Value]| evaluate(name, args).unwrap().unwrap();
        let schema = json!({
            "type": "object",
            "required": ["name", "age"],
            "properties": {
                "name": {"type": "string", "minLength": 1},
                "age": {"type": "integer", "minimum": 0},
                "tags": {"type": "array", "items": {"type": "string"}}
            }
        });
        let good = json!({"name": "Ada", "age": 34, "tags": ["vip"]});
        let bad = json!({"name": "", "age": -1, "tags": ["vip", 3]});
        assert_eq!(
            call("JSON_SCHEMA_VALID", &[good.clone(), schema.clone()]),
            json!(true)
        );
        assert_eq!(
            call("JSON_SCHEMA_VALID", &[bad.clone(), schema.clone()]),
            json!(false)
        );
        assert_eq!(
            call("JSON_SCHEMA_ERRORS", &[good, schema.clone()]),
            json!([])
        );
        let errors = call("JSON_SCHEMA_ERRORS", &[bad, schema.clone()]);
        let mut paths: Vec<&str> = errors
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["/age", "/name", "/tags/1"]);
        let missing = call(
            "JSON_SCHEMA_ERRORS",
            &[json!({"name": "Ben"}), schema.clone()],
        );
        assert_eq!(missing[0]["path"], json!(""));
        assert!(missing[0]["message"].as_str().unwrap().contains("age"));
        // A $ref inside the schema works; one outside it is refused.
        let inner = json!({"$defs": {"n": {"type": "number"}}, "$ref": "#/$defs/n"});
        assert_eq!(call("JSON_SCHEMA_VALID", &[json!(3), inner]), json!(true));
        let outside = json!({"$ref": "http://169.254.169.254/latest/meta-data"});
        assert!(evaluate("JSON_SCHEMA_VALID", &[json!(3), outside]).is_err());
        let file = json!({"$ref": "file:///etc/passwd"});
        assert!(evaluate("JSON_SCHEMA_VALID", &[json!(3), file]).is_err());
        let message = evaluate(
            "JSON_SCHEMA_VALID",
            &[
                json!(3),
                json!({"properties": {"a": {"$ref": "https://example.com/a.json"}}}),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains("the $ref 'https://example.com/a.json' points outside"),
            "{message}"
        );
        // `format` is checked.
        assert_eq!(
            call(
                "JSON_SCHEMA_VALID",
                &[json!("nope"), json!({"format": "email"})]
            ),
            json!(false)
        );
        assert_eq!(
            call(
                "JSON_SCHEMA_VALID",
                &[json!("a@b.co"), json!({"format": "email"})]
            ),
            json!(true)
        );
        // The specification's meta-schemas are held, not fetched.
        let meta = json!({"$ref": "https://json-schema.org/draft/2020-12/schema"});
        assert_eq!(
            call(
                "JSON_SCHEMA_VALID",
                &[json!({"type": "string"}), meta.clone()]
            ),
            json!(true)
        );
        assert_eq!(
            call("JSON_SCHEMA_VALID", &[json!({"type": 12}), meta]),
            json!(false)
        );
        // A "$ref" inside a const is data.
        assert_eq!(
            call(
                "JSON_SCHEMA_VALID",
                &[json!({"$ref": "x"}), json!({"const": {"$ref": "x"}})]
            ),
            json!(true)
        );
        // true and false are schemas too.
        assert_eq!(
            call("JSON_SCHEMA_VALID", &[json!(1), json!(false)]),
            json!(false)
        );
        assert_eq!(
            call("JSON_SCHEMA_VALID", &[json!(1), Value::Null]),
            Value::Null
        );
        assert!(evaluate("JSON_SCHEMA_VALID", &[json!(1), json!({"type": 12})]).is_err());
        assert!(evaluate("JSON_SCHEMA_VALID", &[json!(1), json!("object")]).is_err());
        assert!(evaluate("JSON_SCHEMA_VALID", &[json!(1)]).is_err());
        // The second call reads the cache.
        assert_eq!(
            call("JSON_SCHEMA_VALID", &[json!({}), schema]),
            json!(false)
        );
    }
}
