//! Fidelity: the M0 probe fixture, promoted. A backup restored into a new
//! persistent database is the source, table for table and byte for byte,
//! and answers every query the same way.

use crate::fts::HybridQuery;
use crate::{Document, Filter, GraphOptions, Ulid, Value, VectorMetric};

use super::*;

/// The 28 tables of the M0 probe fixture (independent of the document count).
/// HNSW graph tables carry a per-build ULID suffix (`hnsw::c::f::<ulid>`), so
/// those two are matched as prefixes.
const M0_TABLES: [&str; 28] = [
    "cidx::articles::category::n",
    "docs::articles",
    "docs::empty_after_delete",
    "docs::index_only",
    "docs::secrets",
    "docs::staged",
    "docs::vector_only",
    "fts::articles::body",
    "fts_len::articles::body",
    "fts_stats::articles::body",
    "hnsw::articles::emb768",
    "hnsw::staged::v",
    "idx::articles::category",
    "idx::articles::tags",
    "meta::compound_indexes",
    "meta::db_version",
    "meta::fts_indexes",
    "meta::hnsw_indexes",
    "meta::index_arrays",
    "meta::indexes",
    "meta::revisions",
    "meta::user_version",
    "meta::vector_builds",
    "meta::vector_graphs",
    "meta::vector_indexes",
    "vec::articles::emb384",
    "vec::articles::emb768",
    "vec::staged::v",
];

