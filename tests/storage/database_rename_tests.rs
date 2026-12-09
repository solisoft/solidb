//! Renaming a database (card #1334): only the catalog moves. Documents,
//! indexes and id counters stay where they are, the old name is free again,
//! and nothing cached under it leaks into the database that takes it next.

use serde_json::json;
use solidb::storage::{IndexType, StorageEngine};
use tempfile::TempDir;

fn engine(dir: &TempDir) -> StorageEngine {
    let engine = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    engine
}

fn fill(engine: &StorageEngine, db: &str, coll: &str, n: usize) {
    let database = engine.get_database(db).unwrap();
    database.create_collection(coll.to_string(), None).unwrap();
    let c = database.get_collection(coll).unwrap();
    for i in 0..n {
        c.insert(json!({"_key": format!("k{i:03}"), "n": i}))
            .unwrap();
    }
}

fn count(engine: &StorageEngine, db: &str, query: &str) -> Vec<serde_json::Value> {
    let parsed = solidb::sdbql::parse(query).unwrap();
    solidb::sdbql::QueryExecutor::with_database(engine, db.to_string())
        .execute(&parsed)
        .unwrap()
}

#[test]
fn a_renamed_database_keeps_its_documents_indexes_and_counters() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir);
    engine.create_database("shop".into()).unwrap();
    fill(&engine, "shop", "items", 30);
    fill(&engine, "shop", "orders", 5);
    engine
        .get_database("shop")
        .unwrap()
        .get_collection("items")
        .unwrap()
        .create_index(
            "by_n".into(),
            vec!["n".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
    engine.create_database("other".into()).unwrap();
    fill(&engine, "other", "items", 3);

    engine.rename_database("shop", "store").unwrap();

    let databases = engine.list_databases();
    assert!(databases.contains(&"store".to_string()));
    assert!(!databases.contains(&"shop".to_string()));
    assert!(engine.get_database("shop").is_err());

    let store = engine.get_database("store").unwrap();
    let mut colls = store.list_collections();
    colls.sort();
    assert_eq!(colls, vec!["items", "orders"]);
    let items = store.get_collection("items").unwrap();
    assert_eq!(items.count(), 30);
    assert_eq!(items.get("k007").unwrap().to_value()["n"], 7);
    let ranged = items.index_lookup_gte("n", &json!(25), None).unwrap();
    assert_eq!(ranged.len(), 5, "the index came along");
    assert_eq!(
        count(
            &engine,
            "store",
            "RETURN LENGTH(FOR d IN items FILTER d.n >= 10 RETURN 1)"
        ),
        vec![json!(20)]
    );

    // A collection created afterwards gets a keyspace of its own, not one
    // of the existing collections'.
    fill(&engine, "store", "fresh", 2);
    assert_eq!(store.get_collection("fresh").unwrap().count(), 2);
    assert_eq!(store.get_collection("items").unwrap().count(), 30);
    assert_eq!(store.get_collection("orders").unwrap().count(), 5);

    // The neighbour is untouched.
    let other = engine.get_database("other").unwrap();
    assert_eq!(other.get_collection("items").unwrap().count(), 3);
}

#[test]
fn a_rename_survives_a_restart() {
    let dir = TempDir::new().unwrap();
    {
        let engine = engine(&dir);
        engine.create_database("before".into()).unwrap();
        fill(&engine, "before", "items", 12);
        engine.rename_database("before", "after").unwrap();
    }
    let engine = engine(&dir);
    assert!(!engine.list_databases().contains(&"before".to_string()));
    let after = engine.get_database("after").unwrap();
    assert_eq!(after.get_collection("items").unwrap().count(), 12);
    assert_eq!(after.list_collections(), vec!["items"]);
}

#[test]
fn the_old_name_is_free_and_starts_empty() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir);
    engine.create_database("app".into()).unwrap();
    fill(&engine, "app", "items", 4);
    // Cache a result under the old name.
    assert_eq!(
        count(&engine, "app", "RETURN LENGTH(FOR d IN items RETURN 1)"),
        vec![json!(4)]
    );

    engine.rename_database("app", "app_old").unwrap();
    engine.create_database("app".into()).unwrap();
    assert!(engine
        .get_database("app")
        .unwrap()
        .list_collections()
        .is_empty());
    fill(&engine, "app", "items", 1);
    assert_eq!(
        count(&engine, "app", "RETURN LENGTH(FOR d IN items RETURN 1)"),
        vec![json!(1)],
        "nothing read under the old name is served to its new owner"
    );
    assert_eq!(
        engine
            .get_database("app_old")
            .unwrap()
            .get_collection("items")
            .unwrap()
            .count(),
        4
    );

    // Renaming back onto a taken name is refused; the dropped one frees it.
    assert!(engine.rename_database("app_old", "app").is_err());
    engine.delete_database("app").unwrap();
    let freed = (0..200).any(|_| {
        if engine.rename_database("app_old", "app").is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        false
    });
    assert!(freed, "a dropped name can be taken by a rename");
    let app = engine.get_database("app").unwrap();
    assert_eq!(app.get_collection("items").unwrap().count(), 4);
}

#[test]
fn renames_that_cannot_be_done_are_refused() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir);
    engine.create_database("a".into()).unwrap();
    engine.create_database("b".into()).unwrap();
    fill(&engine, "a", "items", 1);

    assert!(engine.rename_database("_system", "sys").is_err());
    assert!(engine.rename_database("a", "_system").is_err());
    assert!(engine.rename_database("a", "b").is_err(), "taken");
    assert!(engine.rename_database("a", "a").is_err(), "same name");
    assert!(engine.rename_database("a", "").is_err());
    assert!(engine.rename_database("a", "x:y").is_err());
    assert!(engine.rename_database("missing", "c").is_err());

    // Nothing moved.
    assert_eq!(
        engine
            .get_database("a")
            .unwrap()
            .get_collection("items")
            .unwrap()
            .count(),
        1
    );
    assert!(engine.get_database("_system").is_ok());
}
