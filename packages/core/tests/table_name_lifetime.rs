//! v0.13.4 M1 / N-01: table names are no longer interned process-wide.
//!
//! Up to v0.13.3 every distinct table name was leaked into a process-global set
//! capped at 4096 names, because redb's `TableDefinition` was assumed to need
//! `&'static str`. Each HNSW build mints a fresh graph table name, so about
//! 4,000 rebuilds used the set up, after which creating *any* table in *any*
//! database in the process failed. redb 4 takes a borrowed name, so nothing is
//! interned any more.
//!
//! These tests run in their own process (one integration-test binary), and
//! each one creates more than 4096 distinct table names, so on v0.13.3 the
//! first of them to run exhausts the set and every test after it fails too.
use taladb::{
    Database, Filter, GraphOptions, Value, VectorMetric, VectorQueryOptions, VectorSearchMode,
};

/// More distinct names than the old process-wide cap of 4096.
const PAST_OLD_CAP: usize = 5_000;

fn vec_val(v: &[f32]) -> Value {
    Value::Array(v.iter().map(|&f| Value::Float(f64::from(f))).collect())
}

fn seeded(name: &str) -> (Database, taladb::Collection) {
    let db = Database::open_in_memory().unwrap();
    let col = db.collection(name).unwrap();
    for i in 0..20u8 {
        let f = f32::from(i);
        col.insert(vec![
            ("i".into(), Value::Int(i64::from(i))),
            ("emb".into(), vec_val(&[f, 1.0, 0.0, 0.0])),
        ])
        .unwrap();
    }
    (db, col)
}

fn hnsw() -> Option<GraphOptions> {
    Some(GraphOptions {
        m: 8,
        ef_construction: 16,
        ..GraphOptions::default()
    })
}

/// An unrelated database in the same process can still create tables.
fn assert_fresh_database_works() {
    let other = Database::open_in_memory().unwrap();
    let col = other.collection("unrelated").unwrap();
    col.insert(vec![("x".into(), Value::Int(1))]).unwrap();
    col.create_index("x").unwrap();
    assert_eq!(col.count(Filter::All).unwrap(), 1);
}

fn nearest_ids(col: &taladb::Collection, mode: VectorSearchMode) -> Vec<i64> {
    let options = VectorQueryOptions {
        mode,
        ..VectorQueryOptions::default()
    };
    col.search_vectors("emb", &[3.0, 1.0, 0.0, 0.0], 3, None, &options)
        .unwrap()
        .hits
        .iter()
        .map(|h| match h.document.get("i") {
            Some(Value::Int(i)) => *i,
            other => panic!("unexpected id field {other:?}"),
        })
        .collect()
}

#[test]
fn thousands_of_hnsw_rebuilds_do_not_exhaust_table_names() {
    let (db, col) = seeded("items");
    col.create_vector_index_with_options("emb", 4, Some(VectorMetric::Euclidean), hnsw())
        .unwrap();
    let exact_before = nearest_ids(&col, VectorSearchMode::Exact);
    for i in 0..PAST_OLD_CAP {
        db.rebuild_hnsw_indexes()
            .unwrap_or_else(|e| panic!("rebuild {i} failed: {e}"));
    }
    assert_fresh_database_works();
    // The graph is still readable and search results are unchanged.
    assert_eq!(nearest_ids(&col, VectorSearchMode::Exact), exact_before);
    assert_eq!(nearest_ids(&col, VectorSearchMode::Ann), exact_before);
    assert_eq!(exact_before, vec![3, 2, 4]);
}

#[test]
fn repeated_vector_index_create_and_drop_do_not_exhaust_table_names() {
    let (_db, col) = seeded("cycled");
    for i in 0..PAST_OLD_CAP {
        col.create_vector_index_with_options("emb", 4, Some(VectorMetric::Euclidean), hnsw())
            .unwrap_or_else(|e| panic!("create {i} failed: {e}"));
        col.drop_vector_index("emb")
            .unwrap_or_else(|e| panic!("drop {i} failed: {e}"));
    }
    assert_fresh_database_works();
}