pub(super) struct Rng(pub(super) u64);
impl Rng {
    pub(super) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn f32(&mut self) -> f32 {
        ((self.next() >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
    pub(super) fn vec(&mut self, d: usize) -> Vec<f32> {
        (0..d).map(|_| self.f32()).collect()
    }
    fn pick<'a>(&mut self, xs: &'a [&'a str]) -> &'a str {
        xs[(self.next() % xs.len() as u64) as usize]
    }
}

const WORDS: &[&str] = &[
    "river", "mountain", "archive", "lantern", "harbor", "vector", "orchid", "granite", "meadow",
    "signal", "copper", "willow", "canyon", "ember", "glacier", "quartz", "saffron", "tundra",
];
const CATS: &[&str] = &["news", "blog", "paper", "note", "memo"];

pub(super) fn emb(v: &[f32]) -> Value {
    Value::Array(v.iter().map(|f| Value::Float(f64::from(*f))).collect())
}

fn text(rng: &mut Rng, n: usize) -> String {
    (0..n)
        .map(|_| rng.pick(WORDS))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) struct Fixture {
    deleted: Vec<Ulid>,
    field_key: crate::EncryptionKey,
}

fn field_key() -> crate::EncryptionKey {
    // A fixed synthetic key: field encryption takes a raw key, no KDF needed.
    #[cfg(feature = "encryption")]
    {
        zeroize::Zeroizing::new([7u8; 32])
    }
    #[cfg(not(feature = "encryption"))]
    {
        [7u8; 32]
    }
}

/// The M0 probe's `fidelity` fixture, plus an audited collection (D-06).
pub(super) fn build(db: &Database, n: usize) -> Fixture {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let arts = db.collection("articles").expect("c");
    arts.create_index("category").expect("i");
    arts.create_index("tags").expect("i");
    arts.create_compound_index(&["category", "n"]).expect("i");
    arts.create_fts_index("body").expect("i");
    arts.create_vector_index("emb384", 384, Some(VectorMetric::Cosine), None)
        .expect("v");
    arts.create_vector_index_with_options(
        "emb768",
        768,
        Some(VectorMetric::Euclidean),
        Some(GraphOptions {
            m: 16,
            ef_construction: 64,
            ..Default::default()
        }),
    )
    .expect("v");
    let mut ids = Vec::new();
    for i in 0..n {
        let mut fields = vec![
            (
                "title".to_string(),
                Value::Str(format!("MARKER-PLAINTEXT-{i}")),
            ),
            ("body".to_string(), Value::Str(text(&mut rng, 5 + (i % 40)))),
            ("category".to_string(), Value::Str(rng.pick(CATS).into())),
            (
                "n".to_string(),
                Value::Int(if i == 0 {
                    9_007_199_254_740_993
                } else {
                    i as i64 - 50
                }),
            ),
            (
                "f".to_string(),
                Value::Float(if i == 1 {
                    -0.0
                } else if i == 2 {
                    0.1
                } else {
                    f64::from(rng.f32()) * 1e300
                }),
            ),
            ("whole".to_string(), Value::Float(1.0)),
            (
                "blob".to_string(),
                Value::Bytes(vec![0, 255, (i % 256) as u8]),
            ),
            (
                "tags".to_string(),
                Value::Array(vec![
                    Value::Str(rng.pick(WORDS).into()),
                    Value::Str(rng.pick(WORDS).into()),
                ]),
            ),
            (
                "nested".to_string(),
                Value::Object(vec![(
                    "a".into(),
                    Value::Object(vec![(
                        "b".into(),
                        Value::Array(vec![
                            Value::Int(1),
                            Value::Str("x".into()),
                            Value::Null,
                            Value::Bool(true),
                        ]),
                    )]),
                )]),
            ),
            ("emb384".to_string(), emb(&rng.vec(384))),
        ];
        if i % 2 == 0 {
            fields.push(("emb768".to_string(), emb(&rng.vec(768))));
        }
        ids.push(arts.insert(fields).expect("insert"));
    }
    let mut deleted = Vec::new();
    for (k, id) in ids.iter().enumerate() {
        if k % 10 == 3 {
            arts.delete_by_id(*id).expect("delete");
            deleted.push(*id);
        } else if k % 10 == 5 {
            let mut d = arts.find_by_id(*id).expect("find").expect("present");
            for (name, v) in &mut d.fields {
                if name == "emb384" {
                    *v = emb(&rng.vec(384));
                }
                if name == "emb768" {
                    *v = emb(&rng.vec(768));
                }
            }
            arts.replace_with_id(d).expect("replace");
        }
    }
    let e = db.collection("empty_after_delete").expect("c");
    for i in 0..3 {
        let id = e.insert(vec![("x".into(), Value::Int(i))]).expect("i");
        e.delete_by_id(id).expect("d");
    }
    db.collection("index_only")
        .expect("c")
        .create_index("x")
        .expect("i");
    db.collection("vector_only")
        .expect("c")
        .create_vector_index("v", 8, None, None)
        .expect("v");
    let _never = db.collection("never_written").expect("c");
    let key = field_key();
    let secrets = db
        .collection("secrets")
        .expect("c")
        .with_field_encryption(vec!["ssn".into()], key.clone());
    for i in 0..5 {
        secrets
            .insert(vec![
                ("name".into(), Value::Str(format!("p{i}"))),
                ("ssn".into(), Value::Str(format!("SSN-SECRET-{i:04}"))),
            ])
            .expect("insert");
    }
    let staged = db.collection("staged").expect("c");
    staged
        .create_vector_index("v", 32, Some(VectorMetric::Cosine), None)
        .expect("v");
    for _ in 0..120 {
        staged
            .insert(vec![("v".into(), emb(&rng.vec(32)))])
            .expect("insert");
    }
    let build = staged
        .begin_vector_build(
            "v",
            Some(GraphOptions {
                m: 8,
                ef_construction: 32,
                ..Default::default()
            }),
        )
        .expect("build");
    staged.step_vector_build("v", &build.id, 40).expect("step");
    db.set_user_version(7).expect("user version");
    Fixture {
        deleted,
        field_key: key,
    }
}

fn docs(db: &Database, col: &str) -> Vec<Document> {
    let mut d = db
        .collection(col)
        .expect("c")
        .find(Filter::All)
        .expect("find");
    d.sort_by_key(|x| x.id);
    d
}

/// Compare `restored` against `src` on every invariant of M0 readiness §4.
pub(super) fn assert_equivalent(src: &Database, restored: &Database, fx: &Fixture, snap: &[u8]) {
    // Every table, byte for byte, the 28 fixture tables and the audit log.
    let a = dump(src);
    let b = dump(restored);
    let names: Vec<&str> = a.keys().map(String::as_str).collect();
    for t in M0_TABLES {
        let graph_prefix = format!("{t}::");
        assert!(
            names
                .iter()
                .any(|n| *n == t || (t.starts_with("hnsw::") && n.starts_with(&graph_prefix))),
            "fixture table {t} missing from the source"
        );
    }
    assert!(names.contains(&"docs::_audit"), "audit log present (D-06)");
    assert_eq!(a.len(), M0_TABLES.len() + 1);
    assert_eq!(b.keys().collect::<Vec<_>>(), a.keys().collect::<Vec<_>>());
    for (t, rows) in &a {
        assert!(b.get(t) == Some(rows), "table {t} differs");
    }
    assert_eq!(
        src.list_collection_names().unwrap(),
        restored.list_collection_names().unwrap()
    );

    // Documents: ids and every Value bit for bit.
    for c in src.list_collection_names().unwrap() {
        let (x, y) = (docs(src, &c), docs(restored, &c));
        assert_eq!(x.len(), y.len(), "{c}");
        for (p, q) in x.iter().zip(&y) {
            assert_eq!(p.id, q.id);
            assert_eq!(format!("{:?}", p.fields), format!("{:?}", q.fields), "{c}");
        }
    }
    let ra = restored.collection("articles").unwrap();
    let first = docs(restored, "articles");
    let get = |d: &Document, k: &str| {
        d.fields
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert!(
        first
            .iter()
            .any(|d| get(d, "n") == Some(Value::Int(9_007_199_254_740_993)))
    );
    assert!(
        first.iter().any(
            |d| matches!(get(d, "f"), Some(Value::Float(z)) if z == 0.0 && z.is_sign_negative())
        )
    );
    assert!(
        first
            .iter()
            .filter_map(|d| get(d, "whole"))
            .all(|v| matches!(v, Value::Float(_))),
        "Float stays Float"
    );
    assert!(
        first
            .iter()
            .filter_map(|d| get(d, "blob"))
            .all(|v| matches!(v, Value::Bytes(_)))
    );
    for id in &fx.deleted {
        assert!(
            ra.find_by_id(*id).unwrap().is_none(),
            "deleted document resurrected"
        );
    }

    // Index definitions and vector state.
    for c in src.list_collection_names().unwrap() {
        assert_eq!(
            format!("{:?}", src.collection(&c).unwrap().list_indexes().unwrap()),
            format!(
                "{:?}",
                restored.collection(&c).unwrap().list_indexes().unwrap()
            )
        );
    }
    let sa = src.collection("articles").unwrap();
    for f in ["emb384", "emb768"] {
        assert_eq!(
            format!("{:?}", sa.vector_index_status(f).unwrap()),
            format!("{:?}", ra.vector_index_status(f).unwrap())
        );
    }

    // Searches. Warm the HNSW graph first: the ANN path only runs warm.
    let mut q = Rng(42);
    let warm = q.vec(768);
    sa.find_nearest("emb768", &warm, 10, None).unwrap();
    ra.find_nearest("emb768", &warm, 10, None).unwrap();
    let ids = |r: Vec<crate::VectorSearchResult>| -> Vec<(Ulid, u32)> {
        r.into_iter()
            .map(|r| (r.document.id, r.score.to_bits()))
            .collect()
    };
    for _ in 0..10 {
        let q384 = q.vec(384);
        let q768 = q.vec(768);
        assert_eq!(
            ids(sa.find_nearest("emb384", &q384, 10, None).unwrap()),
            ids(ra.find_nearest("emb384", &q384, 10, None).unwrap()),
            "exact vector results"
        );
        assert_eq!(
            ids(sa.find_nearest("emb768", &q768, 10, None).unwrap()),
            ids(ra.find_nearest("emb768", &q768, 10, None).unwrap()),
            "HNSW results"
        );
        let t = text(&mut q, 2);
        let bm = |c: &crate::Collection| -> Vec<(Ulid, u32)> {
            c.search_text("body", &t, 10)
                .unwrap()
                .into_iter()
                .map(|r| (r.document.id, r.score.to_bits()))
                .collect()
        };
        assert_eq!(bm(&sa), bm(&ra), "BM25 results");
        let hy = |c: &crate::Collection| -> Vec<Ulid> {
            c.hybrid_search(HybridQuery::new("body", &t, "emb384", &q384, 10))
                .unwrap()
                .into_iter()
                .map(|r| r.document.id)
                .collect()
        };
        assert_eq!(hy(&sa), hy(&ra), "hybrid results");
    }
    assert_eq!(restored.user_version().unwrap(), 7);
    assert_eq!(
        crate::read_audit_log(src.backend(), None, None)
            .unwrap()
            .len(),
        crate::read_audit_log(restored.backend(), None, None)
            .unwrap()
            .len()
    );

    // Field encryption: ciphertext in the stream, decryptable with the
    // original field key after restore.
    assert!(!snap.windows(11).any(|w| w == b"SSN-SECRET-"));
    #[cfg(feature = "encryption")]
    {
        let sec = restored
            .collection("secrets")
            .unwrap()
            .with_field_encryption(vec!["ssn".into()], fx.field_key.clone());
        let all = sec.find(Filter::All).unwrap();
        assert_eq!(all.len(), 5);
        assert!(
            all.iter().all(
                |d| matches!(get(d, "ssn"), Some(Value::Str(s)) if s.starts_with("SSN-SECRET-"))
            )
        );
    }

    // The staged build resumes to ready.
    let st = restored.collection("staged").unwrap();
    let mut p = st
        .vector_index_status("v")
        .unwrap()
        .build
        .expect("build in progress");
    assert_eq!(p.state, "building");
    for _ in 0..100 {
        if p.state != "building" {
            break;
        }
        p = st.step_vector_build("v", &p.id, 40).unwrap();
    }
    assert_eq!(p.state, "ready");
    // And the restored database takes writes.
    ra.insert(vec![("emb384".into(), emb(&Rng(9).vec(384)))])
        .unwrap();
}

pub(super) fn audit(db: &Database) {
    db.collection("articles")
        .unwrap()
        .with_audit_log("synthetic:test".into())
        .insert(vec![("title".into(), Value::Str("audited".into()))])
        .unwrap();
}

/// Plaintext source → staged, published plaintext database.
#[test]
fn plaintext_source_restores_to_an_identical_persistent_database() {
    let dir = tempfile::tempdir().unwrap();
    let src = Database::open(&dir.path().join("src.db")).unwrap();
    let fx = build(&src, 120);
    audit(&src);
    let (bytes, steps) = backup_with(
        &src,
        StepBudget {
            max_bytes: 64 * 1024,
            max_records: 256,
        },
    );
    assert!(steps > 3);
    assert_eq!(bytes, src.export_snapshot().unwrap(), "golden");
    let dest = dir.path().join("dest.db");
    restore_path(&bytes, &dest, &RestoreOptions::default(), 37 * 1024).unwrap();
    let restored = Database::open(&dest).unwrap();
    assert_equivalent(&src, &restored, &fx, &bytes);
}

/// Encrypted source → staged, published encrypted database (fresh salt,
/// independent passphrase).
#[cfg(feature = "encryption")]
#[test]
fn encrypted_source_restores_to_an_identical_encrypted_database() {
    let dir = tempfile::tempdir().unwrap();
    let src = Database::open_encrypted(&dir.path().join("src.db"), "source-pass").unwrap();
    let fx = build(&src, 60);
    audit(&src);
    let bytes = backup(&src);
    assert_eq!(bytes, src.export_snapshot().unwrap(), "golden");
    let dest = dir.path().join("dest.db");
    let options = RestoreOptions {
        destination_passphrase: Some(zeroize::Zeroizing::new("dest-pass".into())),
        ..RestoreOptions::default()
    };
    restore_path(&bytes, &dest, &options, 50_000).unwrap();
    let restored = Database::open_encrypted(&dest, "dest-pass").unwrap();
    assert_equivalent(&src, &restored, &fx, &bytes);
    // A different salt from the source's: the destination is a new database.
    assert_ne!(
        std::fs::read(dir.path().join("src.db.taladb-salt")).unwrap(),
        std::fs::read(dir.path().join("dest.db.taladb-salt")).unwrap()
    );
}
