//! Keyspace handles read directly: legacy (own column family) and shared
//! (prefixed) keyspaces behave the same through `KsDbExt`, and a tracked
//! handle records what a transaction read — by key with the revision, or by
//! range.

use chrono::Utc;
use serde_json::json;
use solidb::storage::engine::META_CF;
use solidb::storage::keyspace::{self, ks_num, Keyspace, KsBatchExt, KsDbExt, KsId, SHARED_CF};
use solidb::storage::kv::{self, IterMode, Kv, KvBatch, KvReadOptions};
use solidb::storage::serializer::{serialize_doc, serialize_to_json};
use solidb::storage::Document;
use std::sync::Arc;
use tempfile::TempDir;

fn stored(key: &str, rev: &str) -> Vec<u8> {
    serialize_doc(&Document {
        key: key.into(),
        id: format!("c/{key}"),
        rev: rev.into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        data: json!({"x": 1}),
    })
    .unwrap()
}

fn open() -> (TempDir, Arc<Kv>) {
    let dir = TempDir::new().unwrap();
    let kv = Arc::new(kv::open(dir.path(), &[META_CF, SHARED_CF]).unwrap());
    kv.create_cf("t:legacy").unwrap();
    (dir, kv)
}

/// Both layouts answer every call with logical keys.
#[test]
fn legacy_and_shared_keyspaces_read_and_write_alike() {
    let (_dir, kv) = open();
    let legacy = Keyspace::legacy(&kv, "t:legacy");
    let shared = Keyspace::shared(&kv, ks_num(3, 4));
    assert!(legacy.is_legacy() && !shared.is_legacy());
    assert_eq!(legacy.cf_name(), "t:legacy");
    assert_eq!(shared.cf_name(), SHARED_CF);
    assert!(legacy.prefix().as_bytes().is_empty());
    assert_eq!(shared.prefix().as_bytes(), ks_num(3, 4).to_be_bytes());
    assert_eq!(shared.id(), &KsId::Shared(ks_num(3, 4)));
    assert_eq!(legacy.id(), &KsId::Legacy("t:legacy".into()));

    // Nothing written yet: a legacy keyspace has no range, a shared one
    // always has its prefix's.
    assert_eq!(legacy.physical_range(&kv), None);
    assert_eq!(legacy.approximate_size(&kv), 0);
    let (lo, hi) = shared.physical_range(&kv).unwrap();
    assert_eq!(lo, ks_num(3, 4).to_be_bytes().to_vec());
    assert!(hi > lo);

    for ks in [&legacy, &shared] {
        let cf = ks.live(&kv, "c").unwrap();
        assert_eq!(cf.prefix().as_bytes(), ks.prefix().as_bytes());
        for i in 0..5u8 {
            kv.put_ks(&cf, [b'k', b'0' + i], [i]).unwrap();
        }
        let mut batch = KvBatch::default();
        batch.put_ks(&cf, b"k9", b"nine");
        batch.delete_ks(&cf, b"k0");
        kv.write(batch).unwrap();

        assert_eq!(kv.get_ks(&cf, b"k1").unwrap(), Some(vec![1]));
        assert_eq!(
            kv.get_pinned_ks(&cf, b"k2").unwrap().as_deref(),
            Some(&[2u8][..])
        );
        assert_eq!(kv.get_ks(&cf, b"k0").unwrap(), None);
        let multi = kv.multi_get_ks(&cf, [b"k3".as_slice(), b"zz".as_slice()]);
        assert_eq!(multi[0].as_ref().unwrap().as_deref(), Some(&[3u8][..]));
        assert!(multi[1].as_ref().unwrap().is_none());
        let pinned = kv.multi_get_pinned_ks(&cf, &[b"k4".as_slice(), b"k9".as_slice()]);
        assert_eq!(pinned[0].as_ref().unwrap().as_deref(), Some(&[4u8][..]));
        assert_eq!(pinned[1].as_ref().unwrap().as_deref(), Some(&b"nine"[..]));

        kv.delete_ks(&cf, b"k4").unwrap();
        let keys: Vec<Vec<u8>> = kv
            .iterator_ks(&cf, IterMode::Start)
            .map(|r| r.unwrap().0.to_vec())
            .collect();
        assert_eq!(
            keys,
            vec![
                b"k1".to_vec(),
                b"k2".to_vec(),
                b"k3".to_vec(),
                b"k9".to_vec()
            ]
        );
        let rev: Vec<Vec<u8>> = kv
            .iterator_ks_opt(&cf, KvReadOptions::default(), IterMode::End)
            .map(|r| r.unwrap().0.to_vec())
            .collect();
        assert_eq!(rev.first().unwrap(), b"k9");
        let from: Vec<Vec<u8>> = kv
            .prefix_iterator_ks(&cf, b"k2")
            .map(|r| r.unwrap().0.to_vec())
            .collect();
        assert_eq!(from.first().unwrap(), b"k2");
        let bounded: Vec<Vec<u8>> = kv
            .iterator_ks_bounded(&cf, IterMode::Start, Some(&b"k2"[..]), Some(&b"k9"[..]))
            .map(|r| r.unwrap().0.to_vec())
            .collect();
        assert_eq!(bounded, vec![b"k2".to_vec(), b"k3".to_vec()]);

        let mut seen = Vec::new();
        kv.for_each_ks(&cf, b"k1", b"k3", 0, None, |k, _| {
            seen.push(k.to_vec());
            true
        })
        .unwrap();
        assert_eq!(seen, vec![b"k1".to_vec(), b"k2".to_vec()]);

        kv.compact_range_ks(&cf, None, None);
        kv.compact_range_ks(&cf, Some(&b"k1"[..]), Some(&b"k3"[..]));
        let sizes = kv.approximate_sizes_ks(&cf, &[(b"k0".to_vec(), b"kz".to_vec())]);
        assert_eq!(sizes.len(), 1);
        assert_eq!(
            kv.get_ks(&cf, b"k3").unwrap(),
            Some(vec![3]),
            "compaction kept data"
        );
    }

    // The two layouts never see each other's keys.
    let l = legacy.handle(&kv).unwrap();
    assert_eq!(kv.iterator_ks(&l, IterMode::Start).count(), 4);
    let (lo, hi) = legacy.physical_range(&kv).unwrap();
    assert_eq!(lo, b"k1".to_vec());
    assert_eq!(hi, b"k9\0".to_vec());
    let _ = legacy.approximate_size(&kv);

    // A dropped keyspace has no handle.
    keyspace::mark_dead(&kv, shared.id());
    assert!(shared.is_dead());
    assert!(shared.handle(&kv).is_none());
    let err = shared.live(&kv, "gone_coll").err().unwrap();
    assert!(
        err.to_string()
            .contains("gone_coll (dropped mid-operation)"),
        "{err}"
    );
    assert!(!legacy.is_dead());

    // A legacy keyspace whose column family went away has neither.
    kv.drop_cf("t:legacy").unwrap();
    assert!(legacy.handle(&kv).is_none());
    assert_eq!(legacy.physical_range(&kv), None);
    assert_eq!(legacy.approximate_size(&kv), 0);
    drop(legacy);
    keyspace::prune_states();
}

