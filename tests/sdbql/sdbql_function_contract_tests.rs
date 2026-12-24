//! The contract of the executor's functions (card #1246): each form a
//! function accepts answers what it should, and each form it refuses fails
//! with an error that says why, rather than a wrong value.
//!
//! One row per call: the query, then `ok(value)` or `err(fragment of the
//! message)`. Every row runs, and the test lists every row that did not
//! answer as written.

use serde_json::{json, Value};
use solidb::sdbql::QueryPrincipal;
use solidb::storage::{StorageEngine, VectorIndexConfig, VectorMetric};
use solidb::{parse, QueryExecutor};
use tempfile::TempDir;

pub enum Expect {
    Ok(Value),
    Err(String),
}

pub fn ok(v: Value) -> Expect {
    Expect::Ok(v)
}

pub fn err(fragment: &str) -> Expect {
    Expect::Err(fragment.to_string())
}

/// Runs every row and returns one line per row that did not answer as
/// written.
pub fn check_rows<Q: AsRef<str>>(engine: &StorageEngine, rows: &[(Q, Expect)]) -> Vec<String> {
    check_rows_as(engine, rows, None)
}

/// [`check_rows`] under `principal` (catalog functions need one that may
/// write).
pub fn check_rows_as<Q: AsRef<str>>(
    engine: &StorageEngine,
    rows: &[(Q, Expect)],
    principal: Option<QueryPrincipal>,
) -> Vec<String> {
    let mut wrong = Vec::new();
    for (q, expect) in rows {
        let q = q.as_ref();
        let got = parse(q).map_err(|e| e.to_string()).and_then(|query| {
            let executor = QueryExecutor::new(engine);
            let executor = match &principal {
                Some(p) => executor.with_principal(p.clone()),
                None => executor,
            };
            executor.execute(&query).map_err(|e| e.to_string())
        });
        match (expect, got) {
            (Expect::Ok(want), Ok(rows)) => {
                let one = rows.into_iter().next().unwrap_or(Value::Null);
                if !same(&one, want) {
                    wrong.push(format!("{q}\n    want {want}\n    got  {one}"));
                }
            }
            (Expect::Ok(want), Err(e)) => {
                wrong.push(format!("{q}\n    want {want}\n    got error {e}"))
            }
            (Expect::Err(fragment), Err(e)) => {
                if !e.contains(fragment.as_str()) {
                    wrong.push(format!(
                        "{q}\n    want an error with {fragment:?}\n    got error {e}"
                    ));
                }
            }
            (Expect::Err(fragment), Ok(rows)) => wrong.push(format!(
                "{q}\n    want an error with {fragment:?}\n    got {}",
                Value::Array(rows)
            )),
        }
    }
    wrong
}

/// Equal, numbers compared as numbers (1 and 1.0 are the same answer).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() < 1e-9
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

/// `docs` (a fulltext index on `body`), `vecs` (a cosine vector index `vi`
/// on `emb`, three dimensions), `hist` (versioned).
fn admin() -> QueryPrincipal {
    QueryPrincipal {
        user: "root".into(),
        roles: vec!["admin".into()],
        can_read: true,
        can_write: true,
        can_admin: true,
        admin_of_database: false,
    }
}

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_collection("docs".to_string(), None).unwrap();
    let docs = engine.get_collection("docs").unwrap();
    docs.create_fulltext_index("ft_body".into(), vec!["body".into()], None)
        .unwrap();
    for (k, body) in [
        ("a", "the quick brown fox"),
        ("b", "a lazy dog sleeps"),
        ("c", "quick thinking wins"),
    ] {
        docs.insert(json!({"_key": k, "body": body})).unwrap();
    }

    engine.create_collection("vecs".to_string(), None).unwrap();
    let vecs = engine.get_collection("vecs").unwrap();
    vecs.create_vector_index(
        VectorIndexConfig::new("vi".to_string(), "emb".to_string(), 3)
            .with_metric(VectorMetric::Cosine),
    )
    .unwrap();
    vecs.create_fulltext_index("ft_text".into(), vec!["text".into()], None)
        .unwrap();
    for (k, emb, text, tag) in [
        ("x", [1.0, 0.0, 0.0], "red apple", "fruit"),
        ("y", [0.0, 1.0, 0.0], "green pear", "fruit"),
        ("z", [0.0, 0.0, 1.0], "blue car", "thing"),
    ] {
        vecs.insert(json!({"_key": k, "emb": emb, "text": text, "tag": tag}))
            .unwrap();
    }

    // vecs/x -> vecs/y -> vecs/z, and a dangling edge to a missing vertex.
    engine
        .create_collection("links".to_string(), Some("edge".to_string()))
        .unwrap();
    let links = engine.get_collection("links").unwrap();
    for (from, to) in [
        ("vecs/x", "vecs/y"),
        ("vecs/y", "vecs/z"),
        ("vecs/x", "vecs/gone"),
    ] {
        links
            .insert(json!({"_from": from, "_to": to, "weight": 2}))
            .unwrap();
    }
    engine
        .create_collection("_rag_pipelines".to_string(), None)
        .unwrap();
    let pipes = engine.get_collection("_rag_pipelines").unwrap();
    for def in [
        json!({"_key": "full", "seed_collection": "vecs", "vector_index": "vi", "edge_collection": "links",
               "retrieve_options": {"hops": 1, "seed_limit": 1},
               "rerank": {"mode": "lexical", "field": "doc.text", "limit": 5, "text_query": "pear"}}),
        json!({"_key": "llm", "seed_collection": "vecs", "vector_index": "vi", "edge_collection": "links",
               "rerank": {"mode": "llm", "field": "doc.text"}}),
        json!({"_key": "no_seed", "vector_index": "vi", "edge_collection": "links"}),
        json!({"_key": "no_index", "seed_collection": "vecs", "edge_collection": "links"}),
        json!({"_key": "no_edges", "seed_collection": "vecs", "vector_index": "vi"}),
    ] {
        pipes.insert(def).unwrap();
    }

    engine
        .create_collection("people".to_string(), None)
        .unwrap();
    let people = engine.get_collection("people").unwrap();
    for (k, name, age, city) in [
        ("p1", "Ann", 30, "Paris"),
        ("p2", "Bob", 25, "Lyon"),
        ("p3", "Cid", 35, "Paris"),
        ("p4", "Dee", 40, "Nice"),
    ] {
        people
            .insert(json!({"_key": k, "name": name, "age": age, "city": city}))
            .unwrap();
    }

    engine.create_collection("hist".to_string(), None).unwrap();
    let hist = engine.get_collection("hist").unwrap();
    hist.enable_versioning().unwrap();
    hist.insert(json!({"_key": "h", "v": 1})).unwrap();
    (engine, tmp)
}

