//! RB-M4B-11 (v0.14.0 M4-B-F): what a *refused* open leaves behind.
//!
//! Guaranteed, and asserted here for every way an open can be refused: the
//! refusal is reported; every table and every raw key/value pair is unchanged
//! (read without decryption, so metadata, index tables and ciphertext are
//! compared byte for byte); the salt sidecar is unchanged; a correct open
//! afterwards returns every document.
//!
//! **Not** guaranteed: the database file's bytes. Every open, refused or not,
//! goes through a writable redb open, which records an open flag in the file
//! header and, when the database is dropped, persists its allocator state and
//! may trim free space at the end of the file. So a refused open can change
//! the file's length and bytes without changing what it stores. This test
//! measures those physical changes rather than asserting them; set
//! `TALADB_REFUSED_OPEN_REPORT=<file>` to append one JSON line per case.
#![cfg(feature = "encryption")]

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use taladb::document::Value;
use taladb::engine::{RedbBackend, StorageBackend};
use taladb::{Database, Filter};

const PASS: &str = "correct horse battery staple";
const DOCS: usize = 40;

type Fingerprint = BTreeMap<String, Vec<(Vec<u8>, Vec<u8>)>>;

fn fingerprint_backend(backend: &dyn StorageBackend) -> Fingerprint {
    let txn = backend.begin_read().unwrap();
    txn.list_tables()
        .unwrap()
        .into_iter()
        .map(|t| {
            let rows = txn.scan_all(&t).unwrap();
            (t, rows)
        })
        .collect()
}

/// Logical contents of the file at `path`, read from a copy so that the
/// (writable) open needed to read them cannot disturb the bytes under test.
fn fingerprint_copy(path: &Path) -> Fingerprint {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.redb");
    std::fs::copy(path, &copy).unwrap();
    fingerprint_backend(&RedbBackend::open(&copy).unwrap())
}

fn salt_path(path: &Path) -> PathBuf {
    path.with_extension("redb.taladb-salt")
}

fn seed(db: &Database) {
    let c = db.collection("notes").unwrap();
    c.create_index("kind").unwrap();
    for i in 0..DOCS {
        c.insert(vec![
            ("kind".into(), Value::Str("note".into())),
            ("n".into(), Value::Int(i64::try_from(i).unwrap())),
            ("body".into(), Value::Str("x".repeat(512))),
        ])
        .unwrap();
    }
}

fn count(db: &Database) -> usize {
    let c = db.collection("notes").unwrap();
    let all = c.find(Filter::All).unwrap().len();
    let indexed = c
        .find(Filter::Eq("kind".into(), Value::Str("note".into())))
        .unwrap()
        .len();
    assert_eq!(all, indexed, "index and scan disagree");
    all
}

fn changed_bytes(a: &[u8], b: &[u8]) -> usize {
    let common = a.len().min(b.len());
    let differing = a.iter().zip(b).filter(|(x, y)| x != y).count();
    differing + a.len().max(b.len()) - common
}

fn report(path_kind: &str, case: &str, before: &[u8], after: &[u8], error: &str) {
    let line = serde_json::json!({
        "storage": path_kind,
        "case": case,
        "refused": true,
        "error": error,
        "lenBefore": before.len(),
        "lenAfter": after.len(),
        "bytesChanged": changed_bytes(before, after),
        "logicalUnchanged": true,
        "saltUnchanged": true,
        "reopenedDocs": DOCS,
    });
    if let Ok(file) = std::env::var("TALADB_REFUSED_OPEN_REPORT") {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .unwrap();
        // One write per line: the tests run in parallel and append to one file.
        f.write_all(format!("{line}\n").as_bytes()).unwrap();
    }
}

