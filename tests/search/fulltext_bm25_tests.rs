//! Fulltext ranking: BM25 over the index's own statistics.
//!
//! Up to 2.3.1 a hit scored +10 per occurrence of a query word and +5 per
//! word within two edits of one, with no weight for how rare a word is, so a
//! chunk full of "les", "des", "pour" outranked the one holding the word the
//! query was about. These tests pin the ranking, not the score's scale.

use serde_json::json;
use solidb::storage::{Collection, StorageEngine};
use solidb::{parse, QueryExecutor};
use tempfile::TempDir;

fn engine_with(docs: &[(&str, &str)]) -> (StorageEngine, Collection, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_collection("chunks".into(), None).unwrap();
    let chunks = engine.get_collection("chunks").unwrap();
    chunks
        .create_fulltext_index("ft_text".into(), vec!["text".into()], None)
        .unwrap();
    for (key, text) in docs {
        chunks.insert(json!({"_key": key, "text": text})).unwrap();
    }
    (engine, chunks, tmp)
}

fn keys(engine: &StorageEngine, q: &str) -> Vec<String> {
    let out = QueryExecutor::new(engine)
        .execute(&parse(q).unwrap())
        .unwrap_or_else(|e| panic!("{q}: {e}"));
    out[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["doc"]["_key"].as_str().unwrap().to_string())
        .collect()
}

/// Common words, however often they occur, weigh less than the rare word.
#[test]
fn rare_word_outranks_repeated_common_words() {
    let mut docs: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("filler{i}"),
                "les notes des réunions pour les équipes".to_string(),
            )
        })
        .collect();
    docs.push((
        "common".into(),
        "les réunions des équipes pour les équipes des réunions pour les notes".into(),
    ));
    docs.push((
        "rare".into(),
        "réplication asynchrone entre deux nœuds".into(),
    ));
    let docs: Vec<(&str, &str)> = docs.iter().map(|(k, t)| (k.as_str(), t.as_str())).collect();
    let (engine, chunks, _tmp) = engine_with(&docs);

    let hits = chunks
        .fulltext_search("les réunions de réplication pour les équipes", None, 5)
        .unwrap();
    assert_eq!(hits[0].doc_key, "rare", "{hits:?}");
    assert_eq!(hits[0].matched_terms, vec!["réplication".to_string()]);
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));

    let via_sdbql = keys(
        &engine,
        r#"RETURN FULLTEXT("chunks", "text", "les réunions de réplication pour les équipes")"#,
    );
    assert_eq!(via_sdbql[0], "rare");
}

/// Only the best candidates are loaded and scored. They used to be picked by
/// how many query words they held, so 200 chunks holding three common words
/// filled the pool and the one holding the rare word was never scored.
#[test]
fn candidate_pool_keeps_the_rare_word() {
    let mut docs: Vec<(String, String)> = (0..200)
        .map(|i| (format!("f{i:03}"), "les notes pour les équipes".to_string()))
        .collect();
    docs.push(("rare".into(), "procédure de réplication".into()));
    let docs: Vec<(&str, &str)> = docs.iter().map(|(k, t)| (k.as_str(), t.as_str())).collect();
    let (_engine, chunks, _tmp) = engine_with(&docs);

    let hits = chunks
        .fulltext_search("réplication pour les équipes notes", None, 10)
        .unwrap();
    assert_eq!(hits[0].doc_key, "rare", "{hits:?}");
}

/// A longer field with the same occurrences ranks lower.
#[test]
fn shorter_field_ranks_higher_for_same_occurrences() {
    let (_engine, chunks, _tmp) = engine_with(&[
        ("short", "sauvegarde incrémentale"),
        (
            "long",
            "sauvegarde complète du serveur avec rotation quotidienne hebdomadaire \
             mensuelle et vérification des archives",
        ),
    ]);
    let hits = chunks.fulltext_search("sauvegarde", None, 10).unwrap();
    assert_eq!(hits[0].doc_key, "short", "{hits:?}");
    assert!(hits[0].score > hits[1].score);
}