#[test]
fn staged_and_cancelled_builds_do_not_exhaust_table_names() {
    let (_db, col) = seeded("staged");
    col.create_vector_index_with_options("emb", 4, Some(VectorMetric::Euclidean), None)
        .unwrap();
    for i in 0..PAST_OLD_CAP {
        let build = col
            .begin_vector_build("emb", hnsw())
            .unwrap_or_else(|e| panic!("begin {i} failed: {e}"));
        if i % 2 == 0 {
            let progress = col.cancel_vector_build("emb", &build.id).unwrap();
            assert_eq!(progress.state, "cancelled");
        } else {
            let mut progress = build;
            while progress.state == "building" {
                progress = col.step_vector_build("emb", &progress.id, 64).unwrap();
            }
            assert_eq!(progress.state, "ready", "{progress:?}");
        }
    }
    assert_fresh_database_works();
    assert_eq!(nearest_ids(&col, VectorSearchMode::Ann), vec![3, 2, 4]);
}

/// A snapshot in the v0.13.x format with `count` one-entry tables named
/// `t{i}`. When `truncate` is set, the last table's entry is cut short.
fn snapshot_with_tables(count: usize, truncate: bool) -> Vec<u8> {
    let header = Database::open_in_memory()
        .unwrap()
        .export_snapshot()
        .unwrap();
    let mut out = header[..8].to_vec(); // magic + format version, unchanged
    out.extend_from_slice(&u32::try_from(count).unwrap().to_le_bytes());
    for i in 0..count {
        let name = format!("t{i}");
        out.extend_from_slice(&u32::try_from(name.len()).unwrap().to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&1u64.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.push(b'k');
        out.extend_from_slice(&1u32.to_le_bytes());
        out.push(b'v');
    }
    if truncate {
        out.pop();
    }
    out
}

#[test]
fn restoring_a_snapshot_with_many_table_names_succeeds() {
    let restored = Database::restore_from_snapshot(&snapshot_with_tables(PAST_OLD_CAP, false))
        .expect("a snapshot with 5000 tables restores");
    let again = restored.export_snapshot().unwrap();
    let again = Database::restore_from_snapshot(&again).unwrap();
    drop((restored, again));
    assert_fresh_database_works();
}

#[test]
fn a_failed_restore_does_not_poison_unrelated_databases() {
    let err = match Database::restore_from_snapshot(&snapshot_with_tables(PAST_OLD_CAP, true)) {
        Ok(_) => panic!("a truncated snapshot must be refused"),
        Err(e) => e,
    };
    assert!(
        matches!(err, taladb::TalaDbError::InvalidSnapshot),
        "a truncated snapshot is reported as such, not as a name limit: {err:?}"
    );
    assert_fresh_database_works();
}

#[test]
fn a_file_database_graph_survives_rebuilds_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.db");
    {
        let db = Database::open(&path).unwrap();
        let col = db.collection("items").unwrap();
        for i in 0..20u8 {
            let f = f32::from(i);
            col.insert(vec![
                ("i".into(), Value::Int(i64::from(i))),
                ("emb".into(), vec_val(&[f, 1.0, 0.0, 0.0])),
            ])
            .unwrap();
        }
        col.create_vector_index_with_options("emb", 4, Some(VectorMetric::Euclidean), hnsw())
            .unwrap();
        for _ in 0..50 {
            db.rebuild_hnsw_indexes().unwrap();
        }
        db.close().unwrap();
    }
    let db = Database::open(&path).unwrap();
    let col = db.collection("items").unwrap();
    let status = col.vector_index_status("emb").unwrap();
    assert_eq!(status.state, "ready", "{status:?}");
    assert_eq!(nearest_ids(&col, VectorSearchMode::Ann), vec![3, 2, 4]);
}
