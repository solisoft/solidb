//! The stored document formats: the current one (2) read every way the
//! engine reads it, plus the older formats it still has to read — version 1
//! (bincode with JSON fields) and the pre-versioned pure JSON.

use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use solidb::storage::serializer::{
    deserialize_doc, deserialize_doc_as_value, deserialize_doc_projected, deserialize_from_json,
    needs_migration, serialize_api_value, serialize_doc, serialize_doc_raw, serialize_to_json,
    stored_timestamp_to_rfc3339, DocumentWithVersion, DOC_FORMAT_VERSION,
};
use solidb::storage::Document;

fn doc() -> Document {
    Document {
        key: "k1".into(),
        id: "c/k1".into(),
        rev: "r1".into(),
        created_at: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
        updated_at: Utc.with_ymd_and_hms(2026, 6, 7, 8, 9, 10).unwrap(),
        data: json!({"name": "Ada", "n": -3, "f": 1.5, "tags": ["a", null, true]}),
    }
}

fn msgpack(v: &Value) -> Vec<u8> {
    rmp_serde::to_vec(v).unwrap()
}

/// Version 1: the same bincode struct, its `data` JSON instead of
/// MessagePack.
fn v1_bytes(d: &Document) -> Vec<u8> {
    let mut dwv = DocumentWithVersion::from_doc(d);
    dwv.version = 1;
    dwv.data = serde_json::to_vec(&d.data).unwrap();
    let mut out = vec![1u8];
    out.extend(bincode::serialize(&dwv).unwrap());
    out
}

#[test]
fn document_with_version_round_trips_and_reads_json_data() {
    let d = doc();
    let dwv = DocumentWithVersion::from_doc(&d);
    assert_eq!(dwv.version, DOC_FORMAT_VERSION);
    assert_eq!(dwv.data, msgpack(&d.data));
    let back = dwv.to_doc();
    assert_eq!(
        (back.key.as_str(), back.id.as_str(), back.rev.as_str()),
        ("k1", "c/k1", "r1")
    );
    assert_eq!(back.created_at, d.created_at);
    assert_eq!(back.data, d.data);
    assert_eq!(dwv.clone().into_doc().data, d.data);

    // JSON text is no fallback here: every printable byte is a MessagePack
    // positive fixint, so `{` reads as 123 (the JSON branch of `to_doc` can
    // not be reached; version-1 documents take `deserialize_doc`'s own path).
    let mut legacy = dwv.clone();
    legacy.data = serde_json::to_vec(&json!({"j": 1})).unwrap();
    assert_eq!(legacy.to_doc().data, json!(123));

    // Neither: the fields read as null rather than failing the document.
    let mut garbage = dwv;
    garbage.data = vec![0xc1];
    assert_eq!(garbage.to_doc().data, Value::Null);
    assert_eq!(garbage.into_doc().data, Value::Null);
}

#[test]
fn stored_timestamps_convert_to_the_api_form() {
    assert_eq!(
        stored_timestamp_to_rfc3339("2026-01-02T03:04:05.5Z"),
        "2026-01-02T03:04:05.5+00:00"
    );
    // An offset is normalised to UTC.
    assert_eq!(
        stored_timestamp_to_rfc3339("2026-01-02T05:04:05+02:00"),
        "2026-01-02T03:04:05+00:00"
    );
    // Not a timestamp: passed through untouched.
    assert_eq!(stored_timestamp_to_rfc3339("yesterday"), "yesterday");
}

#[test]
fn every_format_decodes_to_the_same_document() {
    let d = doc();
    let v2 = serialize_doc(&d).unwrap();
    let v1 = v1_bytes(&d);
    let json_bytes = serialize_to_json(&d).unwrap();
    assert!(!needs_migration(&v2));
    assert!(needs_migration(&v1));
    assert!(needs_migration(&json_bytes));
    assert!(!needs_migration(&[]));

    for (name, bytes) in [("v2", &v2), ("v1", &v1), ("json", &json_bytes)] {
        let got = deserialize_doc(bytes).unwrap();
        assert_eq!(got.key, "k1", "{name}");
        assert_eq!(got.rev, "r1", "{name}");
        assert_eq!(got.updated_at, d.updated_at, "{name}");
        assert_eq!(got.data, d.data, "{name}");

        let v = deserialize_doc_as_value(bytes).unwrap();
        assert_eq!(v["_key"], "k1", "{name}");
        assert_eq!(v["_id"], "c/k1", "{name}");
        assert_eq!(v["name"], "Ada", "{name}");
        assert_eq!(v["_created_at"], "2026-01-02T03:04:05+00:00", "{name}");

        let fields = vec![
            "name".to_string(),
            "_rev".to_string(),
            "missing".to_string(),
        ];
        let p = deserialize_doc_projected(bytes, &fields).unwrap();
        assert_eq!(p, json!({"name": "Ada", "_rev": "r1"}), "{name}");
    }

    assert_eq!(deserialize_from_json(&json_bytes).unwrap().data, d.data);
    let err = deserialize_from_json(b"{not json").unwrap_err();
    assert!(
        err.to_string().contains("JSON deserialization failed"),
        "{err}"
    );
}

