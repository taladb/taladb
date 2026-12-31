//! `storage_cache_bytes` (v0.14.0 M4-A, RB-04): the redb page cache is chosen
//! when a database opens. It changes memory and speed only, never the stored
//! bytes or what a query returns.

use taladb::{
    Database, Filter, MAX_STORAGE_CACHE_BYTES, MIN_STORAGE_CACHE_BYTES, TalaDbError, Value,
};

const MIB: usize = 1024 * 1024;

fn fill(db: &Database) {
    let col = db.collection("docs").unwrap();
    col.create_index("n").unwrap();
    for i in 0..300i64 {
        col.insert(vec![
            ("n".into(), Value::Int(i)),
            ("s".into(), Value::Str(format!("row {i}"))),
        ])
        .unwrap();
    }
}

fn count_gte(db: &Database, n: i64) -> u64 {
    db.collection("docs")
        .unwrap()
        .count(Filter::Gte("n".into(), Value::Int(n)))
        .unwrap()
}

#[test]
fn a_file_database_opens_with_any_supported_cache_and_reopens_with_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.redb");
    {
        let db = Database::open_with_storage_cache(&path, Some(MIN_STORAGE_CACHE_BYTES)).unwrap();
        fill(&db);
        assert_eq!(count_gte(&db, 250), 50);
        db.close().unwrap();
    }
    for cache in [None, Some(16 * MIB), Some(128 * MIB)] {
        let db = Database::open_with_storage_cache(&path, cache).unwrap();
        assert_eq!(count_gte(&db, 250), 50, "{cache:?}");
        db.close().unwrap();
    }
    // The default constructor reads the same file: the format is unchanged.
    let db = Database::open(&path).unwrap();
    assert_eq!(count_gte(&db, 0), 300);
}

#[test]
fn an_in_memory_database_takes_the_cache_too() {
    let db = Database::open_in_memory_with_storage_cache(Some(4 * MIB)).unwrap();
    fill(&db);
    assert_eq!(count_gte(&db, 299), 1);
}

#[test]
fn out_of_range_sizes_are_refused_before_anything_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("never.redb");
    for bad in [0, MIN_STORAGE_CACHE_BYTES - 1, MAX_STORAGE_CACHE_BYTES + 1] {
        let err = Database::open_with_storage_cache(&path, Some(bad))
            .err()
            .expect("refused");
        assert!(matches!(err, TalaDbError::Config(_)), "{bad}: {err}");
        assert!(!path.exists(), "a refused open must not create the file");
        assert!(Database::open_in_memory_with_storage_cache(Some(bad)).is_err());
    }
}

#[cfg(feature = "encryption")]
#[test]
fn an_encrypted_database_opens_with_a_cache_and_with_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("enc.redb");
    {
        let db = Database::open_encrypted_with_storage_cache(&path, "pw", Some(8 * MIB)).unwrap();
        fill(&db);
        db.close().unwrap();
    }
    let db = Database::open_encrypted(&path, "pw").unwrap();
    assert_eq!(count_gte(&db, 100), 200);
    db.close().unwrap();
    let err = Database::open_encrypted_with_storage_cache(&path, "pw", Some(1))
        .err()
        .expect("refused");
    assert!(matches!(err, TalaDbError::Config(_)), "{err}");
}
