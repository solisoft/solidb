use serde_json::{json, Value};
use solidb::sdbql::executor::QueryExecutor;
use solidb::sdbql::parser::Parser;
use solidb::storage::document::Document;
use solidb::storage::engine::StorageEngine;
use std::sync::Arc;
use tempfile::tempdir;

fn setup_test_db() -> (Arc<StorageEngine>, String) {
    let dir = tempdir().unwrap();
    let engine = StorageEngine::new(dir.path()).unwrap();
    engine.initialize().unwrap();
    (Arc::new(engine), dir.path().to_str().unwrap().to_string())
}

#[test]
fn test_create_materialized_view_basic() {
    let (engine, _dir) = setup_test_db();

    // Create source collection and data
    engine.create_collection("users".to_string(), None).unwrap();
    let users = engine.get_collection("users").unwrap();
    users.insert(json!({"name": "Alice", "age": 30})).unwrap();
    users.insert(json!({"name": "Bob", "age": 25})).unwrap();
    users.insert(json!({"name": "Charlie", "age": 35})).unwrap();

    // Create View
    let query_str =
        "CREATE MATERIALIZED VIEW older_users AS FOR u IN users FILTER u.age >= 30 RETURN u";
    let mut parser = Parser::new(query_str).unwrap();
    let query = parser.parse().unwrap();
    let executor = QueryExecutor::new(&engine);
    let result = executor.execute(&query).unwrap();

    assert!(!result.is_empty());
    assert_eq!(
        result[0],
        Value::String("Materialized view 'older_users' created".to_string())
    );

    // Verify _views metadata
    let views = engine.get_collection("_system:_views").unwrap();
    let meta = views.get("older_users").unwrap();
    assert_eq!(meta.get("_key").unwrap(), "older_users");
    assert_eq!(meta.get("type").unwrap(), "materialized");
    assert_eq!(
        meta.get("query_text").unwrap(),
        "FOR u IN users FILTER u.age >= 30 RETURN u"
    );

    // Verify View Data
    // View creation uses _system prefix if no DB.
    // The executor logic: if db is None -> _system.
    // Create view name: _system:older_users
    let view = engine.get_collection("_system:older_users").unwrap();
    assert_eq!(view.count(), 2);

    let docs = view.scan(None);
    let names: Vec<String> = docs
        .iter()
        .map(|d: &Document| d.get("name").unwrap().as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"Alice".to_string()));
    assert!(names.contains(&"Charlie".to_string()));
    assert!(!names.contains(&"Bob".to_string())); // Bob is 25
}

#[test]
fn test_refresh_materialized_view() {
    let (engine, _dir) = setup_test_db();

    // Setup
    engine
        .create_collection("products".to_string(), None)
        .unwrap();
    let products = engine.get_collection("products").unwrap();
    products.insert(json!({"name": "A", "price": 100})).unwrap();

    let executor = QueryExecutor::new(&engine);

    // Create View
    let create_q = "CREATE MATERIALIZED VIEW expensive_products AS FOR p IN products FILTER p.price > 50 RETURN p";
    let mut parser = Parser::new(create_q).unwrap();
    let query = parser.parse().unwrap();
    executor.execute(&query).unwrap();

    let view = engine.get_collection("_system:expensive_products").unwrap();
    assert_eq!(view.count(), 1);

    // Update Source Data
    products.insert(json!({"name": "B", "price": 200})).unwrap();
    products.insert(json!({"name": "C", "price": 10})).unwrap(); // Should be filtered out

    // Verify View is stale
    assert_eq!(view.count(), 1);

    // Refresh View
    let refresh_q = "REFRESH MATERIALIZED VIEW expensive_products";
    let mut parser = Parser::new(refresh_q).unwrap();
    let query = parser.parse().unwrap();
    let result = executor.execute(&query).unwrap();

    assert_eq!(
        result[0],
        Value::String("Materialized view 'expensive_products' refreshed".to_string())
    );

    // Verify View is updated
    // count might need recalculation if not auto? insert_batch updates count.
    // truncate updates count?
    // Let's verify data directly.
    assert_eq!(view.count(), 2);

    let docs = view.scan(None);
    let names: Vec<String> = docs
        .iter()
        .map(|d: &Document| d.get("name").unwrap().as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"A".to_string()));
    assert!(names.contains(&"B".to_string()));
    assert!(!names.contains(&"C".to_string()));
}

