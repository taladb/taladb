//! v0.13.4 M1 / N-02: index metadata belongs to exactly one collection.
//!
//! Index metadata is keyed `"{collection}::{field}"` and read with a key-range
//! scan from `"{collection}::"`. A collection whose name ends in `:` has keys
//! that start with its prefix-less neighbour's range: `"b:" + "::" + "v"` is
//! `"b:::v"`, inside `"b::"..`. Up to v0.13.3 collection `b` therefore picked
//! up `b:`'s vector index and refused its own valid writes, and
//! `rebuild_hnsw_indexes` split `"b:::v"` on the first `::` and rebuilt
//! collection `b`, field `:v`, which does not exist.
//!
//! The stored keys are unchanged. Readers now keep only definitions whose
//! recorded collection is exactly the one asked for, and names ending in `:`
//! stay valid.
use taladb::{
    Database, Filter, GraphOptions, Value, VectorMetric, VectorQueryOptions, VectorSearchMode,
};

fn vec_val(v: &[f32]) -> Value {
    Value::Array(v.iter().map(|&f| Value::Float(f64::from(f))).collect())
}

fn doc(tag: &str, v: &[f32]) -> Vec<(String, Value)> {
    vec![
        ("tag".into(), Value::Str(tag.into())),
        ("v".into(), vec_val(v)),
    ]
}

fn hnsw() -> Option<GraphOptions> {
    Some(GraphOptions {
        m: 8,
        ef_construction: 16,
        ..GraphOptions::default()
    })
}

fn tags(col: &taladb::Collection, query: &[f32], mode: VectorSearchMode) -> Vec<String> {
    let options = VectorQueryOptions {
        mode,
        ..VectorQueryOptions::default()
    };
    col.search_vectors("v", query, 10, None, &options)
        .unwrap()
        .hits
        .iter()
        .map(|h| match h.document.get("tag") {
            Some(Value::Str(s)) => s.clone(),
            other => panic!("unexpected tag {other:?}"),
        })
        .collect()
}

fn populate(db: &Database, hnsw_b: Option<GraphOptions>) {
    let b = db.collection("b").unwrap();
    let b_colon = db.collection("b:").unwrap();
    b.create_vector_index_with_options("v", 2, Some(VectorMetric::Euclidean), hnsw_b.clone())
        .unwrap();
    b_colon
        .create_vector_index_with_options("v", 3, Some(VectorMetric::Euclidean), hnsw_b)
        .unwrap();
    // Each collection accepts its own dimensions; on v0.13.3 the first insert
    // failed with VectorDimensionMismatch { expected: 3, got: 2 }.
    b.insert(doc("b-1", &[1.0, 0.0])).unwrap();
    b.insert(doc("b-2", &[0.0, 1.0])).unwrap();
    b_colon.insert(doc("bc-1", &[1.0, 0.0, 0.0])).unwrap();
    b_colon.insert(doc("bc-2", &[0.0, 0.0, 1.0])).unwrap();
    // And refuses the other collection's dimensions.
    assert!(b.insert(doc("wrong", &[1.0, 0.0, 0.0])).is_err());
    assert!(b_colon.insert(doc("wrong", &[1.0, 0.0])).is_err());
}

fn assert_isolated(db: &Database) {
    let b = db.collection("b").unwrap();
    let b_colon = db.collection("b:").unwrap();
    for mode in [VectorSearchMode::Exact, VectorSearchMode::Auto] {
        assert_eq!(tags(&b, &[1.0, 0.0], mode), ["b-1", "b-2"]);
        assert_eq!(tags(&b_colon, &[0.0, 0.0, 1.0], mode), ["bc-2", "bc-1"]);
    }
    assert_eq!(b.list_indexes().unwrap().vector, ["v"]);
    assert_eq!(b_colon.list_indexes().unwrap().vector, ["v"]);
}

#[test]
fn flat_vector_indexes_of_b_and_b_colon_stay_separate() {
    let db = Database::open_in_memory().unwrap();
    populate(&db, None);
    assert_isolated(&db);
}