/// The distance lets a misspelt query word score, as half an occurrence,
/// in documents found through another word.
#[test]
fn fuzzy_match_counts_within_the_distance() {
    let (engine, _chunks, _tmp) = engine_with(&[
        ("typo", "configurer la réplication du cluster"),
        ("plain", "configurer le cluster"),
    ]);
    // "replicaton" has no postings: candidates come from "cluster".
    let exact = keys(
        &engine,
        r#"RETURN FULLTEXT("chunks", "text", "réplicaton cluster", 0)"#,
    );
    assert_eq!(exact.len(), 2);
    let fuzzy = keys(
        &engine,
        r#"RETURN FULLTEXT("chunks", "text", "réplicaton cluster", 2)"#,
    );
    assert_eq!(fuzzy[0], "typo", "{fuzzy:?}");
}

/// The allowed edits shrink with the word: at distance 2 a three-letter word
/// gets one edit, so "dix" (two edits from "des") no longer matches it.
#[test]
fn short_words_get_fewer_edits() {
    let (engine, _chunks, _tmp) = engine_with(&[("far", "cluster dix")]);
    let hits = QueryExecutor::new(&engine)
        .execute(&parse(r#"RETURN FULLTEXT("chunks", "text", "cluster des", 2)"#).unwrap())
        .unwrap();
    let hits = hits[0].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["matched"], json!(["cluster"]), "{hits:?}");
}

/// `BM25(doc.field, q)` reads its corpus from the document's collection
/// (card #1199): a term in one document weighs more than a term in all of
/// them, and every score matches BM25 over statistics counted here.
#[test]
fn bm25_function_weighs_terms_by_the_collection() {
    use solidb::storage::{bm25_score, tokenize};
    use std::collections::HashMap;
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database("bm".into()).unwrap();
    let db = engine.get_database("bm").unwrap();
    db.create_collection("docs".into(), None).unwrap();
    let coll = db.get_collection("docs").unwrap();
    // "common" in every document, "rare" in one; same lengths.
    let mut texts = vec![
        ("a".to_string(), "common filler words here".to_string()),
        ("b".to_string(), "rare filler words here".to_string()),
    ];
    let vocab = ["alpha", "beta", "gamma", "delta", "common", "omega"];
    let mut x = 7u64;
    for i in 0..200 {
        let mut words = vec!["common".to_string()];
        for _ in 0..(1 + i % 7) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            words.push(vocab[(x % vocab.len() as u64) as usize].to_string());
        }
        texts.push((format!("n{i}"), words.join(" ")));
    }
    for (k, t) in &texts {
        coll.insert(json!({"_key": k, "body": {"text": t}}))
            .unwrap();
    }
    // A document without the field and one with a number: not in the corpus.
    coll.insert(json!({"_key": "none"})).unwrap();
    coll.insert(json!({"_key": "num", "body": {"text": 3}}))
        .unwrap();

    let query = "common rare gamma";
    let terms = tokenize(query);
    let docs: Vec<Vec<String>> = texts.iter().map(|(_, t)| tokenize(t)).collect();
    let avg = docs.iter().map(Vec::len).sum::<usize>() as f64 / docs.len() as f64;
    let mut df: HashMap<String, usize> = HashMap::new();
    for t in &terms {
        df.insert(t.clone(), docs.iter().filter(|d| d.contains(t)).count());
    }

    let rows = QueryExecutor::with_database(&engine, "bm".to_string())
        .execute(
            &parse(&format!(
                "FOR d IN docs FILTER IS_STRING(d.body.text) \
                 RETURN {{k: d._key, s: BM25(d.body.text, '{query}')}}"
            ))
            .unwrap(),
        )
        .unwrap();
    let got: HashMap<String, f64> = rows
        .iter()
        .map(|r| {
            (
                r["k"].as_str().unwrap().to_string(),
                r["s"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(got.len(), texts.len());
    for ((k, _), d) in texts.iter().zip(&docs) {
        let want = bm25_score(&terms, d, d.len(), avg, docs.len(), &df);
        assert!((got[k] - want).abs() < 1e-9, "{k}: {} vs {want}", got[k]);
    }
    assert!(
        got["b"] > 2.0 * got["a"],
        "rare {} vs common {}",
        got["b"],
        got["a"]
    );
}

/// BM25 by hand: Lucene's idf, k1 = 1.5, b = 0.75, and each field's length
/// over the average length of that field across the collection (card
/// #1222: it was the average of the candidates scored, so a two-word query
/// mixed a word of short documents and a word of long ones otherwise).
fn bm25_by_hand(corpus: &[(&str, &str)], terms: &[&str], key: &str) -> f64 {
    let words = |t: &str| t.split_whitespace().map(str::to_string).collect::<Vec<_>>();
    let n = corpus.len() as f64;
    let avg = corpus.iter().map(|(_, t)| words(t).len()).sum::<usize>() as f64 / n;
    let doc = words(corpus.iter().find(|(k, _)| *k == key).unwrap().1);
    terms
        .iter()
        .map(|term| {
            let df = corpus
                .iter()
                .filter(|(_, t)| words(t).iter().any(|w| w == term))
                .count() as f64;
            let tf = doc.iter().filter(|w| w == term).count() as f64;
            if tf == 0.0 {
                return 0.0;
            }
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            let norm = 1.5 * (1.0 - 0.75 + 0.75 * doc.len() as f64 / avg);
            idf * tf * 2.5 / (tf + norm)
        })
        .sum()
}

#[test]
fn scores_are_bm25_over_the_collection() {
    let mut corpus: Vec<(String, String)> = vec![
        ("a1".into(), "alpha beta".into()),
        ("a2".into(), "alpha alpha gamma".into()),
        (
            "o1".into(),
            "omega delta delta delta delta delta delta delta delta delta delta delta".into(),
        ),
        (
            "o2".into(),
            "omega omega epsilon epsilon epsilon epsilon epsilon epsilon epsilon epsilon epsilon"
                .into(),
        ),
        ("ao".into(), "alpha omega theta theta theta".into()),
    ];
    for i in 0..20 {
        corpus.push((
            format!("f{i}"),
            "filler words that hold neither term of the query here".into(),
        ));
    }
    let corpus: Vec<(&str, &str)> = corpus
        .iter()
        .map(|(k, t)| (k.as_str(), t.as_str()))
        .collect();
    let (_engine, chunks, _tmp) = engine_with(&corpus);
    for (query, terms) in [
        ("alpha omega", vec!["alpha", "omega"]),
        ("alpha", vec!["alpha"]),
        ("omega", vec!["omega"]),
    ] {
        let hits = chunks.fulltext_search(query, None, 10).unwrap();
        assert!(!hits.is_empty(), "{query}");
        for hit in &hits {
            let want = bm25_by_hand(&corpus, &terms, &hit.doc_key);
            assert!(
                (hit.score - want).abs() <= 1e-9 * want.abs().max(1.0),
                "{query}: {} scored {}, BM25 gives {want}",
                hit.doc_key,
                hit.score
            );
        }
    }
    // A document's score for a word does not depend on the other words
    // asked with it.
    let alone = chunks.fulltext_search("alpha", None, 10).unwrap();
    let mixed = chunks.fulltext_search("alpha omega", None, 10).unwrap();
    let a1 = |hits: &[solidb::storage::FulltextMatch]| {
        hits.iter().find(|h| h.doc_key == "a1").unwrap().score
    };
    assert!((a1(&alone) - a1(&mixed)).abs() < 1e-12);
}

/// The average follows the writes.
#[test]
fn the_average_length_follows_the_writes() {
    let (_engine, chunks, _tmp) = engine_with(&[("a", "alpha beta"), ("b", "gamma delta")]);
    let before = chunks.fulltext_search("alpha", None, 10).unwrap()[0].score;
    chunks
        .insert(json!({"_key": "long", "text": "zeta zeta zeta zeta zeta zeta zeta zeta zeta zeta zeta zeta"}))
        .unwrap();
    let after = chunks.fulltext_search("alpha", None, 10).unwrap()[0].score;
    let corpus = [
        ("a", "alpha beta"),
        ("b", "gamma delta"),
        (
            "long",
            "zeta zeta zeta zeta zeta zeta zeta zeta zeta zeta zeta zeta",
        ),
    ];
    let want = bm25_by_hand(&corpus, &["alpha"], "a");
    assert!(
        (after - want).abs() <= 1e-9 * want,
        "{after} against {want}"
    );
    assert!(
        after > before,
        "a short document weighs more beside a long one"
    );
}