/// What a tracked handle records, for each kind of read.
#[test]
fn a_tracked_handle_records_point_reads_and_ranges() {
    let (_dir, kv) = open();
    for ks in [
        Keyspace::legacy(&kv, "t:legacy"),
        Keyspace::shared(&kv, ks_num(5, 0)),
    ] {
        let plain = ks.handle(&kv).unwrap();
        kv.put_ks(&plain, b"doc:a", stored("a", "r1")).unwrap();
        // Written before the format had a version byte: read through serde.
        let mut legacy_doc = Document::new("c", json!({"_key": "j"}));
        legacy_doc.rev = "rj".into();
        kv.put_ks(&plain, b"doc:j", serialize_to_json(&legacy_doc).unwrap())
            .unwrap();
        kv.put_ks(&plain, b"doc:junk", b"\x07not a document")
            .unwrap();
        kv.put_ks(&plain, b"idx_meta:x", b"{}").unwrap();

        let tracker = ks.new_tracker();
        let tracked = ks.tracked(tracker.clone());
        assert!(tracked.tracker().is_some());
        let cf = tracked.handle(&kv).unwrap();

        // Metadata reads are not data reads.
        kv.get_ks(&cf, b"idx_meta:x").unwrap();
        assert!(tracker.points().is_empty() && !tracker.is_ranged());

        // Point reads remember the revision, or that the key was absent.
        kv.get_ks(&cf, b"doc:a").unwrap();
        kv.get_pinned_ks(&cf, b"doc:j").unwrap();
        kv.multi_get_ks(&cf, [b"doc:missing".as_slice()]);
        kv.multi_get_pinned_ks(&cf, &[b"doc:a".as_slice()]);
        let mut points = tracker.points();
        points.sort();
        assert_eq!(
            points,
            vec![
                (b"a".to_vec(), Some("r1".into())),
                (b"j".to_vec(), Some("rj".into())),
                (b"missing".to_vec(), None),
            ]
        );
        assert!(!tracker.is_ranged());
        assert!(tracker.conflict().is_none());

        // The same key read again at another revision is a conflict.
        kv.put_ks(&plain, b"doc:a", stored("a", "r2")).unwrap();
        kv.get_ks(&cf, b"doc:a").unwrap();
        let conflict = tracker.conflict().expect("a conflict");
        assert!(conflict.contains("document 'a' changed"), "{conflict}");

        // A value that is no document, and any scan, fall back to the range
        // rule.
        let t2 = ks.new_tracker();
        let cf2 = ks.tracked(t2.clone());
        let cf2 = cf2.handle(&kv).unwrap();
        kv.get_ks(&cf2, b"doc:junk").unwrap();
        assert!(t2.is_ranged());
        let t3 = ks.new_tracker();
        let cf3 = ks.tracked(t3.clone());
        let cf3 = cf3.handle(&kv).unwrap();
        kv.get_ks(&cf3, b"not_a_doc_key").unwrap();
        assert!(t3.is_ranged(), "a non-document key is a range read");
        for scan in 0..4 {
            let t = ks.new_tracker();
            let h = ks.tracked(t.clone());
            let h = h.handle(&kv).unwrap();
            match scan {
                0 => {
                    let _ = kv
                        .iterator_ks_opt(&h, KvReadOptions::default(), IterMode::Start)
                        .count();
                }
                1 => {
                    let _ = kv
                        .iterator_ks_opt(
                            &h,
                            KvReadOptions::default(),
                            IterMode::From(b"doc:", kv::Direction::Forward),
                        )
                        .count();
                }
                2 => {
                    kv.for_each_ks(&h, b"doc:", b"doc;", 0, None, |_, _| true)
                        .unwrap();
                }
                _ => {
                    let _ = kv.split_points_ks(&h, b"doc:", b"doc;", 2, None);
                }
            }
            assert!(t.is_ranged(), "scan {scan}");
        }
        // Reading metadata by range is still not a data read.
        let t = ks.new_tracker();
        let h = ks.tracked(t.clone());
        let h = h.handle(&kv).unwrap();
        kv.for_each_ks(&h, b"idx_meta:", b"idx_meta;", 0, None, |_, _| true)
            .unwrap();
        assert!(!t.is_ranged());
        assert!(!t.generation_moved());
        assert!(Arc::ptr_eq(t.state(), ks.state()));
    }
}