#[test]
fn test_create_materialized_view_with_refresh_schedule() {
    let (engine, _dir) = setup_test_db();
    engine.create_collection("users".to_string(), None).unwrap();
    let users = engine.get_collection("users").unwrap();
    users.insert(json!({"name": "Alice", "age": 30})).unwrap();

    let query_str =
        "CREATE MATERIALIZED VIEW adults REFRESH \"5m\" AS FOR u IN users FILTER u.age >= 18 RETURN u";
    let mut parser = Parser::new(query_str).unwrap();
    let query = parser.parse().unwrap();

    // The schedule is captured on the AST clause.
    let clause = query.create_materialized_view_clause.as_ref().unwrap();
    assert_eq!(clause.refresh_schedule.as_deref(), Some("5m"));

    let executor = QueryExecutor::new(&engine);
    executor.execute(&query).unwrap();

    // ...and persisted into the _views metadata for the background worker.
    let views = engine.get_collection("_system:_views").unwrap();
    let meta = views.get("adults").unwrap();
    assert_eq!(meta.get("refresh_schedule").unwrap(), "5m");
}

#[test]
fn test_materialized_view_without_schedule_has_null_refresh() {
    let (engine, _dir) = setup_test_db();
    engine.create_collection("users".to_string(), None).unwrap();

    let query_str = "CREATE MATERIALIZED VIEW everyone AS FOR u IN users RETURN u";
    let mut parser = Parser::new(query_str).unwrap();
    let query = parser.parse().unwrap();
    let clause = query.create_materialized_view_clause.as_ref().unwrap();
    assert_eq!(clause.refresh_schedule, None);

    QueryExecutor::new(&engine).execute(&query).unwrap();
    let views = engine.get_collection("_system:_views").unwrap();
    let meta = views.get("everyone").unwrap();
    // Stored as JSON null when there's no schedule.
    assert!(meta
        .get("refresh_schedule")
        .map(|v| v.is_null())
        .unwrap_or(true));
}

