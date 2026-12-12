//! Columnar storage paths the other suites leave out: filter parsing, the
//! sorted index answering ranges against non-numbers, time buckets, groups
//! of keys of different kinds, rows under older ids, tags read and
//! restored, the `Database` columnar API and the column arrays themselves.

use serde_json::{json, Value};
use solidb::storage::columnar::{
    AggregateOp, ColumnDef, ColumnFilter, ColumnType, ColumnarCollection, ColumnarIndexType,
    CompressionType, GroupByColumn,
};
use solidb::storage::columnar_blocks::{ColBlock, ColData, Column, IdRef, Ids};
use solidb::storage::StorageEngine;
use solidb::sync::columnar;
use solidb::DbError;
use std::collections::HashSet;
use tempfile::TempDir;

fn col_def(name: &str, data_type: ColumnType) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        data_type,
        nullable: true,
        indexed: false,
        index_type: None,
    }
}

fn engine() -> (StorageEngine, TempDir) {
    let dir = TempDir::new().unwrap();
    let engine = StorageEngine::new(dir.path().join("data").to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("app".to_string()).unwrap();
    (engine, dir)
}

fn make(engine: &StorageEngine, name: &str, columns: Vec<ColumnDef>) -> ColumnarCollection {
    let db = engine.get_database("app").unwrap();
    columnar::create(&db, None, name, columns, CompressionType::Lz4).unwrap()
}

fn ints(values: &[Value], column: &str) -> Vec<i64> {
    let mut out: Vec<i64> = values
        .iter()
        .map(|v| v[column].as_i64().expect("an integer"))
        .collect();
    out.sort();
    out
}

// ==================== ColumnFilter::from_json ====================

#[test]
fn filter_operators_parse_to_their_comparison() {
    let cases: &[(&str, &str)] = &[
        ("EQ", "Eq"),
        ("=", "Eq"),
        ("==", "Eq"),
        ("ne", "Ne"),
        ("!=", "Ne"),
        ("<>", "Ne"),
        ("GT", "Gt"),
        (">", "Gt"),
        ("gte", "Gte"),
        (">=", "Gte"),
        ("LT", "Lt"),
        ("<", "Lt"),
        ("LTE", "Lte"),
        ("<=", "Lte"),
    ];
    for (op, kind) in cases {
        let f = ColumnFilter::from_json(&json!({"column": "a", "op": op, "value": 3})).unwrap();
        let debug = format!("{:?}", f);
        assert!(
            debug.starts_with(&format!("{kind}(")),
            "{op} parsed as {debug}"
        );
        assert_eq!(f.column(), Some("a"));
    }
    match ColumnFilter::from_json(&json!({"column": "a", "op": "in", "value": [1, 2]})).unwrap() {
        ColumnFilter::In(c, values) => {
            assert_eq!(c, "a");
            assert_eq!(values, vec![json!(1), json!(2)]);
        }
        other => panic!("{:?}", other),
    }
    // No value is a null value.
    match ColumnFilter::from_json(&json!({"column": "a", "op": "EQ"})).unwrap() {
        ColumnFilter::Eq(_, v) => assert!(v.is_null()),
        other => panic!("{:?}", other),
    }
    let nested = ColumnFilter::from_json(&json!({"or": [
        {"column": "a", "op": "EQ", "value": 1},
        {"and": [{"column": "b", "op": ">", "value": 2}]}
    ]}))
    .unwrap();
    match nested {
        ColumnFilter::Or(sides) => {
            assert_eq!(sides.len(), 2);
            assert!(matches!(&sides[1], ColumnFilter::And(inner) if inner.len() == 1));
        }
        other => panic!("{:?}", other),
    }
    assert_eq!(
        ColumnFilter::from_json(&json!({"and": []}))
            .unwrap()
            .column(),
        None
    );
}

#[test]
fn malformed_filters_are_refused_with_their_reason() {
    let mut deep = json!({"column": "a", "op": "EQ", "value": 1});
    for _ in 0..20 {
        deep = json!({ "and": [deep] });
    }
    let cases: Vec<(Value, &str)> = vec![
        (deep, "nested too deeply"),
        (json!([1, 2]), "must be an object"),
        (json!("a == 1"), "must be an object"),
        (json!({"and": {"column": "a"}}), "array of filters"),
        (json!({"or": "x"}), "array of filters"),
        (json!({"op": "EQ", "value": 1}), "string 'column'"),
        (json!({"column": 4, "op": "EQ"}), "string 'column'"),
        (json!({"column": "a", "value": 1}), "string 'op'"),
        (
            json!({"column": "a", "op": "IN", "value": 3}),
            "requires an array",
        ),
        (
            json!({"column": "a", "op": "LIKE", "value": "x"}),
            "Unknown filter operator: LIKE",
        ),
        (
            json!({"and": [{"column": "a", "op": "??"}]}),
            "Unknown filter operator",
        ),
    ];
    for (filter, wanted) in cases {
        match ColumnFilter::from_json(&filter) {
            Err(DbError::BadRequest(message)) => {
                assert!(message.contains(wanted), "{filter}: {message}")
            }
            other => panic!("{filter}: {:?}", other.map(|f| format!("{:?}", f))),
        }
    }
}

#[test]
fn column_types_are_inferred_from_values() {
    let cases = [
        (json!(true), ColumnType::Bool),
        (json!(3), ColumnType::Int64),
        (json!(3.5), ColumnType::Float64),
        (json!("hello"), ColumnType::String),
        (json!("2026-01-02T03:04:05Z"), ColumnType::Timestamp),
        (json!([1, 2]), ColumnType::Json),
        (json!({"a": 1}), ColumnType::Json),
        (Value::Null, ColumnType::String),
    ];
    for (value, wanted) in cases {
        assert_eq!(ColumnType::infer_from_value(&value), wanted, "{value}");
    }
    for (op, wanted) in [
        ("sum", Some(AggregateOp::Sum)),
        ("Average", Some(AggregateOp::Avg)),
        ("count_distinct", Some(AggregateOp::CountDistinct)),
        ("median", None),
    ] {
        assert_eq!(
            AggregateOp::from_str(op).map(|o| format!("{:?}", o)),
            wanted.map(|o| format!("{:?}", o)),
            "{op}"
        );
    }
    assert_eq!(GroupByColumn::Simple("a".into()).name(), "a");
    assert_eq!(
        GroupByColumn::TimeBucket("t".into(), "1h".into()).name(),
        "t"
    );
}

// ==================== Sorted indexes answering ranges ====================

/// A range against a string is the sorted index's: it reads its entries
/// in order and compares the values it decodes.
#[test]
fn a_sorted_index_answers_a_range_against_a_string() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "names",
        vec![
            col_def("name", ColumnType::String),
            col_def("n", ColumnType::Int64),
        ],
    );
    let names = ["apple", "banana", "cherry", "date", "elder", "fig", "grape"];
    col.insert_rows(
        names
            .iter()
            .enumerate()
            .map(|(i, name)| json!({"name": name, "n": i}))
            .collect(),
    )
    .unwrap();
    assert!(!col.has_sorted_index("name"), "no index yet");
    col.create_index("name", ColumnarIndexType::Sorted).unwrap();
    assert!(col.has_sorted_index("name"));
    assert_eq!(col.get_index_type("name"), Some(ColumnarIndexType::Sorted));
    assert_eq!(
        col.index_answering(&ColumnFilter::Gt("name".into(), json!("c"))),
        Some(ColumnarIndexType::Sorted)
    );
    assert_eq!(
        col.index_answering(&ColumnFilter::Gt("name".into(), json!(3))),
        None,
        "a range against a number is the arrays'"
    );

    let cases = [
        (
            ColumnFilter::Gt("name".into(), json!("cherry")),
            vec![3, 4, 5, 6],
        ),
        (
            ColumnFilter::Gte("name".into(), json!("cherry")),
            vec![2, 3, 4, 5, 6],
        ),
        (ColumnFilter::Lt("name".into(), json!("cherry")), vec![0, 1]),
        (
            ColumnFilter::Lte("name".into(), json!("cherry")),
            vec![0, 1, 2],
        ),
        (ColumnFilter::Gt("name".into(), json!("zzz")), vec![]),
    ];
    for (filter, wanted) in cases {
        let found = col.scan_filtered(&filter, &["n"]).unwrap();
        assert_eq!(ints(&found, "n"), wanted, "{:?}", filter);
        assert_eq!(
            col.count_filtered(&filter).unwrap(),
            wanted.len() as u64,
            "{:?}",
            filter
        );
    }
}