#[test]
fn broken_bytes_report_which_format_failed() {
    let err = deserialize_doc_as_value(&[]).unwrap_err();
    assert!(err.to_string().contains("empty bytes"), "{err}");
    let err = deserialize_doc(&[]).unwrap_err();
    assert!(err.to_string().contains("empty bytes"), "{err}");

    let err = deserialize_doc(&[2, 9, 9]).unwrap_err();
    assert!(err.to_string().contains("Deserialization failed"), "{err}");
    let err = deserialize_doc_as_value(&[2, 9, 9]).unwrap_err();
    assert!(err.to_string().contains("Deserialization failed"), "{err}");
    let err = deserialize_doc(&[1, 9, 9]).unwrap_err();
    assert!(
        err.to_string().contains("Legacy v1 deserialization failed"),
        "{err}"
    );
    let err = deserialize_doc(b"{\"_key\": 1").unwrap_err();
    assert!(
        err.to_string()
            .contains("Legacy JSON deserialization failed"),
        "{err}"
    );
}

/// A current-format document whose timestamps carry an offset is not read
/// by hand; the bincode path reads it, in UTC.
#[test]
fn an_offset_timestamp_takes_the_checked_decode() {
    let data = msgpack(&json!({"a": 1}));
    let bytes = serialize_doc_raw(
        "k",
        "c/k",
        "r",
        "2026-03-01T12:00:00+02:00",
        "2026-03-01T13:00:00+02:00",
        &data,
    )
    .unwrap();
    let d = deserialize_doc(&bytes).unwrap();
    assert_eq!(
        d.created_at,
        Utc.with_ymd_and_hms(2026, 3, 1, 10, 0, 0).unwrap()
    );
    assert_eq!(d.data, json!({"a": 1}));

    let v = deserialize_doc_as_value(&bytes).unwrap();
    assert_eq!(v["_updated_at"], "2026-03-01T11:00:00+00:00");

    let p =
        deserialize_doc_projected(&bytes, &["_created_at".to_string(), "a".to_string()]).unwrap();
    assert_eq!(
        p,
        json!({"a": 1, "_created_at": "2026-03-01T10:00:00+00:00"})
    );
}

/// Fields that are not a map: the document still decodes, without them.
#[test]
fn non_object_fields_decode_through_the_document() {
    let data = msgpack(&json!([1, 2, 3]));
    let bytes = serialize_doc_raw(
        "k",
        "c/k",
        "r",
        "2026-03-01T12:00:00Z",
        "2026-03-01T12:00:00Z",
        &data,
    )
    .unwrap();
    let v = deserialize_doc_as_value(&bytes).unwrap();
    assert_eq!(v["_key"], "k");
    assert_eq!(v["_rev"], "r");
    let d = deserialize_doc(&bytes).unwrap();
    assert_eq!(d.data, json!([1, 2, 3]));
}

/// A key that is not UTF-8 cannot become a document: every reader refuses
/// it rather than inventing one.
#[test]
fn a_non_utf8_system_field_is_refused() {
    let data = msgpack(&json!({"a": 1}));
    let good = serialize_doc_raw(
        "kk",
        "c/kk",
        "r",
        "2026-03-01T12:00:00Z",
        "2026-03-01T12:00:00Z",
        &data,
    )
    .unwrap();
    // The key's two bytes sit right after the version bytes and its length.
    let mut bad = good.clone();
    assert_eq!(&bad[10..12], b"kk");
    bad[10] = 0xff;
    bad[11] = 0xfe;
    assert!(deserialize_doc(&bad).is_err());
    assert!(deserialize_doc_as_value(&bad).is_err());
    assert!(deserialize_doc_projected(&bad, &["_key".to_string()]).is_err());
    // A projection that does not ask for the key still reads the fields.
    assert_eq!(
        deserialize_doc_projected(&bad, &["a".to_string()]).unwrap(),
        json!({"a": 1})
    );
    assert_eq!(deserialize_doc(&good).unwrap().key, "kk");
}

#[test]
fn api_values_serialize_only_with_their_system_fields() {
    let d = doc();
    let api = d.to_value();
    let direct = serialize_api_value("c", "k1", &api).unwrap().unwrap();
    assert_eq!(direct, serialize_doc(&d).unwrap());

    // An offset timestamp is accepted and stored in UTC.
    let mut shifted = api.clone();
    shifted["_updated_at"] = json!("2026-06-07T10:09:10+02:00");
    let bytes = serialize_api_value("c", "k1", &shifted).unwrap().unwrap();
    assert_eq!(deserialize_doc(&bytes).unwrap().updated_at, d.updated_at);

    for (what, v) in [
        ("not an object", json!([1])),
        ("no _rev", {
            let mut v = api.clone();
            v.as_object_mut().unwrap().remove("_rev");
            v
        }),
        ("a numeric timestamp", {
            let mut v = api.clone();
            v["_created_at"] = json!(5);
            v
        }),
        ("an unparsable timestamp", {
            let mut v = api.clone();
            v["_created_at"] = json!("last tuesday");
            v
        }),
    ] {
        assert_eq!(serialize_api_value("c", "k1", &v).unwrap(), None, "{what}");
    }
}