#[test]
fn hnsw_indexes_of_b_and_b_colon_stay_separate_through_rebuild() {
    let db = Database::open_in_memory().unwrap();
    populate(&db, hnsw());
    assert_isolated(&db);
    db.rebuild_hnsw_indexes()
        .expect("rebuild resolves each index to its own collection");
    assert_isolated(&db);
    for col in ["b", "b:"] {
        let status = db
            .collection(col)
            .unwrap()
            .vector_index_status("v")
            .unwrap();
        assert_eq!(status.state, "ready", "{col}: {status:?}");
    }
    assert_eq!(
        tags(
            &db.collection("b").unwrap(),
            &[1.0, 0.0],
            VectorSearchMode::Ann
        ),
        ["b-1", "b-2"]
    );
}

#[test]
fn dropping_one_collections_vector_index_leaves_the_other_intact() {
    let db = Database::open_in_memory().unwrap();
    populate(&db, hnsw());
    db.collection("b:").unwrap().drop_vector_index("v").unwrap();
    let b = db.collection("b").unwrap();
    assert_eq!(b.list_indexes().unwrap().vector, ["v"]);
    assert_eq!(
        tags(&b, &[1.0, 0.0], VectorSearchMode::Exact),
        ["b-1", "b-2"]
    );
    assert!(
        db.collection("b:")
            .unwrap()
            .list_indexes()
            .unwrap()
            .vector
            .is_empty()
    );
    // `b:` accepts any vector now that it has no index.
    db.collection("b:")
        .unwrap()
        .insert(doc("free", &[1.0]))
        .unwrap();
    db.rebuild_hnsw_indexes().unwrap();
}

#[test]
fn isolation_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("names.db");
    {
        let db = Database::open(&path).unwrap();
        populate(&db, hnsw());
        db.close().unwrap();
    }
    let db = Database::open(&path).unwrap();
    assert_isolated(&db);
    db.collection("b")
        .unwrap()
        .insert(doc("b-3", &[0.5, 0.5]))
        .unwrap();
}

#[test]
fn scalar_compound_and_fts_indexes_stay_with_their_collection() {
    let db = Database::open_in_memory().unwrap();
    let a = db.collection("a").unwrap();
    let a_colon = db.collection("a:").unwrap();
    a_colon.create_index("x").unwrap();
    a_colon.create_compound_index(&["x", "y"]).unwrap();
    a_colon.create_fts_index("text").unwrap();
    for (col, n) in [(&a, 3), (&a_colon, 2)] {
        for i in 0..n {
            col.insert(vec![
                ("x".into(), Value::Int(i)),
                ("y".into(), Value::Int(i)),
                ("text".into(), Value::Str(format!("word{i}"))),
            ])
            .unwrap();
        }
    }
    let info = a.list_indexes().unwrap();
    assert!(info.btree.is_empty(), "{:?}", info.btree);
    assert!(info.fts.is_empty(), "{:?}", info.fts);
    let info = a_colon.list_indexes().unwrap();
    assert_eq!(info.btree, ["x"]);
    assert_eq!(info.fts, ["text"]);
    assert_eq!(a.count(Filter::Eq("x".into(), Value::Int(1))).unwrap(), 1);
    assert_eq!(
        a_colon
            .count(Filter::Eq("x".into(), Value::Int(1)))
            .unwrap(),
        1
    );
    // Creating the same index on `a` is not refused as a duplicate of `a:`'s.
    a.create_index("x").unwrap();
    a.create_compound_index(&["x", "y"]).unwrap();
    assert_eq!(a.count(Filter::Eq("x".into(), Value::Int(2))).unwrap(), 1);
    a.drop_index("x").unwrap();
    assert_eq!(a_colon.list_indexes().unwrap().btree, ["x"]);
}

#[test]
fn previously_valid_names_with_colons_remain_usable() {
    let db = Database::open_in_memory().unwrap();
    for name in ["b:", ":b", "a:b", "x:y:"] {
        let col = db.collection(name).unwrap();
        col.create_vector_index_with_options("v", 2, Some(VectorMetric::Cosine), None)
            .unwrap();
        col.insert(doc(name, &[1.0, 0.0])).unwrap();
        assert_eq!(col.count(Filter::All).unwrap(), 1, "{name}");
    }
    // `::` stays reserved, as before.
    assert!(db.collection("a::b").is_err());
}

