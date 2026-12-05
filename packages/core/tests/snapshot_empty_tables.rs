//! G-01 (v0.14.0 M1): a table with no entries must survive
//! `export_snapshot` → `restore_from_snapshot`.
//!
//! The snapshot has always *written* zero-entry tables (name plus a count of
//! 0); up to v0.13.4 the reader never created them, because it only created a
//! table by putting a key into it. An empty collection, or one whose index
//! exists with nothing indexed yet, then vanished on restore while its index
//! definitions in `meta::*` survived, orphaned.
//!
//! Every test here fails against v0.13.4 and passes with the fix. The snapshot
//! format is unchanged: the bytes were always there.

use std::collections::BTreeMap;

use taladb::{Database, Value, VectorMetric};

type Kv = BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>;

fn dump(db: &Database) -> Kv {
    let txn = db.backend().begin_read().unwrap();
    txn.list_tables()
        .unwrap()
        .into_iter()
        .map(|t| {
            let rows = txn.scan_all(&t).unwrap().into_iter().collect();
            (t, rows)
        })
        .collect()
}

fn round_trip(db: &Database) -> Database {
    Database::restore_from_snapshot(&db.export_snapshot().unwrap()).unwrap()
}

#[test]
fn empty_collection_after_deletes_survives_restore() {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("emptied").unwrap();
    let id = c.insert(vec![("x".into(), Value::Int(1))]).unwrap();
    c.delete_by_id(id).unwrap();
    assert_eq!(db.list_collection_names().unwrap(), ["emptied"]);

    let restored = round_trip(&db);
    assert_eq!(restored.list_collection_names().unwrap(), ["emptied"]);
}

#[test]
fn empty_indexed_collection_survives_restore_with_its_index() {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("indexed").unwrap();
    c.create_index("x").unwrap();
    c.create_compound_index(&["x", "y"]).unwrap();
    c.create_fts_index("body").unwrap();
    let before = format!("{:?}", c.list_indexes().unwrap());

    let restored = round_trip(&db);
    let rc = restored.collection("indexed").unwrap();
    assert_eq!(format!("{:?}", rc.list_indexes().unwrap()), before);
    assert_eq!(
        dump(&restored),
        dump(&db),
        "every table, empty ones included"
    );
}

#[test]
fn empty_vector_indexed_collection_survives_restore() {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("vectors").unwrap();
    c.create_vector_index("v", 8, Some(VectorMetric::Cosine), None)
        .unwrap();
    let status = format!("{:?}", c.vector_index_status("v").unwrap());

    let restored = round_trip(&db);
    assert_eq!(
        dump(&restored),
        dump(&db),
        "every table, empty ones included"
    );
    let rc = restored.collection("vectors").unwrap();
    assert_eq!(
        format!("{:?}", rc.vector_index_status("v").unwrap()),
        status
    );
    // The restored, still-empty index accepts vectors and finds them.
    rc.insert(vec![(
        "v".into(),
        Value::Array((0..8).map(|i| Value::Float(f64::from(i))).collect()),
    )])
    .unwrap();
    let q: Vec<f32> = (0..8).map(|i| i as f32).collect();
    assert_eq!(rc.find_nearest("v", &q, 1, None).unwrap().len(), 1);
}

/// Every table the source has (empty or not) is present after restore, byte
/// for byte, and a restore of the restore is identical again.
#[test]
fn every_table_including_empty_ones_round_trips() {
    let db = Database::open_in_memory().unwrap();
    let full = db.collection("full").unwrap();
    full.create_index("n").unwrap();
    for n in 0..20 {
        full.insert(vec![("n".into(), Value::Int(n))]).unwrap();
    }
    let gone = db.collection("gone").unwrap();
    let ids: Vec<_> = (0..3)
        .map(|n| gone.insert(vec![("n".into(), Value::Int(n))]).unwrap())
        .collect();
    for id in ids {
        gone.delete_by_id(id).unwrap();
    }
    db.collection("index_only")
        .unwrap()
        .create_index("x")
        .unwrap();

    let src = dump(&db);
    assert!(
        src.values().any(BTreeMap::is_empty),
        "the fixture must contain a zero-entry table"
    );
    let once = round_trip(&db);
    assert_eq!(dump(&once), src);
    assert_eq!(dump(&round_trip(&once)), src);
}
