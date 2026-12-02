#![no_main]

use libfuzzer_sys::fuzz_target;
use solidb::sdbql::executor::builtins::{decimal, everyday};

// The document and text helpers on arbitrary JSON arguments: an answer or
// an error, never a panic. The input is a JSON array of arguments, the
// function picked by its first byte.
const FUNCTIONS: &[&str] = &[
    "JSON_PATCH", "MERGE_PATCH", "FLATTEN_OBJECT", "UNFLATTEN_OBJECT", "RENAME_KEYS",
    "COMPACT", "SEMVER_COMPARE", "SEMVER_SATISFIES", "CIDR_CONTAINS", "IS_IP",
    "UUIDV7_TIMESTAMP", "ULID_TIMESTAMP", "NORMALIZE_PHONE", "SAFE_DIV",
];
const DECIMALS: &[&str] = &["DEC_ADD", "DEC_SUB", "DEC_MUL", "DEC_DIV", "DEC_ROUND", "DEC_KEY", "DEC_FORMAT", "DEC_AVG"];

fuzz_target!(|data: &[u8]| {
    let Some((&pick, rest)) = data.split_first() else {
        return;
    };
    let Ok(serde_json::Value::Array(args)) = serde_json::from_slice::<serde_json::Value>(rest) else {
        return;
    };
    let pick = pick as usize;
    if pick % 2 == 0 {
        let _ = everyday::evaluate(FUNCTIONS[(pick / 2) % FUNCTIONS.len()], &args);
    } else {
        let _ = decimal::evaluate(DECIMALS[(pick / 2) % DECIMALS.len()], &args);
    }
});