/// Booleans, negative and positive floats and integers each have their
/// own encoding in a sorted index, read back by the range scan.
#[test]
fn a_sorted_index_encodes_every_kind_of_value() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "kinds",
        vec![
            col_def("flag", ColumnType::Bool),
            col_def("x", ColumnType::Float64),
            col_def("i", ColumnType::Int64),
            col_def("n", ColumnType::Int64),
        ],
    );
    let xs = [-2.5, -1.0, 0.0, 0.5, 3.25, 7.0];
    col.insert_rows(
        xs.iter()
            .enumerate()
            .map(|(n, x)| json!({"flag": n % 2 == 0, "x": x, "i": n as i64 - 3, "n": n}))
            .collect(),
    )
    .unwrap();
    for column in ["flag", "x", "i"] {
        col.create_index(column, ColumnarIndexType::Sorted).unwrap();
        assert!(col.has_sorted_index(column), "{column}");
    }

    // Equalities go through the index's point lookup.
    for (filter, wanted) in [
        (ColumnFilter::Eq("x".into(), json!(-2.5)), vec![0]),
        (ColumnFilter::Eq("x".into(), json!(3.25)), vec![4]),
        (ColumnFilter::Eq("i".into(), json!(-3)), vec![0]),
        (ColumnFilter::Eq("flag".into(), json!(true)), vec![0, 2, 4]),
        (
            ColumnFilter::In("x".into(), vec![json!(-1.0), json!(7.0), json!(99.0)]),
            vec![1, 5],
        ),
    ] {
        let found = col.scan_filtered(&filter, &["n"]).unwrap();
        assert_eq!(ints(&found, "n"), wanted, "{:?}", filter);
    }

    // Ranges against a boolean: the index decodes its booleans.
    for (filter, wanted) in [
        (ColumnFilter::Lt("flag".into(), json!(true)), vec![1, 3, 5]),
        (
            ColumnFilter::Lte("flag".into(), json!(true)),
            vec![0, 1, 2, 3, 4, 5],
        ),
        (ColumnFilter::Gt("flag".into(), json!(false)), vec![0, 2, 4]),
        (ColumnFilter::Gte("flag".into(), json!(true)), vec![0, 2, 4]),
    ] {
        let found = col.scan_filtered(&filter, &["n"]).unwrap();
        assert_eq!(ints(&found, "n"), wanted, "{:?}", filter);
    }

    // A range of numbers against a boolean bound decodes the floats and
    // integers of the index: no number is ordered against a boolean.
    for column in ["x", "i"] {
        let filter = ColumnFilter::Gt(column.into(), json!(true));
        assert!(
            col.scan_filtered(&filter, &["n"]).unwrap().is_empty(),
            "{column}"
        );
        let filter = ColumnFilter::Lt(column.into(), json!(true));
        assert!(
            col.scan_filtered(&filter, &["n"]).unwrap().is_empty(),
            "{column}"
        );
    }

    // The index's metadata is listed, and dropping it leaves no sorted one.
    let listed = col.list_indexes().unwrap();
    let columns: HashSet<String> = listed.iter().map(|i| i.column.clone()).collect();
    assert_eq!(
        columns,
        ["flag", "x", "i"].iter().map(|s| s.to_string()).collect()
    );
    col.drop_index("x").unwrap();
    assert!(!col.has_sorted_index("x"));
    assert!(!col.has_index("x"));
    col.create_index("x", ColumnarIndexType::Hash).unwrap();
    assert!(col.has_index("x"));
    assert!(!col.has_sorted_index("x"), "a hash index is not sorted");
}

// ==================== Groups and time buckets ====================

#[test]
fn time_buckets_take_each_unit_and_leave_other_values_as_they_are() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "events",
        vec![
            col_def("at", ColumnType::String),
            col_def("v", ColumnType::Int64),
        ],
    );
    col.insert_rows(vec![
        json!({"at": "2026-01-01T10:00:10Z", "v": 1}),
        json!({"at": "2026-01-01T10:00:50Z", "v": 2}),
        json!({"at": "2026-01-01T10:07:00Z", "v": 4}),
        json!({"at": "2026-01-02T03:00:00Z", "v": 8}),
        json!({"at": "not a date", "v": 16}),
    ])
    .unwrap();

    let sums = |interval: &str| -> Vec<(String, f64)> {
        let mut groups: Vec<(String, f64)> = col
            .group_by(
                &[GroupByColumn::TimeBucket("at".into(), interval.into())],
                "v",
                AggregateOp::Sum,
            )
            .unwrap()
            .into_iter()
            .map(|g| {
                (
                    g["at"].as_str().unwrap().to_string(),
                    g["_agg"].as_f64().unwrap(),
                )
            })
            .collect();
        groups.sort_by(|a, b| a.0.cmp(&b.0));
        groups
    };
    let not_a_date = ("\"not a date\"".to_string(), 16.0);
    assert_eq!(
        sums("30s"),
        vec![
            not_a_date.clone(),
            ("2026-01-01T10:00:00+00:00".to_string(), 1.0),
            ("2026-01-01T10:00:30+00:00".to_string(), 2.0),
            ("2026-01-01T10:07:00+00:00".to_string(), 4.0),
            ("2026-01-02T03:00:00+00:00".to_string(), 8.0),
        ]
    );
    assert_eq!(
        sums("5m"),
        vec![
            not_a_date.clone(),
            ("2026-01-01T10:00:00+00:00".to_string(), 3.0),
            ("2026-01-01T10:05:00+00:00".to_string(), 4.0),
            ("2026-01-02T03:00:00+00:00".to_string(), 8.0),
        ]
    );
    assert_eq!(
        sums("1d"),
        vec![
            not_a_date.clone(),
            ("2026-01-01T00:00:00+00:00".to_string(), 7.0),
            ("2026-01-02T00:00:00+00:00".to_string(), 8.0),
        ]
    );
    // An unknown unit counts seconds; an interval that is not one is an hour.
    assert_eq!(sums("60x"), sums("1m"));
    assert_eq!(sums("x"), sums("1h"));
    assert_eq!(
        sums("1h"),
        vec![
            not_a_date,
            ("2026-01-01T10:00:00+00:00".to_string(), 7.0),
            ("2026-01-02T03:00:00+00:00".to_string(), 8.0),
        ]
    );
}

/// `1` and `"1"` are two keys of the same text: one group, as they always
/// were. Rows of the tail that lack the column add nothing to a sum.
#[test]
fn keys_of_the_same_text_are_one_group() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "mixed",
        vec![
            col_def("k", ColumnType::Json),
            col_def("v", ColumnType::Json),
        ],
    );
    col.insert_rows(vec![
        json!({"k": 1, "v": 10}),
        json!({"k": "1", "v": 5}),
        json!({"k": 2, "v": "not a number"}),
        json!({"k": 2}),
        json!({"k": "x", "v": 2.5}),
    ])
    .unwrap();
    let mut groups: Vec<(String, Value)> = col
        .group_by(&[GroupByColumn::Simple("k".into())], "v", AggregateOp::Sum)
        .unwrap()
        .into_iter()
        .map(|g| (g["k"].to_string(), g["_agg"].clone()))
        .collect();
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        groups,
        vec![
            ("\"x\"".to_string(), json!(2.5)),
            ("1.0".to_string(), json!(15)),
            ("2.0".to_string(), json!(0)),
        ]
    );

    // COUNT counts the rows, nulls included; MIN and MAX take numbers.
    let counted = col
        .group_by(
            &[GroupByColumn::Simple("k".into())],
            "v",
            AggregateOp::Count,
        )
        .unwrap();
    let total: f64 = counted.iter().map(|g| g["_agg"].as_f64().unwrap()).sum();
    assert_eq!(total, 5.0);
    assert_eq!(col.aggregate("v", AggregateOp::Min).unwrap(), json!(2.5));
    assert_eq!(col.aggregate("v", AggregateOp::Max).unwrap(), json!(10.0));
    assert_eq!(col.aggregate("v", AggregateOp::Count).unwrap(), json!(5));
    assert_eq!(
        col.aggregate("v", AggregateOp::CountDistinct).unwrap(),
        json!(5),
        "10, 5, the text, null and 2.5"
    );
}

// ==================== Rows under an older id ====================

