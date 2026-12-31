//! v0.14.0 M4-A: cross-platform `TDBK` portability (native ↔ browser).
//! Synthetic data only; not a supported tool. Needs `backup-internals`.
//!
//! ```text
//! make  <db> <out.tdbk> <src-pass|->                    every feature, raw-key backup
//! check <in.tdbk> <expect-db> <expect-pass|-> <dest-pass|->
//!       restore natively into a new file and compare with <expect-db>
//! digest <db> <pass|->                     SHA-256 of export_snapshot (M4-C)
//! artifact-digest <in.tdbk> <raw|pass:P>   restore to a temp file, then digest
//! queries <db> <pass|->                    search results as JSON (M4-C):
//!       exact, HNSW, BM25, hybrid, and the staged build continued to the end
//! restore-to <in.tdbk> <dest> <raw|pass:P> [dest-pass] one restore to a fixed path (the
//!       cross-process same-destination race; prints ok or the refusal)
//! ```
//!
//! The raw key is the browser e2e's (`RAW_KEY`, byte i = (7i + 3) mod 256),
//! so artifacts made on either side restore on the other. "Equal" means the
//! SHA-256 of `export_snapshot` matches: the complete key/value content,
//! byte for byte, which is what a backup carries. Field-encrypted values are
//! also decrypted and compared.

use std::path::Path;

use sha2::{Digest, Sha256};
use taladb::backup::StepBudget;
use taladb::backup::container::BackupKey;
use taladb::backup::secure::{
    BackupOptions, SecureRestoreOptions, backup_to_writer, restore_backup_to_path,
};
use taladb::{Database, Filter, GraphOptions, HnswOptions, Value, VectorMetric};

type R<T> = Result<T, Box<dyn std::error::Error>>;

fn raw_key() -> [u8; 32] {
    std::array::from_fn(|i| ((i * 7 + 3) & 255) as u8)
}

fn field_key() -> R<taladb::EncryptionKey> {
    Ok(taladb::crypto::derive_key(
        "field secret",
        &[9u8; 16],
        600_000,
    )?)
}

fn open(path: &Path, pass: &str) -> R<Database> {
    Ok(if pass == "-" {
        Database::open(path)?
    } else {
        Database::open_encrypted(path, pass)?
    })
}