/// `CREATE_VIEW` (search views) and materialized views share `_views`, keyed
/// by name. Creating a search view over a materialized view's name used to
/// replace its definition, silently dropping its query and refresh schedule.
#[test]
fn test_create_view_does_not_overwrite_materialized_view() {
    let (engine, _dir) = setup_test_db();
    engine.create_collection("users".to_string(), None).unwrap();

    let mv = Parser::new("CREATE MATERIALIZED VIEW adults AS FOR u IN users RETURN u")
        .unwrap()
        .parse()
        .unwrap();
    QueryExecutor::new(&engine).execute(&mv).unwrap();

    let principal = solidb::sdbql::QueryPrincipal::from_roles("tester", vec!["editor".into()]);
    let run = |q: &str| {
        let query = Parser::new(q).unwrap().parse().unwrap();
        QueryExecutor::with_database(&engine, "_system".to_string())
            .with_principal(principal.clone())
            .execute(&query)
    };

    let err = run(r#"RETURN CREATE_VIEW("adults", {collection: "users"})"#).unwrap_err();
    assert!(err.to_string().contains("materialized"), "{err}");
    let meta = engine
        .get_collection("_system:_views")
        .unwrap()
        .get("adults")
        .unwrap();
    assert_eq!(meta.get("type").unwrap(), "materialized");

    // A search view can still replace another search view.
    run(r#"RETURN CREATE_VIEW("people", {collection: "users"})"#).unwrap();
    run(r#"RETURN CREATE_VIEW("people", {collection: "users", fields: ["name"]})"#).unwrap();
}

/// A refresh cut short by a kill is redone once the server is back (card
/// #1186): the schedule is kept in `_views`, and the worker's next-due map,
/// in memory, starts empty, so a view an hour from its next refresh is
/// refreshed on the worker's first pass after a restart, not an hour later.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_view_cut_short_is_refreshed_after_a_restart() {
    use solidb::queue::QueueWorker;
    use solidb::scripting::ScriptStats;
    let dir = tempdir().unwrap();
    let count = |engine: &StorageEngine| -> Value {
        let executor = QueryExecutor::with_database(engine, "_system".to_string());
        let mut parser = Parser::new("FOR v IN hourly COLLECT WITH COUNT INTO n RETURN n").unwrap();
        executor.execute(&parser.parse().unwrap()).unwrap()[0].clone()
    };
    {
        let engine = StorageEngine::new(dir.path()).unwrap();
        engine.initialize().unwrap();
        let db = engine.get_database("_system").unwrap();
        db.create_collection("readings".to_string(), None).unwrap();
        let readings = db.get_collection("readings").unwrap();
        for i in 0..10 {
            readings.insert(json!({"n": i})).unwrap();
        }
        let executor = QueryExecutor::with_database(&engine, "_system".to_string());
        let mut parser = Parser::new(
            "CREATE MATERIALIZED VIEW hourly REFRESH \"1h\" AS FOR r IN readings RETURN r",
        )
        .unwrap();
        executor.execute(&parser.parse().unwrap()).unwrap();
        assert_eq!(count(&engine), json!(10));
        // More rows, then a refresh killed after it emptied the view.
        for i in 10..25 {
            readings.insert(json!({"n": i})).unwrap();
        }
        let hourly = db.get_collection("hourly").unwrap();
        assert!(hourly.truncate().is_err());
        assert!(hourly.insert(json!({"n": 123})).is_err());
        hourly.replace_view_rows(Vec::new()).unwrap();
        assert_eq!(count(&engine), json!(0));
        // No clean shutdown: the process is gone.
    }
    let engine = Arc::new(StorageEngine::new(dir.path()).unwrap());
    engine.initialize().unwrap();
    let worker = Arc::new(QueueWorker::new(
        engine.clone(),
        Arc::new(ScriptStats::default()),
    ));
    let notify = worker.notifier();
    let running = tokio::spawn(worker.clone().start());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let _ = notify.send(());
        if count(&engine) == json!(25) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the view holds {} rows 20 s after the restart, not 25",
            count(&engine)
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    running.abort();
}

#[test]
fn failed_materialization_preserves_last_good_generation() {
    let (engine, _dir) = setup_test_db();
    engine.create_collection("source".into(), None).unwrap();
    let src = engine.get_collection("source").unwrap();
    src.insert(json!({"group_id":"g"})).unwrap();
    let executor = QueryExecutor::new(&engine);
    let run = |text: &str| executor.execute(&Parser::new(text).unwrap().parse().unwrap());
    run("CREATE MATERIALIZED VIEW summary AS FOR d IN source RETURN {_key:d.group_id}").unwrap();
    src.insert(json!({"group_id":"g"})).unwrap();
    assert!(run("REFRESH MATERIALIZED VIEW summary").is_err());
    let target = engine.get_collection("_system:summary").unwrap();
    assert!(target.get("g").is_ok());
    assert!(
        run("CREATE MATERIALIZED VIEW broken AS FOR d IN source RETURN {_key:d.group_id}").is_err()
    );
    assert!(engine.get_collection("_system:broken").is_err());
    assert!(engine
        .get_collection("_system:_views")
        .unwrap()
        .get("broken")
        .is_err());
    src.truncate().unwrap();
    run("REFRESH MATERIALIZED VIEW summary").unwrap();
    assert!(target.all().is_empty());
    let db = engine.get_database("_system").unwrap();
    assert!(db.delete_collection("summary").is_err());
    let views = db.system_collection("_views").unwrap();
    let stale = views.get("summary").unwrap().to_value();
    db.delete_collection_if_current("summary", Some(target.backing_id().unwrap()))
        .unwrap();
    assert!(views.get("summary").is_err());
    assert!(db.get_collection("summary").is_err());
    // Simulate an orphaned definition from an older database.
    views.insert(stale).unwrap();
    db.create_collection("summary".into(), None).unwrap();
    let replacement = db.get_collection("summary").unwrap();
    replacement.insert(json!({"_key":"independent"})).unwrap();
    assert!(run("REFRESH MATERIALIZED VIEW summary").is_err());
    assert!(db
        .delete_collection_if_current("summary", Some(target.backing_id().unwrap()))
        .is_err());
    assert!(replacement.get("independent").is_ok());
}