const OLD_ID: &str = "00000000-0000-7000-8000-000000000001";

/// A row a peer applies under an older id sits before the blocks: every
/// filter reads row by row, and still keeps the rows it should.
#[test]
fn a_row_with_an_older_id_is_found_by_every_kind_of_filter() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "late",
        vec![
            col_def("t", ColumnType::Timestamp),
            col_def("v", ColumnType::Int64),
        ],
    );
    // One sealed block of 4,096 rows.
    col.insert_rows(
        (0..4096)
            .map(|i| json!({"t": 1_700_000_000 + i, "v": i}))
            .collect(),
    )
    .unwrap();
    assert!(col
        .insert_row_with_id(OLD_ID, json!({"t": 1_600_000_000, "v": -1}))
        .unwrap());
    assert!(
        !col.insert_row_with_id(OLD_ID, json!({"t": 1, "v": -2}))
            .unwrap(),
        "the same id twice is not a second row"
    );
    assert_eq!(col.count(), 4097);
    match col.insert_row_with_id("00000000-0000-7000-8000-000000000002", json!([1])) {
        Err(DbError::BadRequest(m)) => assert!(m.contains("JSON object"), "{m}"),
        other => panic!("{:?}", other),
    }
    let ids = col.list_row_uuids().unwrap();
    assert_eq!(ids[0], OLD_ID, "rows come in the order of their ids");

    let found = col
        .scan_filtered(&ColumnFilter::Lt("t".into(), json!(1_650_000_000)), &["v"])
        .unwrap();
    assert_eq!(ints(&found, "v"), vec![-1]);
    let found = col
        .scan_filtered(&ColumnFilter::Gte("t".into(), json!(1_700_004_090)), &["v"])
        .unwrap();
    assert_eq!(ints(&found, "v"), vec![4090, 4091, 4092, 4093, 4094, 4095]);
    let found = col
        .scan_filtered(&ColumnFilter::Lt("v".into(), json!(1)), &["v"])
        .unwrap();
    assert_eq!(ints(&found, "v"), vec![-1, 0]);
    assert_eq!(
        col.count_filtered(&ColumnFilter::Eq("v".into(), json!(-1)))
            .unwrap(),
        1
    );
    // A range of a timestamp column against something that is no instant.
    match col.scan_filtered(&ColumnFilter::Gt("t".into(), json!("soon")), &["v"]) {
        Err(DbError::BadRequest(message)) => {
            assert!(message.contains("is a timestamp"), "{message}")
        }
        other => panic!("{:?}", other),
    }
}

/// A timestamp column added after a block was sealed is null in it; a
/// block whose instants are all outside a range is passed over.
#[test]
fn a_timestamp_column_added_later_is_null_in_older_blocks() {
    let (engine, _dir) = engine();
    let col = make(&engine, "grown", vec![col_def("v", ColumnType::Int64)]);
    col.insert_rows((0..4096).map(|i| json!({"v": i})).collect())
        .unwrap();
    for bad in ["", "_t", "a:b"] {
        match col.add_column(col_def(bad, ColumnType::Int64)) {
            Err(DbError::BadRequest(m)) => assert!(m.contains("is not a column name"), "{m}"),
            other => panic!("{bad}: {:?}", other),
        }
        match col.rename_column("v", bad) {
            Err(DbError::BadRequest(m)) => assert!(m.contains("is not a column name"), "{m}"),
            other => panic!("{bad}: {:?}", other),
        }
    }
    col.add_column(col_def("t", ColumnType::Timestamp)).unwrap();
    col.insert_rows(
        (0..4096)
            .map(|i| json!({"v": 10_000 + i, "t": 1_700_000_000 + i}))
            .collect(),
    )
    .unwrap();
    col.insert_rows(vec![json!({"v": 50_000, "t": "2030-01-01T00:00:00Z"})])
        .unwrap();

    // Nulls: the first block whole.
    assert_eq!(
        col.count_filtered(&ColumnFilter::Eq("t".into(), Value::Null))
            .unwrap(),
        4096
    );
    // After every instant of the second block: it is passed over.
    let found = col
        .scan_filtered(
            &ColumnFilter::Gt("t".into(), json!("2029-01-01T00:00:00Z")),
            &["v"],
        )
        .unwrap();
    assert_eq!(ints(&found, "v"), vec![50_000]);
    // Before every one of them: none of the second block.
    assert_eq!(
        col.count_filtered(&ColumnFilter::Lt("t".into(), json!(1_600_000_000)))
            .unwrap(),
        0
    );
    // A range that keeps the whole second block.
    assert_eq!(
        col.count_filtered(&ColumnFilter::Gte("t".into(), json!(1_700_000_000)))
            .unwrap(),
        4097
    );
    // Equal to an instant written another way.
    assert_eq!(
        col.count_filtered(&ColumnFilter::Eq(
            "t".into(),
            json!("2030-01-01 01:00:00+01:00")
        ))
        .unwrap(),
        1
    );
}

// ==================== Reading blocks ====================

#[test]
fn blocks_are_read_a_few_at_a_time_and_only_those_named() {
    let (engine, _dir) = engine();
    let col = make(&engine, "wide", vec![col_def("v", ColumnType::Int64)]);
    for part in 0..3 {
        col.insert_rows((0..4096).map(|i| json!({"v": part * 10_000 + i})).collect())
            .unwrap();
    }
    col.insert_rows(vec![json!({"v": -5})]).unwrap();
    assert!(!col.larger_than_kept());
    assert!(format!("{:?}", col).contains("wide"));

    let mut keys = Vec::new();
    let mut calls = 0;
    col.for_each_blocks(2, None, |blocks| {
        calls += 1;
        assert!(blocks.len() <= 2);
        keys.extend(blocks.iter().map(|b| b.key.clone()));
        Ok(())
    })
    .unwrap();
    assert_eq!(keys.len(), 3);
    assert_eq!(calls, 2, "two then one");

    let only: HashSet<String> = [keys[1].clone()].into_iter().collect();
    let mut seen = Vec::new();
    col.for_each_blocks(4, Some(&only), |blocks| {
        seen.extend(blocks.iter().map(|b| (b.key.clone(), b.len())));
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![(keys[1].clone(), 4096)]);

    // The callback's error stops the read.
    let err = col
        .for_each_blocks(1, None, |_| Err(DbError::BadRequest("stop".into())))
        .unwrap_err();
    assert!(matches!(err, DbError::BadRequest(m) if m == "stop"));

    let tail = col.tail_rows().unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].1["v"], json!(-5));

    // A tag reads its blocks from what it holds; its tail was sealed.
    col.create_tag("t1").unwrap();
    col.insert_rows(vec![json!({"v": 99})]).unwrap();
    let view = col.at_tag("t1").unwrap();
    assert!(!view.larger_than_kept());
    let mut at_tag = Vec::new();
    view.for_each_blocks(10, None, |blocks| {
        at_tag.extend(blocks.iter().map(|b| b.len()));
        Ok(())
    })
    .unwrap();
    assert_eq!(at_tag.iter().sum::<usize>(), 3 * 4096 + 1);
    assert!(view.tail_rows().unwrap().is_empty());
    let mut picked = 0;
    view.for_each_blocks(10, Some(&only), |blocks| {
        picked += blocks.len();
        Ok(())
    })
    .unwrap();
    assert_eq!(picked, 1);
    // A tag is read, not written.
    match view.drop_tag("t1") {
        Err(DbError::OperationNotSupported(m)) => assert!(m.contains("read, not written"), "{m}"),
        other => panic!("{:?}", other),
    }

    // A branch reads its parent's blocks and its own.
    let db = engine.get_database("app").unwrap();
    let branch = columnar::create_branch(&db, "wide", "trial", Some("t1")).unwrap();
    let mut in_branch = 0;
    branch
        .for_each_blocks(2, None, |blocks| {
            in_branch += blocks.iter().map(|b| b.len()).sum::<usize>();
            Ok(())
        })
        .unwrap();
    assert_eq!(in_branch, 3 * 4096 + 1);
    let mut named = 0;
    branch
        .for_each_blocks(2, Some(&only), |blocks| {
            named += blocks.len();
            Ok(())
        })
        .unwrap();
    assert_eq!(named, 1);
}

// ==================== Tags ====================

