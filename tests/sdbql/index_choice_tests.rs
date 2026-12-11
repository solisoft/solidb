//! Two indexes the FILTER can read using as many fields each, one far more
//! selective: `customer_id == @c AND campaign_id == @k` over
//! `(customer_id, perimeter_id)` and `(campaign_id, perimeter_id,
//! requirement_id)`. The planner took the shorter index without counting,
//! and read every answer of the customer (75 M on a seeded base, the
//! campaign's 9,000 at most) or, past a quarter of the collection, all of
//! it. Every index the FILTER can read is now counted.

use serde_json::{json, Value};
use solidb::parse;
use solidb::sdbql::QueryExecutor;
use solidb::storage::{IndexType, StorageEngine};
use std::collections::HashMap;
use tempfile::TempDir;

const DB: &str = "choice";
const CAMPAIGNS: usize = 200;
const PERIMETERS: usize = 20;
const REQUIREMENTS: usize = 5;

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("answers".to_string(), None).unwrap();
    let answers = db.get_collection("answers").unwrap();
    let mut docs = Vec::new();
    for c in 0..CAMPAIGNS {
        for p in 0..PERIMETERS {
            for r in 0..REQUIREMENTS {
                // One customer holds nine campaigns in ten.
                let customer = if c % 10 == 9 { "other" } else { "big" };
                docs.push(json!({
                    "customer_id": customer,
                    "campaign_id": format!("camp{c}"),
                    "perimeter_id": format!("p{p}"),
                    "requirement_id": format!("r{r}"),
                }));
            }
        }
    }
    answers.insert_batch(docs).unwrap();
    for (name, fields, unique) in [
        (
            "idx_campaign",
            vec!["campaign_id", "perimeter_id", "requirement_id"],
            true,
        ),
        (
            "idx_customer_perimeter",
            vec!["customer_id", "perimeter_id"],
            false,
        ),
        (
            "idx_customer_linked",
            vec!["customer_id", "linked_actions"],
            false,
        ),
    ] {
        answers
            .create_index(
                name.to_string(),
                fields.into_iter().map(String::from).collect(),
                IndexType::Persistent,
                unique,
            )
            .unwrap();
    }
    (engine, tmp)
}

fn exec<'a>(engine: &'a StorageEngine, binds: &Value) -> QueryExecutor<'a> {
    let binds: HashMap<String, Value> = serde_json::from_value(binds.clone()).unwrap();
    QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), binds)
}

#[test]
fn the_more_selective_index_is_read_whatever_the_shape() {
    let (engine, _tmp) = engine();
    let one = PERIMETERS * REQUIREMENTS;
    let perimeters: Vec<String> = (0..3).map(|p| format!("p{p}")).collect();
    let cases = [
        (
            "d.customer_id == @c AND d.campaign_id == @k",
            json!({"c": "big", "k": "camp7"}),
            one,
        ),
        (
            "d.customer_id == @c FILTER d.campaign_id == @k",
            json!({"c": "big", "k": "camp7"}),
            one,
        ),
        (
            "d.customer_id == @c AND d.campaign_id IN @k",
            json!({"c": "big", "k": ["camp1", "camp2", "camp3"]}),
            3 * one,
        ),
        // Both indexes use two fields here: the customer's and the
        // perimeters', or the campaigns' and the perimeters'.
        (
            "d.customer_id == @c AND d.campaign_id IN @k AND d.perimeter_id IN @p",
            json!({"c": "big", "k": ["camp1", "camp2"], "p": perimeters}),
            2 * 3 * REQUIREMENTS,
        ),
    ];
    for (filter, binds, expected) in cases {
        let q = format!("FOR d IN answers FILTER {filter} RETURN d");
        let query = parse(&q).unwrap();
        let rows = exec(&engine, &binds).execute(&query).unwrap();
        assert_eq!(rows.len(), expected, "{filter}");
        let explained = exec(&engine, &binds).explain(&query).unwrap();
        assert_eq!(
            explained.collections[0].index_used.as_deref(),
            Some("idx_campaign"),
            "{filter}: {:?}",
            explained.collections[0]
        );
        assert_eq!(explained.documents_scanned, expected, "{filter}");
    }
}

/// The customer's index stays the choice when it is the selective one.
#[test]
fn the_customer_index_is_kept_when_it_reads_less() {
    let (engine, _tmp) = engine();
    let q = "FOR d IN answers FILTER d.customer_id == @c AND d.campaign_id >= @k RETURN d";
    let binds = json!({"c": "other", "k": "camp"});
    let query = parse(q).unwrap();
    let rows = exec(&engine, &binds).execute(&query).unwrap();
    assert_eq!(rows.len(), CAMPAIGNS / 10 * PERIMETERS * REQUIREMENTS);
    let explained = exec(&engine, &binds).explain(&query).unwrap();
    assert_eq!(
        explained.collections[0].index_used.as_deref(),
        Some("idx_customer_perimeter"),
        "{:?}",
        explained.collections[0]
    );
}