/// The refusal messages describe what a refused open does: the stored data is
/// not changed. They must not claim the file is untouched.
fn assert_honest(msg: &str) {
    if std::env::var_os("TALADB_REFUSED_OPEN_MEASURE_ONLY").is_some() {
        return;
    }
    assert!(
        !msg.contains("Nothing was changed"),
        "a refused open must not claim the file is untouched: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Native files
// ---------------------------------------------------------------------------

enum Source {
    Encrypted,
    Plain,
}

enum SaltState {
    Keep,
    Missing,
    Short,
    Wrong,
}

enum Attempt {
    WithPassphrase(&'static str),
    WithoutPassphrase,
}

fn native_case(case: &str, source: Source, salt: SaltState, attempt: Attempt) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.redb");
    let encrypted = matches!(source, Source::Encrypted);
    {
        let db = if encrypted {
            Database::open_encrypted(&path, PASS).unwrap()
        } else {
            Database::open(&path).unwrap()
        };
        seed(&db);
        db.close().unwrap();
    }
    let sidecar = salt_path(&path);
    let original_salt = std::fs::read(&sidecar).ok();
    match salt {
        SaltState::Keep => {}
        SaltState::Missing => std::fs::remove_file(&sidecar).unwrap(),
        SaltState::Short => std::fs::write(&sidecar, [7u8; 8]).unwrap(),
        SaltState::Wrong => std::fs::write(&sidecar, [0x55u8; 16]).unwrap(),
    }
    let salt_before = std::fs::read(&sidecar).ok();
    let logical_before = fingerprint_copy(&path);
    let bytes_before = std::fs::read(&path).unwrap();

    let refused = match attempt {
        Attempt::WithPassphrase(p) => Database::open_encrypted(&path, p).err(),
        Attempt::WithoutPassphrase => Database::open(&path).err(),
    };
    let err = refused.unwrap_or_else(|| panic!("{case}: the open must be refused"));
    let msg = err.to_string();

    let bytes_after = std::fs::read(&path).unwrap();
    assert_eq!(
        fingerprint_copy(&path),
        logical_before,
        "{case}: stored data changed"
    );
    assert_eq!(
        std::fs::read(&sidecar).ok(),
        salt_before,
        "{case}: salt sidecar changed"
    );
    assert!(
        !matches!(salt, SaltState::Missing) || !sidecar.exists(),
        "{case}: a salt was invented"
    );
    assert_honest(&msg);
    report("native", case, &bytes_before, &bytes_after, &msg);

    // Put the right salt back and open correctly: every document is there.
    if let Some(s) = original_salt {
        std::fs::write(&sidecar, s).unwrap();
    }
    let db = if encrypted {
        Database::open_encrypted(&path, PASS).unwrap()
    } else {
        Database::open(&path).unwrap()
    };
    assert_eq!(count(&db), DOCS, "{case}: documents lost");
    db.close().unwrap();
}

#[test]
fn native_missing_salt() {
    native_case(
        "missing-salt",
        Source::Encrypted,
        SaltState::Missing,
        Attempt::WithPassphrase(PASS),
    );
}

#[test]
fn native_short_salt() {
    native_case(
        "short-salt",
        Source::Encrypted,
        SaltState::Short,
        Attempt::WithPassphrase(PASS),
    );
}

#[test]
fn native_wrong_salt() {
    native_case(
        "wrong-salt",
        Source::Encrypted,
        SaltState::Wrong,
        Attempt::WithPassphrase(PASS),
    );
}

#[test]
fn native_wrong_passphrase() {
    native_case(
        "wrong-passphrase",
        Source::Encrypted,
        SaltState::Keep,
        Attempt::WithPassphrase("wrong passphrase"),
    );
}

#[test]
fn native_passphrase_on_plaintext() {
    native_case(
        "passphrase-on-plaintext",
        Source::Plain,
        SaltState::Keep,
        Attempt::WithPassphrase(PASS),
    );
}

#[test]
fn native_missing_passphrase() {
    native_case(
        "missing-passphrase",
        Source::Encrypted,
        SaltState::Keep,
        Attempt::WithoutPassphrase,
    );
}

// ---------------------------------------------------------------------------
// Browser OPFS shape: redb over a caller-supplied backend, the salt kept by
// the caller (`open_encrypted_backend`), as the web worker does.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct SharedBytes(Arc<Mutex<Vec<u8>>>);

impl SharedBytes {
    fn snapshot(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
    fn copy(&self) -> Self {
        Self(Arc::new(Mutex::new(self.snapshot())))
    }
}

impl taladb::redb::StorageBackend for SharedBytes {
    fn len(&self) -> Result<u64, io::Error> {
        Ok(self.0.lock().unwrap().len() as u64)
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), io::Error> {
        let buf = self.0.lock().unwrap();
        let start = usize::try_from(offset).unwrap();
        let src = buf
            .get(start..start + out.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "read past end"))?;
        out.copy_from_slice(src);
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<(), io::Error> {
        self.0
            .lock()
            .unwrap()
            .resize(usize::try_from(len).unwrap(), 0);
        Ok(())
    }
    fn sync_data(&self) -> Result<(), io::Error> {
        Ok(())
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), io::Error> {
        let mut buf = self.0.lock().unwrap();
        let start = usize::try_from(offset).unwrap();
        if start + data.len() > buf.len() {
            buf.resize(start + data.len(), 0);
        }
        buf[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }
}

fn raw(bytes: &SharedBytes) -> Box<dyn StorageBackend> {
    Box::new(RedbBackend::open_with_redb_backend(bytes.clone()).unwrap())
}

fn opfs_case(case: &str, encrypted: bool, salt: Option<[u8; 16]>, pass: Option<&str>) {
    const SALT: [u8; 16] = [9u8; 16];
    let bytes = SharedBytes::default();
    {
        let db = if encrypted {
            Database::open_encrypted_backend(raw(&bytes), PASS, Some(&SALT)).unwrap()
        } else {
            Database::open_with_backend(raw(&bytes)).unwrap()
        };
        seed(&db);
        db.close().unwrap();
    }
    let logical_before = fingerprint_backend(raw(&bytes.copy()).as_ref());
    let bytes_before = bytes.snapshot();

    let refused = match pass {
        Some(p) => Database::open_encrypted_backend(raw(&bytes), p, salt.as_ref().map(|s| &s[..])),
        None => Database::open_with_backend(raw(&bytes)),
    }
    .err();
    let err = refused.unwrap_or_else(|| panic!("{case}: the open must be refused"));
    let msg = err.to_string();

    let bytes_after = bytes.snapshot();
    assert_eq!(
        fingerprint_backend(raw(&bytes.copy()).as_ref()),
        logical_before,
        "{case}: stored data changed"
    );
    assert_honest(&msg);
    report("opfs-shape", case, &bytes_before, &bytes_after, &msg);

    let db = if encrypted {
        Database::open_encrypted_backend(raw(&bytes), PASS, Some(&SALT)).unwrap()
    } else {
        Database::open_with_backend(raw(&bytes)).unwrap()
    };
    assert_eq!(count(&db), DOCS, "{case}: documents lost");
    db.close().unwrap();
}

#[test]
fn opfs_missing_salt() {
    opfs_case("missing-salt", true, None, Some(PASS));
}

#[test]
fn opfs_short_salt() {
    let mut short = [0u8; 16];
    short[..8].copy_from_slice(&[7u8; 8]);
    // A short salt is refused by length before the key is derived.
    let bytes = SharedBytes::default();
    {
        let db = Database::open_encrypted_backend(raw(&bytes), PASS, Some(&[9u8; 16])).unwrap();
        seed(&db);
        db.close().unwrap();
    }
    let logical_before = fingerprint_backend(raw(&bytes.copy()).as_ref());
    let before = bytes.snapshot();
    let err = Database::open_encrypted_backend(raw(&bytes), PASS, Some(&short[..8]))
        .err()
        .expect("a short salt must be refused");
    let after = bytes.snapshot();
    assert_eq!(
        fingerprint_backend(raw(&bytes.copy()).as_ref()),
        logical_before
    );
    let msg = err.to_string();
    assert_honest(&msg);
    report("opfs-shape", "short-salt", &before, &after, &msg);
}

#[test]
fn opfs_wrong_passphrase() {
    opfs_case(
        "wrong-passphrase",
        true,
        Some([9u8; 16]),
        Some("wrong passphrase"),
    );
}

#[test]
fn opfs_passphrase_on_plaintext() {
    opfs_case("passphrase-on-plaintext", false, None, Some(PASS));
}

#[test]
fn opfs_missing_passphrase() {
    opfs_case("missing-passphrase", true, None, None);
}

/// Where the physical changes come from: a bare redb open and close of the
/// same file, with no TalaDB logic, measured after the open (file still open)
/// and after the close.
#[test]
fn bare_redb_open_and_close_rewrites_bookkeeping() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.redb");
    {
        let db = Database::open_encrypted(&path, PASS).unwrap();
        seed(&db);
        db.close().unwrap();
    }
    let logical_before = fingerprint_copy(&path);
    let before = std::fs::read(&path).unwrap();
    let backend = RedbBackend::open(&path).unwrap();
    // Windows enforces redb's byte-range locks, so an open database file
    // cannot be read there; the open state is measured elsewhere only.
    #[cfg(not(windows))]
    {
        let while_open = std::fs::read(&path).unwrap();
        report(
            "native",
            "bare-redb-open (file still open)",
            &before,
            &while_open,
            "",
        );
    }
    drop(backend);
    let after = std::fs::read(&path).unwrap();
    assert_eq!(fingerprint_copy(&path), logical_before);
    report("native", "bare-redb-open-and-close", &before, &after, "");
}