#[test]
fn a_restore_replaces_blocks_tail_and_indexes() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "snap",
        vec![
            col_def("v", ColumnType::Int64),
            col_def("s", ColumnType::String),
        ],
    );
    col.insert_rows(
        (0..4096)
            .map(|i| json!({"v": i, "s": format!("s{}", i % 5)}))
            .collect(),
    )
    .unwrap();
    col.insert_rows(vec![json!({"v": -1, "s": "tail"})])
        .unwrap();
    col.create_tag("t1").unwrap();

    // Unknown tags.
    for result in [
        col.drop_tag("nope").map(|_| ()),
        col.restore_tag("nope").map(|_| ()),
        col.tag_start("nope").map(|_| ()),
    ] {
        match result {
            Err(e) => assert!(e.to_string().contains("nope"), "{e}"),
            Ok(()) => panic!("an unknown tag was found"),
        }
    }
    assert!(col.at_tag("nope").is_err());

    // Writes after the tag: a new block, tail rows, an index.
    col.insert_rows(
        (0..4096)
            .map(|i| json!({"v": 100_000 + i, "s": "new"}))
            .collect(),
    )
    .unwrap();
    col.insert_rows(vec![json!({"v": -2, "s": "tail2"})])
        .unwrap();
    col.create_index("s", ColumnarIndexType::Hash).unwrap();
    assert_eq!(col.count(), 2 * 4096 + 2);
    assert_eq!(col.index_coverage("s"), 2 * 4096 + 2);

    let (columns, _, rows) = col.tag_start("t1").unwrap();
    assert_eq!(rows, 4097);
    assert_eq!(columns.len(), 2);

    col.restore_tag("t1").unwrap();
    assert_eq!(col.count(), 4097);
    assert_eq!(col.index_coverage("s"), 0, "the index holds no row now");
    let found = col
        .scan_filtered(&ColumnFilter::Eq("s".into(), json!("tail")), &["v"])
        .unwrap();
    assert_eq!(ints(&found, "v"), vec![-1]);
    assert_eq!(
        col.count_filtered(&ColumnFilter::Eq("s".into(), json!("new")))
            .unwrap(),
        0
    );
    assert_eq!(
        col.aggregate("v", AggregateOp::Sum).unwrap(),
        json!((0..4096).sum::<i64>() - 1)
    );

    // Reopened, the same.
    let db = engine.get_database("app").unwrap();
    let again = ColumnarCollection::load("snap".to_string(), "app", db.db_arc()).unwrap();
    assert_eq!(again.count(), 4097);
    assert_eq!(again.list_tags().unwrap().len(), 1);
    col.drop_tag("t1").unwrap();
    assert!(col.list_tags().unwrap().is_empty());
}

// ==================== Dropping ====================

#[test]
fn a_dropped_columnar_collection_is_gone() {
    let (engine, _dir) = engine();
    let col = make(&engine, "gone", vec![col_def("v", ColumnType::Int64)]);
    col.insert_rows(vec![json!({"v": 1})]).unwrap();
    let db = engine.get_database("app").unwrap();
    col.drop().unwrap();
    assert!(
        ColumnarCollection::load("gone".to_string(), "app", db.db_arc()).is_err(),
        "its metadata went with it"
    );
}

// ==================== Database's columnar API ====================

