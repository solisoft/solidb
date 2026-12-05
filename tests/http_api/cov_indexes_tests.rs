//! The index routes' contract: every index kind and option the create
//! endpoints accept, the ones they refuse, searches through each kind, the
//! generic drop finding the index whatever its kind, and an index on a
//! sharded collection reaching its shards.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App, Opts};

const D: &str = "/_api/database/d";

#[tokio::test(flavor = "multi_thread")]
async fn regular_index_kinds_and_their_refusals() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert(
        "d",
        "c",
        &[json!({"_key": "a", "t": "hello world", "n": 1})],
    )
    .await;
    let idx = format!("{D}/index/c");
    app.assert_rows(vec![
        post(&idx, json!({"name": "nofield"}), 400, "One of 'field' or 'fields' must be provided"),
        post(&idx, json!({"name": "bad", "field": "n", "type": "sideways"}), 400, "Unknown index type: sideways"),
        post(&idx, json!({"name": "bl", "field": "n", "type": "bloom"}), 200, r#""status":"created""#),
        post(&idx, json!({"name": "ck", "field": "n", "type": "cuckoo"}), 200, r#""status":"created""#),
        post(&idx, json!({"name": "tg", "field": "t", "type": "trigram"}), 200, r#""status":"created""#),
        post(&idx, json!({"name": "ng", "fields": ["t"], "type": "ngram"}), 200, r#""status":"created""#),
        post(&idx, json!({"name": "ft", "field": "t", "type": "fulltext", "min_length": 2, "fold_accents": true}), 200, r#""status":"created""#),
        get(&idx, 200, r#""name":"bl""#),
        put(&format!("{idx}/rebuild"), Value::Null, 200, ""),
        post(&format!("{idx}/check"), Value::Null, 200, ""),
        // The generic drop finds a fulltext index as well as a regular one.
        delete(&format!("{idx}/bl"), 204, ""),
        delete(&format!("{idx}/ft"), 204, ""),
        delete(&format!("{idx}/ft"), 400, "Index 'ft' not found"),
        delete(&format!("{D}/index/nope/x"), 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn geo_indexes_answer_near_and_within() {
    let app = App::new();
    app.db("d", &["places"]).await;
    app.insert(
        "d",
        "places",
        &[
            json!({"_key": "paris", "loc": {"lat": 48.8566, "lon": 2.3522}}),
            json!({"_key": "lyon", "loc": {"lat": 45.764, "lon": 4.8357}}),
            json!({"_key": "nyc", "loc": {"lat": 40.7128, "lon": -74.006}}),
        ],
    )
    .await;
    let geo = format!("{D}/geo/places");
    app.assert_rows(vec![
        post(
            &geo,
            json!({"name": "g", "field": "loc"}),
            200,
            r#""type":"geo""#,
        ),
        get(&geo, 200, r#""g""#),
        post(
            &format!("{geo}/loc/near"),
            json!({"lat": 48.85, "lon": 2.35, "limit": 2}),
            200,
            r#""count":2"#,
        ),
        post(
            &format!("{geo}/loc/near"),
            json!({"lat": 48.85, "lon": 2.35}),
            200,
            r#""_key":"paris""#,
        ),
        // Within 500 km of Paris: Paris and Lyon, not New York.
        post(
            &format!("{geo}/loc/within"),
            json!({"lat": 48.85, "lon": 2.35, "radius": 500000.0}),
            200,
            r#""count":2"#,
        )
        .without("nyc"),
        post(
            &format!("{geo}/other/near"),
            json!({"lat": 0.0, "lon": 0.0}),
            400,
            "No geo index found on field 'other'",
        ),
        post(
            &format!("{geo}/other/within"),
            json!({"lat": 0.0, "lon": 0.0, "radius": 1.0}),
            400,
            "No geo index found on field 'other'",
        ),
        delete(&format!("{geo}/g"), 204, ""),
        post(
            &format!("{geo}/loc/near"),
            json!({"lat": 0.0, "lon": 0.0}),
            400,
            "No geo index",
        ),
        // Through the generic drop.
        post(&geo, json!({"name": "g2", "field": "loc"}), 200, "created"),
        delete(&format!("{D}/index/places/g2"), 204, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ttl_indexes_are_dropped_by_either_route() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let ttl = format!("{D}/ttl/c");
    app.assert_rows(vec![
        post(
            &ttl,
            json!({"name": "t1", "field": "at", "expire_after_seconds": 60}),
            200,
            r#""expire_after_seconds":60"#,
        ),
        get(&ttl, 200, r#""t1""#),
        delete(&format!("{ttl}/t1"), 204, ""),
        post(
            &ttl,
            json!({"name": "t2", "field": "at", "expire_after_seconds": 5}),
            200,
            "created",
        ),
        delete(&format!("{D}/index/c/t2"), 204, ""),
        get(&ttl, 200, "").without("t2"),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn vector_indexes_take_every_metric_and_quantization() {
    let app = App::new();
    app.db("d", &["v"]).await;
    app.insert(
        "d",
        "v",
        &[
            json!({"_key": "x", "e": [1.0, 0.0, 0.0], "txt": "red"}),
            json!({"_key": "y", "e": [0.0, 1.0, 0.0], "txt": "green"}),
            json!({"_key": "z", "e": [0.0, 0.0, 1.0], "txt": "blue"}),
        ],
    )
    .await;
    let vec = format!("{D}/vector/v");
    app.assert_rows(vec![
        post(&vec, json!({"name": "eu", "field": "e", "dimension": 3, "metric": "euclidean", "m": 8, "ef_construction": 50}), 200, r#""metric":"euclidean""#),
        post(&vec, json!({"name": "dp", "field": "e", "dimension": 3, "metric": "dotproduct"}), 200, r#""metric":"dot""#),
        post(&vec, json!({"name": "sq", "field": "e", "dimension": 3, "quantization": "scalar"}), 200, r#""quantization":"scalar""#),
        post(&vec, json!({"name": "bq", "field": "e", "dimension": 3, "quantization": "binary"}), 400, "binary quantization is not available"),
        post(&vec, json!({"name": "co", "field": "e", "dimension": 3}), 200, r#""metric":"cosine""#),
        get(&vec, 200, r#""eu""#),
        // Search by vector: the nearest is the same vector.
        post(&format!("{vec}/co/search"), json!({"vector": [1.0, 0.0, 0.0], "limit": 1}), 200, r#""doc_key":"x""#),
        post(&format!("{vec}/eu/search"), json!({"vector": [0.0, 0.9, 0.1], "limit": 1, "ef_search": 20}), 200, r#""doc_key":"y""#),
        post(&format!("{vec}/co/search"), json!({"vectors": [[0.0, 0.0], [1.0]], "limit": 1}), 200, r#""doc_key":"z""#),
        post(&format!("{vec}/co/search"), json!({"text": "red", "limit": 1}), 400, "").without("doc_key"),
        post(&format!("{vec}/nope/search"), json!({"text": "red", "limit": 1}), 400, "no vector index 'nope'"),
        post(&format!("{vec}/nope/search"), json!({"vector": [1.0, 0.0, 0.0], "limit": 1}), 400, "Vector Index 'nope' not found"),
        // Quantize: scalar by default, binary, and a kind that is not one.
        post(&format!("{vec}/co/quantize"), Value::Null, 200, r#""status":"quantized""#),
        post(&format!("{vec}/co/dequantize"), Value::Null, 200, r#""status":"dequantized""#),
        post(&format!("{vec}/co/quantize?type=binary"), Value::Null, 400, "binary quantization is not available"),
        post(&format!("{vec}/co/quantize?type=zip"), Value::Null, 400, "unknown quantization 'zip'"),
        delete(&format!("{vec}/dp"), 204, ""),
        get(&vec, 200, "").without(r#""dp""#),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vector_index_with_an_embedding_source_needs_a_provider() {
    let app = App::new();
    app.db("d", &["v"]).await;
    let vec = format!("{D}/vector/v");
    app.assert_rows(vec![
        post(&vec, json!({"name": "auto", "field": "emb", "dimension": 3, "embedding_source": "body", "embedding_provider": "openai", "embedding_model": "text-embedding-3-small"}), 200, r#""status":"created""#),
        // No API key is configured: the document is stored without a
        // vector rather than refused.
        post(&format!("{D}/document/v"), json!({"_key": "a", "body": "some text"}), 200, r#""_key":"a""#).without("emb"),
        // A blank text and a vector already there are left alone.
        post(&format!("{D}/document/v"), json!({"_key": "b", "body": "   "}), 200, r#""_key":"b""#).without("emb"),
        post(&format!("{D}/document/v"), json!({"_key": "c", "body": "x", "emb": [1.0, 0.0, 0.0]}), 200, r#""emb":[1.0,0.0,0.0]"#),
        post(&format!("{D}/document/v"), json!(["not", "an", "object"]), 400, ""),
        // A text search needs the provider too.
        post(&format!("{vec}/auto/search"), json!({"text": "hello", "limit": 1}), 400, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hybrid_search_fuses_vector_and_text() {
    let app = App::new();
    app.db("d", &["h"]).await;
    app.insert(
        "d",
        "h",
        &[
            json!({"_key": "a", "e": [1.0, 0.0], "t": "rust database"}),
            json!({"_key": "b", "e": [0.0, 1.0], "t": "python notebook"}),
        ],
    )
    .await;
    app.call(
        "POST",
        &format!("{D}/vector/h"),
        json!({"name": "vi", "field": "e", "dimension": 2}),
    )
    .await;
    app.call(
        "POST",
        &format!("{D}/index/h"),
        json!({"name": "ft", "field": "t", "type": "fulltext"}),
    )
    .await;
    let url = format!("{D}/hybrid/h/search");
    let body = |fusion: Option<&str>| {
        let mut b = json!({"vector": [1.0, 0.0], "text_query": "rust", "vector_index": "vi", "fulltext_field": "t", "limit": 1, "vector_weight": 0.7, "text_weight": 0.3});
        if let Some(f) = fusion {
            b["fusion"] = json!(f);
        }
        b
    };
    app.assert_rows(vec![
        post(&url, body(None), 200, r#""count":1"#),
        post(&url, body(Some("rrf")), 200, r#""a""#),
        post(&url, body(Some("weighted")), 200, r#""a""#),
        post(
            &url,
            body(Some("median")),
            400,
            "Invalid fusion method 'median'",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_on_a_sharded_collection_reaches_its_shards() {
    let app = App::with(Opts {
        keyfile: true,
        sync_log: true,
        coordinator: true,
        manager: false,
        ..Default::default()
    });
    app.db("d", &[]).await;
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "s", "numShards": 2}),
    )
    .await;
    app.insert(
        "d",
        "s",
        &[json!({"_key": "a", "n": 1}), json!({"_key": "b", "n": 2})],
    )
    .await;
    app.assert_rows(vec![
        post(
            &format!("{D}/index/s"),
            json!({"name": "byn", "field": "n"}),
            200,
            "created",
        ),
        get(&format!("{D}/index/s_s0"), 200, r#""byn""#),
        get(&format!("{D}/index/s_s1"), 200, r#""byn""#),
        post(
            &format!("{D}/geo/s"),
            json!({"name": "g", "field": "loc"}),
            200,
            "created",
        ),
        get(&format!("{D}/geo/s_s1"), 200, r#""g""#),
        delete(&format!("{D}/index/s/byn"), 204, ""),
        get(&format!("{D}/index/s_s0"), 200, "").without("byn"),
        delete(&format!("{D}/geo/s/g"), 204, ""),
        get(&format!("{D}/geo/s_s1"), 200, "").without(r#""g""#),
    ])
    .await;
    let ops: Vec<String> = app
        .sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 1000)
        .into_iter()
        .filter(|e| e.collection.starts_with("s"))
        .map(|e| format!("{:?}", e.operation))
        .collect();
    assert!(ops.iter().any(|o| o == "DropIndex"), "{ops:?}");
}
