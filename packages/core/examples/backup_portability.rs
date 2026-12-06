//! v0.14.0 M4-A: cross-platform `TDBK` portability (native ↔ browser).
//! Synthetic data only; not a supported tool. Needs `backup-internals`.
//!
//! ```text
//! make  <db> <out.tdbk> <src-pass|->                    every feature, raw-key backup
//! check <in.tdbk> <expect-db> <expect-pass|-> <dest-pass|->
//!       restore natively into a new file and compare with <expect-db>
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

fn main() -> R<()> {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).ok_or("missing argument");
    match arg(1)? {
        "make" => make(Path::new(arg(2)?), Path::new(arg(3)?), arg(4)?),
        "check" => check(Path::new(arg(2)?), Path::new(arg(3)?), arg(4)?, arg(5)?),
        other => Err(format!("unknown phase {other}").into()),
    }
}