#[test]
fn the_database_columnar_api_checks_what_it_is_given() {
    let (engine, _dir) = engine();
    let db = engine.get_database("app").unwrap();
    assert_eq!(db.db_name(), "app");
    assert!(format!("{:?}", db).contains("app"));

    // A column definition that is not one.
    match db.create_columnar("bad".to_string(), vec![json!({"name": "a"})]) {
        Err(DbError::BadRequest(m)) => assert!(m.contains("Invalid column definition"), "{m}"),
        other => panic!("{:?}", other),
    }
    db.create_columnar(
        "sales".to_string(),
        vec![
            json!({"name": "region", "data_type": "string", "nullable": true}),
            json!({"name": "amount", "data_type": "int64", "nullable": true}),
            json!({"name": "flag", "data_type": "bool", "nullable": true}),
        ],
    )
    .unwrap();
    assert!(db.is_columnar_collection("sales"));
    assert!(!db.is_columnar_collection("nothing"));
    assert_eq!(
        db.insert_columnar(
            "sales",
            vec![
                json!({"region": "eu", "amount": 10, "flag": true}),
                json!({"region": "us", "amount": 20, "flag": false}),
                json!({"region": "eu", "amount": 5}),
                json!({"region": null, "amount": 1, "flag": true}),
            ],
        )
        .unwrap(),
        4
    );
    assert_eq!(db.get_columnar("sales").unwrap().row_count, 4);

    // Aggregations: each must be an object, with a known operation.
    let bad = [
        (json!("SUM"), "must be an object"),
        (json!({"column": "amount"}), "string 'column' and 'op'"),
        (
            json!({"column": "amount", "op": "MEDIAN"}),
            "unknown aggregate operation 'MEDIAN'",
        ),
    ];
    for (agg, wanted) in bad {
        match db.aggregate_columnar("sales", vec![agg.clone()], None, None) {
            Err(DbError::BadRequest(m)) => assert!(m.contains(wanted), "{agg}: {m}"),
            other => panic!("{agg}: {:?}", other),
        }
    }
    match db.aggregate_columnar(
        "sales",
        vec![
            json!({"column": "amount", "op": "SUM"}),
            json!({"column": "amount", "op": "MAX"}),
        ],
        Some(vec!["region".to_string()]),
        None,
    ) {
        Err(DbError::OperationNotSupported(m)) => assert!(m.contains("exactly one"), "{m}"),
        other => panic!("{:?}", other),
    }
    match db.aggregate_columnar(
        "sales",
        vec![json!({"column": "amount", "op": "SUM"})],
        None,
        Some("{not json".to_string()),
    ) {
        Err(DbError::BadRequest(m)) => assert!(m.contains("not valid JSON"), "{m}"),
        other => panic!("{:?}", other),
    }

    // Without a filter: every row.
    let all = db
        .aggregate_columnar(
            "sales",
            vec![
                json!({"column": "amount", "op": "SUM"}),
                json!({"column": "amount", "op": "count"}),
            ],
            None,
            Some("  ".to_string()),
        )
        .unwrap();
    assert_eq!(all, vec![json!({"amount_sum": 36, "amount_count": 4})]);
    let mut grouped = db
        .aggregate_columnar(
            "sales",
            vec![json!({"column": "amount", "op": "SUM"})],
            Some(vec!["region".to_string()]),
            None,
        )
        .unwrap();
    grouped.sort_by_key(|g| g["region"].to_string());
    assert_eq!(
        grouped,
        vec![
            json!({"region": "eu", "_agg": 15}),
            json!({"region": "null", "_agg": 1}),
            json!({"region": "us", "_agg": 20}),
        ]
    );
    let filtered = db
        .aggregate_columnar(
            "sales",
            vec![json!({"column": "amount", "op": "SUM"})],
            Some(vec!["region".to_string()]),
            Some(r#"{"column": "amount", "op": ">", "value": 5}"#.to_string()),
        )
        .unwrap();
    assert_eq!(filtered.len(), 2);

    // order_by over values of several kinds: null < bool < number < string.
    let ordered = db
        .query_columnar_rows(
            "sales",
            Some(vec!["flag".to_string(), "amount".to_string()]),
            None,
            Some("flag DESC".to_string()),
            0,
            None,
        )
        .unwrap();
    let flags: Vec<Value> = ordered.iter().map(|r| r["flag"].clone()).collect();
    assert_eq!(
        flags,
        vec![json!(true), json!(true), json!(false), Value::Null]
    );
    let by_region = db
        .query_columnar_rows(
            "sales",
            Some(vec!["region".to_string()]),
            None,
            Some("region".to_string()),
            1,
            Some(2),
        )
        .unwrap();
    assert_eq!(
        by_region,
        vec![json!({"region": "eu"}), json!({"region": "eu"})]
    );
    match db.query_columnar(
        "sales",
        None,
        None,
        Some("amount SIDEWAYS".to_string()),
        None,
    ) {
        Err(DbError::BadRequest(m)) => assert!(m.contains("ASC or DESC"), "{m}"),
        other => panic!("{:?}", other),
    }
    match db.query_columnar("sales", None, None, Some("nope".to_string()), Some(0)) {
        Err(DbError::BadRequest(m)) => assert!(m.contains("returned column"), "{m}"),
        other => panic!("{:?}", other),
    }

    // The default index of the Database API is sorted.
    db.create_columnar_index("sales", "region").unwrap();
    let indexes = db.list_columnar_indexes("sales").unwrap();
    assert_eq!(indexes.len(), 1);
    assert_eq!(indexes[0].index_type, ColumnarIndexType::Sorted);
    let eu = db
        .query_columnar(
            "sales",
            Some(vec!["amount".to_string()]),
            Some(r#"{"column": "region", "op": "==", "value": "eu"}"#.to_string()),
            None,
            None,
        )
        .unwrap();
    assert_eq!(ints(&eu, "amount"), vec![5, 10]);
    db.delete_columnar_index("sales", "region").unwrap();
    assert!(db.list_columnar_indexes("sales").unwrap().is_empty());

    db.delete_columnar("sales").unwrap();
    assert!(!db.is_columnar_collection("sales"));
    assert!(db.get_columnar("sales").is_err());
}

// ==================== The arrays of a block ====================

#[test]
fn integers_and_floats_make_one_mixed_column() {
    let values = [json!(1), json!(2.5), Value::Null, json!(-4)];
    let column = Column::of_values(values.iter().map(Some), true).expect("a mixed column");
    assert!(matches!(column.data, ColData::Mixed { .. }));
    assert_eq!(column.len(), 4);
    assert_eq!(
        (0..4).map(|at| column.value(at)).collect::<Vec<_>>(),
        vec![json!(1), json!(2.5), Value::Null, json!(-4)]
    );
    assert_eq!(column.number(0), Some(1.0));
    assert_eq!(column.number(1), Some(2.5));
    assert_eq!(column.number(2), None, "a null is no number");
    let mut sum = solidb_types::ExactSum::default();
    for at in 0..4 {
        column.add_to_sum(at, &mut sum);
    }
    assert_eq!(sum.value(), -0.5);
    assert!(!column.add_to_sum(2, &mut solidb_types::ExactSum::default()));
    assert!(column.rows_of(0).is_empty(), "not a column of strings");
    assert_eq!(column.int_range(), None);
    assert_eq!(column.float_range(), None);

    // Without `numbers`, or with what a float cannot hold, there is none.
    assert!(Column::of_values(values.iter().map(Some), false).is_none());
    let huge = [json!(1), json!(1.5), json!(i64::MAX)];
    assert!(Column::of_values(huge.iter().map(Some), true).is_none());
    let text = [json!(1), json!(1.5), json!("x")];
    assert!(Column::of_values(text.iter().map(Some), true).is_none());
    // A column of one kind is that kind.
    let one_kind = [json!(1), json!(2)];
    let column = Column::of_values(one_kind.iter().map(Some), true).unwrap();
    assert!(matches!(column.data, ColData::Int(_)));
    assert_eq!(column.int_range(), Some((1, 2)));
}

#[test]
fn a_json_column_sums_only_its_numbers() {
    let names = vec!["j".to_string()];
    let rows: Vec<serde_json::Map<String, Value>> = [
        json!({"j": 3}),
        json!({"j": "x"}),
        json!({"j": [1]}),
        json!({"j": 1.5}),
        json!({"j": true}),
    ]
    .into_iter()
    .map(|v| v.as_object().unwrap().clone())
    .collect();
    let block = ColBlock::of_rows(&names, &rows);
    let column = block.column("j").expect("the column");
    assert!(matches!(column.data, ColData::Json(_)));
    let mut sum = solidb_types::ExactSum::default();
    let held: Vec<bool> = (0..5).map(|at| column.add_to_sum(at, &mut sum)).collect();
    assert_eq!(held, vec![true, false, false, true, false]);
    assert_eq!(sum.value(), 4.5);
    assert_eq!(column.number(0), Some(3.0));
    assert_eq!(column.number(1), None);
    assert_eq!(column.value(2), json!([1]));
    assert_eq!(column.len(), 5);

    // Strings and booleans hold no number.
    let rows: Vec<serde_json::Map<String, Value>> = [json!({"s": "a", "b": true})]
        .into_iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();
    let block = ColBlock::of_rows(&["s".to_string(), "b".to_string()], &rows);
    for name in ["s", "b"] {
        let column = block.column(name).unwrap();
        assert!(!column.add_to_sum(0, &mut solidb_types::ExactSum::default()));
        assert_eq!(column.number(0), None, "{name}");
    }
    assert!(block.column("missing").is_none());
    assert!(block.stats("missing").is_none());
}

#[test]
fn ids_compare_by_their_text() {
    let a = "018f0000-0000-7000-8000-000000000001";
    let b = "018f0000-0000-7000-8000-000000000002";
    assert!(IdRef::of(a) == IdRef::of(a));
    assert!(IdRef::of(a) != IdRef::of(b));
    assert!(IdRef::of(a) < IdRef::of(b));
    assert!(IdRef::of("not-a-uuid") == IdRef::of("not-a-uuid"));
    assert_eq!(IdRef::of(b).text(), b);
    let ids = Ids::of(vec![a.to_string(), "plain".to_string()]);
    assert_eq!(ids.len(), 2);
    assert_eq!(ids.text(1), "plain");
    assert_eq!(ids.text(0), a);
}

// ==================== Index edge cases ====================

/// An index on a column of JSON values: arrays are entries of their own,
/// found by equality and never by a range.
#[test]
fn an_index_on_json_values_finds_arrays_by_equality() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "docs",
        vec![
            col_def("j", ColumnType::Json),
            col_def("n", ColumnType::Int64),
        ],
    );
    col.insert_rows(vec![
        json!({"j": [1, 2], "n": 0}),
        json!({"j": "text", "n": 1}),
        json!({"j": [1, 2], "n": 2}),
        json!({"j": {"a": 1}, "n": 3}),
    ])
    .unwrap();
    col.create_index("j", ColumnarIndexType::Sorted).unwrap();
    let found = col
        .scan_filtered(&ColumnFilter::Eq("j".into(), json!([1, 2])), &["n"])
        .unwrap();
    assert_eq!(ints(&found, "n"), vec![0, 2]);
    let found = col
        .scan_filtered(&ColumnFilter::Eq("j".into(), json!({"a": 1})), &["n"])
        .unwrap();
    assert_eq!(ints(&found, "n"), vec![3]);
    // A range against a string reads the strings of the index; the arrays
    // and objects it cannot decode are passed over.
    let found = col
        .scan_filtered(&ColumnFilter::Gte("j".into(), json!("a")), &["n"])
        .unwrap();
    assert_eq!(ints(&found, "n"), vec![1]);
    // No string of the index is at or below the empty one.
    let found = col
        .scan_filtered(&ColumnFilter::Lte("j".into(), json!("")), &["n"])
        .unwrap();
    assert!(found.is_empty());
}

#[test]
fn index_operations_name_the_column_they_cannot_find() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "idx",
        vec![
            col_def("s", ColumnType::String),
            col_def("v", ColumnType::Int64),
        ],
    );
    col.insert_rows(vec![json!({"s": "a", "v": 1})]).unwrap();
    for (what, result) in [
        (
            "create",
            col.create_index("missing", ColumnarIndexType::Hash),
        ),
        ("drop", col.drop_index("missing")),
        (
            "start",
            col.start_index_build("missing", ColumnarIndexType::Hash, false)
                .map(|_| ()),
        ),
    ] {
        match result {
            Err(DbError::BadRequest(m)) => {
                assert!(m.contains("Column 'missing' not found"), "{what}: {m}")
            }
            other => panic!("{what}: {:?}", other),
        }
    }
    match col.drop_index("s") {
        Err(DbError::BadRequest(m)) => assert!(m.contains("has no index"), "{m}"),
        other => panic!("{:?}", other),
    }
    col.create_index("s", ColumnarIndexType::Hash).unwrap();
    match col.create_index("s", ColumnarIndexType::Hash) {
        Err(DbError::BadRequest(m)) => assert!(m.contains("already has an index"), "{m}"),
        other => panic!("{:?}", other),
    }
    // A rebuild replaces it, of another kind.
    col.rebuild_index("s", ColumnarIndexType::Sorted).unwrap();
    assert!(col.has_sorted_index("s"));
    assert_eq!(col.refresh_stale_indexes(), 0, "the index holds every row");
}