// ---------------------------------------------------------------------------
// Upgrading a database written by v0.13.3.
//
// v0.13.3 read `a:`'s index definitions as `a`'s own, so writes to `a` also
// maintained index tables under `a`'s name (`idx::a::x`, …) with no definition
// of their own. 0.13.4 no longer maintains them, so they go stale. Creating
// that index on `a` later must rebuild the table, not merge into the stale one.
// The helpers below plant exactly such a stale entry: one for a value the
// document no longer has.
// ---------------------------------------------------------------------------

fn plant(db: &Database, table: &str, keys: Vec<Vec<u8>>, value: &[u8]) {
    let mut w = db.backend().begin_write().unwrap();
    for k in keys {
        w.put(table, &k, value).unwrap();
    }
    w.commit().unwrap();
}

#[test]
fn creating_an_index_over_a_stale_table_from_an_older_release_rebuilds_it() {
    use taladb::index::{
        compound_table_name, encode_compound_keys, encode_index_keys, index_table_name,
    };
    let db = Database::open_in_memory().unwrap();
    let a = db.collection("a").unwrap();
    let id = a
        .insert(vec![
            ("x".into(), Value::Int(2)),
            ("y".into(), Value::Int(2)),
        ])
        .unwrap();
    // Stale: v0.13.3 indexed this document when x and y were still 1.
    plant(
        &db,
        &index_table_name("a", "x"),
        encode_index_keys(&Value::Int(1), id),
        &[],
    );
    plant(
        &db,
        &compound_table_name("a", &["x", "y"]),
        encode_compound_keys(&[&Value::Int(1), &Value::Int(1)], id).unwrap(),
        &[],
    );
    a.create_index("x").unwrap();
    a.create_compound_index(&["x", "y"]).unwrap();
    let x1 = Filter::Eq("x".into(), Value::Int(1));
    assert_eq!(
        a.count(x1.clone()).unwrap(),
        0,
        "no stale scalar key counted"
    );
    assert!(a.find(x1).unwrap().is_empty());
    let both1 = Filter::And(vec![
        Filter::Eq("x".into(), Value::Int(1)),
        Filter::Eq("y".into(), Value::Int(1)),
    ]);
    assert_eq!(a.count(both1).unwrap(), 0, "no stale compound key counted");
    assert_eq!(a.count(Filter::Eq("x".into(), Value::Int(2))).unwrap(), 1);
}

#[test]
fn creating_a_text_index_over_a_stale_table_from_an_older_release_rebuilds_it() {
    use taladb::fts::{encode_fts_key, fts_table_name};
    let db = Database::open_in_memory().unwrap();
    let a = db.collection("a").unwrap();
    let id = a
        .insert(vec![("t".into(), Value::Str("current words".into()))])
        .unwrap();
    plant(
        &db,
        &fts_table_name("a", "t"),
        vec![encode_fts_key("stale", &id)],
        &1u32.to_le_bytes(),
    );
    a.create_fts_index("t").unwrap();
    assert!(
        a.search_text("t", "stale", 10).unwrap().is_empty(),
        "no stale posting"
    );
    assert_eq!(a.search_text("t", "current", 10).unwrap().len(), 1);
}