#[test]
fn evaluate_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        // GROUPING
        ("FOR x IN [1, 2] COLLECT a = x ROLLUP RETURN GROUPING(a, a)", err("takes one group variable")),
        ("FOR x IN [1, 2] COLLECT a = x ROLLUP RETURN GROUPING(a + 1)", err("not an expression")),
        ("LET x = 1 RETURN GROUPING(x)", err("only valid on the rows of a COLLECT")),
        ("FOR x IN [1, 2] COLLECT a = x ROLLUP RETURN GROUPING(b)", err("is not a group variable")),
        // BM25's argument fails before the corpus is read.
        ("FOR d IN docs RETURN BM25(d.body, DOCUMENT())", err("DOCUMENT requires 1 or 2 arguments")),
        // TRY
        ("RETURN TRY(1, 2, 3)", err("TRY requires 1-2 arguments")),
        ("RETURN TRY(DOCUMENT(), 'fallback')", ok(json!("fallback"))),
        // EXISTS on an attribute path: a stored null is present.
        ("LET d = {a: null} RETURN EXISTS(d.a)", ok(json!(true))),
        ("LET d = {a: 1} RETURN EXISTS(d.b)", ok(json!(false))),
        ("LET d = {a: 1} RETURN EXISTS(d['a'])", ok(json!(true))),
        ("LET d = {a: 1} RETURN EXISTS(d?.a)", ok(json!(true))),
        ("LET a = [1, 2] RETURN [EXISTS(a[1]), EXISTS(a[-1]), EXISTS(a[5]), EXISTS(a[-5])]", ok(json!([true, true, false, false]))),
        ("LET d = 5 RETURN EXISTS(d.a)", ok(json!(false))),
        ("LET d = {a: 1} RETURN EXISTS(d.a, 'type', 'number')", ok(json!(true))),
        ("LET d = {a: 1} RETURN EXISTS(d.a, 'type', 'string')", ok(json!(false))),
        ("LET d = {a: 1} RETURN EXISTS(d.b, 'type', 'string')", ok(json!(false))),
        ("LET d = {a: 1} RETURN EXISTS(d.a, 'type', 'weird')", err("unknown type 'weird'")),
        ("LET d = {a: 1} RETURN EXISTS(d.a, 'foo')", err("expected EXISTS(path)")),
        // EXISTS on a computed value.
        ("RETURN EXISTS(1 + 1)", ok(json!(true))),
        ("RETURN EXISTS(null)", ok(json!(false))),
        ("RETURN EXISTS(1, 'a', 'b', 'c')", err("EXISTS requires 1-3 arguments")),
        ("RETURN [EXISTS([1], 'type', 'array'), EXISTS({}, 'type', 'object'), EXISTS(true, 'type', 'bool'), EXISTS('s', 'type', 'string'), EXISTS(1, 'type', 'numeric')]", ok(json!([true, true, true, true, true]))),
        // VECTOR_INDEX_STATS
        ("RETURN VECTOR_INDEX_STATS('vecs')", err("VECTOR_INDEX_STATS requires 2 arguments")),
        ("RETURN VECTOR_INDEX_STATS(1, 'vi')", err("first argument must be a string")),
        ("RETURN VECTOR_INDEX_STATS('vecs', 1)", err("second argument must be a string")),
        ("RETURN VECTOR_INDEX_STATS('vecs', 'nope')", err("index 'nope' not found in collection 'vecs'")),
        ("RETURN KEEP(VECTOR_INDEX_STATS('vecs', 'vi'), 'name', 'field', 'dimension', 'vectors', 'metric')", ok(json!({"name": "vi", "field": "emb", "dimension": 3, "vectors": 3, "metric": "cosine"}))),
        ("RETURN HAS(VECTOR_INDEX_STATS('vecs', 'vi'), 'memory_bytes')", ok(json!(true))),
        // VECTOR_SIMILARITY / VECTOR_NORMALIZE / VECTOR_DISTANCE
        ("RETURN VECTOR_SIMILARITY([1, 0])", err("VECTOR_SIMILARITY requires 2 arguments")),
        ("RETURN VECTOR_SIMILARITY([1, 0], [1, 0, 0])", err("vectors must have the same dimension (2 vs 3)")),
        ("RETURN VECTOR_SIMILARITY([1, 0], [2, 0])", ok(json!(1.0))),
        ("RETURN VECTOR_NORMALIZE()", err("VECTOR_NORMALIZE requires 1 argument")),
        ("RETURN VECTOR_NORMALIZE([0, 0])", ok(json!([]))),
        ("RETURN (FOR x IN VECTOR_NORMALIZE([3, 4]) RETURN ROUND(x * 100) / 100)", ok(json!([0.6, 0.8]))),
        ("RETURN VECTOR_DISTANCE([1])", err("VECTOR_DISTANCE requires 2 or 3 arguments")),
        ("RETURN VECTOR_DISTANCE([0, 0], [3, 4], 1)", err("metric must be a string")),
        ("RETURN VECTOR_DISTANCE([0, 0], [3, 4], 'manhattan')", err("unknown metric 'manhattan'")),
        ("RETURN VECTOR_DISTANCE([0, 0], [3, 4])", ok(json!(5.0))),
        ("RETURN VECTOR_DISTANCE([0, 0], [3, 4], null)", ok(json!(5.0))),
        ("RETURN VECTOR_DISTANCE([0, 0], [3, 4], 'L2')", ok(json!(5.0))),
        ("RETURN VECTOR_DISTANCE([1, 0], [0, 1], 'cosine')", ok(json!(1.0))),
        ("RETURN VECTOR_DISTANCE([0, 0], [0, 1], 'cosine_distance')", ok(json!(0.0))),
        ("RETURN VECTOR_DISTANCE([1, 2], [3, 4], 'inner_product')", ok(json!(11.0))),
        // FULLTEXT
        ("RETURN FULLTEXT('docs', 'body')", err("FULLTEXT requires 3-4 arguments")),
        ("RETURN FULLTEXT(1, 'body', 'quick')", err("FULLTEXT: collection must be a string")),
        ("RETURN FULLTEXT('docs', 1, 'quick')", err("FULLTEXT: field must be a string")),
        ("RETURN FULLTEXT('docs', 'body', 1)", err("FULLTEXT: query must be a string")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', -1)", err("distance must be a non-negative integer")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', {distance: 'x'})", err("distance must be a non-negative integer")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', {limit: 'x'})", err("limit must be a non-negative integer")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', {phrase: -1})", err("phrase must be a non-negative integer")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', {colour: 1})", err("unknown option 'colour'")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', true)", err("4th argument must be a distance or an options object")),
        ("RETURN FULLTEXT('docs', 'body', 'quick', {limit: 0})", ok(json!([]))),
        ("RETURN (FOR r IN FULLTEXT('docs', 'body', 'quick', 0) SORT r.doc._key RETURN r.doc._key)", ok(json!(["a", "c"]))),
        ("RETURN LENGTH(FULLTEXT('docs', 'body', 'quick', {limit: 1, distance: 0}))", ok(json!(1))),
        ("RETURN (FOR r IN FULLTEXT('docs', 'body', 'quick brown', {phrase: 0}) RETURN r.doc._key)", ok(json!(["a"]))),
        ("RETURN FULLTEXT('docs', 'body', 'quick', null)[0].field", ok(json!("body"))),
        // SAMPLE
        ("RETURN SAMPLE('docs')", err("SAMPLE requires 2 arguments")),
        ("RETURN SAMPLE(1, 2)", err("SAMPLE: collection must be a string")),
        ("RETURN SAMPLE('docs', 'two')", err("SAMPLE: count must be a number")),
        ("RETURN SAMPLE('docs', 0)", ok(json!([]))),
        ("RETURN LENGTH(SAMPLE('docs', 2))", ok(json!(2))),
        ("RETURN LENGTH(SAMPLE('docs', 10))", ok(json!(3))),
        // DOCUMENT
        ("RETURN DOCUMENT('nokey')", err("id must be in format 'collection/key'")),
        ("RETURN DOCUMENT('docs/a').body", ok(json!("the quick brown fox"))),
        ("RETURN DOCUMENT('docs/zz')", ok(json!(null))),
        ("RETURN DOCUMENT(['docs/a', 'missing/x', 5, 'noslash', 'docs/zz'])[*]._key", ok(json!(["a"]))),
        // The qualified form needs a database context, which this executor has not.
        ("RETURN DOCUMENT(['_system:docs/b'])[*]._key", ok(json!([]))),
        ("RETURN DOCUMENT('_system:docs/c')._key", err("Collection '_system:docs' not found")),
        ("RETURN DOCUMENT(null)", ok(json!(null))),
        ("RETURN DOCUMENT(5)", err("first argument must be a string or array")),
        ("RETURN DOCUMENT(5, 'a')", err("DOCUMENT: collection must be a string")),
        ("RETURN DOCUMENT('docs', 'b')._key", ok(json!("b"))),
        ("RETURN DOCUMENT('_system:docs', 'b')._key", err("Collection '_system:docs' not found")),
        ("RETURN DOCUMENT('docs', ['a', 5, 'zz', 'c'])[*]._key", ok(json!(["a", "c"]))),
        ("RETURN DOCUMENT('docs', null)", ok(json!(null))),
        ("RETURN DOCUMENT('docs', 5)", err("DOCUMENT: key must be a string or array")),
        ("RETURN DOCUMENT('docs', 'a', 'b')", err("DOCUMENT requires 1 or 2 arguments")),
        // LEVENSHTEIN, LEVENSHTEIN_MATCH
        ("RETURN LEVENSHTEIN('a')", err("LEVENSHTEIN requires 2 arguments")),
        ("RETURN LEVENSHTEIN_DISTANCE(1, 'a')", err("LEVENSHTEIN_DISTANCE: first argument must be a string")),
        ("RETURN LEVENSHTEIN('a', 1)", err("LEVENSHTEIN: second argument must be a string")),
        ("RETURN LEVENSHTEIN_DISTANCE('kitten', 'sitting')", ok(json!(3))),
        ("RETURN LEVENSHTEIN(CONCAT_SEPARATOR('', (FOR i IN 1..5000 RETURN 'a')), 'b')", err("characters are not supported")),
        ("RETURN LEVENSHTEIN_MATCH('a', 'b')", err("LEVENSHTEIN_MATCH requires 3 arguments")),
        ("RETURN LEVENSHTEIN_MATCH(1, 'b', 1)", ok(json!(false))),
        ("RETURN LEVENSHTEIN_MATCH('a', 'b', 5)", err("distance must be an integer between 0 and 4")),
        ("RETURN LEVENSHTEIN_MATCH('a', 'abcdef', 2)", ok(json!(false))),
        ("RETURN LEVENSHTEIN_MATCH('abc', 'abd', 1)", ok(json!(true))),
        ("RETURN LEVENSHTEIN_MATCH('abc', 'xyz', 1)", ok(json!(false))),
        ("RETURN LEVENSHTEIN_MATCH('café🍐', 'cafe🍎', 2)", ok(json!(true))),
        ("RETURN LEVENSHTEIN_MATCH('café🍐', 'cafe🍎', 1)", ok(json!(false))),
        ("RETURN LEVENSHTEIN_MATCH('form', 'from', 1)", ok(json!(false))),
        ("RETURN LEVENSHTEIN_MATCH(CONCAT_SEPARATOR('', (FOR i IN 1..4097 RETURN 'a')), 'a', 2)", ok(json!(false))),
        ("LET s = CONCAT_SEPARATOR('', (FOR i IN 1..4097 RETURN 'a')) RETURN LEVENSHTEIN_MATCH(s, s, 0)", err("characters are not supported")),
        ("LET s = CONCAT_SEPARATOR('', (FOR i IN 1..4097 RETURN 'a')) RETURN [FUZZY_MATCH(s, s), FUZZY_MATCH(s, s, 4097), s ~= s]", ok(json!([false,true,false]))),
        // NGRAM_MATCH
        ("RETURN NGRAM_MATCH('a')", err("NGRAM_MATCH requires 2-4 arguments")),
        ("RETURN NGRAM_MATCH(1, 'a')", ok(json!(false))),
        ("RETURN NGRAM_MATCH('hello', 'hello', 0.5, 0)", err("ngramSize must be an integer between 1 and 16")),
        ("RETURN NGRAM_MATCH('hello', 'hello', 2)", err("threshold must be a number between 0 and 1")),
        ("RETURN NGRAM_MATCH('hello', 'hello')", ok(json!(true))),
        ("RETURN NGRAM_MATCH('hello', 'world', null, 2)", ok(json!(false))),
        // IN_RANGE
        ("RETURN IN_RANGE(1, 2)", err("IN_RANGE requires 3-5 arguments")),
        ("RETURN IN_RANGE(5, 1, 10, 'yes')", err("includeLow / includeHigh must be booleans")),
        ("RETURN [IN_RANGE(5, 1, 10), IN_RANGE(1, 1, 10, false), IN_RANGE(10, 1, 10, true, false), IN_RANGE(10, 1, 10, null, null), IN_RANGE('b', 'a', 'c')]", ok(json!([true, false, false, true, true]))),
        ("RETURN [SIMILARITY('猫','狗'), NGRAM_MATCH('猫','狗',0.7,3), SIMILARITY('éé','àà'), NGRAM_MATCH('éé','ÉÉ')]", ok(json!([0.0,false,0.0,true]))),
        // SIMILARITY, FUZZY_MATCH
        ("RETURN SIMILARITY('a')", err("SIMILARITY requires 2 arguments")),
        ("RETURN SIMILARITY(1, 'a')", err("SIMILARITY: first argument must be a string")),
        ("RETURN SIMILARITY('a', 1)", err("SIMILARITY: second argument must be a string")),
        ("RETURN SIMILARITY('abcdef', 'abcdef')", ok(json!(1.0))),
        ("RETURN FUZZY_MATCH('a')", err("FUZZY_MATCH requires 2-3 arguments")),
        ("RETURN FUZZY_MATCH(1, 'a')", err("FUZZY_MATCH: first argument must be a string")),
        ("RETURN FUZZY_MATCH('a', 1)", err("FUZZY_MATCH: second argument must be a string")),
        ("RETURN [FUZZY_MATCH('hello', 'helo'), FUZZY_MATCH('hello', 'xyz', 1), FUZZY_MATCH('hello', 'hellooo', 'x')]", ok(json!([true, false, true]))),
        // MERGE
        ("RETURN MERGE()", err("MERGE requires at least 1 argument")),
        ("RETURN MERGE([{a: 1}, {b: 2}])", ok(json!({"a": 1, "b": 2}))),
        ("RETURN MERGE({a: 1}, null, {a: 2})", ok(json!({"a": 2}))),
        ("RETURN MERGE({a: 1}, 5)", err("MERGE: all arguments must be objects, got: 5")),
        ("RETURN MERGE(null)", ok(json!({}))),
        // COLLECTION_COUNT
        ("RETURN COLLECTION_COUNT()", err("COLLECTION_COUNT requires 1 argument")),
        ("RETURN COLLECTION_COUNT(1)", err("argument must be a string (collection name)")),
        ("RETURN COLLECTION_COUNT('docs')", ok(json!(3))),
        // HYBRID_SEARCH
        ("RETURN HYBRID_SEARCH('vecs', 'vi', 'text', [1, 0, 0])", err("HYBRID_SEARCH requires 5-6 arguments")),
        ("RETURN HYBRID_SEARCH(1, 'vi', 'text', [1, 0, 0], 'apple')", err("HYBRID_SEARCH: collection must be a string")),
        ("RETURN HYBRID_SEARCH('vecs', 1, 'text', [1, 0, 0], 'apple')", err("HYBRID_SEARCH: vector_index must be a string")),
        ("RETURN HYBRID_SEARCH('vecs', 'vi', 1, [1, 0, 0], 'apple')", err("HYBRID_SEARCH: fulltext_field must be a string")),
        ("RETURN HYBRID_SEARCH('vecs', 'vi', 'text', [1, 0, 0], 1)", err("HYBRID_SEARCH: text_query must be a string")),
        ("RETURN HYBRID_SEARCH('vecs', 'vi', 'text', [1, 0, 0], 'apple')[0].doc._key", ok(json!("x"))),
        ("RETURN HYBRID_SEARCH('vecs', 'vi', 'text', [0, 0, 1], 'car', {vector_weight: 0.9, text_weight: 0.1, limit: 1, fusion: 'rrf'})[*].doc._key", ok(json!(["z"]))),
        ("RETURN HAS(HYBRID_SEARCH('vecs', 'vi', 'text', [1, 0, 0], 'apple', 'not options')[0], 'sources')", ok(json!(true))),
        // VECTOR_SEARCH
        ("RETURN VECTOR_SEARCH('vecs', 'vi', [1, 0, 0])", err("VECTOR_SEARCH requires 4-5 arguments")),
        ("RETURN VECTOR_SEARCH(1, 'vi', [1, 0, 0], 1)", err("VECTOR_SEARCH: collection must be a string")),
        ("RETURN VECTOR_SEARCH('vecs', 1, [1, 0, 0], 1)", err("VECTOR_SEARCH: index must be a string")),
        ("RETURN VECTOR_SEARCH('vecs', 'vi', [1, 0, 0], -1)", err("k must be a non-negative integer")),
        ("RETURN VECTOR_SEARCH('vecs', 'vi', [1, 0, 0], 1)[*].doc._key", ok(json!(["x"]))),
        ("RETURN VECTOR_SEARCH('vecs', 'vi', [1, 0, 0], 3, {filter: {tag: 'thing'}})[*].doc._key", ok(json!(["z"]))),
        ("RETURN VECTOR_SEARCH('vecs', 'vi', [0, 1, 0], 1, {overfetch: 1000, ef: 64})[*].doc._key", ok(json!(["y"]))),
        // DOC_AS_OF, VERSION_TAG, DOC_HISTORY, SNAPSHOT_DIFF
        ("RETURN DOC_AS_OF('hist', 'h')", err("DOC_AS_OF requires 3 arguments")),
        ("RETURN DOC_AS_OF(1, 'h', 0)", err("DOC_AS_OF: collection must be a string")),
        ("RETURN DOC_AS_OF('hist', 1, 0)", err("DOC_AS_OF: key must be a string")),
        ("RETURN DOC_AS_OF('hist', 'h', -5)", err("timestamp must be non-negative")),
        ("RETURN DOC_AS_OF('hist', 'h', 'yesterday')", err("string timestamp must be RFC3339")),
        ("RETURN DOC_AS_OF('hist', 'h', true)", err("timestamp must be epoch millis (number) or an RFC3339 string")),
        ("RETURN DOC_AS_OF('hist', 'h', '2999-01-01T00:00:00Z').v", ok(json!(1))),
        ("RETURN DOC_AS_OF('hist', 'h', 1.5)", ok(json!(null))),
        ("RETURN VERSION_TAG('hist')", err("VERSION_TAG requires 2 arguments")),
        ("RETURN VERSION_TAG(1, 't')", err("VERSION_TAG: collection must be a string")),
        ("RETURN VERSION_TAG('hist', 1)", err("VERSION_TAG: name must be a string")),
        ("RETURN VERSION_TAG('hist', 'nope')", err("'hist' has no version tag 'nope'")),
        ("RETURN DOC_HISTORY('hist')", err("DOC_HISTORY requires 2 arguments")),
        ("RETURN DOC_HISTORY(1, 'h')", err("DOC_HISTORY: collection must be a string")),
        ("RETURN DOC_HISTORY('hist', 1)", err("DOC_HISTORY: key must be a string")),
        ("RETURN LENGTH(DOC_HISTORY('hist', 'h'))", ok(json!(1))),
        ("RETURN SNAPSHOT_DIFF('hist', 0)", err("SNAPSHOT_DIFF requires collection, t1, t2")),
        ("RETURN SNAPSHOT_DIFF(1, 0, 1)", err("SNAPSHOT_DIFF: collection must be a string")),
        ("LET d = SNAPSHOT_DIFF('hist', 0, '2999-01-01T00:00:00Z') RETURN [d.inserted[*]._key, d.updated, d.deleted]", ok(json!([["h"], [], []]))),
        // CURRENT_*, ROW_POLICY, APPLY, CALL
        ("RETURN CURRENT_DATABASE(1)", err("CURRENT_DATABASE takes no arguments")),
        ("RETURN [CURRENT_DATABASE(), CURRENT_USER(), CURRENT_ROLES()]", ok(json!(["_system", null, []]))),
        ("RETURN ROW_POLICY()", err("ROW_POLICY requires collection [, predicate]")),
        ("RETURN ROW_POLICY(1)", err("ROW_POLICY: collection must be a string")),
        ("RETURN ROW_POLICY('docs')", ok(json!(null))),
        ("RETURN ROW_POLICY('docs', 'doc.x == 1')", err("requires admin")),
        ("RETURN APPLY()", err("APPLY requires function name")),
        ("RETURN APPLY(5)", err("APPLY: name must be a string")),
        ("RETURN [APPLY('UPPER', ['a']), APPLY('LENGTH', [[1, 2]])]", ok(json!(["A", 2]))),
        ("RETURN CALL()", err("CALL requires function name")),
        ("RETURN CALL(5)", err("CALL: name must be a string")),
        ("RETURN CALL('CONCAT', 'a', 'b')", ok(json!("ab"))),
        ("RETURN EXTRACT('text only')", err("EXTRACT requires text, schema")),
        ("RETURN SEARCH_SCORE()", ok(json!(0.0))),
        ("RETURN AVG(3)", err("AVG: not applicable to (")),
        ("RETURN NO_SUCH_FUNCTION(1)", err("Unknown function")),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn array_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN SORTED('x')", err("SORTED: argument must be an array")),
        ("RETURN SORTED_DESC([1, 3, 2])", ok(json!([3, 2, 1]))),
        ("RETURN SORTED_DESC('x')", err("SORTED_DESC: argument must be an array")),
        ("RETURN SORTED_UNIQUE(null)", ok(json!(null))),
        ("RETURN SORTED_UNIQUE([3, 1, 3])", ok(json!([1, 3]))),
        ("RETURN UNIQUE('x')", err("UNIQUE: argument must be an array")),
        ("RETURN FLATTEN()", err("FLATTEN requires at least 1 argument")),
        ("RETURN FLATTEN('x')", err("FLATTEN: first argument must be an array")),
        ("RETURN PUSH([1])", err("PUSH requires 2-3 arguments")),
        ("RETURN PUSH('x', 1)", err("PUSH: first argument must be an array")),
        ("RETURN [PUSH([1], 1, true), PUSH([1], 1)]", ok(json!([[1], [1, 1]]))),
        ("RETURN POP([1, 2, 3])", ok(json!([1, 2]))),
        ("RETURN POP('x')", err("POP: argument must be an array")),
        ("RETURN SLICE([1])", err("SLICE requires 2-3 arguments")),
        ("RETURN SLICE('x', 1)", err("SLICE: first argument must be an array")),
        ("RETURN [SLICE([1, 2, 3], 1), SLICE([1, 2, 3], -2, 1), SLICE([1, 2, 3], 1, null)]", ok(json!([[2, 3], [2], [2, 3]]))),
        ("RETURN POSITION([1])", err("POSITION requires 2-3 arguments")),
        ("RETURN POSITION('x', 1)", err("POSITION: first argument must be an array")),
        ("RETURN [POSITION([1, 2], 2), POSITION([1, 2], 2, true), POSITION([1, 2], 5, true)]", ok(json!([true, 1, -1]))),
        ("RETURN INDEX_OF([1])", err("INDEX_OF requires 2 arguments")),
        ("RETURN INDEX_OF('x', 1)", err("INDEX_OF: first argument must be an array")),
        ("RETURN NTH([1])", err("NTH requires 2 arguments")),
        ("RETURN NTH('x', 1)", err("NTH: first argument must be an array")),
        ("RETURN NTH([1], 'a')", err("NTH: index must be a number")),
        ("RETURN [NTH([1, 2], 1.0), NTH([1, 2], 9)]", ok(json!([2, null]))),
        ("RETURN CONTAINS_ARRAY([1])", err("CONTAINS requires 2 arguments")),
        ("RETURN CONTAINS_ARRAY(null, 1)", ok(json!(null))),
        ("RETURN CONTAINS_ARRAY(5, 1)", err("CONTAINS: first argument must be an array")),
        ("RETURN TAKE([1])", err("TAKE requires 2 arguments")),
        ("RETURN TAKE(null, 1)", ok(json!(null))),
        ("RETURN TAKE('x', 1)", err("TAKE: first argument must be an array")),
        ("RETURN [TAKE([1, 2], 0), TAKE([1, 2], -1), TAKE([1, 2], 1)]", ok(json!([[], [], [1]]))),
        ("RETURN DROP([1])", err("DROP requires 2 arguments")),
        ("RETURN SKIP(null, 1)", ok(json!(null))),
        ("RETURN SKIP('x', 1)", err("SKIP: first argument must be an array")),
        ("RETURN [DROP([1, 2, 3], 2), SKIP([1, 2], -1)]", ok(json!([[3], [1, 2]]))),
        ("RETURN CHUNK([1])", err("CHUNK requires 2 arguments")),
        ("RETURN CHUNK(null, 2)", ok(json!(null))),
        ("RETURN CHUNK('x', 2)", err("CHUNK: first argument must be an array")),
        ("RETURN CHUNK([1, 2], 0)", err("CHUNK: size must be a positive integer")),
        ("RETURN CHUNK([1, 2, 3], 2)", ok(json!([[1, 2], [3]]))),
        ("RETURN ZIP([1])", err("ZIP requires at least 2 array arguments")),
        ("RETURN ZIP(null, [1])", ok(json!(null))),
        ("RETURN ZIP([1], 'x')", err("ZIP: all arguments must be arrays")),
        ("RETURN ZIP([1, 2], ['a'])", ok(json!([[1, "a"]]))),
        ("RETURN ZIP_OBJECT([1])", err("ZIP_OBJECT requires keys[], values[]")),
        ("RETURN ZIP_OBJECT('k', [1])", err("ZIP_OBJECT: keys must be an array")),
        ("RETURN ZIP_OBJECT(['k'], 1)", err("ZIP_OBJECT: values must be an array")),
        ("RETURN ZIP_OBJECT(['a', 1, 'b'], [1, 2])", ok(json!({"a": 1}))),
        ("RETURN OUTERSECTION([1])", err("OUTERSECTION requires at least 2 array arguments")),
        ("RETURN SYMDIFF(null, [1])", ok(json!(null))),
        ("RETURN SORTED(OUTERSECTION([1, 2], [2, 3]))", ok(json!([1, 3]))),
        ("RETURN APPEND([1])", err("APPEND requires at least 2 arguments")),
        ("RETURN APPEND('x', [1])", err("APPEND: first argument must be an array")),
        ("RETURN SHIFT(null)", ok(json!(null))),
        ("RETURN SHIFT('x')", err("SHIFT: argument must be an array")),
        ("RETURN [SHIFT([]), SHIFT([1, 2])]", ok(json!([[], [2]]))),
        ("RETURN UNSHIFT([1])", err("UNSHIFT requires at least 2 arguments")),
        ("RETURN UNSHIFT('x', 1)", err("UNSHIFT: first argument must be an array")),
        ("RETURN UNION([1], 'x')", err("UNION: all arguments must be arrays")),
        ("RETURN INTERSECTION([1])", err("INTERSECTION requires at least 2 arguments")),
        ("RETURN INTERSECTION('x', [1])", err("INTERSECTION: first argument must be an array")),
        ("RETURN MINUS([1])", err("MINUS requires at least 2 arguments")),
        ("RETURN MINUS('x', [1])", err("MINUS: first argument must be an array")),
        ("RETURN DIFFERENCE([1, 2, 3], [2])", ok(json!([1, 3]))),
        ("RETURN REMOVE_VALUE([1])", err("REMOVE_VALUE requires 2-3 arguments")),
        ("RETURN REMOVE_VALUE(null, 1)", ok(json!(null))),
        ("RETURN REMOVE_VALUE([1, 1], 1, 'x')", err("REMOVE_VALUE: limit must be an integer")),
        ("RETURN REMOVE_VALUE([1, 2, 1, 1], 1, 2)", ok(json!([2, 1]))),
        ("RETURN REMOVE_VALUES(null, [1])", ok(json!(null))),
        ("RETURN REMOVE_VALUES([1, 2, 3], [1, 3])", ok(json!([2]))),
        ("RETURN REMOVE_NTH(null, 1)", ok(json!(null))),
        ("RETURN REMOVE_NTH([1], 'a')", err("REMOVE_NTH: position must be an integer")),
        ("RETURN [REMOVE_NTH([1, 2, 3], -1), REMOVE_NTH([1, 2], 7)]", ok(json!([[1, 2], [1, 2]]))),
        ("RETURN REPLACE_NTH([1], 0)", err("REPLACE_NTH requires 3-4 arguments")),
        ("RETURN REPLACE_NTH(null, 0, 1)", ok(json!(null))),
        ("RETURN REPLACE_NTH([1], 'a', 1)", err("REPLACE_NTH: position must be an integer")),
        ("RETURN [REPLACE_NTH([1, 2], 0, 9), REPLACE_NTH([1], 3, 9, 0), REPLACE_NTH([1], 2, 9)]", ok(json!([[9, 2], [1, 0, 0, 9], [1, null, 9]]))),
        ("RETURN JACCARD(null, [1])", ok(json!(null))),
        ("RETURN [JACCARD([], []), JACCARD([1, 2], [2, 3])]", ok(json!([1.0, 0.3333333333333333]))),
        ("RETURN INTERLEAVE()", err("INTERLEAVE requires at least 1 array argument")),
        ("RETURN INTERLEAVE([1], 'x')", err("INTERLEAVE")),
        ("RETURN INTERLEAVE([1, 2, 3], ['a'])", ok(json!([1, "a", 2, 3]))),
        ("RETURN DISTINCT_BY([1])", err("DISTINCT_BY requires 2 arguments")),
        ("RETURN DISTINCT_BY(null, 'a')", ok(json!(null))),
        ("RETURN DISTINCT_BY([{a: 1}], 5)", err("DISTINCT_BY: second argument must be an attribute path or a lambda")),
        ("RETURN DISTINCT_BY([{a: 1, b: 1}, {a: 1, b: 2}, {b: 3}, {b: 4}], 'a')[*].b", ok(json!([1, 3]))),
        ("RETURN KEY_BY([{a: 1}], 5)", err("KEY_BY: second argument must be an attribute path or a lambda")),
        ("RETURN KEY_BY(null, 'a')", ok(json!(null))),
        ("RETURN COUNT_BY([{a: 'x'}, {a: 'x'}, {a: 'y'}], 'a')", ok(json!({"x": 2, "y": 1}))),
        ("RETURN MODE(null)", ok(json!(null))),
        ("RETURN [MODE([1, 2, 2, 3]), MODE([])]", ok(json!([2, null]))),
        ("RETURN SLIDING_WINDOW([1])", err("SLIDING_WINDOW requires 2-3 arguments")),
        ("RETURN SLIDING_WINDOW(null, 2)", ok(json!(null))),
        ("RETURN SLIDING_WINDOW(1..100000, 50000, 1)", err("would hold more than")),
        ("RETURN [SLIDING_WINDOW([1, 2, 3], 2), SLIDING_WINDOW([1, 2, 3, 4], 2, 2), SLIDING_WINDOW([1, 2, 3], 2, null)]", ok(json!([[[1, 2], [2, 3]], [[1, 2], [3, 4]], [[1, 2], [2, 3]]]))),
        ("RETURN SUM_BY([1])", err("SUM_BY requires 2 arguments")),
        ("RETURN PARTITION(null, 'a')", ok(json!(null))),
        ("RETURN SUM_BY([{a: 1}], 5)", err("SUM_BY: second argument must be an attribute path or a lambda")),
        ("RETURN [SUM_BY([{a: 1}, {a: 2}, {b: 3}], 'a'), PARTITION([{a: true}, {a: false}, {}], 'a')]", ok(json!([3, {"pass": [{"a": true}], "fail": [{"a": false}, {}]}]))),
        ("RETURN TOP_K([1])", err("TOP_K requires 2-4 arguments")),
        ("RETURN TOP_K(null, 1)", ok(json!(null))),
        ("RETURN TOP_K([1], 1, 5)", err("TOP_K: the key is an attribute path or a lambda")),
        ("RETURN TOP_K([1], -1)", err("TOP_K: k must be an integer >= 0")),
        ("RETURN TOP_K([1], 1, null, 'sideways')", err("the order is \"desc\" or \"asc\", not")),
        ("RETURN [TOP_K([3, 1, 2], 2), TOP_K([3, 1, 2], 2, null, 'asc'), TOP_K([{n: 1}, {n: 5}], 1, 'n'), TOP_K([1, 2], 0)]", ok(json!([[3, 2], [1, 2], [{"n": 5}], []]))),
        ("RETURN PAIRWISE(null)", ok(json!(null))),
        ("RETURN PAIRWISE([1, 2, 3])", ok(json!([[1, 2], [2, 3]]))),
        ("RETURN TRANSPOSE(null)", ok(json!(null))),
        ("RETURN TRANSPOSE([[1, 2], [3]])", ok(json!([[1, 3], [2, null]]))),
        ("RETURN SHUFFLE(null)", ok(json!(null))),
        ("RETURN SORTED(SHUFFLE([3, 1, 2]))", ok(json!([1, 2, 3]))),
        ("RETURN MIN_BY(null, 'a')", ok(json!(null))),
        ("RETURN [MIN_BY([{a: 2}, {a: 1}], 'a'), MAX_BY([{a: 2}, {a: 1}], 'a')]", ok(json!([{"a": 1}, {"a": 2}]))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn object_and_misc_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("FOR d IN [{a:{b:2},k:'a'}] RETURN [GET(d, CONCAT(d.k,'.b'),9), HAS(d,d.k), KEEP(d,d.k), UNSET(d,d.k)]", ok(json!([2,true,{"a":{"b":2}},{"k":"a"}]))),
        ("LET d = {a:{b:1}} RETURN [DEEP_MERGE(d,{a:{c:2}}), GET(d,'a.c',7), d]", ok(json!([{"a":{"b":1,"c":2}},7,{"a":{"b":1}}]))),
        ("FOR d IN [{v:[3,4]}] RETURN [VECTOR_DISTANCE(d.v,[0,0],'l2'),VECTOR_SIMILARITY(d.v,d.v)]", ok(json!([5,1]))),
        ("FOR d IN [{a:1}] RETURN GET(d,'a',ASSERT(false,'evaluated default'))", err("evaluated default")),
        // The lazy forms are evaluated before the call; APPLY and CALL reach
        // the eager ones with evaluated arguments.
        ("RETURN [CALL('COALESCE', null, 2), CALL('NOT_NULL', null, null)]", ok(json!([2, null]))),
        ("RETURN NULLIF(1)", err("NULLIF requires 2 arguments")),
        ("RETURN [NULLIF(1, 1), NULLIF(1, 2)]", ok(json!([null, 1]))),
        ("RETURN ASSERT()", err("ASSERT requires at least 1 argument")),
        ("RETURN ASSERT(1, 'one')", ok(json!(true))),
        ("RETURN ASSERT(null, 'never null')", err("never null")),
        ("RETURN TO_ARRAY(null)", ok(json!([]))),
        ("RETURN CALL('IF', 1, 2)", err("IF requires 3 arguments")),
        ("RETURN [CALL('IF', true, 1, 2), CALL('IF', null, 1, 2), CALL('IF', 'x', 1, 2)]", ok(json!([1, 2, 1]))),
        ("RETURN KEYS()", err("KEYS requires 1-3 arguments")),
        ("RETURN KEYS(null)", ok(json!(null))),
        ("RETURN KEYS([{b: 1, _a: 2}, 5, {c: 3}], true, true)", ok(json!(["b", "c"]))),
        ("RETURN ATTRIBUTES({b: 1}, 'yes')", err("ATTRIBUTES: removeInternal must be a boolean")),
        ("RETURN ATTRIBUTES(5)", err("ATTRIBUTES: argument must be an object or array of objects")),
        ("RETURN VALUES()", err("VALUES requires 1-2 arguments")),
        ("RETURN VALUES(null)", ok(json!(null))),
        ("RETURN VALUES([{a: 1, _k: 2}, 5, {b: 3}], true)", ok(json!([1, 3]))),
        ("RETURN VALUES(5)", err("VALUES: argument must be an object or array of objects")),
        ("RETURN KEEP({a: 1})", err("KEEP requires at least 2 arguments")),
        ("RETURN KEEP(null, 'a')", ok(json!(null))),
        ("RETURN KEEP(5, 'a')", err("KEEP: first argument must be an object")),
        ("RETURN KEEP({a: 1, b: 2}, ['a', 'zz'])", ok(json!({"a": 1}))),
        ("RETURN UNSET({a: 1})", err("UNSET requires at least 2 arguments")),
        ("RETURN UNSET(null, 'a')", ok(json!(null))),
        ("RETURN UNSET(5, 'a')", err("UNSET: first argument must be an object")),
        ("RETURN UNSET({a: 1}, 5)", err("attribute names must be strings or arrays of strings")),
        ("RETURN REDACT({a: 1})", err("REDACT requires 2 arguments")),
        ("RETURN REDACT({a: 1}, 5)", err("REDACT: keys must be an array or string")),
        ("RETURN REDACT([{a: 1, b: 2}, {a: {a: 3}}], 'a')", ok(json!([{"b": 2}, {}]))),
        ("RETURN [PARSE_IDENTIFIER('c/k'), PARSE_IDENTIFIER('plain'), PARSE_IDENTIFIER(5)]", ok(json!([{"collection": "c", "key": "k"}, {"collection": null, "key": "plain"}, null]))),
        ("RETURN [PARSE_COLLECTION({_id: 'c/k'}), PARSE_COLLECTION(5), PARSE_KEY('c/k'), PARSE_KEY(5)]", ok(json!(["c", null, "k", null]))),
        ("RETURN UNSET_RECURSIVE({a: 1})", err("UNSET_RECURSIVE requires object, keys")),
        ("RETURN UNSET_RECURSIVE({a: 1, b: {a: 2, c: 3}}, ['a'])", ok(json!({"b": {"c": 3}}))),
        ("RETURN KEEP_RECURSIVE({a: 1})", err("KEEP_RECURSIVE requires object, keys")),
        ("RETURN [KEEP_RECURSIVE([{a: 1}], 'a'), KEEP_RECURSIVE([{b: 1}], 'a'), KEEP_RECURSIVE(5, 'a')]", ok(json!([[{"a": 1}], [], 5]))),
        ("RETURN GET({a: 1})", err("GET requires 2-3 arguments")),
        ("RETURN [GET(null, 'a', 'd'), GET(null, 'a')]", ok(json!(["d", null]))),
        ("RETURN GET({a: 1}, 5)", err("GET: path must be a string")),
        ("RETURN [GET({a: [10, 20]}, 'a.1'), GET({a: [10]}, 'a.x', 'd'), GET({a: 'x'}, 'a.b', 'd')]", ok(json!([20, "d", "d"]))),
        ("RETURN [SET_PATH({a: [1, 2]}, 'a.1', 9), SET_PATH({}, ['a', 'b'], 1)]", ok(json!([{"a": [1, 9]}, {"a": {"b": 1}}]))),
        ("RETURN SET_PATH({}, 5, 1)", err("SET_PATH: path must be a string or an array")),
        ("RETURN [UNSET_PATH({a: [1, 2]}, 'a.0'), UNSET_PATH({a: 1}, 'a.b.c'), UNSET_PATH({a: [1]}, 'a.7')]", ok(json!([{"a": [2]}, {"a": 1}, {"a": [1]}]))),
        ("RETURN MERGE_RECURSIVE()", err("MERGE_RECURSIVE requires at least 1 argument")),
        ("RETURN DEEP_MERGE({a: {b: 1}}, null, {a: {c: 2}})", ok(json!({"a": {"b": 1, "c": 2}}))),
        ("RETURN DEEP_MERGE({a: 1}, 5)", err("DEEP_MERGE: all arguments must be objects")),
        ("RETURN ENTRIES(null)", ok(json!(null))),
        ("RETURN ENTRIES(5)", err("ENTRIES: argument must be an object")),
        ("RETURN FROM_ENTRIES(null)", ok(json!(null))),
        ("RETURN FROM_ENTRIES(5)", err("FROM_ENTRIES: argument must be an array of pairs")),
        ("RETURN FROM_ENTRIES([5])", err("FROM_ENTRIES: each item must be [key, value]")),
        ("RETURN FROM_ENTRIES([[1, 2]])", err("FROM_ENTRIES: key must be a string")),
        ("RETURN HAS({a: 1})", err("HAS requires 2 arguments")),
        ("RETURN [HAS([{a: 1}, 5], 'a'), HAS(5, 'a'), HAS({a: {b: [1]}}, 'a.b.0'), HAS({a: [1]}, ['a', '3']), HAS({a: 1}, 'a.b')]", ok(json!([true, false, true, false, false]))),
        ("RETURN HAS({a: 1}, 5)", err("HAS: second argument must be a key")),
        ("RETURN MATCHES({a: 1})", err("MATCHES requires 2-3 arguments")),
        ("RETURN MATCHES({a: 1}, 5)", err("MATCHES: examples must be an object or an array of objects")),
        ("RETURN MATCHES({a: 1}, {a: 1}, 'x')", err("MATCHES: returnIndex must be a boolean")),
        ("RETURN [MATCHES({a: 1}, [5, {a: 1}], true), MATCHES(5, {a: 1}), MATCHES({a: [1, {b: 2}]}, {a: [1, {b: 2}]})]", ok(json!([1, false, true]))),
        ("RETURN TRANSLATE(1)", err("TRANSLATE requires 2-3 arguments")),
        ("RETURN [TRANSLATE('a', null), TRANSLATE('a', null, 'd'), TRANSLATE(1, {'1': 'one'})]", ok(json!(["a", "d", "one"]))),
        ("RETURN TRANSLATE('a', 5)", err("TRANSLATE: lookup must be an object")),
        ("RETURN VALUE({a: 1}, 'a')", err("VALUE: path must be an array of attribute names and indexes")),
        ("RETURN VALUE({a: 1}, [true])", err("VALUE: path elements must be strings or numbers")),
        ("RETURN [VALUE({a: [1, 2]}, ['a', -1]), VALUE(5, ['a']), VALUE({a: 1}, ['b'])]", ok(json!([2, null, null]))),
        // HASH is stable for equal values and tells types apart.
        ("RETURN HASH(null) == HASH(null) AND HASH(true) != HASH(false) AND HASH('1') != HASH(1) AND HASH(1.5) != HASH(1) AND HASH(-1) != HASH(1) AND HASH([1]) != HASH({a: 1})", ok(json!(true))),
        ("RETURN DIFF(5, {})", err("DIFF: the first argument must be an object or null")),
        ("RETURN DIFF({a: 1, b: 1}, null)", ok(json!({"a": {"old": 1, "new": null}, "b": {"old": 1, "new": null}}))),
        ("RETURN PARSE_URL(5)", ok(json!(null))),
        ("RETURN QUERY_STRING(null)", ok(json!(null))),
        ("RETURN QUERY_STRING(5)", err("QUERY_STRING: argument must be an object")),
        ("RETURN [TYPENAME(null), TYPENAME(true), TYPENAME([]), TYPENAME({})]", ok(json!(["null", "bool", "array", "object"]))),
        ("RETURN RANGE()", err("RANGE requires 1-3 arguments")),
        ("RETURN RANGE('a')", err("RANGE: arguments must be numbers")),
        ("RETURN [RANGE(3), RANGE(3, 1), RANGE(0, 1, 0.5)]", ok(json!([[0, 1, 2, 3], [3, 2, 1], [0, 0.5, 1]]))),
        ("RETURN [TO_STRING([1]), TO_STRING({a: 1}), TO_STRING(1e20), TO_NUMBER('1.5'), TO_NUMBER(' x '), TO_NUMBER([7]), TO_NUMBER({})]", ok(json!(["[1]", "{\"a\":1}", "1e+20", 1.5, 0, 7, 0]))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// Each string function refuses a wrong argument count by name, and
/// answers null for a null text.
#[test]
fn string_functions_check_their_arity_and_pass_null_through() {
    let (engine, _tmp) = engine();
    // (function, a call with too few or too many arguments, the rest of a
    // call whose first argument is null)
    let table: &[(&str, &str, &str)] = &[
        ("UPPER", "'a', 'b'", ""),
        ("LOWER", "'a', 'b'", ""),
        ("TRIM", "", ""),
        ("LTRIM", "", ""),
        ("RTRIM", "'a', 'b', 'c'", ", 'x'"),
        ("CONTAINS", "'a'", ", 'a'"),
        ("STARTS_WITH", "'a'", ", 'a'"),
        ("ENDS_WITH", "'a'", ", 'a'"),
        ("SUBSTRING", "'a'", ", 1"),
        ("SUBSTRING_BYTES", "'a'", ", 1"),
        ("REPLACE", "'a'", ", 'a', 'b'"),
        ("LEFT", "'a'", ", 1"),
        ("RIGHT", "'a'", ", 1"),
        ("CHAR_LENGTH", "", ""),
        ("FIND_FIRST", "'a'", ", 'a'"),
        ("LIKE", "'a'", ", 'a'"),
        ("REGEX_TEST", "'a'", ", 'a'"),
        ("REGEX_REPLACE", "'a', 'b'", ", 'a', 'b'"),
        ("REGEX_MATCHES", "'a'", ", 'a'"),
        ("REGEX_EXTRACT", "'a'", ", 'a'"),
        ("REGEX_SPLIT", "'a'", ", 'a'"),
        ("REPEAT", "'a'", ", 2"),
        ("PAD_LEFT", "'a'", ", 3"),
        ("PAD_RIGHT", "'a'", ", 3"),
        ("CAPITALIZE", "", ""),
        ("TITLE_CASE", "", ""),
        ("WORD_COUNT", "", ""),
        ("TRUNCATE_TEXT", "'a'", ", 3"),
        ("MASK", "", ""),
        ("RANDOM_TOKEN", "", ""),
        ("ENCODE_URI", "", ""),
        ("DECODE_URI", "", ""),
        ("IPV4_TO_NUMBER", "", ""),
        ("IPV4_FROM_NUMBER", "", ""),
        ("NGRAM_POSITIONAL_SIMILARITY", "'a'", ", 'a', 2"),
        ("UNACCENT", "", ""),
        ("SPLIT_PART", "'a'", ", ',', 1"),
        ("HUMAN_BYTES", "", ""),
        ("NUMBER_FORMAT", "", ""),
        ("SPLIT", "'a'", ", ','"),
        ("SUBSTITUTE", "'a'", ", 'a', 'b'"),
        ("PHRASE", "'a'", ", 'a'"),
        ("BOOST", "'a'", ", 2"),
    ];
    let mut rows: Vec<(String, Expect)> = Vec::new();
    for (f, bad, rest) in table {
        rows.push((format!("RETURN {f}({bad})"), err(&format!("{f} requires"))));
        if !matches!(
            *f,
            "PHRASE"
                | "BOOST"
                | "IPV4_FROM_NUMBER"
                | "HUMAN_BYTES"
                | "NUMBER_FORMAT"
                | "IPV4_TO_NUMBER"
                | "UNACCENT"
                | "SPLIT_PART"
                | "NGRAM_POSITIONAL_SIMILARITY"
                | "MASK"
                | "RANDOM_TOKEN"
        ) {
            rows.push((format!("RETURN {f}(null{rest})"), ok(json!(null))));
        }
    }
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn string_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN [TRIM('  a  ', 1), TRIM('  a  ', 2), TRIM(' a ', 0), TRIM('xxaxx', 'x'), TRIM(' a ', null), TRIM(' a ', true)]", ok(json!(["a  ", "  a", "a", "a", null, "a"]))),
        ("RETURN [LTRIM('xxa', 'x'), RTRIM('axx', 'x')]", ok(json!(["a", "a"]))),
        ("RETURN [JOIN(), JOIN(null), JOIN([1, 'a', null], '-'), JOIN([1, 2])]", ok(json!(["", null, "1-a-", "1,2"]))),
        ("RETURN JOIN(5)", err("JOIN requires an array as first argument")),
        ("RETURN [CONCAT_WS(), CONCAT_WS(null, 'a'), CONCAT_WS('-', 'a', null, ['b', 'c'])]", ok(json!(["", null, "a-b-c"]))),
        ("RETURN [CAPITALIZE(''), CAPITALIZE('abc'), CAPITALIZE('élan'), TITLE_CASE('hello big world')]", ok(json!(["", "Abc", "Élan", "Hello Big World"]))),
        ("RETURN CAPITALIZE(5)", err("CAPITALIZE requires a string argument")),
        ("RETURN TITLE_CASE(5)", err("TITLE_CASE requires a string argument")),
        ("RETURN RANDOM_TOKEN(100000000)", err("RANDOM_TOKEN: n must be <=")),
        ("RETURN [LENGTH(RANDOM_TOKEN(12)), RANDOM_TOKEN(null)]", ok(json!([12, null]))),
        ("RETURN ENCODE_URI(5)", err("ENCODE_URI requires a string argument")),
        ("RETURN DECODE_URI(5)", err("DECODE_URI requires a string argument")),
        ("RETURN [ENCODE_URI('a b/é'), DECODE_URI('a%20b')]", ok(json!(["a%20b%2F%C3%A9", "a b"]))),
        ("RETURN REGEX_EXTRACT('ab', '(a)', -1)", err("the group must be a number from 0 or a name")),
        ("RETURN REGEX_EXTRACT('ab', '(a)', true)", err("the group must be a number from 0 or a name")),
        ("RETURN [REGEX_EXTRACT('ab', '(a)(b)', 2), REGEX_EXTRACT('ab', '(?P<x>b)', 'x')]", ok(json!(["b", "b"]))),
        ("RETURN [REGEX_SPLIT('a,b,c', ',', 2), REGEX_SPLIT('a,b', ',', 0)]", ok(json!([["a", "b,c"], ["a", "b"]]))),
        ("RETURN [PHRASE('the quick brown fox', ['quick', 'brown']), PHRASE('the quick fox', 5), PHRASE(5, 'quick')]", ok(json!([true, true, false]))),
        ("RETURN [BOOST(true, 2), BOOST(false, 2), BOOST(3, 2), BOOST('x', 2), BOOST(1, 'x')]", ok(json!([2.0, 0.0, 6.0, 0.0, 1.0]))),
        ("RETURN [PAD_LEFT('a', 3, ''), PAD_LEFT('abc', 2), PAD_RIGHT('a', 3, 'xy'), LPAD('a', 3), RPAD('é', 2, 'é')]", ok(json!(["a", "abc", "axy", "  a", "éé"]))),
        ("RETURN PAD_LEFT('a', 2000000, 'x')", err("PAD: result would exceed 1 MiB")),
        ("RETURN [FIND_FIRST('abc', 'b', 10), FIND_LAST('abc', '', 1), FIND_FIRST('abc', 'b', 2, 1), FIND_FIRST('abc', '', 1), FIND_LAST('abcb', 'b', -3)]", ok(json!([-1, 3, -1, 1, 3]))),
        ("RETURN [SUBSTRING('abc', -10), SUBSTRING('abc', 5), SUBSTRING('abc', 1, -1), SUBSTRING('héllo', -10, 2), SUBSTRING('héllo', 9), SUBSTRING('héllo', 1, -2), SUBSTRING('héllo', -2)]", ok(json!(["abc", "", "", "hé", "", "", "lo"]))),
        ("RETURN [SUBSTRING_BYTES('héllo', 1, 1), SUBSTRING_BYTES('abc', -2), SUBSTRING_BYTES('abc', 1, -1)]", ok(json!([null, "bc", ""]))),
        ("RETURN [NGRAM_POSITIONAL_SIMILARITY('', '', 3), NGRAM_POSITIONAL_SIMILARITY('a', 'a', 3), NGRAM_POSITIONAL_SIMILARITY('a', 'b', 3)]", ok(json!([1.0, 1.0, 0.0]))),
        ("RETURN HUMAN_BYTES(1024, 'yes')", err("HUMAN_BYTES: binary must be a boolean")),
        ("RETURN HUMAN_BYTES(1024, true, 9)", err("HUMAN_BYTES: decimals must be an integer from 0 to 6")),
        ("RETURN NUMBER_FORMAT(1234.5, 1, {thousands: 5})", err("NUMBER_FORMAT: 'thousands' must be a string")),
        ("RETURN NUMBER_FORMAT(1234.5, 1, 5)", err("NUMBER_FORMAT: third argument must be a locale string or an object")),
        ("RETURN NUMBER_FORMAT(1234.5, 1, 'en')", ok(json!("1,234.5"))),
        ("RETURN SUBSTITUTE('a', {a: 'b'}, 1, 2)", err("SUBSTITUTE requires 2-3 with a mapping object")),
        ("RETURN [SPLIT('', ','), SPLIT('abc', []), SPLIT('a,b,c', ',', 2)]", ok(json!([[""], ["a", "b", "c"], ["a", "b"]]))),
        ("RETURN [IPV4_FROM_NUMBER(3232235777.0), IPV4_FROM_NUMBER('x')]", ok(json!(["192.168.1.1", null]))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn date_functions_check_their_arity_and_pass_null_through() {
    let (engine, _tmp) = engine();
    // (function, a call with a wrong argument count, the rest of a call
    // whose first argument is null — None when null is not passed through)
    let table: &[(&str, &str, Option<&str>)] = &[
        ("DATE_YEAR", "", None),
        ("DATE_LEAPYEAR", "", Some("")),
        ("DATE_ISO8601", "", Some("")),
        ("DATE_TIMESTAMP", "", Some("")),
        ("DATE_FORMAT", "1", Some(", '%Y'")),
        ("DATE_TIMEZONE", "1", None),
        ("DATE_TIMEZONES", "1", None),
        ("DATE_ADD", "1", None),
        ("DATE_SUBTRACT", "1, 2, 3, 4, 5", None),
        ("DATE_END_OF", "1", None),
        ("DATE_SERIES", "1", Some(", 1, 'day'")),
        ("DATE_TRUNC", "1", Some(", 'day'")),
        ("DATE_ROUND", "1", Some(", 1, 'day'")),
        ("DATE_COMPARE", "1", Some(", 1, 'year'")),
        ("DATE_DIFF", "1", Some(", 1, 'day'")),
        ("DATE_UTCTOLOCAL", "1", Some(", 'UTC'")),
        ("DATE_LOCALTOUTC", "1", Some(", 'UTC'")),
        ("TIME_BUCKET", "1", None),
        ("HUMAN_TIME", "", Some("")),
        ("DATE_PARSE", "1", None),
        ("DATE_OVERLAPS", "1", None),
        ("DATE_BUSINESS_DAYS", "1", Some(", '2024-01-10'")),
        ("DATE_ADD_BUSINESS_DAYS", "1", Some(", 2")),
        ("DATE_AGE", "", Some("")),
        ("DURATION", "", None),
    ];
    let mut rows: Vec<(String, Expect)> = Vec::new();
    for (f, bad, null_rest) in table {
        rows.push((format!("RETURN {f}({bad})"), err(&format!("{f} requires"))));
        if let Some(rest) = null_rest {
            rows.push((format!("RETURN {f}(null{rest})"), ok(json!(null))));
        }
    }
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn date_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN [DATE_MILLISECOND('2024-05-17T10:11:12.345Z'), DATE_ISOWEEKYEAR('2021-01-01T00:00:00Z')]", ok(json!([345, 2020]))),
        ("RETURN DATE_FORMAT(0, 5)", err("DATE_FORMAT: format must be a string")),
        ("RETURN DATE_ADD(0, true, 'day')", err("DATE_ADD: amount must be a number")),
        ("RETURN DATE_ADD(0, 'x', 'day')", err("'x' is not an ISO 8601 duration")),
        ("RETURN DATE_ADD(0, 1, 5)", err("unit must be a string")),
        ("RETURN DATE_ADD('2024-01-31T00:00:00Z', 1, 'month')", ok(json!("2024-02-29T00:00:00.000Z"))),
        ("RETURN DATE_ADD('2024-01-01T00:00:00Z', 'P1W')", ok(json!("2024-01-08T00:00:00.000Z"))),
        ("RETURN [DATE_TRUNC('2024-05-17T10:11:12Z', 'minute'), DATE_TRUNC('2024-05-17T10:11:12Z', 'hour'), DATE_TRUNC('2024-05-17T10:11:12Z', 'second')]", ok(json!(["2024-05-17T10:11:00.000Z", "2024-05-17T10:00:00.000Z", "2024-05-17T10:11:12.000Z"]))),
        ("RETURN DATE_ROUND(0, 0, 'day')", err("DATE_ROUND: amount must be a positive integer")),
        // Down to the step, as AQL.
        ("RETURN DATE_ROUND('2024-05-17T10:11:12Z', 15, 'minutes')", ok(json!("2024-05-17T10:00:00.000Z"))),
        ("RETURN DATE_ROUND(0, 1, 'month')", err("DATE_ROUND: unit must be one of d, h, i, s, f")),
        ("RETURN DATE_ROUND('2024-05-17T10:11:12Z', 'hour')", ok(json!("2024-05-17T10:00:00.000Z"))),
        ("RETURN [DATE_DIFF('2024-01-01T00:00:00Z', '2024-01-15T00:00:00Z', 'week'), DATE_DIFF('2024-01-01T00:00:00Z', '2024-01-01T01:30:00Z', 'minute'), DATE_DIFF('2024-01-01T00:00:00Z', '2024-01-02T00:00:00Z')]", ok(json!([2, 90, 1]))),
        ("RETURN [DURATION('1w'), DURATION('P1D')]", ok(json!([604800000, 86400000]))),
        ("RETURN [DATE_COMPARE('2024-05-17T10:11:12Z', '2024-05-17T10:59:00Z', 'year', 'hour'), DATE_COMPARE('2024-05-17T10:11:12Z', '2024-05-17T10:59:00Z', 'minutes')]", ok(json!([true, false]))),
        ("RETURN DATE_UTCTOLOCAL(0, 'Not/AZone')", err("Not/AZone")),
        ("RETURN DATE_LOCALTOUTC('2024-01-01T00:00:00', 'Europe/Paris')", ok(json!("2023-12-31T23:00:00.000Z"))),
        ("RETURN TIME_BUCKET(0, 5)", err("TIME_BUCKET: interval must be a string")),
        ("RETURN TIME_BUCKET('2024-05-17T10:11:12Z', '15m')", ok(json!("2024-05-17T10:00:00.000Z"))),
        ("RETURN DATE_PARSE('2024', 5)", err("DATE_PARSE: format must be a string or a non-empty array of strings")),
        ("RETURN DATE_PARSE('2024', ['%Y', 5])", err("DATE_PARSE: formats must be strings")),
        ("RETURN DATE_PARSE('nope', ['%Y-%m-%d', '%d/%m/%Y'])", err("any of the 2 formats")),
        // A number under 10^10 is seconds since the epoch, a larger one milliseconds.
        ("RETURN [HUMAN_TIME('2024-01-01T00:00:00Z', '2024-01-01T01:00:00Z'), HUMAN_TIME('2024-01-01T00:00:00Z', '2024-02-10T00:00:00Z'), HUMAN_TIME('2024-01-01T00:00:00Z', '2026-03-01T00:00:00Z'), HUMAN_TIME('2024-01-02T00:00:00Z', '2024-01-01T00:00:00Z')]", ok(json!(["1 hour ago", "1 month ago", "2 years ago", "in 1 day"]))),
        ("RETURN DATE_OVERLAPS('2024-01-01', '2024-01-05', '2024-01-03', '2024-01-10')", ok(json!(true))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn graph_rag_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        // NEIGHBORS
        ("RETURN NEIGHBORS('links')", err("NEIGHBORS requires 2-3 arguments")),
        ("RETURN NEIGHBORS(1, [])", err("NEIGHBORS: edge_collection must be a string")),
        ("RETURN NEIGHBORS('links', 5)", err("NEIGHBORS: seeds must be an array")),
        ("RETURN NEIGHBORS('links', [5])", err("each seed must be a string or an object")),
        ("RETURN NEIGHBORS('links', [{score: 1}])", err("seed object requires an 'id' or '_id' string")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], 5)", err("NEIGHBORS")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {seedLimit: 1})", err("seedLimit")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {hops: 'x'})", err("option 'hops' must be a non-negative integer")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {include_seeds: 1})", err("option 'include_seeds' must be a boolean")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {direction: 5})", err("option 'direction' must be a string")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {direction: 'up'})", err("unknown direction 'up'")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {decay: 2})", err("decay must be in (0, 1]")),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {combine: 'avg'})", err("unknown combine 'avg'")),
        ("RETURN NEIGHBORS('links', [], {})", ok(json!([]))),
        // Seeds come back first, with their own score, unless include_seeds is false.
        ("RETURN NEIGHBORS('links', ['vecs/x'], {hops: 2})[*].id", ok(json!(["vecs/x", "vecs/y", "vecs/z"]))),
        ("RETURN NEIGHBORS('links', ['vecs/x'], {hops: 2, include_seeds: false})[*].id", ok(json!(["vecs/y", "vecs/z"]))),
        ("RETURN NEIGHBORS('links', ['x'], {seed_collection: 'vecs', hops: 1, include_seeds: true})[*].id", ok(json!(["vecs/x", "vecs/y"]))),
        ("RETURN NEIGHBORS('links', [{_id: 'vecs/z', score: 2}], {direction: 'in', hops: 2, combine: 'sum', max_frontier: 10, limit: 1})[*].id", ok(json!(["vecs/z"]))),
        ("RETURN NEIGHBORS('links', ['vecs/y'], {direction: 'any', hops: 1})[*].id", ok(json!(["vecs/y", "vecs/x", "vecs/z"]))),
        ("RETURN NEIGHBORS('links', ['nocollection'], {hops: 1})", ok(json!([]))),
        // GRAPH_RAG
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links')", err("GRAPH_RAG requires 4-5 arguments")),
        ("RETURN GRAPH_RAG(1, 'vi', 'links', [1, 0, 0])", err("GRAPH_RAG: seed_collection must be a string")),
        ("RETURN GRAPH_RAG('vecs', 1, 'links', [1, 0, 0])", err("GRAPH_RAG: vector_index must be a string")),
        ("RETURN GRAPH_RAG('vecs', 'vi', 1, [1, 0, 0])", err("GRAPH_RAG: edge_collection must be a string")),
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links', [1, 0, 0], {seed_mode: 'magic'})", err("unknown seed_mode 'magic'")),
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links', [1, 0, 0], {seed_mode: 'hybrid'})", err("seed_mode 'hybrid' requires options.fulltext_field")),
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links', [1, 0, 0], {seed_mode: 'hybrid', fulltext_field: 'text'})", err("seed_mode 'hybrid' requires options.text_query")),
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links', [1, 0, 0], {seed_mode: 'hybrid', fulltext_field: 'text', text_query: 'apple', fusion: 'nope'})", err("nope")),
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links', [1, 0, 0], {seed_mode: 'hybrid', fulltext_field: 'text', text_query: 'apple', fusion: 'rrf', vector_weight: 0.7, text_weight: 0.3, seed_limit: 1, hops: 1, include_seeds: true})[*].id", ok(json!(["vecs/x", "vecs/y"]))),
        ("RETURN GRAPH_RAG('vecs', 'vi', 'links', [1, 0, 0], {seed_limit: 1, ef: 16, hops: 1})[*].id", ok(json!(["vecs/x", "vecs/y"]))),
        // COMMUNITY_SEARCH
        ("RETURN COMMUNITY_SEARCH()", err("COMMUNITY_SEARCH requires 1-2 arguments")),
        ("RETURN COMMUNITY_SEARCH(5)", err("COMMUNITY_SEARCH: query_text must be a string")),
        ("RETURN COMMUNITY_SEARCH('x', {limit: 'x'})", err("option 'limit' must be a non-negative integer")),
        // PAGERANK, DEGREE_CENTRALITY
        ("RETURN PAGERANK()", err("PAGERANK requires 1-2 args")),
        ("RETURN PAGERANK(5)", err("PAGERANK: edge_collection must be string")),
        ("RETURN PAGERANK('links', {damping: 2})", err("damping must be in (0, 1]")),
        ("RETURN PAGERANK('links', {iterations: 0})", err("iterations must be between 1 and 1000")),
        ("RETURN LENGTH(PAGERANK('links', {limit: 1}))", ok(json!(1))),
        ("RETURN DEGREE_CENTRALITY()", err("DEGREE_CENTRALITY(edge_collection) required")),
        ("RETURN DEGREE_CENTRALITY(5)", err("DEGREE_CENTRALITY: edge_collection must be string")),
        // Ties in node order.
        ("RETURN DEGREE_CENTRALITY('links')[*].node", ok(json!(["vecs/x", "vecs/y", "vecs/gone", "vecs/z"]))),
        // RERANK
        ("RETURN RERANK('q')", err("RERANK requires 2-3 args")),
        ("RETURN RERANK(5, [])", err("RERANK: query must be a string")),
        ("RETURN RERANK('q', 5)", err("RERANK: docs must be an array")),
        ("RETURN RERANK('q', [])", ok(json!([]))),
        ("RETURN RERANK('q', ['a'], {mode: 'psychic'})", err("unknown mode 'psychic'")),
        ("RETURN RERANK('q', ['a'], {colour: 1})", err("colour")),
        ("RETURN RERANK('green pear', [{t: 'red apple'}, {t: 'green pear'}], {field: 't', limit: 1})", ok(json!([{"t": "green pear"}]))),
        // No LLM provider is configured: the LLM mode falls back to lexical.
        ("RETURN RERANK('green pear', ['red apple', 'green pear'], {mode: 'llm'})", ok(json!(["green pear", "red apple"]))),
        // RAG_PIPELINE
        ("RETURN RAG_PIPELINE('full')", err("RAG_PIPELINE requires 2-3 args")),
        ("RETURN RAG_PIPELINE(5, [1, 0, 0])", err("RAG_PIPELINE: name must be a string")),
        ("RETURN RAG_PIPELINE('full', [1, 0, 0], {k: 1})", err("k")),
        ("RETURN RAG_PIPELINE('missing', [1, 0, 0])", err("pipeline 'missing' not found")),
        ("RETURN RAG_PIPELINE('no_seed', [1, 0, 0])", err("definition missing seed_collection")),
        ("RETURN RAG_PIPELINE('no_index', [1, 0, 0])", err("definition missing vector_index")),
        ("RETURN RAG_PIPELINE('no_edges', [1, 0, 0])", err("definition missing edge_collection")),
        // Reranked by the stored text query, "pear".
        ("RETURN RAG_PIPELINE('full', [1, 0, 0])[*].id", ok(json!(["vecs/y", "vecs/x"]))),
        ("RETURN RAG_PIPELINE('full', [1, 0, 0], {text_query: 'pear', limit: 0})", ok(json!([]))),
        ("RETURN RAG_PIPELINE('llm', [1, 0, 0], {text_query: 'car'})[0].id", ok(json!("vecs/z"))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn math_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN ROUND()", err("ROUND requires 1-3 arguments")),
        ("RETURN ROUND(1.5, 'x')", err("ROUND: decimals must be an integer")),
        ("RETURN ROUND(1.5, 0, 'sideways')", err("ROUND: unknown mode 'sideways'")),
        ("RETURN ROUND(1.5, 0, 5)", err("ROUND: mode must be a string")),
        ("RETURN [ROUND(2.5, 0, 'half_even'), ROUND(1.25, 1, 'half_up'), ROUND(1.21, 1, 'up'), ROUND(1.5, null)]", ok(json!([2, 1.3, 1.3, 2]))),
        ("RETURN HYPOT()", err("HYPOT requires at least 1 argument")),
        ("RETURN [HYPOT(3, 4), HYPOT(3)]", ok(json!([5, 3]))),
        ("RETURN GCD(4)", err("GCD requires at least 2 arguments")),
        ("RETURN LCM(4, 'x')", err("LCM: arguments must be integers")),
        ("RETURN LCM(9223372036854775807, 9223372036854775806)", err("LCM: result overflows")),
        ("RETURN [GCD(12, 18, 27), LCM(4, 6), LCM(0, 6), GCD(4, null)]", ok(json!([3, 12, 0, null]))),
        ("RETURN SQRT(-1)", err("SQRT: argument must be non-negative")),
        ("RETURN POW(2)", err("POW requires 2 arguments")),
        ("RETURN ASIN(2)", err("ASIN: argument must be between -1 and 1")),
        ("RETURN ATAN2(1)", err("ATAN2 requires 2 arguments")),
        ("RETURN [ROUND(E() * 1000), ROUND(ATAN2(1, 1) * 1000), ROUND(ACOS(1))]", ok(json!([2718, 785, 0]))),
        ("RETURN MOD(1)", err("MOD requires 2 arguments")),
        ("RETURN [MOD(null, 2), MOD(7, 3)]", ok(json!([null, 1]))),
        ("RETURN MOD(7, 0)", err("MOD")),
        ("RETURN BIT_NEGATE()", err("BIT_NEGATE requires 1 argument")),
        ("RETURN BIT_NEGATE('x')", err("BIT_NEGATE: argument must be an integer")),
        ("RETURN [BIT_NEGATE(null), BIT_NOT(0), BIT_SHIFT_RIGHT(8, 2), BIT_SHIFT_LEFT(1, 3)]", ok(json!([null, -1, 2, 8]))),
        ("RETURN BIT_AND(1)", err("BIT_AND requires 2 arguments")),
        ("RETURN BIT_OR(1, 'x')", err("BIT_OR: arguments must be integers")),
        ("RETURN [BIT_XOR(null, 1), BIT_AND(6, 3), BIT_OR(4, 1), BIT_XOR(5, 1)]", ok(json!([null, 2, 5, 4]))),
        ("RETURN CLAMP(1, 2)", err("CLAMP requires 3 arguments")),
        ("RETURN [CLAMP(null, 0, 1), CLAMP(5, 0, 3), CLAMP(-1, 0, 3)]", ok(json!([null, 3, 0]))),
        // Two or more numbers: a null makes the answer null, as in SQL arithmetic
        // (GREATEST / LEAST skip nulls).
        ("RETURN [MIN(3, null, 1), MAX(null, null), MAX(2, 7), MIN(3, 1)]", ok(json!([null, null, 7, 1]))),
        ("RETURN [MINIMUM([3, 1]), MAXIMUM([3, 1])]", ok(json!([1, 3]))),
        ("RETURN PRODUCT(null)", ok(json!(null))),
        ("RETURN PRODUCT(5)", err("PRODUCT: argument must be an array")),
        ("RETURN PRODUCT([2, 3, null])", ok(json!(6))),
        ("RETURN RANDOM_INT(1)", err("RANDOM_INT requires 2 arguments")),
        ("RETURN RANDOM_INT(1, 'x')", err("RANDOM_INT: bounds must be integers")),
        ("RETURN RANDOM_INT(4, 4)", ok(json!(4))),
        ("RETURN [PERCENTILE([1, 2, 3, 4], 'x'), PERCENTILE([1, 2, 3, 4], 50, 'interpolation'), QUANTILE([1, 2, 3, 4], 101)]", ok(json!([null, 2.5, null]))),
        ("RETURN PERCENTILES([1])", err("PERCENTILES requires 2-3 arguments")),
        ("RETURN PERCENTILES(null, [50])", ok(json!(null))),
        ("RETURN PERCENTILES([1], 50)", err("PERCENTILES: expects an array of numbers and an array of ranks")),
        ("RETURN PERCENTILES([1], [500])", ok(json!([null]))),
        ("RETURN PERCENTILES([1, 2, 3, 4], [50, 100], 'interpolation')", ok(json!([2.5, 4]))),
        ("RETURN [VARIANCE([1, 2, 3, 4]), VAR_SAMP([1, 2, 3, 4]), STDDEV_POP([2, 2]), VAR_SAMP([1])]", ok(json!([1.25, 1.6666666666666667, 0, null]))),
        ("RETURN [COUNT_DISTINCT([1, 1, 2]), UNIQUE_COUNT([])]", ok(json!([2, 0]))),
        ("RETURN DECAY_GAUSS(1)", err("DECAY_GAUSS")),
        ("RETURN FLOOR('x')", err("FLOOR: argument must be a number")),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn geo_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let square = "[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]";
    let rows: Vec<(String, Expect)> = vec![
        ("RETURN DISTANCE(1, 2, 3)".into(), err("DISTANCE requires 4 arguments")),
        ("RETURN DISTANCE(1, 2, 3, 'x')".into(), err("DISTANCE: lon2 must be a number")),
        ("RETURN [DISTANCE(1, 2, 3, null), DISTANCE(100, 0, 0, 0)]".into(), ok(json!([null, null]))),
        ("RETURN GEO_DISTANCE([0, 0])".into(), err("GEO_DISTANCE requires 2 arguments")),
        ("RETURN GEO_DISTANCE([0, 0], 'x')".into(), err("GEO_DISTANCE: invalid geometry")),
        ("RETURN [GEO_DISTANCE(null, [0, 0]), GEO_DISTANCE([0, 100], [0, 0])]".into(), ok(json!([null, null]))),
        // A polygon is measured from its vertex average.
        (format!("RETURN ROUND(GEO_DISTANCE({square}, [5, 5]))"), ok(json!(0))),
        ("RETURN GEO_EQUALS([0, 0])".into(), err("GEO_EQUALS requires 2 arguments")),
        ("RETURN GEO_EQUALS(null, [0, 0])".into(), ok(json!(null))),
        (format!("RETURN [GEO_EQUALS({square}, {square}), GEO_EQUALS([0, 0], {square}), GEO_EQUALS(GEO_LINESTRING([[0, 0], [1, 1]]), GEO_LINESTRING([[0, 0], [1, 1]])), GEO_EQUALS(GEO_MULTIPOINT([[0, 0]]), GEO_MULTIPOINT([[0, 0], [1, 1]])), GEO_EQUALS(GEO_MULTILINESTRING([[[0, 0], [1, 1]]]), GEO_MULTILINESTRING([[[0, 0], [1, 1]]])), GEO_EQUALS(GEO_MULTIPOLYGON([[{square}]]), GEO_MULTIPOLYGON([[{square}]]))]"), ok(json!([true, false, true, false, true, true]))),
        ("RETURN GEO_WITHIN([0, 0])".into(), err("GEO_WITHIN requires 2 arguments")),
        ("RETURN GEO_WITHIN(null, [0, 0])".into(), ok(json!(null))),
        (format!("RETURN GEO_WITHIN({square}, {square})"), err("GEO_WITHIN: first argument must be a geo point")),
        ("RETURN GEO_WITHIN([1, 1], [[0, 0], [1, 1]])".into(), err("GEO_WITHIN: polygon must have at least 3 points")),
        ("RETURN GEO_WITHIN([1, 1], GEO_LINESTRING([[0, 0], [1, 1]]))".into(), err("GEO_WITHIN: second argument must be a polygon")),
        (format!("RETURN [GEO_WITHIN([5, 5], GEO_MULTIPOLYGON([[{square}]])), GEO_WITHIN([0, 5], {square}), GEO_WITHIN([50, 5], {square})]"), ok(json!([true, true, false]))),
        ("RETURN GEO_POINT(1)".into(), err("GEO_POINT requires lat, lon")),
        ("RETURN GEO_POINT('x', 1)".into(), err("GEO_POINT: lat must be a number")),
        ("RETURN GEO_POINT(1, 'x')".into(), err("GEO_POINT: lon must be a number")),
        ("RETURN GEO_POLYGON()".into(), err("GEO_POLYGON requires coordinates")),
        ("RETURN GEO_POLYGON([[1, 2]])".into(), err("GEO_POLYGON: invalid coordinates for a Polygon")),
        ("RETURN GEO_CONTAINS([0, 0])".into(), err("GEO_CONTAINS requires 2 arguments")),
        ("RETURN [GEO_CONTAINS(null, [0, 0]), GEO_INTERSECTS(null, [0, 0])]".into(), ok(json!([null, null]))),
        ("RETURN GEO_INTERSECTS([0, 0])".into(), err("GEO_INTERSECTS requires 2 arguments")),
        (format!("RETURN [GEO_CONTAINS({square}, GEO_MULTIPOLYGON([[[[1, 1], [2, 1], [2, 2], [1, 1]]]])), GEO_CONTAINS(GEO_MULTIPOINT([[0, 0], [1, 1]]), [1, 1]), GEO_CONTAINS(GEO_MULTILINESTRING([[[0, 0], [4, 0]]]), GEO_LINESTRING([[1, 0], [2, 0]])), GEO_CONTAINS(GEO_LINESTRING([[0, 0], [4, 0]]), [9, 9])]"), ok(json!([true, true, true, false]))),
        ("RETURN GEO_IN_RANGE([0, 0], [0, 0], 0)".into(), err("GEO_IN_RANGE requires point, origin")),
        ("RETURN GEO_IN_RANGE(null, [0, 0], 0, 1)".into(), ok(json!(null))),
        (format!("RETURN GEO_IN_RANGE({square}, [0, 0], 0, 1)"), err("GEO_IN_RANGE: point must be a geo point")),
        ("RETURN GEO_IN_RANGE([0, 0], [0, 0], 'x', 1)".into(), err("GEO_IN_RANGE: low must be a number")),
        ("RETURN GEO_IN_RANGE([0, 0], [0, 0], 0, 1, 'x')".into(), err("GEO_IN_RANGE: includeLow must be a boolean")),
        ("RETURN [GEO_IN_RANGE([0, 0], [0, 0], 0, 1, false), GEO_IN_RANGE([0, 100], [0, 0], 0, 1)]".into(), ok(json!([false, null]))),
        ("RETURN GEO_AREA()".into(), err("GEO_AREA requires a polygon")),
        ("RETURN GEO_AREA(null)".into(), ok(json!(null))),
        (format!("RETURN GEO_AREA({square}, 'mars')"), err("GEO_AREA: ellipsoid must be 'sphere' or 'wgs84'")),
        (format!("RETURN [GEO_AREA({square}, 'sphere') > 0, GEO_AREA({square}, 'wgs84') > 0, GEO_AREA(GEO_MULTIPOLYGON([[{square}], [{square}]])) == 2 * GEO_AREA({square}), GEO_AREA([0, 0])]"), ok(json!([true, true, true, 0]))),
        ("RETURN GEO_DISTANCE({type: 'Feature', geometry: {type: 'Point', coordinates: [0, 0]}}, [0, 0])".into(), ok(json!(0))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn time_series_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        // Intervals, through RATE.
        ("RETURN RATE([1, 2], 'x')", err("interval 'x'")),
        ("RETURN RATE([1, 2], '0s')", err("must be greater than 0")),
        ("RETURN RATE([1, 2], '9999999999999999999ms')", err("invalid number")),
        ("RETURN RATE([1, 2], '9223372036854775807w')", err("value is too large")),
        ("RETURN RATE([1, 2], '5 parsecs')", err("unknown unit 'parsecs'")),
        ("RETURN RATE([1, 2], '1mo')", err("months and years have no fixed length here")),
        ("RETURN RATE([1, 2], '1 years')", err("months and years have no fixed length here")),
        ("RETURN [RATE([1, 2], '1 millisecond')[0].v, RATE([1, 2], '2 seconds')[0].v, RATE([1, 2], '1 min')[0].v, RATE([1, 2], '1 hour')[0].v, RATE([1, 2], '1 day')[0].v, RATE([1, 2], '1 week')[0].v]", ok(json!([1.0, 2000.0, 60000.0, 3600000.0, 86400000.0, 604800000.0]))),
        ("RETURN RATE([1])", err("RATE requires 2 arguments")),
        ("RETURN RATE([1], 5)", err("RATE: interval must be a string")),
        ("RETURN [RATE([1], '1s'), RATE([{t: 5, v: 1}, {t: 5, v: 2}], '1s')[0].v]", ok(json!([[], null]))),
        // Series shapes, through DELTA.
        ("RETURN DELTA()", err("DELTA requires 1 argument")),
        ("RETURN DELTA(5)", err("time-series function expects an array")),
        ("RETURN DELTA([{t: 1}])", err("time-series object needs numeric v/value")),
        ("RETURN DELTA(['x'])", err("time-series items must be numbers or {t,v} objects")),
        ("RETURN DELTA([{ts: 20, value: 5}, null, {time: 10, v: 1}])", ok(json!([{"t": 20, "v": 4.0}]))),
        // FILL
        ("RETURN FILL([1])", err("FILL requires 2 arguments")),
        ("RETURN FILL(5, 'prev')", err("FILL: series must be an array")),
        ("RETURN FILL([1], 'sideways')", err("FILL: unknown mode 'sideways'")),
        ("RETURN FILL([null, 1, null, 3, null], 'interp')[*].v", ok(json!([1.0, 1.0, 2.0, 3.0, 3.0]))),
        // With nothing to take from, a gap is 0.
        ("RETURN FILL([null, 1, null], 'next')[*].v", ok(json!([1.0, 1.0, 0.0]))),
        ("RETURN FILL([null, 1, null], 'prev')[*].v", ok(json!([0.0, 1.0, 1.0]))),
        ("RETURN FILL([null, 1, null], 7)[*].v", ok(json!([7.0, 1.0, 7.0]))),
        // RESAMPLE
        ("RETURN RESAMPLE([1])", err("RESAMPLE requires 2 arguments")),
        ("RETURN RESAMPLE([1], 5)", err("RESAMPLE: interval must be a string")),
        ("RETURN RESAMPLE([], '1s')", ok(json!([]))),
        // MOVING_AVG, EMA, PCT_CHANGE, CUMULATIVE_SUM
        ("RETURN MOVING_AVG([1])", err("MOVING_AVG requires 2-3 arguments")),
        ("RETURN MOVING_AVG([1], 2, 0)", err("MOVING_AVG: min_points must be an integer >= 1")),
        ("RETURN MOVING_AVG([1], true)", err("the window must be a count >= 1 or an interval")),
        ("RETURN MOVING_AVG(5, 2)", err("MOVING_AVG")),
        ("RETURN MOVING_AVG(['x'], 2)", err("series items must be numbers or {t, v} objects")),
        ("RETURN MOVING_AVG([{t: 0, v: 1}, {t: 1000, v: 3}, {t: 5000, v: 5}], '2s')[*].v", ok(json!([1, 2, 5]))),
        ("RETURN EMA([1])", err("EMA requires 2 arguments")),
        ("RETURN EMA([1], 0)", err("the smoothing is an alpha")),
        ("RETURN EMA([2, 4], 3)", ok(json!([2, 3]))),
        ("RETURN PCT_CHANGE()", err("PCT_CHANGE requires 1-2 arguments")),
        ("RETURN PCT_CHANGE([1], 0)", err("PCT_CHANGE: periods must be an integer >= 1")),
        ("RETURN PCT_CHANGE([1, 2, 3], 2)", ok(json!([null, null, 200]))),
        ("RETURN CUMULATIVE_SUM()", err("CUMULATIVE_SUM requires 1 argument")),
        ("RETURN CUMULATIVE_SUM(5)", err("CUMULATIVE_SUM: expects an array")),
        ("RETURN CUMULATIVE_SUM(['50000000000000000000000000000', '50000000000000000000000000000'])", err("more than 28 significant digits")),
        ("RETURN [CUMULATIVE_SUM(['0.1', '0.2']), CUMULATIVE_SUM([{t: 1, v: 1}, {t: 2, v: 2}])[*].v]", ok(json!([["0.1", "0.3"], [1, 3]]))),
        // WIDTH_BUCKET, HISTOGRAM, SESSIONIZE
        ("RETURN WIDTH_BUCKET(1, 0, 10)", err("WIDTH_BUCKET requires 4 arguments")),
        ("RETURN WIDTH_BUCKET('x', 0, 10, 5)", err("value, low and high must be numbers")),
        ("RETURN WIDTH_BUCKET(1, 0, 10, 0)", err("count must be an integer from 1 to 1000000")),
        ("RETURN WIDTH_BUCKET(1, 5, 5, 2)", err("low and high must be different finite numbers")),
        ("RETURN [WIDTH_BUCKET(1, 0, 10, 5), WIDTH_BUCKET(-1, 0, 10, 5), WIDTH_BUCKET(11, 0, 10, 5), WIDTH_BUCKET(1, 10, 0, 5)]", ok(json!([1, 0, 6, 5]))),
        ("RETURN HISTOGRAM([1])", err("HISTOGRAM requires 2-4 arguments")),
        ("RETURN HISTOGRAM(5, 2)", err("HISTOGRAM: expects an array of numbers")),
        ("RETURN HISTOGRAM([1], [0, 1], 0)", err("low and high go with a count of buckets, not with edges")),
        ("RETURN HISTOGRAM([1], [1])", err("edges must be at least 2 increasing numbers")),
        ("RETURN HISTOGRAM([1], 0)", err("buckets must be a count from 1 to 10000")),
        ("RETURN HISTOGRAM([1], 2, 'x', 3)", err("HISTOGRAM: low and high must be numbers")),
        ("RETURN HISTOGRAM([1], 2, 5, 3)", err("low must not be above high")),
        ("RETURN HISTOGRAM([1, 1], 3, 1, 1)", ok(json!([{"min": 1, "max": 1, "count": 2}]))),
        ("RETURN HISTOGRAM([1, 2, 3], [0, 2, 4])[*].count", ok(json!([1, 2]))),
        ("RETURN SESSIONIZE([1])", err("SESSIONIZE requires 2-3 arguments")),
        ("RETURN SESSIONIZE(5, '1m')", err("SESSIONIZE: expects an array of events")),
        ("RETURN SESSIONIZE([], true)", err("the gap is an interval like '30m' or milliseconds >= 0")),
        ("RETURN SESSIONIZE([], '1m', 5)", err("the time path is text")),
        ("RETURN SESSIONIZE([{at: true}], '1m', 'at')", err("event 0 has a time that is neither milliseconds nor a date")),
        ("RETURN SESSIONIZE([{at: 0}, {at: 1000}, {at: 600000}], 60000, 'at')[*].count", ok(json!([2, 1]))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// A malformed query fails to parse with a message that names what was
/// expected.
#[test]
fn malformed_clauses_say_what_was_expected() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("LET 5 = 1 RETURN 1", err("Expected variable name after LET")),
        ("CREATE STREAM 5 AS FOR d IN docs RETURN d", err("Expected stream name")),
        ("CREATE MATERIALIZED VIEW 5 AS FOR d IN docs RETURN d", err("Expected view name")),
        ("CREATE MATERIALIZED VIEW v REFRESH 5 AS FOR d IN docs RETURN d", err("Expected a refresh interval string after REFRESH")),
        ("REFRESH MATERIALIZED VIEW 5", err("Expected view name")),
        ("FOR d IN docs WINDOW HOPPING (SIZE '1m') RETURN d", err("Expected TUMBLING or SLIDING")),
        ("FOR d IN docs WINDOW TUMBLING (SIZE 5) RETURN d", err("Expected duration string")),
        ("FOR d IN docs JOIN 5 ON d._key == 1 RETURN d", err("Expected collection name after JOIN")),
        ("FOR d IN hist SYSTEM_TIME 5 RETURN d", err("Expected AS OF after SYSTEM_TIME")),
        ("FOR d IN hist SYSTEM_TIME AS 5 RETURN d", err("Expected OF after SYSTEM_TIME AS")),
        ("INSERT {} WITH docs", err("Expected INTO or IN after the INSERT document")),
        ("UPDATE 'a' FROM docs", err("Expected WITH or IN after the UPDATE document")),
        ("REMOVE 'a' FROM docs", err("Expected IN after the REMOVE expression")),
        ("REMOVE 'a' IN 5", err("Expected collection name after")),
        ("FOR d IN docs OPTIONS 5 RETURN d", err("Expected an object literal after OPTIONS")),
        ("FOR d IN docs OPTIONS {indexHint: [5]} RETURN d", err("indexHint entries must be strings")),
        ("FOR d IN docs OPTIONS {indexHint: 5} RETURN d", err("indexHint must be a string or an array of strings")),
        ("FOR d IN docs OPTIONS {tag: 5} RETURN d", err("FOR OPTIONS tag must be a string")),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {uniqueVertices: 'sometimes'} RETURN v", err("uniqueVertices must be")),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {uniqueEdges: 'global'} RETURN v", err("uniqueEdges must be \"none\" or \"path\"")),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {order: 'random'} RETURN v", err("order must be \"bfs\" or \"dfs\"")),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {colour: 1} RETURN v", err("Unknown traversal option 'colour'")),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {uniqueEdges: 'path', order: 'bfs'} RETURN v._key", ok(json!("y"))),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {bfs: true} RETURN v._key", ok(json!("y"))),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' links OPTIONS {bfs: false} RETURN v._key", ok(json!("y"))),
        ("FOR v IN 1 OUTBOUND 'vecs/x' links RETURN v._key", ok(json!("y"))),
        ("FOR v IN OUTBOUND 'vecs/x' links RETURN v._key", ok(json!("y"))),
        ("FOR v IN 1..2 OUTBOUND 'vecs/x' 5 RETURN v", err("Expected edge collection or GRAPH name")),
        ("FOR x IN [1] COLLECT a = x ROLLUP CUBE RETURN a", err("ROLLUP and CUBE each appear once")),
        ("FOR x IN [1] COLLECT a = x INTO 5 RETURN a", err("Expected variable name after INTO")),
        ("FOR x IN [1] COLLECT a = x INTO g KEEP 5 RETURN a", err("Expected variable name after KEEP")),
        ("FOR x IN [1] COLLECT a = x WITH 5 RETURN a", err("Expected COUNT after WITH in COLLECT")),
        ("FOR x IN [1] COLLECT a = x WITH COUNT 5 RETURN a", err("Expected INTO after WITH COUNT")),
        ("FOR x IN [1] COLLECT a = x WITH COUNT INTO 5 RETURN a", err("Expected variable name after WITH COUNT INTO")),
        ("FOR x IN [1] COLLECT a = x OPTIONS {speed: 'fast'} RETURN a", err("Unknown COLLECT option 'speed'")),
        ("FOR x IN [1] COLLECT AGGREGATE s = 5 RETURN s", err("Expected aggregate function name")),
        ("WITH 5 AS (RETURN 1) RETURN 1", err("Expected CTE name after WITH")),
        ("WITH t (5) AS (RETURN 1) RETURN t", err("Expected column name in CTE column list")),
        // One row per path: `v` is where it ends.
        ("RETURN (FOR v IN OUTBOUND SHORTEST_PATH 'vecs/x' TO 'vecs/z' links RETURN v._key)", ok(json!(["z"]))),
        ("FOR v IN OUTBOUND SHORTEST_PATH 'vecs/x' TO 'vecs/z' OUTBOUND links RETURN v", err("The direction is written once")),
        ("FOR v IN SHORTEST_PATH 'vecs/x' TO 'vecs/z' links RETURN v", err("Expected OUTBOUND, INBOUND, or ANY after target vertex")),
        ("FOR d IN docs VALID_TIME AS 5 RETURN d", err("Expected OF after VALID_TIME AS")),
        ("FOR d IN docs VALID_TIME FROM 1 UNTIL 2 RETURN d", err("Expected TO after VALID_TIME FROM")),
        ("FOR d IN docs VALID_TIME DURING 1 RETURN d", err("Expected AS OF or FROM after VALID_TIME")),
        // A keyword is a field name after `[*].`, as it was written.
        ("LET a = [{sort: 1, filter: 2, return: 3, in: 4, count: 5}] RETURN [a[*].sort, a[*].filter, a[*].return, a[*].in, a[*].count]", ok(json!([[1], [2], [3], [4], [5]]))),
        ("LET a = [{order: 3, asc: 1}] RETURN [a[*].order, a[*].asc]", ok(json!([[3], [1]]))),
        ("RETURN COUNT([1, 2])", ok(json!(2))),
        ("FOR x IN [1, 2] RETURN COUNT(x) OVER ()", ok(json!(2))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// A call with no argument, or with eight, is refused with an error that
/// names the function (the forms below take neither).
#[test]
fn a_wrong_argument_count_is_refused_by_name() {
    let (engine, _tmp) = engine();
    let names = [
        "SAFE_DIV",
        "BLANK_TO_NULL",
        "COMPACT",
        "FLATTEN_OBJECT",
        "UNFLATTEN_OBJECT",
        "IS_IP",
        "IS_IPV6",
        "CIDR_CONTAINS",
        "JSON_PATCH",
        "MERGE_PATCH",
        "RENAME_KEYS",
        "UUIDV7_TIMESTAMP",
        "SEMVER_COMPARE",
        "SEMVER_SATISFIES",
        "NORMALIZE_PHONE",
        "DEC_SUB",
        "DEC_DIV",
        "DEC_ROUND",
        "DEC_CMP",
        "DEC_SPLIT",
        "DEC_SUM",
        "DEC_ABS",
        "DEC_NEG",
        "DEC_MIN",
        "DEC_AVG",
        "DEC_FORMAT",
        "DEC_KEY",
        "MD5",
        "SHA1",
        "SHA256",
        "SHA512",
        "CRC32",
        "FNV64",
        "BASE64_ENCODE",
        "BASE64_DECODE",
        "HEX_ENCODE",
        "HEX_DECODE",
        "ARGON2_VERIFY",
        "HMAC_SHA256",
        "APPROX_COUNT_DISTINCT",
        "APPROX_PERCENTILE",
        "APPROX_TOP_K",
        "SKETCH_MERGE",
        "MINHASH",
    ];
    let mut rows: Vec<(String, Expect)> = Vec::new();
    for f in names {
        rows.push((format!("RETURN {f}()"), err(f)));
        rows.push((format!("RETURN {f}(1, 1, 1, 1, 1, 1, 1, 1)"), err(f)));
    }
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn everyday_decimal_crypto_and_sketch_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN [SAFE_DIV(1, 0), SAFE_DIV(1, 0, -1), SAFE_DIV('a', 1, 0), SAFE_DIV(6, 3)]", ok(json!([null, -1, 0, 2]))),
        ("RETURN [COALESCE_EMPTY('', [], {}, null, 'x'), BLANK_TO_NULL('  '), BLANK_TO_NULL(1)]", ok(json!(["x", null, 1]))),
        ("RETURN [COMPACT([1, null, '', [null]]), COMPACT({a: null, b: {c: null}}, true), COMPACT(null)]", ok(json!([[1, "", [null]], {"b": {}}, null]))),
        ("RETURN COMPACT(5)", err("COMPACT: expects an array or an object, not number")),
        ("RETURN [FLATTEN_OBJECT({a: {b: 1}}), FLATTEN_OBJECT({a: {b: 1}}, '/'), UNFLATTEN_OBJECT({'a.b': 1}), FLATTEN_OBJECT(null)]", ok(json!([{"a.b": 1}, {"a/b": 1}, {"a": {"b": 1}}, null]))),
        ("RETURN FLATTEN_OBJECT({a: 1}, '')", err("the separator must be a non-empty string")),
        ("RETURN FLATTEN_OBJECT([1])", err("FLATTEN_OBJECT: expects an object, not array")),
        ("RETURN [IS_IP('1.2.3.4'), IS_IP('::1', 6), IS_IP('::1', 4), IS_IPV6('::1'), IS_IP(5)]", ok(json!([true, true, false, true, false]))),
        ("RETURN IS_IP('1.2.3.4', 5)", err("IS_IP: the version is 4 or 6")),
        ("RETURN [CIDR_CONTAINS('10.0.0.0/8', '10.1.2.3'), CIDR_CONTAINS(['192.168.0.0/16', '10.0.0.0/8'], '10.1.2.3'), CIDR_CONTAINS('10.0.0.0/8', null)]", ok(json!([true, true, null]))),
        ("RETURN CIDR_CONTAINS(5, '10.1.2.3')", err("a network is text like \"10.0.0.0/8\"")),
        ("RETURN CIDR_CONTAINS([5], '10.1.2.3')", err("a network is text like \"10.0.0.0/8\"")),
        ("RETURN [JSON_PATCH({a: 1}, [{op: 'replace', path: '/a', value: 2}]), JSON_PATCH(null, []), MERGE_PATCH({a: 1, b: 2}, {b: null, c: 3})]", ok(json!([{"a": 2}, null, {"a": 1, "c": 3}]))),
        ("RETURN [RENAME_KEYS({a: 1, b: 2}, {a: 'x'}), RENAME_KEYS(null, {a: 'x'})]", ok(json!([{"x": 1, "b": 2}, null]))),
        ("RETURN RENAME_KEYS({a: 1}, 5)", err("the renames are an object")),
        ("RETURN RENAME_KEYS({a: 1}, {a: 5})", err("a new name is text, not 5")),
        ("RETURN RENAME_KEYS(5, {a: 'x'})", err("RENAME_KEYS: expects an object, not number")),
        // Decimals.
        ("RETURN [DEC_ADD('0.1', '0.2'), DEC_MUL('1.5', 2), DEC_SUB('1', '0.25'), DEC_DIV('1', '4', 2), DEC_ROUND('1.005', 2), DEC_ROUND('1.005', 2, 'half_up'), DEC_ROUND('1.005', 2, 'down'), DEC_CMP('1.0', '1')]", ok(json!(["0.3", "3.0", "0.75", "0.25", "1.00", "1.01", "1.00", 0]))),
        ("RETURN [DEC_SUB(null, '1'), DEC_DIV(null, '1', 2), DEC_CMP(null, '1'), DEC_SPLIT(null, 2), DEC_SUM(null), DEC_MIN(null), DEC_AVG(null)]", ok(json!([null, null, null, null, null, null, null]))),
        ("RETURN DEC_ADD('1')", err("DEC_ADD takes two decimals or more")),
        ("RETURN DEC_ADD('1', true)", err("expects a decimal as text")),
        ("RETURN DEC_ROUND('1.5', 0, 5)", err("the rounding mode must be text")),
        ("RETURN DEC_DIV('1', '0')", err("DEC_DIV")),
        ("RETURN [DEC_SPLIT('10', 3), DEC_SPLIT('10', [50, 30, 20]), DEC_SPLIT('1', 3, 0)]", // The cents left over go to the last parts.
        ok(json!([["3.33", "3.33", "3.34"], ["5.00", "3.00", "2.00"], ["0", "0", "1"]]))),
        ("RETURN DEC_SPLIT('10', [1, null])", err("DEC_SPLIT: a weight is null")),
        ("RETURN DEC_SPLIT('10', 'x')", err("parts must be a count (3) or an array of weights")),
        ("RETURN [DEC_SUM(['1.1', '2.2', null]), DEC_ABS('-1.5'), DEC_NEG('1.5'), DEC_MIN(['2', '1.5']), DEC_MAX(['2', '1.5']), DEC_AVG(['1', '2'])]", ok(json!(["3.3", "1.5", "-1.5", "1.5", "2", "1.5"]))),
        ("RETURN DEC_SUM(5)", err("DEC_SUM: expects an array, not 5")),
        ("RETURN DEC_MIN(5)", err("DEC_MIN: expects an array, not 5")),
        ("RETURN DEC_AVG(5)", err("DEC_AVG: expects an array, not 5")),
        ("RETURN DEC_ADD('79228162514264337593543950335', '1')", err("DEC_ADD")),
        // Hashes and encodings.
        ("RETURN [LENGTH(SHA512('a')), BASE64_ENCODE('hi'), BASE64_DECODE('aGk='), HEX_ENCODE('hi'), HEX_DECODE('6869'), BASE64_DECODE(null), HEX_DECODE(null)]", ok(json!([128, "aGk=", "hi", "6869", "hi", null, null]))),
        ("RETURN BASE64_DECODE('!!')", err("BASE64_DECODE: invalid base64")),
        ("RETURN BASE64_DECODE('/w==')", err("BASE64_DECODE: result is not valid utf8")),
        ("RETURN HEX_DECODE('zz')", err("HEX_DECODE: invalid hex string")),
        ("RETURN HEX_DECODE('ff')", err("HEX_DECODE: result is not valid utf8")),
        ("RETURN [ARGON2_VERIFY(ARGON2_HASH('pw'), 'pw'), ARGON2_VERIFY(ARGON2_HASH('pw'), 'no')]", ok(json!([true, false]))),
        ("RETURN ARGON2_VERIFY('not a hash', 'pw')", err("ARGON2_VERIFY: invalid hash format")),
        ("RETURN HMAC_SHA256('key', 'The quick brown fox jumps over the lazy dog')", ok(json!("f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"))),
        // Sketches.
        ("RETURN [APPROX_COUNT_DISTINCT([1, 2, 2, 3]), APPROX_COUNT_DISTINCT([1, 2], {precision: 10})]", ok(json!([3, 2]))),
        ("RETURN APPROX_COUNT_DISTINCT([1], 5)", err("APPROX_COUNT_DISTINCT: options must be an object")),
        ("RETURN APPROX_COUNT_DISTINCT(5)", err("APPROX_COUNT_DISTINCT expects an array or HLL sketch")),
        ("RETURN APPROX_PERCENTILE([1, 2], 'x')", err("APPROX_PERCENTILE: p must be a number 0-100")),
        ("RETURN APPROX_PERCENTILE(5, 50)", err("APPROX_PERCENTILE expects an array")),
        ("RETURN [APPROX_PERCENTILE([], 50), APPROX_PERCENTILE([1, 2, 3], 0)]", ok(json!([null, 1]))),
        ("RETURN APPROX_TOP_K(5, 1)", err("APPROX_TOP_K expects an array")),
        ("RETURN APPROX_TOP_K(['a', 'a', 'b'], 1)[0]", ok(json!({"value": "a", "count": 2}))),
        ("RETURN SKETCH_MERGE({_type: 'hll'}, {_type: 'cms'})", err("SKETCH_MERGE: sketches must have the same _type")),
        ("RETURN SKETCH_MERGE({_type: 'hll'}, {_type: 'hll'})", err("SKETCH_MERGE: invalid HLL")),
        ("RETURN SKETCH_MERGE({_type: 'other'}, {_type: 'other'})", err("SKETCH_MERGE: unsupported sketch type")),
        ("RETURN MINHASH(5, 4)", err("MINHASH: first argument must be an array")),
        ("RETURN [LENGTH(MINHASH(['a', 'b'], 4)), MINHASH_COUNT(MINHASH(['a', 'b'], 8)) > 0, MINHASH_ERROR(100)]", ok(json!([4, true, 0.1]))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn window_and_sequence_functions_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        // A window function inside other expressions is found and computed.
        ("RETURN (FOR x IN [1, 2] RETURN [x > 1 ? ROW_NUMBER() OVER (ORDER BY x) : 0, CASE WHEN x > 0 THEN RANK() OVER (ORDER BY x) END, -(ROW_NUMBER() OVER (ORDER BY x)), [10, 20][ROW_NUMBER() OVER (ORDER BY x) - 1], $\"n${ROW_NUMBER() OVER (ORDER BY x)}\", (ROW_NUMBER() OVER (ORDER BY x)) * 10])", ok(json!([[0, 1, -1, 10, "n1", 10], [2, 2, -2, 20, "n2", 20]]))),
        ("RETURN (FOR x IN [1, 2] RETURN CASE x WHEN 1 THEN ROW_NUMBER() OVER (ORDER BY x) ELSE COUNT(x) OVER () END)", ok(json!([1, 2]))),
        ("RETURN (FOR x IN [5] RETURN [PERCENT_RANK() OVER (ORDER BY x), CUME_DIST() OVER (ORDER BY x)])", ok(json!([[0.0, 1.0]]))),
        ("RETURN (FOR x IN [1, 2, 3, 4, 5] RETURN NTILE(2) OVER (ORDER BY x))", ok(json!([1, 1, 1, 2, 2]))),
        ("RETURN (FOR x IN [1, 2] RETURN NTILE(5) OVER (ORDER BY x))", ok(json!([1, 2]))),
        ("FOR x IN [1] RETURN NTILE(0) OVER (ORDER BY x)", err("NTILE: bucket count must be a positive integer")),
        ("FOR x IN [1] RETURN NTILE('two') OVER (ORDER BY x)", err("NTILE: argument 1 must be an integer")),
        ("FOR x IN [1] RETURN LAG(x, -1) OVER (ORDER BY x)", err("offset must not be negative")),
        ("RETURN (FOR x IN [1, 2, 3] RETURN [LAG(x, 1, 0) OVER (ORDER BY x), LEAD(x) OVER (ORDER BY x)])", ok(json!([[0, 2], [1, 3], [2, null]]))),
        ("FOR x IN [1] RETURN NTH_VALUE(x, 0) OVER (ORDER BY x)", err("NTH_VALUE: position must be a positive integer (1-based)")),
        ("RETURN (FOR x IN [1, 2, 3] RETURN NTH_VALUE(x, 2) OVER (ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING))", ok(json!([2, 2, 2]))),
        ("RETURN (FOR x IN [1, 2] RETURN NTH_VALUE(x, 5) OVER (ORDER BY x))", ok(json!([null, null]))),
        // MATCH_SEQ, SEMANTIC.
        ("RETURN MATCH_SEQ([])", err("MATCH_SEQ requires events, key_field, steps")),
        ("RETURN MATCH_SEQ(5, 'u', [])", err("MATCH_SEQ: events must be an array")),
        ("RETURN MATCH_SEQ([], 5, [])", err("MATCH_SEQ: key_field must be a string")),
        ("RETURN MATCH_SEQ([], 'u', 5)", err("MATCH_SEQ: steps must be an array")),
        ("RETURN MATCH_SEQ([{u: 1}], 'u', [])", ok(json!([]))),
        ("RETURN LENGTH(MATCH_SEQ([{u: 1, type: 'view', time: 1}, {u: 1, type: 'pay', t: 2}, {type: 'pay', ts: 3}], 'u', [{type: 'view'}, {type: 'pay'}]))", ok(json!(1))),
        ("RETURN SEMANTIC()", err("SEMANTIC requires doc, query, [options]")),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// SQL is translated to SDBQL and run: each row checks what the query
/// answers, not the text of the translation.
#[test]
fn sql_queries_answer_once_translated() {
    let rows: &[(&str, Expect)] = &[
        ("SELECT name FROM people WHERE age > 30 ORDER BY age DESC", ok(json!({"name": "Dee"}))),
        ("SELECT name FROM people WHERE age >= 30 AND city <> 'Nice' ORDER BY name", ok(json!({"name": "Ann"}))),
        ("SELECT name FROM people WHERE age <= 25 OR age < 0", ok(json!({"name": "Bob"}))),
        ("SELECT name FROM people WHERE NOT (age != 35)", ok(json!({"name": "Cid"}))),
        ("SELECT name FROM people WHERE age + 1 = 26 AND age - 1 = 24 AND age * 2 = 50 AND age / 5 = 5 AND age % 7 = 4", ok(json!({"name": "Bob"}))),
        ("SELECT name FROM people WHERE age = 25 name", err("Expected: end of statement")),
        ("SELECT name FROM people WHERE name NOT IN ('Ann', 'Bob') AND age NOT BETWEEN 36 AND 99", ok(json!({"name": "Cid"}))),
        ("SELECT name FROM people WHERE age = 250E-1;", ok(json!({"name": "Bob"}))),
        ("SELECT city, COUNT(*) AS n FROM people GROUP BY city ORDER BY city LIMIT 1", ok(json!({"city": "Lyon", "n": 1}))),
        ("SELECT city FROM people GROUP BY city HAVING city = 'Nice'", ok(json!({"city": "Nice"}))),
        ("SELECT city, SUM(age) AS s FROM people GROUP BY city HAVING SUM(age) + 1 > 65", ok(json!({"city": "Paris", "s": 65}))),
        ("SELECT /* a comment */ name FROM people -- and another\n WHERE name LIKE 'A%'", ok(json!({"name": "Ann"}))),
        ("SELECT \"name\" FROM people WHERE `age` = 40", ok(json!({"name": "Dee"}))),
        ("SELECT name FROM people WHERE name = 'O''Neil'", ok(json!(null))),
        ("SELECT name FROM people WHERE age = 2.5e1", ok(json!({"name": "Bob"}))),
        ("SELECT city, COUNT(*) AS n FROM people GROUP BY city HAVING COUNT(*) > 1", ok(json!({"city": "Paris", "n": 2}))),
        ("SELECT city, SUM(age) AS total FROM people GROUP BY city HAVING SUM(age) >= 65", ok(json!({"city": "Paris", "total": 65}))),
        ("SELECT city, AVG(age) AS a, MIN(age) AS lo, MAX(age) AS hi FROM people GROUP BY city HAVING MAX(age) < 30", ok(json!({"city": "Lyon", "a": 25, "lo": 25, "hi": 25}))),
        ("SELECT city, COUNT(*) AS n FROM people GROUP BY city HAVING COUNT(*) = 1 AND MIN(age) <= 25", ok(json!({"city": "Lyon", "n": 1}))),
        ("SELECT city, COUNT(*) AS n FROM people GROUP BY city HAVING COUNT(*) != 1 OR MAX(age) >= 99", ok(json!({"city": "Paris", "n": 2}))),
        ("SELECT name FROM people ORDER BY age LIMIT 1 OFFSET 2", ok(json!({"name": "Cid"}))),
        ("SELECT name FROM people WHERE city IN ('Nice') AND age BETWEEN 30 AND 50", ok(json!({"name": "Dee"}))),
        ("SELECT name FROM people WHERE city IS NOT NULL AND name NOT LIKE 'A%' ORDER BY name", ok(json!({"name": "Bob"}))),
        ("SELECT p.name, q.name AS other FROM people p RIGHT JOIN people q ON p._key = q._key WHERE p.age = 25", ok(json!({"name": "Bob", "other": "Bob"}))),
        ("SELECT name FROM people WHERE age > ", err("")),
        ("SELECT name FROM people WHERE name = 'unterminated", err("Unterminated string")),
        ("SELECT name FROM people WHERE \"unterminated", err("")),
        ("SELECT name FROM people WHERE age # 3", err("No infix parser for token Sharp")),
        ("CREATE TABLE t (a INT)", err("")),
        ("SELECT FROM", err("")),
    ];
    check_sql(rows);
}

fn check_sql(rows: &[(&str, Expect)]) {
    let (engine, _tmp) = engine();
    let mut translated: Vec<(String, Expect)> = Vec::new();
    let mut wrong = Vec::new();
    for (sql, expect) in rows {
        match solidb::sql::translate_sql_to_sdbql(sql) {
            Ok(q) => translated.push((
                q,
                match expect {
                    Expect::Ok(v) => Expect::Ok(v.clone()),
                    Expect::Err(e) => Expect::Err(e.clone()),
                },
            )),
            Err(e) => {
                if let Expect::Ok(v) = expect {
                    wrong.push(format!("{sql}\n    want {v}\n    got error {e}"));
                } else if let Expect::Err(fragment) = expect {
                    if !e.to_string().contains(fragment.as_str()) {
                        wrong.push(format!(
                            "{sql}\n    want an error with {fragment:?}\n    got error {e}"
                        ));
                    }
                }
            }
        }
    }
    wrong.extend(check_rows(&engine, &translated));
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// Each localized soundex codes the letters of one sound group alike and
/// the groups apart; hiragana and katakana of a word code alike.
#[test]
fn localized_soundex_codes_sound_groups_alike() {
    let (engine, _tmp) = engine();
    let groups: &[(&str, &[&str])] = &[
        (
            "SOUNDEX_FR",
            &["BP", "CKQ", "DT", "L", "MN", "R", "GJ", "SXZ", "FV"],
        ),
        (
            "SOUNDEX_ES",
            &["BVW", "KQ", "DT", "L", "MN", "R", "GJX", "SZ", "FP"],
        ),
        (
            "SOUNDEX_IT",
            &["BP", "CKQ", "DT", "L", "MN", "R", "GJ", "SXZ", "FV"],
        ),
        (
            "SOUNDEX_PT",
            &["BP", "CKQ", "DT", "L", "MN", "R", "GJX", "SZ", "FV"],
        ),
        (
            "SOUNDEX_NL",
            &["BP", "CKQ", "DT", "L", "MN", "R", "GJ", "SXZ", "FV"],
        ),
        (
            "SOUNDEX_EL",
            &["BP", "GK", "DT", "L", "MN", "R", "SZ", "FV"],
        ),
    ];
    let mut rows: Vec<(String, Expect)> = Vec::new();
    for (f, gs) in groups {
        rows.push((format!("RETURN [{f}(''), {f}('123')]"), ok(json!(["", ""]))));
        // French reads GO as KO and CE as SE: its words end in U.
        let vowel = if *f == "SOUNDEX_FR" { 'U' } else { 'O' };
        let word = |c: char| format!("{f}('MA{c}{vowel}')");
        for g in gs.iter() {
            let mut letters = g.chars();
            let first = letters.next().unwrap();
            for c in letters {
                rows.push((
                    format!("RETURN {} == {}", word(first), word(c)),
                    ok(json!(true)),
                ));
            }
        }
        for pair in gs.windows(2) {
            let (a, b) = (
                pair[0].chars().next().unwrap(),
                pair[1].chars().next().unwrap(),
            );
            rows.push((
                format!("RETURN {} != {}", word(a), word(b)),
                ok(json!(true)),
            ));
        }
    }
    rows.push((
        "RETURN SOUNDEX_JA('あいうえおかきくけこがぎぐげごさしすせそざじずぜぞたちつてとだぢづでどなにぬねのはひふへほばびぶべぼぱぴぷぺぽまみむめもやゆよらりるれろわをん') == SOUNDEX_JA('アイウエオカキクケコガギグゲゴサシスセソザジズゼゾタチツテトダヂヅデドナニヌネノハヒフヘホバビブベボパピプペポマミムメモヤユヨラリルレロワヲン')".to_string(),
        ok(json!(true)),
    ));
    rows.push((
        "RETURN [SOUNDEX_JA(''), SOUNDEX_JA('かな') != SOUNDEX_JA('さら')]".to_string(),
        ok(json!(["", true])),
    ));
    rows.push(("RETURN [SLUGIFY('Hello World!'), SLUGIFY(null), IS_EMAIL('a@b.co'), IS_EMAIL('nope'), IS_URL('https://x.io/a'), IS_URL('x'), IS_UUID('123e4567-e89b-12d3-a456-426614174000'), IS_UUID(5), IS_BLANK(' '), IS_BLANK(null), IS_BLANK(0)]".to_string(),
        ok(json!(["hello-world", null, true, false, true, false, true, false, true, true, false]))));
    rows.push((
        "RETURN SLUGIFY()".to_string(),
        err("SLUGIFY requires exactly 1 argument"),
    ));
    rows.push((
        "RETURN SLUGIFY(5)".to_string(),
        err("SLUGIFY requires a string argument"),
    ));
    rows.push((
        "RETURN SNIPPET({}, -1)".to_string(),
        err("SNIPPET: width must be a non-negative integer"),
    ));
    rows.push(("RETURN [LENGTH(UUID()), LENGTH(UUID_V7()), LENGTH(ULID()), LENGTH(NANOID()), LENGTH(NANOID(8))]".to_string(), ok(json!([36, 36, 26, 21, 8]))));
    rows.push(("RETURN [SOUNDEX('Robert') == SOUNDEX('Rupert'), METAPHONE('Thompson') != '', DOUBLE_METAPHONE('Schmidt')[0] != '', COLOGNE_PHONETIC('Müller') == COLOGNE_PHONETIC('Mueller'), CAVERPHONE('Stevenson') != '', NYSIIS('Knight') == NYSIIS('Night')]".to_string(),
        ok(json!([true, true, true, true, true, true]))));
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// The rules of each classic phonetic code, written as the spellings they
/// make equal.
#[test]
fn phonetic_codes_follow_their_rules() {
    let (engine, _tmp) = engine();
    let truths = [
        // NYSIIS: MAC → MCC, KN → NN, K → C, PH → FF, SCH → SSS, EE/IE → Y,
        // DT/RT/RD/NT/ND → D, Q → G, Z → S, M → N.
        "NYSIIS('MacDonald') == NYSIIS('McCDonald')",
        "NYSIIS('Knight') == NYSIIS('Nnight')",
        "NYSIIS('Kay') == NYSIIS('Cay')",
        "NYSIIS('Phil') == NYSIIS('Ffil')",
        "NYSIIS('Schmidt') == NYSIIS('Sssmidt')",
        "NYSIIS('Lee') == NYSIIS('Ly')",
        "NYSIIS('Grant') == NYSIIS('Grad')",
        "NYSIIS('Aqa') == NYSIIS('Aga')",
        "NYSIIS('Aza') == NYSIIS('Asa')",
        "NYSIIS('Ama') == NYSIIS('Ana')",
        "NYSIIS('') == ''",
        // Metaphone: final MB, CH → X, DGE → J, D → T, GH → F, final GN, GE → J, Q → K.
        "METAPHONE('Lamb') == METAPHONE('Lam')",
        "LEFT(METAPHONE('Chat'), 1) == 'X'",
        "METAPHONE('Edge') == METAPHONE('Eje')",
        "METAPHONE('Dad') == METAPHONE('Tat')",
        "METAPHONE('Rough') == METAPHONE('Ruf')",
        "METAPHONE('Sign') == METAPHONE('Sin')",
        "METAPHONE('Gem') == METAPHONE('Jem')",
        "METAPHONE('Qat') == METAPHONE('Kat')",
        "METAPHONE('Bob') != METAPHONE('Pop')",
        "METAPHONE('Ahead') != ''",
        "METAPHONE('') == ''",
        // Cologne: PH → 3 as F, X after a vowel → 48 as KS, B → 1.
        "COLOGNE_PHONETIC('Phil') == COLOGNE_PHONETIC('Fil')",
        "COLOGNE_PHONETIC('Axel') == COLOGNE_PHONETIC('Aksel')",
        "COLOGNE_PHONETIC('Bad') == COLOGNE_PHONETIC('Pad')",
        "COLOGNE_PHONETIC('Wasser') == COLOGNE_PHONETIC('Vasser')",
        "COLOGNE_PHONETIC('Chor') == COLOGNE_PHONETIC('Kor')",
        "COLOGNE_PHONETIC('Dschungel') != ''",
        "COLOGNE_PHONETIC('Hexe') != ''",
        "COLOGNE_PHONETIC('') == ''",
        // Caverphone 2: always ten characters.
        "CAVERPHONE('') == '1111111111'",
        "LENGTH(CAVERPHONE('Cough')) == 10",
        "LENGTH(CAVERPHONE('Rough')) == 10",
        "LENGTH(CAVERPHONE('Tough')) == 10",
        "LENGTH(CAVERPHONE('Enough')) == 10",
        "LENGTH(CAVERPHONE('Gnome')) == 10",
        "LENGTH(CAVERPHONE('Lamb')) == 10",
        // Not text: null.
        "SOUNDEX_FR(5) == null",
        "SOUNDEX_ES(5) == null",
        "SOUNDEX_IT(5) == null",
        "SOUNDEX_PT(5) == null",
        "SOUNDEX_NL(5) == null",
        "SOUNDEX_EL(5) == null",
        "SOUNDEX_JA(5) == null",
    ];
    let rows: Vec<(String, Expect)> = truths
        .iter()
        .map(|t| (format!("RETURN {t}"), ok(json!(true))))
        .collect();
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn catalog_functions_and_views_answer_their_contract() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN CREATE_GRAPH('g')", err("CREATE_GRAPH(name, {vertices, edges}) required")),
        ("RETURN CREATE_GRAPH(5, {})", err("CREATE_GRAPH: name must be a string")),
        ("RETURN CREATE_GRAPH('g', 5)", err("CREATE_GRAPH: spec must be an object")),
        ("RETURN CREATE_GRAPH('g', {vertices: 'vecs', edges: 'links'})", err("CREATE_GRAPH: vertices and edges must be arrays")),
        ("RETURN DROP_GRAPH()", err("DROP_GRAPH(name) required")),
        ("RETURN GRAPH_INFO()", err("GRAPH_INFO(name) required")),
        ("RETURN GRAPH_INFO('nope')", err("unknown graph 'nope'")),
        ("RETURN CREATE_VIEW('v')", err("CREATE_VIEW(name, {collection, fields, analyzer?}) required")),
        ("RETURN CREATE_VIEW(5, {})", err("CREATE_VIEW: name must be a string")),
        ("RETURN CREATE_VIEW('v', 5)", err("CREATE_VIEW: spec must be an object")),
        ("RETURN CREATE_VIEW('v', {fields: ['body']})", err("CREATE_VIEW: collection is required")),
        ("RETURN DROP_VIEW()", err("DROP_VIEW(name) required")),
        ("RETURN SEARCH_INDEX('docs', 'body')", err("SEARCH_INDEX(collection, field, query [, limit]) required")),
        ("RETURN SEARCH_INDEX(5, 'body', 'q')", err("SEARCH_INDEX: collection must be a string")),
        ("RETURN SEARCH_INDEX('docs', 5, 'q')", err("SEARCH_INDEX: field must be a string")),
        ("RETURN SEARCH_INDEX('docs', 'body', 5)", err("SEARCH_INDEX: query must be a string")),
        // Materialized views.
        ("CREATE MATERIALIZED VIEW bad AS FOR d IN docs INSERT {} INTO docs", err("the view query must be read-only")),
        ("REFRESH MATERIALIZED VIEW never_made", err("never_made")),
        // Optional access on what is not an object.
        ("LET x = 5 RETURN [x?.a, null?.a, {a: 1}?.a]", ok(json!([null, null, 1]))),
        ("LET s = ['a', 'b'] RETURN [('a' IN s), ('z' NOT IN s), (FOR d IN docs FILTER d._key IN s SORT d._key RETURN d._key)]", ok(json!([true, true, ["a", "b"]]))),
        ("RETURN ROW_POLICY('docs', 'doc.x ==')", err("ROW_POLICY: invalid predicate")),
        ("RETURN ROW_POLICY('docs', 'REMOVE doc IN docs')", err("ROW_POLICY")),
        ("RETURN ROW_POLICY('docs', 5)", err("ROW_POLICY: predicate must be a string")),
        ("RETURN [ROW_POLICY('docs', 'doc._key != \"b\"'), COLLECTION_COUNT('docs'), ROW_POLICY('docs', null), ROW_POLICY('docs')]", ok(json!(["doc._key != \"b\"", 3, null, null]))),
    ];
    let wrong = check_rows_as(&engine, &rows, Some(admin()));
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// A graph and a search view, made, read and dropped through the catalog
/// functions.
#[test]
fn catalog_functions_make_read_and_drop() {
    let (engine, _tmp) = engine();
    let rows: Vec<(&str, Expect)> = vec![
        ("RETURN CREATE_GRAPH('g', {vertices: ['vecs'], edges: ['links']}).name", ok(json!("g"))),
        ("RETURN GRAPH_INFO('g').edges", ok(json!(["links"]))),
        ("RETURN (FOR v IN 1..1 OUTBOUND 'vecs/x' GRAPH g SORT v._key RETURN v._key)", ok(json!(["y"]))),
        ("RETURN DROP_GRAPH('g')", ok(json!(true))),
        ("RETURN GRAPH_INFO('g')", err("unknown graph 'g'")),
        ("RETURN CREATE_VIEW('sv', {collection: 'docs', fields: ['body']}) != null", ok(json!(true))),
        ("RETURN (FOR h IN SEARCH_INDEX('docs', 'body', 'quick') SORT h.doc._key RETURN h.doc._key)", ok(json!(["a", "c"]))),
        ("RETURN DROP_VIEW('sv')", ok(json!(true))),
        ("CREATE MATERIALIZED VIEW mv AS FOR d IN docs RETURN {k: d._key}", ok(json!("Materialized view 'mv' created"))),
        ("CREATE MATERIALIZED VIEW mv AS FOR d IN docs RETURN d", err("mv")),
        ("REFRESH MATERIALIZED VIEW mv", ok(json!("Materialized view 'mv' refreshed"))),
        ("RETURN DROP_VIEW('nothing')", err("not found")),
        ("RETURN (FOR m IN mv SORT m.k RETURN m.k)", ok(json!(["a", "b", "c"]))),
    ];
    let wrong = check_rows_as(&engine, &rows, Some(admin()));
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn mutations_answer_their_contract() {
    let (engine, _tmp) = engine();
    engine.create_collection("muts".to_string(), None).unwrap();
    let rows: Vec<(&str, Expect)> = vec![
        ("INSERT {_key: 'a', o: {x: 1}, n: 1} INTO muts RETURN NEW._key", ok(json!("a"))),
        ("UPDATE {nokey: 1} WITH {v: 1} IN muts", err("selector object must have a _key field")),
        ("UPDATE 5 WITH {v: 1} IN muts", err("selector must be a string key or an object with _key field")),
        ("UPDATE 'a' WITH 5 IN muts", err("changes must be an object")),
        ("REPLACE 'a' WITH 5 IN muts", err("must be an object")),
        // keepNull false: nulls remove attributes, nested objects lose their nulls.
        ("UPDATE 'a' WITH {o: {y: null, z: 2}, n: null} IN muts OPTIONS {keepNull: false, mergeObjects: false} RETURN UNSET(NEW, '_id', '_rev', '_created_at', '_updated_at')", ok(json!({"_key": "a", "o": {"z": 2}}))),
        ("UPDATE 'a' WITH {o: {w: 3}} IN muts OPTIONS {mergeObjects: true} RETURN NEW.o", ok(json!({"z": 2, "w": 3}))),
        // mergeObjects is false by default: the object is replaced.
        ("UPDATE 'a' WITH {o: {q: null}} IN muts RETURN NEW.o", ok(json!({"q": null}))),
        ("INSERT {_key: 'a'} INTO muts OPTIONS {overwriteMode: 'conflict'}", err("already exists")),
        ("INSERT {_key: 'a', v: 9} INTO muts OPTIONS {overwriteMode: 'update'} RETURN [NEW.v, NEW.o]", ok(json!([9, {"q": null}]))),
        ("INSERT {_key: 'a', v: 10} INTO muts OPTIONS {overwriteMode: 'replace'} RETURN UNSET(NEW, '_id', '_rev', '_created_at', '_updated_at')", ok(json!({"_key": "a", "v": 10}))),
        ("INSERT {_key: 'a', v: 11} INTO muts OPTIONS {overwriteMode: 'ignore'} RETURN NEW", ok(json!(null))),
        ("RETURN DOCUMENT('muts/a').v", ok(json!(10))),
        ("UPDATE 'nothing' WITH {v: 1} IN muts OPTIONS {ignoreErrors: true} RETURN NEW", ok(json!(null))),
        ("REMOVE 'nothing' IN muts OPTIONS {ignoreErrors: true} RETURN OLD", ok(json!(null))),
        ("REMOVE {_key: 'a'} IN muts RETURN OLD.v", ok(json!(10))),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

/// Traversals over a document collection used as edges, which is not
/// indexed on its own: through the adjacency map, a single-field index,
/// and ids written with their database.
#[test]
fn traversals_over_unindexed_and_single_indexed_edges() {
    use solidb::IndexType;
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("gdb".to_string()).unwrap();
    let db = engine.get_database("gdb").unwrap();
    db.create_collection("v".to_string(), None).unwrap();
    db.create_collection("rels".to_string(), None).unwrap();
    db.create_collection("links1".to_string(), None).unwrap();
    let v = db.get_collection("v").unwrap();
    for k in ["a", "b", "c", "d"] {
        v.insert(json!({"_key": k})).unwrap();
    }
    let rels = db.get_collection("rels").unwrap();
    let links1 = db.get_collection("links1").unwrap();
    for (from, to) in [("v/a", "v/b"), ("v/b", "v/c"), ("gdb:v/c", "gdb:v/d")] {
        rels.insert(json!({"_from": from, "_to": to})).unwrap();
        links1.insert(json!({"_from": from, "_to": to})).unwrap();
    }
    // `links1` is indexed on each end alone, never on the pair.
    links1
        .create_index(
            "f".into(),
            vec!["_from".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    links1
        .create_index("t".into(), vec!["_to".into()], IndexType::Persistent, false)
        .unwrap();

    let run = |q: &str, rows: usize| -> Result<Vec<Value>, String> {
        QueryExecutor::with_database(&engine, "gdb".to_string())
            .with_max_intermediate_rows(rows)
            .execute(&parse(q).unwrap())
            .map_err(|e| e.to_string())
    };
    for coll in ["rels", "links1"] {
        for (q, want) in [
            (
                format!("FOR x IN 1..3 OUTBOUND 'v/a' {coll} RETURN x._key"),
                json!(["b", "c", "d"]),
            ),
            (
                format!("FOR x IN 1..3 INBOUND 'v/d' {coll} RETURN x._key"),
                json!(["c", "b", "a"]),
            ),
            (
                format!("FOR x IN 1..1 ANY 'v/b' {coll} SORT x._key RETURN x._key"),
                json!(["a", "c"]),
            ),
            (
                format!("FOR x, e IN 1..1 OUTBOUND 'v/c' {coll} RETURN e._to"),
                json!(["gdb:v/d"]),
            ),
        ] {
            let got = run(&q, 10_000).unwrap_or_else(|e| panic!("{q}: {e}"));
            assert_eq!(Value::Array(got), want, "{q}");
        }
    }
    // Without an index, the adjacency map is bounded by the row ceiling.
    let e = run("FOR x IN 1..2 OUTBOUND 'v/a' rels RETURN x", 2).unwrap_err();
    assert!(
        e.contains("has more than 2 edges and no _from/_to index"),
        "{e}"
    );
}

/// Every word of SDBQL called as a SQL function: either refused by the
/// translator or read back by the parser, never handed over broken.
#[test]
fn a_reserved_word_called_from_sql_is_refused_or_parses() {
    let words = "FOR IN FILTER SORT ORDER LIMIT RETURN LET ASC DESC AND OR NOT LIKE TRUE FALSE \
        NULL INSERT INTO UPDATE UPSERT WITH RECURSIVE REMOVE REPLACE OUTBOUND INBOUND ANY \
        SHORTEST_PATH GRAPH TO OVER PARTITION CASE WHEN THEN ELSE END COLLECT AGGREGATE \
        SATISFIES CREATE STREAM AS WINDOW TUMBLING SLIDING SIZE MATERIALIZED VIEW REFRESH JOIN \
        LEFT RIGHT FULL OUTER ON DISTINCT KEEP NEW OLD CURRENT OPTIONS QUALIFY SEARCH PRUNE ALL \
        NONE EXPLAIN ROLLUP CUBE BY SAMPLE MATCH BETWEEN IS NULLS PIVOT UNPIVOT GROUPING \
        RETURNING PAGINATE FACETS SETS";
    let mut broken = Vec::new();
    for word in words.split_whitespace() {
        for call in ["", "1", "a, 2"] {
            let sql = format!("SELECT \"{word}\"({call}) AS x FROM t WHERE \"{word}\"({call}) = 1");
            if let Ok(sdbql) = solidb::sql::translate_sql_to_sdbql(&sql) {
                if let Err(e) = solidb::sdbql::parser::parse(&sdbql) {
                    broken.push(format!("{word}({call}): {e}"));
                }
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// One SQL expression a row, against the value PostgreSQL gives it.
#[test]
fn sql_expressions_answer_as_in_postgresql() {
    let rows: Vec<(&str, serde_json::Value)> = vec![
        ("CAST('12' AS INTEGER) + 1", json!(13)),
        ("CAST('1.5' AS DOUBLE PRECISION)", json!(1.5)),
        ("CAST(12 AS TEXT)", json!("12")),
        ("CAST('yes' AS BOOLEAN)", json!(true)),
        ("CAST('off' AS BOOLEAN)", json!(false)),
        ("CAST('2026-03-04T05:06:07Z' AS DATE)", json!("2026-03-04")),
        ("'7'::int", json!(7)),
        ("CAST(NULL AS INTEGER)", json!(null)),
        (
            "(CAST('{\"a\":{\"b\":[1,2]}}' AS JSONB)->'a')->'b'",
            json!([1, 2]),
        ),
        ("CAST('{\"a\":1}' AS JSON)->>'a'", json!("1")),
        ("CAST('{\"a\":\"x\"}' AS JSON)->>'a'", json!("x")),
        ("CAST('[5,6]' AS JSON)->1", json!(6)),
        ("TRIM('  x  ')", json!("x")),
        ("TRIM(LEADING 'x' FROM 'xxaxx')", json!("axx")),
        ("TRIM(TRAILING 'x' FROM 'xxaxx')", json!("xxa")),
        ("TRIM(BOTH 'x' FROM 'xxaxx')", json!("a")),
        ("BTRIM('xxaxx', 'x')", json!("a")),
        ("SUBSTRING('hello', 2, 3)", json!("ell")),
        ("SUBSTRING('hello' FROM 2)", json!("ello")),
        ("SUBSTRING('hello', 0, 2)", json!("h")),
        ("SUBSTR('hello', 1 + 1, 2)", json!("el")),
        ("SUBSTRING(NULL, 1, 2)", json!(null)),
        ("POSITION('l' IN 'hello')", json!(3)),
        ("STRPOS('hello', 'z')", json!(0)),
        ("STRPOS(NULL, 'z')", json!(null)),
        ("LENGTH('héllo')", json!(5)),
        ("OCTET_LENGTH('héllo')", json!(6)),
        ("CHAR_LENGTH(NULL)", json!(null)),
        ("LPAD('7', 3, '0')", json!("007")),
        ("RPAD('7', 3, '0')", json!("700")),
        ("LPAD('7', 3)", json!("  7")),
        ("INITCAP('ann lee')", json!("Ann Lee")),
        ("CONCAT_WS('-', 'a', 'b')", json!("a-b")),
        ("'a' || 'b'", json!("ab")),
        ("'a' || NULL", json!(null)),
        ("MOD(7, 3)", json!(1)),
        ("POWER(2, 10)", json!(1024)),
        ("CEILING(1.2)", json!(2)),
        ("CEIL(1.2)", json!(2)),
        ("FLOOR(-1.2)", json!(-2)),
        ("ROUND(LN(1), 3)", json!(0)),
        ("ROUND(LOG(1000), 6)", json!(3)),
        ("ROUND(LOG(2, 8), 6)", json!(3)),
        ("MOD(NULL, 3)", json!(null)),
        ("IFNULL(NULL, 4)", json!(4)),
        ("NVL(5, 4)", json!(5)),
        ("NULLIF(3, 3)", json!(null)),
        ("COALESCE(NULL, NULL, 9)", json!(9)),
        ("+5", json!(5)),
        ("-(-5)", json!(5)),
        (".5 + 1.", json!(1.5)),
        ("EXTRACT(YEAR FROM '2026-03-01T05:06:07Z')", json!(2026)),
        ("EXTRACT(MONTH FROM '2026-03-01T05:06:07Z')", json!(3)),
        ("EXTRACT(DAY FROM '2026-03-01T05:06:07Z')", json!(1)),
        ("EXTRACT(HOUR FROM '2026-03-01T05:06:07Z')", json!(5)),
        ("EXTRACT(MINUTE FROM '2026-03-01T05:06:07Z')", json!(6)),
        ("EXTRACT(SECOND FROM '2026-03-01T05:06:07Z')", json!(7)),
        ("EXTRACT(DOW FROM '2026-03-01T05:06:07Z')", json!(0)),
        ("EXTRACT(ISODOW FROM '2026-03-01T05:06:07Z')", json!(7)),
        ("EXTRACT(DOY FROM '2026-03-01T05:06:07Z')", json!(60)),
        ("EXTRACT(QUARTER FROM '2026-03-01T05:06:07Z')", json!(1)),
        ("EXTRACT(WEEK FROM '2026-03-01T05:06:07Z')", json!(9)),
        ("EXTRACT(EPOCH FROM '1970-01-02T00:00:00Z')", json!(86400)),
        ("DATE_PART('year', '2026-03-01T05:06:07Z')", json!(2026)),
        ("EXTRACT(YEAR FROM NULL)", json!(null)),
        (
            "LEFT(CAST('2026-01-31T00:00:00Z' AS TIMESTAMP) + INTERVAL '2 days', 10)",
            json!("2026-02-02"),
        ),
        (
            "LEFT(CAST('2026-03-31T00:00:00Z' AS TIMESTAMP) - INTERVAL '1' MONTH, 10)",
            json!("2026-02-28"),
        ),
        (
            "LEFT(DATE_TRUNC('month', '2026-03-17T05:06:07Z'), 10)",
            json!("2026-03-01"),
        ),
        ("(1 = 1) IS TRUE", json!(true)),
        ("NULL IS TRUE", json!(false)),
        ("NULL IS NOT TRUE", json!(true)),
        ("(1 = 2) IS FALSE", json!(true)),
        ("(1 = 2) IS NOT FALSE", json!(false)),
        ("1 IS DISTINCT FROM NULL", json!(true)),
        ("NULL IS NOT DISTINCT FROM NULL", json!(true)),
        ("CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' END", json!("b")),
        ("CASE WHEN 1 = 2 THEN 'a' END", json!(null)),
        ("CASE NULL WHEN NULL THEN 'a' ELSE 'b' END", json!("b")),
        ("ARRAY[10, 20, 30][2]", json!(20)),
        ("3 = ANY(ARRAY[1, 3])", json!(true)),
        ("3 <> ALL(ARRAY[1, 3])", json!(false)),
        ("3 IN (1, NULL, 3)", json!(true)),
        ("'abc' ~ '^a'", json!(true)),
        ("'abc' ~* '^A'", json!(true)),
        ("'abc' !~ '^a'", json!(false)),
        ("'Abc' ILIKE 'a%'", json!(true)),
        ("'a%c' LIKE 'a\\%c' ESCAPE '\\'", json!(true)),
        ("'abc' LIKE 'a_c'", json!(true)),
        ("NOT (1 < 2)", json!(false)),
        ("NOT (2 <= 1)", json!(true)),
        ("NOT (1 > 2)", json!(true)),
        ("NOT (1 >= 2)", json!(true)),
        ("NOT TRUE", json!(false)),
    ];
    let queries: Vec<String> = rows
        .iter()
        .map(|(sql, _)| format!("SELECT {sql} AS v"))
        .collect();
    let checks: Vec<(&str, Expect)> = queries
        .iter()
        .zip(&rows)
        .map(|(sql, (_, v))| (sql.as_str(), ok(json!({ "v": v }))))
        .collect();
    check_sql(&checks);
}

/// What the translator does not support is refused by an error that names
/// it, never translated into something else.
#[test]
fn unsupported_sql_is_refused_by_name() {
    check_sql(&[
        (
            "SELECT name FROM people LIMIT 1 + 1",
            err("number or a parameter"),
        ),
        ("SELECT name FROM people LIMIT 1.5", err("whole number")),
        ("SELECT name FROM people WHERE SUM(age) > 1", err("HAVING")),
        (
            "SELECT LOWER(DISTINCT name) FROM people",
            err("are for aggregates"),
        ),
        ("SELECT LOWER(*) FROM people", err("means nothing")),
        (
            "SELECT LOWER(name) FILTER (WHERE age > 1) FROM people",
            err("applies to aggregates"),
        ),
        (
            "SELECT SUM(DISTINCT age) FROM people",
            err("only COUNT(DISTINCT"),
        ),
        ("SELECT MOD(1) FROM people", err("argument(s)")),
        (
            "SELECT LOWER(name) OVER () FROM people",
            err("not a window function"),
        ),
        (
            "SELECT EXTRACT(CENTURY FROM name) FROM people",
            err("not supported"),
        ),
        (
            "SELECT name FROM people WHERE name SIMILAR TO 'a'",
            err("SIMILAR TO"),
        ),
        (
            "SELECT name FROM people WHERE name LIKE 'a' ESCAPE 'x'",
            err("ESCAPE"),
        ),
        (
            "SELECT name FROM people WHERE age > ANY(ARRAY[1])",
            err("= ANY"),
        ),
        ("SELECT INTERVAL '2 days'", err("INTERVAL")),
        ("SELECT CAST(name AS BYTEA) FROM people", err("CAST to")),
        ("SELECT name FROM people FOR UPDATE", err("FOR UPDATE")),
        ("SELECT 1; SELECT 2", err("one statement at a time")),
        ("", err("no SQL statement")),
        ("EXPLAIN ANALYZE SELECT 1", err("EXPLAIN takes no option")),
        (
            "INSERT INTO people (name, name) VALUES ('a', 'b')",
            err("given twice"),
        ),
        ("INSERT INTO app.people (name) VALUES ('a')", err("alone")),
        (
            "INSERT INTO people (name) VALUES ('a') ON DUPLICATE KEY UPDATE name = 'b'",
            err("ON DUPLICATE KEY"),
        ),
        ("DELETE FROM people WHERE COUNT(*) > 1", err("aggregate")),
    ]);
}

/// Window frames, and queries over the sample people.
#[test]
fn sql_windows_and_shapes_answer_once_translated() {
    check_sql(&[
        ("SELECT name, ROW_NUMBER() OVER (ORDER BY age DESC) AS n FROM people ORDER BY n", ok(json!({"name": "Dee", "n": 1}))),
        ("SELECT name, SUM(age) OVER (ORDER BY age ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS s FROM people ORDER BY age DESC", ok(json!({"name": "Dee", "s": 75}))),
        ("SELECT name, SUM(age) OVER (ORDER BY age ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING) AS s FROM people ORDER BY age", ok(json!({"name": "Bob", "s": 55}))),
        ("SELECT name, SUM(age) OVER (ORDER BY age ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS s FROM people ORDER BY age", ok(json!({"name": "Bob", "s": 130}))),
        ("SELECT name, LAG(name) OVER (ORDER BY age) AS p FROM people ORDER BY age DESC", ok(json!({"name": "Dee", "p": "Cid"}))),
        ("SELECT COUNT(DISTINCT city) AS n FROM people", ok(json!({"n": 3}))),
        ("SELECT COUNT(*) FILTER (WHERE age > 30) AS n FROM people", ok(json!({"n": 2}))),
        ("SELECT SUM(age) FILTER (WHERE age > 99) AS n FROM people", ok(json!({"n": null}))),
        ("SELECT COUNT(*) AS n, SUM(age) AS s FROM people WHERE age > 99", ok(json!({"n": 0, "s": null}))),
        ("SELECT name FROM people ORDER BY 1 DESC FETCH FIRST 1 ROW ONLY", ok(json!({"name": "Dee"}))),
        ("SELECT name FROM people ORDER BY name LIMIT ALL OFFSET 3", ok(json!({"name": "Dee"}))),
        ("WITH old AS (SELECT name, age FROM people WHERE age > 30) SELECT COUNT(*) AS n FROM old", ok(json!({"n": 2}))),
        ("SELECT name FROM people WHERE age = (SELECT MAX(age) FROM people)", ok(json!({"name": "Dee"}))),
        ("SELECT name FROM people p WHERE EXISTS (SELECT 1 FROM people q WHERE q.city = p.city AND q._key <> p._key) ORDER BY name", ok(json!({"name": "Ann"}))),
        ("SELECT name FROM people WHERE city IN (SELECT city FROM people WHERE age = 25)", ok(json!({"name": "Bob"}))),
        ("SELECT city FROM people WHERE age = 25 UNION SELECT city FROM people WHERE age = 25", ok(json!({"city": "Lyon"}))),
        ("SELECT CASE WHEN age > 30 THEN 'old' ELSE 'young' END AS k, COUNT(*) AS n FROM people GROUP BY 1 ORDER BY 1", ok(json!({"k": "old", "n": 2}))),
    ]);
}

/// Nested SQL at every depth: translated into what the SDBQL parser reads,
/// or refused, and not refused long before it has to be (fuzz find,
/// sql_translate, 2026-12-22: `NOT` and `-` take a level too).
#[test]
fn nested_sql_is_refused_or_parses_at_every_depth() {
    let wrap = |open: &str, close: &str, n: usize| {
        format!("SELECT {}1{} AS x FROM t", open.repeat(n), close.repeat(n))
    };
    type Nested = Box<dyn Fn(usize) -> String>;
    let kinds: Vec<(&str, Nested)> = vec![
        (
            "chain of ~",
            Box::new(|n| format!("SELECT 1{} AS x", " ~ 1".repeat(n))),
        ),
        (
            "chain of !~",
            Box::new(|n| format!("SELECT 1{} AS x", " !~ 1".repeat(n))),
        ),
        (
            "chain of !~~",
            Box::new(|n| format!("SELECT a{} AS x FROM t", " !~~ 1".repeat(n))),
        ),
        (
            "ending in a sign",
            Box::new(|n| {
                format!(
                    "SELECT a FROM t WHERE a{} !~~* -3 - 9e-8",
                    " !~~ 1".repeat(n)
                )
            }),
        ),
        ("calls", Box::new(move |n| wrap("ABS(", ")", n))),
        ("signs", Box::new(move |n| wrap("-ABS(", ")", n))),
        (
            "subtractions",
            Box::new(move |n| wrap("(2 - ABS(", "))", n)),
        ),
        (
            "NOT",
            Box::new(|n| {
                format!(
                    "SELECT a FROM t WHERE {}a = 1{}",
                    "NOT (b = 2 OR ".repeat(n),
                    ")".repeat(n)
                )
            }),
        ),
        (
            "subqueries",
            Box::new(|n| {
                format!(
                    "SELECT a FROM t WHERE {}a = 1{}",
                    "a IN (SELECT a FROM t WHERE ".repeat(n),
                    ")".repeat(n)
                )
            }),
        ),
    ];
    let mut wrong = Vec::new();
    for (kind, sql) in &kinds {
        let mut deepest = 0;
        for n in 1..70 {
            let Ok(sdbql) = solidb::sql::translate_sql_to_sdbql(&sql(n)) else {
                continue;
            };
            deepest = n;
            if let Err(e) = solidb::sdbql::parser::parse(&sdbql) {
                wrong.push(format!("{kind}, {n} deep: {e}"));
            }
        }
        if deepest < 5 {
            wrong.push(format!("{kind}: refused past {deepest}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