/// An index left behind by an insert of many rows is built again by the
/// next refresh, in the background, and then answers for all of them.
#[test]
fn a_stale_index_is_rebuilt_in_the_background() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "stale",
        vec![
            col_def("s", ColumnType::String),
            col_def("v", ColumnType::Int64),
        ],
    );
    col.insert_rows(
        (0..10)
            .map(|i| json!({"s": format!("k{}", i % 3), "v": i}))
            .collect(),
    )
    .unwrap();
    col.create_index("s", ColumnarIndexType::Bitmap).unwrap();
    assert_eq!(col.index_coverage("s"), 10);
    col.insert_rows(
        (10..5010)
            .map(|i| json!({"s": format!("k{}", i % 3), "v": i}))
            .collect(),
    )
    .unwrap();
    assert_eq!(col.index_coverage("s"), 10, "inserts do not add to it");
    assert_eq!(col.refresh_stale_indexes(), 1);
    let build = col.index_build("s").expect("a build was started");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while build.state() == solidb::storage::columnar::BuildState::Building {
        assert!(
            std::time::Instant::now() < deadline,
            "the build never ended"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(build.state(), solidb::storage::columnar::BuildState::Done);
    assert_eq!(col.index_coverage("s"), 5010);
    assert_eq!(col.index_builds().len(), 1);
    assert_eq!(
        col.index_answering(&ColumnFilter::Eq("s".into(), json!("k1"))),
        Some(ColumnarIndexType::Bitmap)
    );
    // The bitmap's bytes with no row of the value are passed over.
    let found = col
        .scan_filtered(&ColumnFilter::Eq("s".into(), json!("k2")), &["v"])
        .unwrap();
    assert_eq!(found.len(), (0..5010).filter(|i| i % 3 == 2).count());
    assert!(ints(&found, "v").iter().all(|v| v % 3 == 2));
    assert_eq!(col.refresh_stale_indexes(), 0);
}

// ==================== Rows, reads and statistics ====================

#[test]
fn reads_by_id_and_rows_with_their_ids() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "byid",
        vec![
            col_def("v", ColumnType::Int64),
            col_def("s", ColumnType::String),
        ],
    );
    // Nothing to insert or delete is nothing done.
    assert_eq!(col.insert_rows_with_ids(Vec::new()).unwrap(), 0);
    assert!(col.delete_rows(&[]).unwrap().is_empty());
    assert!(col.insert_rows(Vec::new()).unwrap().is_empty());

    let empty = col.stats().unwrap();
    assert_eq!(empty.row_count, 0);
    assert_eq!(empty.compression_ratio, 1.0);

    let ids = col
        .insert_rows((0..4096).map(|i| json!({"v": i, "s": "b"})).collect())
        .unwrap();
    let tail_ids = col.insert_rows(vec![json!({"v": -1, "s": "t"})]).unwrap();
    let picked = vec![
        tail_ids[0].clone(),
        ids[7].clone(),
        "no-such-row".to_string(),
    ];
    let read = col.read_columns(&["v", "s"], Some(&picked)).unwrap();
    assert_eq!(
        read,
        vec![
            json!({"v": -1, "s": "t"}),
            json!({"v": 7, "s": "b"}),
            json!({"v": null, "s": null}),
        ]
    );
    let with_ids = col.rows_with_ids().unwrap();
    assert_eq!(with_ids.len(), 4097);
    assert_eq!(with_ids[7].0, ids[7]);
    assert_eq!(with_ids[7].1["v"], json!(7));
    assert_eq!(with_ids[4096].0, tail_ids[0]);

    let stats = col.stats().unwrap();
    assert_eq!(stats.row_count, 4097);
    assert_eq!(stats.column_count, 2);
    assert!(stats.compressed_size_bytes > 0);
    assert!(stats.uncompressed_size_bytes > 0);

    // A replicated batch under ids: the ones already there are passed over.
    let again = vec![(ids[0].clone(), with_ids[0].1.clone())];
    assert_eq!(col.insert_rows_with_ids(again).unwrap(), 0);
}

#[test]
fn rows_that_do_not_fit_the_schema_are_refused() {
    let (engine, _dir) = engine();
    let mut strict = col_def("v", ColumnType::Int64);
    strict.nullable = false;
    let col = make(
        &engine,
        "strict",
        vec![strict, col_def("f", ColumnType::Float64)],
    );
    let cases = [
        (json!({"f": 1.5}), "is not nullable and has no value"),
        (json!({"v": null}), "is not nullable and has no value"),
        (json!({"v": {"a": 1}}), "got an object"),
        (json!({"v": [1]}), "got an array"),
        (json!({"v": 1.5}), "got a float"),
        (json!({"v": "1"}), "got a string"),
        (json!({"v": true}), "got a boolean"),
        (json!({"v": 1, "f": "x"}), "float64"),
        (json!({"v": 1, "z": 1}), "unknown column 'z'"),
        (json!(null), "must be an object, got null"),
        (json!(7), "must be an object, got an integer"),
    ];
    for (row, wanted) in cases {
        match col.insert_rows(vec![row.clone()]) {
            Err(DbError::BadRequest(m)) => assert!(m.contains(wanted), "{row}: {m}"),
            other => panic!("{row}: {:?}", other),
        }
    }
    assert_eq!(col.count(), 0);
    // An integer in a float column is a float.
    col.insert_rows(vec![json!({"v": 1, "f": 2})]).unwrap();
    assert_eq!(col.read_column("f", None).unwrap(), vec![json!(2.0)]);
}

/// An aggregate over rows that are not in the order of their ids (a row
/// applied under an older id) reads them one position at a time.
#[test]
fn aggregates_over_rows_out_of_order() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "ooo",
        vec![
            col_def("v", ColumnType::Int64),
            col_def("g", ColumnType::String),
        ],
    );
    col.insert_rows(
        (0..4096)
            .map(|i| json!({"v": i, "g": if i % 2 == 0 { "even" } else { "odd" }}))
            .collect(),
    )
    .unwrap();
    col.insert_row_with_id(OLD_ID, json!({"v": 1_000_000, "g": "old"}))
        .unwrap();
    let filter = ColumnFilter::Gte("v".into(), json!(4094));
    assert_eq!(
        col.aggregate_where(&filter, "v", AggregateOp::Sum).unwrap(),
        json!(4094 + 4095 + 1_000_000)
    );
    assert_eq!(
        col.aggregate_where(&filter, "v", AggregateOp::Avg).unwrap(),
        json!((4094.0 + 4095.0 + 1_000_000.0) / 3.0)
    );
    let mut groups = col
        .group_by_where(
            &filter,
            &[GroupByColumn::Simple("g".into())],
            "v",
            AggregateOp::Count,
        )
        .unwrap();
    groups.sort_by_key(|g| g["g"].to_string());
    assert_eq!(
        groups,
        vec![
            json!({"g": "even", "_agg": 1}),
            json!({"g": "odd", "_agg": 1}),
            json!({"g": "old", "_agg": 1}),
        ]
    );
    assert_eq!(
        col.aggregate("v", AggregateOp::Avg).unwrap(),
        json!(((0..4096).sum::<i64>() + 1_000_000) as f64 / 4097.0)
    );
    let rows = col.rows_with_ids().unwrap();
    assert_eq!(rows[0].0, OLD_ID);
    assert_eq!(rows[0].1["v"], json!(1_000_000));
}

#[test]
fn a_truncated_branch_stops_reading_its_tag() {
    let (engine, _dir) = engine();
    let col = make(&engine, "trunk", vec![col_def("v", ColumnType::Int64)]);
    col.insert_rows((0..4096).map(|i| json!({"v": i})).collect())
        .unwrap();
    let db = engine.get_database("app").unwrap();
    let branch = columnar::create_branch(&db, "trunk", "twig", None).unwrap();
    assert_eq!(branch.count(), 4096);
    branch.truncate().unwrap();
    assert_eq!(branch.count(), 0);
    assert!(branch.list_row_uuids().unwrap().is_empty());
    let again = ColumnarCollection::load("twig".to_string(), "app", db.db_arc()).unwrap();
    assert_eq!(again.count(), 0);
    assert!(again.read_column("v", None).unwrap().is_empty());
    // The parent keeps its rows.
    assert_eq!(col.count(), 4096);
    assert_eq!(
        col.aggregate("v", AggregateOp::Sum).unwrap(),
        json!((0..4096).sum::<i64>())
    );
}

// ==================== Column blocks of a time series ====================

mod column_blocks {
    use serde_json::{json, Value};
    use solidb::storage::blocks::BlocksDef;
    use solidb::storage::StorageEngine;
    use solidb::{parse, BindVars, QueryExecutor};
    use tempfile::TempDir;