#[test]
fn creating_a_vector_index_over_a_stale_table_from_an_older_release_rebuilds_it() {
    use taladb::vector::{encode_f32_vec, vec_table_name};
    let db = Database::open_in_memory().unwrap();
    let a = db.collection("a").unwrap();
    let near = a.insert(doc("near", &[1.0, 0.0])).unwrap();
    a.insert(doc("far", &[0.0, 1.0])).unwrap();
    // Stale: "near" used to sit on the far side.
    plant(
        &db,
        &vec_table_name("a", "v"),
        vec![near.to_bytes().to_vec()],
        &encode_f32_vec(&[-1.0, 0.0]),
    );
    // Stale: a document that was deleted after v0.13.3 last saw it.
    let gone = a.insert(doc("gone", &[1.0, 0.0])).unwrap();
    a.delete_many(Filter::Eq("tag".into(), Value::Str("gone".into())))
        .unwrap();
    plant(
        &db,
        &vec_table_name("a", "v"),
        vec![gone.to_bytes().to_vec()],
        &encode_f32_vec(&[1.0, 0.0]),
    );
    a.create_vector_index_with_options("v", 2, Some(VectorMetric::Euclidean), None)
        .unwrap();
    assert_eq!(
        tags(&a, &[1.0, 0.0], VectorSearchMode::Exact),
        ["near", "far"]
    );
    let status = a.vector_index_status("v").unwrap();
    assert_eq!(status.total_vectors, 2, "{status:?}");
}

// ---------------------------------------------------------------------------
// v0.13.4 M1-F: index keys shared by two different indexes.
//
// `"{collection}::{field}"` is not one-to-one: collection `b` with field `:x`
// and collection `b:` with field `x` both use `"b:::x"`, for every index kind;
// so do compound fields `["x:", "y"]` and `["x", ":y"]` of one collection.
// Before M1-F, reaching the other index's key through valid calls on `b`
// dropped `b:`'s index (and `b:` then answered `count` with 0 rows for a
// matching document until reopen), "created" an index that did not exist, and
// rebuilt `b:`'s HNSW graph. An index must only ever act on its own key.
// ---------------------------------------------------------------------------

fn tagged(tag: &str, x: i64) -> Vec<(String, Value)> {
    vec![
        ("tag".into(), Value::Str(tag.into())),
        ("x".into(), Value::Int(x)),
        ("y".into(), Value::Int(x)),
        ("t".into(), Value::Str(format!("hello {tag}"))),
    ]
}

/// `b:` with every index kind and two documents; `b` with none.
fn b_colon_with_every_index_kind() -> Database {
    let db = Database::open_in_memory().unwrap();
    let bc = db.collection("b:").unwrap();
    bc.create_index("x").unwrap();
    bc.create_fts_index("t").unwrap();
    bc.create_compound_index(&["x", "y"]).unwrap();
    bc.create_vector_index_with_options("v", 3, Some(VectorMetric::Euclidean), hnsw())
        .unwrap();
    for (tag, x, v) in [("bc-1", 1, [1.0, 0.0, 0.0]), ("bc-2", 2, [0.0, 0.0, 1.0])] {
        let mut d = tagged(tag, x);
        d.push(("v".into(), vec_val(&v)));
        bc.insert(d).unwrap();
    }
    db
}

fn assert_b_colon_intact(db: &Database) {
    let bc = db.collection("b:").unwrap();
    let li = bc.list_indexes().unwrap();
    assert_eq!(li.btree, ["x"]);
    assert_eq!(li.fts, ["t"]);
    assert_eq!(li.vector, ["v"]);
    assert_eq!(bc.count(Filter::Eq("x".into(), Value::Int(1))).unwrap(), 1);
    assert_eq!(
        bc.find(Filter::Eq("x".into(), Value::Int(1)))
            .unwrap()
            .len(),
        1
    );
    for mode in [VectorSearchMode::Exact, VectorSearchMode::Auto] {
        assert_eq!(tags(&bc, &[0.0, 0.0, 1.0], mode), ["bc-2", "bc-1"]);
    }
    assert_eq!(bc.vector_index_status("v").unwrap().state, "ready");
}

#[test]
fn dropping_through_a_shared_key_never_drops_the_other_collections_index() {
    let db = b_colon_with_every_index_kind();
    let b = db.collection("b").unwrap();
    assert_eq!(b.drop_index(":x").unwrap_err().code(), "IndexNotFound");
    assert_eq!(b.drop_fts_index(":t").unwrap_err().code(), "IndexNotFound");
    assert_eq!(
        b.drop_compound_index(&[":x", "y"]).unwrap_err().code(),
        "IndexNotFound"
    );
    assert_eq!(
        b.drop_vector_index(":v").unwrap_err().code(),
        "VectorIndexNotFound"
    );
    assert_b_colon_intact(&db);
}