fn sha(db: &Database) -> R<String> {
    let bytes = db.export_snapshot()?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn vec(seed: u64, d: usize) -> Value {
    Value::Array(
        (0..d)
            .map(|i| Value::Float(((seed as f64) * 12.9898 + i as f64 * 78.233).sin() * 0.5))
            .collect(),
    )
}

fn make(db_path: &Path, out: &Path, pass: &str) -> R<()> {
    let _ = std::fs::remove_file(db_path);
    let db = open(db_path, pass)?;
    let docs = db.collection("docs")?.with_audit_log("portability".into());
    docs.create_index("n")?;
    docs.create_compound_index(&["cat", "n"])?;
    docs.create_fts_index("body")?;
    docs.create_vector_index("v", 8, Some(VectorMetric::Cosine), None)?;
    for i in 0..120i64 {
        docs.insert(vec![
            ("n".into(), Value::Int(i)),
            ("cat".into(), Value::Str(format!("c{}", i % 3))),
            ("body".into(), Value::Str(format!("alpha beta note {i}"))),
            ("v".into(), vec(i as u64, 8)),
            ("bytes".into(), Value::Bytes(vec![0, 255, i as u8])),
            ("negzero".into(), Value::Float(-0.0)),
            ("max".into(), Value::Int(i64::MAX)),
            (
                "nested".into(),
                Value::Object(vec![(
                    "a".into(),
                    Value::Array(vec![Value::Null, Value::Bool(true)]),
                )]),
            ),
        ])?;
    }
    docs.delete_many(Filter::Gte("n".into(), Value::Int(100)))?;
    db.collection("empty")?.create_index("x")?;
    let secret = db
        .collection("secret")?
        .with_field_encryption(vec!["ssn".into()], field_key()?);
    for i in 0..10 {
        secret.insert(vec![
            ("i".into(), Value::Int(i)),
            ("ssn".into(), Value::Str(format!("{i:03}-00-1234"))),
        ])?;
    }
    let graph = db.collection("graph")?;
    graph.create_vector_index(
        "v",
        16,
        None,
        Some(HnswOptions {
            m: 8,
            ef_construction: 32,
        }),
    )?;
    for i in 0..120u64 {
        graph.insert(vec![("v".into(), vec(i + 1000, 16))])?;
    }
    let _ = graph.upgrade_vector_index("v");
    let staged = db.collection("staged")?;
    staged.create_vector_index("v", 8, None, None)?;
    for i in 0..100u64 {
        staged.insert(vec![("v".into(), vec(i + 2000, 8))])?;
    }
    let p = staged.begin_vector_build(
        "v",
        Some(GraphOptions {
            m: 4,
            ef_construction: 16,
            ..Default::default()
        }),
    )?;
    staged.step_vector_build("v", &p.id, 10)?;
    db.set_user_version(7)?;
    let digest = sha(&db)?;
    let mut f = std::fs::File::create(out)?;
    let key = raw_key();
    let info = backup_to_writer(
        &db,
        BackupKey::Raw(&key),
        &BackupOptions::default(),
        &mut f,
        StepBudget::default(),
    )?;
    println!(
        "{{\"phase\":\"make\",\"source_encrypted\":{},\"snapshot_sha256\":\"{digest}\",\"artifact_bytes\":{},\"entries\":{}}}",
        pass != "-",
        info.artifact_bytes,
        info.entries
    );
    Ok(())
}

fn check(input: &Path, expect: &Path, expect_pass: &str, dest_pass: &str) -> R<()> {
    let expected = sha(&open(expect, expect_pass)?)?;
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("restored.db");
    let mut options = SecureRestoreOptions {
        allow_plaintext_destination: dest_pass == "-",
        ..SecureRestoreOptions::default()
    };
    if dest_pass != "-" {
        options.restore.destination_passphrase =
            Some(zeroize::Zeroizing::new(dest_pass.to_owned()));
    }
    let key = raw_key();
    let manifest = restore_backup_to_path(
        &mut std::fs::File::open(input)?,
        BackupKey::Raw(&key),
        &dest,
        &options,
    )?;
    let db = open(&dest, dest_pass)?;
    let got = sha(&db)?;
    let secret = db
        .collection("secret")?
        .with_field_encryption(vec!["ssn".into()], field_key()?);
    let decrypted = secret
        .find(Filter::Eq("i".into(), Value::Int(3)))?
        .first()
        .and_then(|d| d.get("ssn").cloned());
    println!(
        "{{\"phase\":\"check\",\"equal\":{},\"expected_sha256\":\"{expected}\",\"restored_sha256\":\"{got}\",\"producer\":\"{}\",\"source_encrypted\":{},\"field_decrypts\":{},\"user_version\":{}}}",
        got == expected,
        manifest.producer,
        manifest.source_encrypted,
        decrypted == Some(Value::Str("003-00-1234".into())),
        db.user_version()?
    );
    if got != expected {
        return Err("restored content differs".into());
    }
    Ok(())
}

/// `raw` (the shared raw key) or `pass:<passphrase>`.
fn with_key<T>(spec: &str, f: impl FnOnce(BackupKey<'_>) -> R<T>) -> R<T> {
    if let Some(p) = spec.strip_prefix("pass:") {
        f(BackupKey::Passphrase(p))
    } else if spec == "raw" {
        let key = raw_key();
        f(BackupKey::Raw(&key))
    } else {
        Err(format!("unknown key spec {spec}").into())
    }
}

fn plaintext_restore() -> SecureRestoreOptions {
    SecureRestoreOptions {
        allow_plaintext_destination: true,
        ..SecureRestoreOptions::default()
    }
}

fn artifact_digest(input: &Path, key: &str) -> R<()> {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("restored.db");
    let manifest = with_key(key, |k| {
        Ok(restore_backup_to_path(
            &mut std::fs::File::open(input)?,
            k,
            &dest,
            &plaintext_restore(),
        )?)
    })?;
    let db = Database::open(&dest)?;
    println!(
        "{{\"phase\":\"artifact-digest\",\"snapshot_sha256\":\"{}\",\"producer\":\"{}\",\"source_encrypted\":{},\"user_version\":{}}}",
        sha(&db)?,
        manifest.producer,
        manifest.source_encrypted,
        db.user_version()?
    );
    Ok(())
}

fn ids<D>(hits: &[D], doc: impl Fn(&D) -> &taladb::Document) -> Vec<String> {
    hits.iter().map(|h| doc(h).id.to_string()).collect()
}

fn queries(db_path: &Path, pass: &str) -> R<()> {
    // A copy: continuing the staged build writes, and the input must stay as it was.
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("q.db");
    std::fs::copy(db_path, &copy)?;
    let salt = db_path.with_extension(format!(
        "{}taladb-salt",
        db_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!("{e}."))
            .unwrap_or_default()
    ));
    if salt.exists() {
        std::fs::copy(&salt, copy.with_extension("db.taladb-salt"))?;
    }
    let db = open(&copy, pass)?;
    let q8: Vec<f32> = (0..8).map(|i| ((i as f32) * 0.37).sin()).collect();
    let q16: Vec<f32> = (0..16).map(|i| ((i as f32) * 0.21).cos()).collect();
    let docs = db.collection("docs")?;
    let exact = docs.find_nearest("v", &q8, 10, None)?;
    let bm25 = docs.search_text("body", "alpha note 42", 10)?;
    let hybrid = docs.hybrid_search(taladb::fts::HybridQuery::new(
        "body",
        "beta note 7",
        "v",
        &q8,
        10,
    ))?;
    let graph = db.collection("graph")?.find_nearest("v", &q16, 10, None)?;
    let staged = db.collection("staged")?;
    let before = staged.vector_index_status("v")?;
    let mut continued = serde_json::Value::Null;
    if let Some(build) = before.build.clone() {
        let mut last = build;
        while last.state != "ready"
            && last.state != "done"
            && last.state != "finished"
            && last.processed < last.total
        {
            last = staged.step_vector_build("v", &last.id, 64)?;
        }
        continued = serde_json::json!({ "state": last.state, "processed": last.processed, "total": last.total });
    }
    let staged_hits = staged.find_nearest("v", &q8, 10, None)?;
    let out = serde_json::json!({
        "phase": "queries",
        "counts": {
            "docs": docs.count(Filter::All)?,
            "deleted_absent": docs.count(Filter::Gte("n".into(), Value::Int(100)))? == 0,
            "empty": db.collection("empty")?.count(Filter::All)?,
            "secret": db.collection("secret")?.count(Filter::All)?,
            "graph": db.collection("graph")?.count(Filter::All)?,
            "staged": staged.count(Filter::All)?,
        },
        "exact": ids(&exact, |h| &h.document),
        "bm25": ids(&bm25, |h| &h.document),
        "hybrid": ids(&hybrid, |h| &h.document),
        "hnsw": ids(&graph, |h| &h.document),
        "staged_before": before.build.map(|b| serde_json::json!({ "state": b.state, "processed": b.processed, "total": b.total })),
        "staged_continued": continued,
        "staged_hits": ids(&staged_hits, |h| &h.document),
        "user_version": db.user_version()?,
    });
    println!("{out}");
    Ok(())
}

fn restore_to(input: &Path, dest: &Path, key: &str, dest_pass: Option<&str>) -> R<()> {
    let mut options = plaintext_restore();
    if let Some(p) = dest_pass {
        options.restore.destination_passphrase = Some(zeroize::Zeroizing::new(p.to_owned()));
    }
    let r = with_key(key, |k| {
        Ok(restore_backup_to_path(
            &mut std::fs::File::open(input)?,
            k,
            dest,
            &options,
        ))
    })?;
    match r {
        Ok(m) => println!(
            "{{\"phase\":\"restore-to\",\"ok\":true,\"producer\":\"{}\"}}",
            m.producer
        ),
        Err(e) => println!(
            "{{\"phase\":\"restore-to\",\"ok\":false,\"error\":{}}}",
            serde_json::Value::String(e.to_string())
        ),
    }
    Ok(())
}

fn main() -> R<()> {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).ok_or("missing argument");
    match arg(1)? {
        "make" => make(Path::new(arg(2)?), Path::new(arg(3)?), arg(4)?),
        "check" => check(Path::new(arg(2)?), Path::new(arg(3)?), arg(4)?, arg(5)?),
        "digest" => {
            println!(
                "{{\"phase\":\"digest\",\"snapshot_sha256\":\"{}\"}}",
                sha(&open(Path::new(arg(2)?), arg(3)?)?)?
            );
            Ok(())
        }
        "artifact-digest" => artifact_digest(Path::new(arg(2)?), arg(3)?),
        "queries" => queries(Path::new(arg(2)?), arg(3)?),
        "restore-to" => restore_to(
            Path::new(arg(2)?),
            Path::new(arg(3)?),
            arg(4)?,
            a.get(5).map(String::as_str),
        ),
        other => Err(format!("unknown phase {other}").into()),
    }
}