    const T0: i64 = 1_760_000_000_000;
    const PART: i64 = 1_000;
    const SUM_Q: &str = "FOR p IN points COLLECT AGGREGATE c = COUNT(), s = SUM(p.m), \
                         lo = MIN(p.m), hi = MAX(p.m) RETURN [c, s, lo, hi]";

    fn run(engine: &StorageEngine, q: &str) -> Vec<Value> {
        QueryExecutor::with_database_and_bind_vars(engine, "db".to_string(), BindVars::new())
            .execute(&parse(q).unwrap())
            .unwrap()
    }

    /// Eight batches, each sealed on its own: eight small blocks, which the
    /// eighth seal merges when their columns can be one. `m` of batch `b`
    /// is given by `m(b, i)`.
    fn sealed_in_parts(m: fn(i64, i64) -> Value) -> (StorageEngine, TempDir, Vec<Value>) {
        let tmp = TempDir::new().unwrap();
        let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        engine.create_database("db".to_string()).unwrap();
        let db = engine.get_database("db").unwrap();
        db.create_collection("points".to_string(), Some("timeseries".to_string()))
            .unwrap();
        let coll = db.get_collection("points").unwrap();
        assert_eq!(coll.seal_column_blocks().unwrap(), 0, "nothing declared");
        assert!(coll.column_blocks_status().is_none());
        coll.set_column_blocks(BlocksDef {
            time: "ts".to_string(),
            fields: vec!["m".to_string()],
        })
        .unwrap();
        for b in 0..8 {
            let docs: Vec<Value> = (0..PART)
                .map(|i| json!({"ts": T0 + (b * PART + i) * 1_000, "m": m(b, i)}))
                .collect();
            coll.insert_batch(docs).unwrap();
            // The UUIDv7 frontier excludes the current millisecond. Let the
            // whole batch age past it, or one part may become two blocks.
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert!(coll.seal_column_blocks().unwrap() >= 1, "batch {b}");
        }
        // The same answers from documents alone, in a copy without blocks.
        let plain = TempDir::new().unwrap();
        let reference = StorageEngine::new(plain.path().to_str().unwrap()).unwrap();
        reference.create_database("db".to_string()).unwrap();
        let rdb = reference.get_database("db").unwrap();
        rdb.create_collection("points".to_string(), Some("timeseries".to_string()))
            .unwrap();
        let rcoll = rdb.get_collection("points").unwrap();
        for b in 0..8 {
            rcoll
                .insert_batch(
                    (0..PART)
                        .map(|i| json!({"ts": T0 + (b * PART + i) * 1_000, "m": m(b, i)}))
                        .collect(),
                )
                .unwrap();
        }
        let wanted = run(&reference, SUM_Q);
        (engine, tmp, wanted)
    }

    /// Integers in some blocks and floats in others merge into one block
    /// of both, and answer as the documents do.
    #[test]
    fn small_blocks_of_integers_and_floats_merge_into_one() {
        let (engine, _tmp, wanted) = sealed_in_parts(|b, i| {
            if b % 2 == 0 {
                json!(i % 7)
            } else {
                json!((i % 7) as f64 + 0.25)
            }
        });
        let coll = engine
            .get_database("db")
            .unwrap()
            .get_collection("points")
            .unwrap();
        let status = coll.column_blocks_status().unwrap();
        assert_eq!(status.blocks, 1, "{status:?}");
        assert_eq!(status.sealed_documents, 8 * PART as u64, "{status:?}");
        assert_eq!(run(&engine, SUM_Q), wanted);

        // Another definition: the blocks of the first are deleted.
        coll.set_column_blocks(BlocksDef {
            time: "ts".to_string(),
            fields: vec!["m".to_string(), "other".to_string()],
        })
        .unwrap();
        let status = coll.column_blocks_status().unwrap();
        assert_eq!(status.blocks, 0, "{status:?}");
        assert_eq!(status.fields, vec!["m".to_string(), "other".to_string()]);
        assert_eq!(run(&engine, SUM_Q), wanted);
        coll.drop_column_blocks().unwrap();
        assert!(coll.column_blocks_status().is_none());
        assert_eq!(coll.seal_column_blocks().unwrap(), 0);
        assert_eq!(run(&engine, SUM_Q), wanted);
    }

    /// Integers beyond what a float holds beside floats cannot be one
    /// column: the blocks stay apart, and still answer.
    #[test]
    fn blocks_whose_columns_cannot_be_one_stay_apart() {
        let (engine, _tmp, wanted) = sealed_in_parts(|b, i| {
            if b == 0 {
                json!((1_i64 << 60) + i)
            } else {
                json!(i as f64 + 0.5)
            }
        });
        let coll = engine
            .get_database("db")
            .unwrap()
            .get_collection("points")
            .unwrap();
        let status = coll.column_blocks_status().unwrap();
        assert_eq!(status.blocks, 8, "{status:?}");
        assert_eq!(status.opaque_blocks, 0, "{status:?}");
        assert_eq!(run(&engine, SUM_Q), wanted);
    }
}

// ==================== Arrow and Parquet ====================

mod arrow_files {
    use super::{col_def, engine, make};
    use serde_json::{json, Value};
    use solidb::storage::arrow_export::{export_collection, export_columnar, ExportFormat};
    use solidb::storage::arrow_import::{read_file, ImportFormat};
    use solidb::storage::columnar::ColumnType;
    use solidb::DbError;

    #[test]
    fn formats_are_named_and_sniffed() {
        for (name, wanted) in [
            ("parquet", Some(ExportFormat::Parquet)),
            ("arrow", Some(ExportFormat::Arrow)),
            ("arrows", Some(ExportFormat::Arrow)),
            ("ipc", Some(ExportFormat::Arrow)),
            ("csv", None),
        ] {
            assert_eq!(ExportFormat::parse(name), wanted, "{name}");
        }
        assert_eq!(
            ExportFormat::Parquet.content_type(),
            "application/vnd.apache.parquet"
        );
        assert_eq!(
            ExportFormat::Arrow.content_type(),
            "application/vnd.apache.arrow.stream"
        );
        assert_eq!(ExportFormat::Parquet.extension(), "parquet");
        assert_eq!(ExportFormat::Arrow.extension(), "arrows");

        for (name, wanted) in [
            ("PARQUET", Some(ImportFormat::Parquet)),
            ("feather", Some(ImportFormat::Arrow)),
            ("Ipc", Some(ImportFormat::Arrow)),
            ("jsonl", None),
        ] {
            assert_eq!(ImportFormat::parse(name), wanted, "{name}");
        }
        assert_eq!(
            ImportFormat::sniff(b"PAR1...."),
            Some(ImportFormat::Parquet)
        );
        assert_eq!(ImportFormat::sniff(b"ARROW1.."), Some(ImportFormat::Arrow));
        assert_eq!(
            ImportFormat::sniff(&[0xFF, 0xFF, 0xFF, 0xFF, 0]),
            Some(ImportFormat::Arrow)
        );
        assert_eq!(ImportFormat::sniff(b"{\"a\":1}"), None);
    }