#[test]
fn creating_on_a_shared_key_is_refused_instead_of_silently_doing_nothing() {
    let db = b_colon_with_every_index_kind();
    let b = db.collection("b").unwrap();
    for err in [
        b.create_index(":x").unwrap_err(),
        b.create_fts_index(":t").unwrap_err(),
        b.create_compound_index(&[":x", "y"]).unwrap_err(),
        b.create_vector_index_with_options(":v", 3, Some(VectorMetric::Euclidean), hnsw())
            .unwrap_err(),
    ] {
        assert_eq!(err.code(), "InvalidOperation", "{err}");
        assert!(err.to_string().contains("\"b:\""), "{err}");
    }
    let li = b.list_indexes().unwrap();
    assert!(li.btree.is_empty() && li.fts.is_empty() && li.vector.is_empty());
    assert_b_colon_intact(&db);

    // The reverse order is refused too: `b` owns the key first.
    let db = Database::open_in_memory().unwrap();
    let b = db.collection("b").unwrap();
    b.create_vector_index_with_options(":v", 3, Some(VectorMetric::Euclidean), hnsw())
        .unwrap();
    let err = db
        .collection("b:")
        .unwrap()
        .create_vector_index_with_options("v", 3, Some(VectorMetric::Euclidean), hnsw())
        .unwrap_err();
    assert_eq!(err.code(), "InvalidOperation", "{err}");
    assert_eq!(b.list_indexes().unwrap().vector, [":v"]);
}

#[test]
fn vector_operations_through_a_shared_key_never_reach_the_other_index() {
    let db = b_colon_with_every_index_kind();
    let b = db.collection("b").unwrap();
    let not_found = |r: Result<(), taladb::TalaDbError>| {
        assert_eq!(r.unwrap_err().code(), "VectorIndexNotFound");
    };
    not_found(b.rebuild_vector_index(":v", None));
    not_found(b.upgrade_vector_index(":v"));
    not_found(b.vector_index_status(":v").map(|_| ()));
    not_found(b.begin_vector_build(":v", None).map(|_| ()));
    not_found(
        b.search_vectors(
            ":v",
            &[0.0, 0.0, 1.0],
            5,
            None,
            &VectorQueryOptions::default(),
        )
        .map(|_| ()),
    );
    assert_b_colon_intact(&db);
}

#[test]
fn compound_field_lists_sharing_a_key_within_one_collection_stay_apart() {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("c").unwrap();
    c.create_compound_index(&["x:", "y"]).unwrap();
    // ["x", ":y"] has the same key; it is neither created nor droppable.
    assert_eq!(
        c.create_compound_index(&["x", ":y"]).unwrap_err().code(),
        "InvalidOperation"
    );
    assert_eq!(
        c.drop_compound_index(&["x", ":y"]).unwrap_err().code(),
        "IndexNotFound"
    );
    c.drop_compound_index(&["x:", "y"]).unwrap();
}

#[test]
fn own_indexes_stay_idempotent_and_droppable() {
    let db = b_colon_with_every_index_kind();
    let bc = db.collection("b:").unwrap();
    bc.create_index("x").unwrap();
    bc.create_fts_index("t").unwrap();
    bc.create_compound_index(&["x", "y"]).unwrap();
    bc.create_vector_index_with_options("v", 3, Some(VectorMetric::Euclidean), None)
        .unwrap();
    assert_b_colon_intact(&db);
    bc.drop_index("x").unwrap();
    bc.drop_fts_index("t").unwrap();
    bc.drop_compound_index(&["x", "y"]).unwrap();
    bc.drop_vector_index("v").unwrap();
    let li = bc.list_indexes().unwrap();
    assert!(li.btree.is_empty() && li.fts.is_empty() && li.vector.is_empty());
    assert_eq!(bc.count(Filter::Eq("x".into(), Value::Int(1))).unwrap(), 1);
}