    /// A columnar collection with a JSON column, out as an Arrow stream and
    /// as an Arrow file, read back to the same documents.
    #[test]
    fn a_columnar_export_reads_back_from_a_stream_and_a_file() {
        let (engine, dir) = engine();
        let col = make(
            &engine,
            "metrics",
            vec![
                col_def("j", ColumnType::Json),
                col_def("ok", ColumnType::Bool),
                col_def("n", ColumnType::Int64),
            ],
        );
        col.insert_rows(vec![
            json!({"j": {"a": [1, 2]}, "ok": true, "n": 1}),
            json!({"j": "plain", "ok": false, "n": 2}),
            json!({"j": null, "n": 3}),
        ])
        .unwrap();

        let mut stream = Vec::new();
        assert_eq!(
            export_columnar(&col, ExportFormat::Arrow, &mut stream).unwrap(),
            3
        );
        let stream_path = dir.path().join("rows.arrows");
        std::fs::write(&stream_path, &stream).unwrap();
        let mut docs = Vec::new();
        let rows = read_file(&stream_path, ImportFormat::Arrow, |batch| {
            docs.extend(batch);
            Ok(())
        })
        .unwrap();
        assert_eq!(rows, 3);
        let by_n = |docs: &[Value], n: i64| -> Value {
            docs.iter()
                .find(|d| d["n"] == json!(n))
                .cloned()
                .unwrap_or_else(|| panic!("no row {n} in {docs:?}"))
        };
        assert_eq!(by_n(&docs, 1)["j"], json!({"a": [1, 2]}));
        assert_eq!(by_n(&docs, 1)["ok"], json!(true));
        // A JSON column's string is JSON text too: "plain" was written as
        // "\"plain\"" and comes back a string.
        assert_eq!(by_n(&docs, 2)["j"], json!("plain"));
        assert!(by_n(&docs, 3).get("j").is_none_or(Value::is_null));

        // The same batches as an Arrow file (`ARROW1`).
        let batches: Vec<_> =
            arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(stream), None)
                .unwrap()
                .map(|b| b.unwrap())
                .collect();
        let file_path = dir.path().join("rows.arrow");
        {
            let file = std::fs::File::create(&file_path).unwrap();
            let mut writer =
                arrow_ipc::writer::FileWriter::try_new(file, &batches[0].schema()).unwrap();
            for batch in &batches {
                writer.write(batch).unwrap();
            }
            writer.finish().unwrap();
        }
        let head = std::fs::read(&file_path).unwrap();
        assert_eq!(ImportFormat::sniff(&head), Some(ImportFormat::Arrow));
        let mut from_file = Vec::new();
        assert_eq!(
            read_file(&file_path, ImportFormat::Arrow, |batch| {
                from_file.extend(batch);
                Ok(())
            })
            .unwrap(),
            3
        );
        assert_eq!(from_file, docs);

        // What is not a file of the format is refused, as a bad request.
        let junk = dir.path().join("junk.bin");
        std::fs::write(&junk, b"definitely not arrow").unwrap();
        for format in [ImportFormat::Arrow, ImportFormat::Parquet] {
            match read_file(&junk, format, |_| Ok(())) {
                Err(DbError::BadRequest(m)) => assert!(m.starts_with("import:"), "{m}"),
                other => panic!("{format:?}: {:?}", other),
            }
        }
        // The callback's refusal stops the read.
        match read_file(&stream_path, ImportFormat::Arrow, |_| {
            Err(DbError::BadRequest("enough".into()))
        }) {
            Err(DbError::BadRequest(m)) => assert_eq!(m, "enough"),
            other => panic!("{:?}", other),
        }
    }

    /// Fields of several kinds are JSON text, lists of numbers are lists;
    /// a document without them holds nulls there.
    #[test]
    fn a_document_export_leaves_nulls_where_a_field_is_missing() {
        let (engine, dir) = engine();
        let db = engine.get_database("app").unwrap();
        db.create_collection("docs".to_string(), None).unwrap();
        let coll = db.get_collection("docs").unwrap();
        coll.insert(json!({"_key": "a", "mixed": 1, "list": [1.5, 2.0]}))
            .unwrap();
        coll.insert(json!({"_key": "b", "mixed": "x"})).unwrap();
        coll.insert(json!({"_key": "c", "mixed": null, "list": [3]}))
            .unwrap();
        let mut out = Vec::new();
        assert_eq!(
            export_collection(&coll, ExportFormat::Arrow, &mut out).unwrap(),
            3
        );
        let path = dir.path().join("docs.arrows");
        std::fs::write(&path, &out).unwrap();
        let mut docs = Vec::new();
        read_file(&path, ImportFormat::Arrow, |batch| {
            docs.extend(batch);
            Ok(())
        })
        .unwrap();
        docs.sort_by_key(|d| d["_key"].as_str().unwrap().to_string());
        assert_eq!(docs.len(), 3);
        assert_eq!(docs[0]["mixed"], json!(1));
        assert_eq!(docs[0]["list"], json!([1.5, 2.0]));
        assert_eq!(docs[1]["mixed"], json!("x"));
        assert!(docs[1].get("list").is_none_or(Value::is_null));
        assert!(docs[2].get("mixed").is_none_or(Value::is_null));
        assert_eq!(docs[2]["list"], json!([3.0]));
    }
}

/// A retention over rows out of id order: the old row goes, and the index,
/// which named positions that moved, no longer answers for the rows after
/// it — they are still found, in their blocks.
#[test]
fn a_prune_among_rows_out_of_order_caps_the_indexes() {
    let (engine, _dir) = engine();
    let col = make(
        &engine,
        "pruned",
        vec![
            col_def("v", ColumnType::Int64),
            col_def("s", ColumnType::String),
        ],
    );
    col.insert_rows(
        (0..4096)
            .map(|i| json!({"v": i, "s": format!("s{}", i % 4)}))
            .collect(),
    )
    .unwrap();
    col.insert_row_with_id(OLD_ID, json!({"v": -1, "s": "old"}))
        .unwrap();
    col.create_index("s", ColumnarIndexType::Hash).unwrap();
    assert_eq!(col.index_coverage("s"), 4097);
    // Nothing is older than the epoch's first millisecond.
    assert_eq!(col.prune_before(0).unwrap(), 0);
    assert_eq!(col.prune_before(1_000).unwrap(), 1);
    assert_eq!(col.count(), 4096);
    assert!(col.index_coverage("s") < 4097);
    assert_eq!(
        col.count_filtered(&ColumnFilter::Eq("s".into(), json!("old")))
            .unwrap(),
        0
    );
    let found = col
        .scan_filtered(&ColumnFilter::Eq("s".into(), json!("s3")), &["v"])
        .unwrap();
    assert_eq!(found.len(), 1024);
    assert!(ints(&found, "v").iter().all(|v| v % 4 == 3));
    // No retention set: nothing expires.
    assert_eq!(col.prune_expired().unwrap(), 0);
}

/// A block with ids that are not UUIDs keeps them as texts, stored and
/// read back the same, packed or not; a column stored at the wrong length
/// reads as nulls rather than as wrong values.
#[test]
fn a_block_round_trips_through_its_stored_form() {
    let names = vec!["v".to_string(), "s".to_string()];
    let rows: Vec<(String, serde_json::Map<String, Value>)> = ["a", "b", "c"]
        .iter()
        .enumerate()
        .map(|(i, id)| {
            (
                id.to_string(),
                json!({"v": i, "s": format!("x{i}")})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
        })
        .collect();
    let block = ColBlock::seal(&names, &rows);
    assert_eq!(block.key, "a");
    assert!(block.bytes() > 0);
    let (first, last) = block.ends().unwrap();
    assert_eq!(
        (first.text(), last.text()),
        ("a".to_string(), "c".to_string())
    );
    for packed in [false, true] {
        let bytes = block.encode(packed).expect("encoded");
        let mut back = ColBlock::decode(bytes).expect("decoded");
        assert_eq!(back.len(), 3);
        let before = back.bytes();
        assert_eq!(back.find("b"), Some(1));
        assert_eq!(back.find("zz"), None);
        assert!(back.bytes() >= before, "the ids decoded count");
        assert_eq!(
            back.row(2),
            *json!({"v": 2, "s": "x2"}).as_object().unwrap()
        );
        // A column taken out of a block read from disk.
        back.remove_column(0);
        assert_eq!(back.row(0), *json!({"s": "x0"}).as_object().unwrap());
        let mut renamed = ColBlock::decode(block.encode(packed).unwrap()).unwrap();
        renamed.rename_column(1, "t");
        assert_eq!(renamed.row(1)["t"], json!("x1"));
        let smaller = renamed.without(1);
        assert_eq!(smaller.len(), 2);
        assert_eq!(smaller.key, "a");
        assert_eq!(smaller.uuids().text(1), "c");
    }

    // Columns of three rows, ids of two: the stored columns do not fit.
    let three: Vec<serde_json::Map<String, Value>> = rows.iter().map(|(_, r)| r.clone()).collect();
    let odd = ColBlock::of_rows(&names, &three).identified(vec!["a".into(), "b".into()]);
    let back = ColBlock::decode(odd.encode(true).unwrap()).unwrap();
    assert_eq!(back.len(), 2);
    let column = back.column("v").unwrap();
    assert_eq!(column.len(), 2);
    assert_eq!(column.value(0), Value::Null);
    assert_eq!(column.value(1), Value::Null);

    // What is not a block.
    assert!(ColBlock::decode(Vec::new()).is_none());
    assert!(ColBlock::decode(vec![0xEE, 1, 2, 3]).is_none());
    let empty = ColBlock::seal(&names, &[]);
    assert!(empty.ends().is_none());
    assert_eq!(empty.len(), 0);
}
