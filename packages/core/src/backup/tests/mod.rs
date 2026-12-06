//! Backup and restore tests (v0.14.0 M1). Unit tests, so they can reach the
//! test-only fault hooks.

mod concurrency;
// M2: the authenticated container.
#[cfg(feature = "encryption")]
mod container;
#[cfg(feature = "encryption")]
mod secure;
// The fixture uses field-level encryption.
#[cfg(feature = "encryption")]
mod fidelity;
mod lifecycle;
mod restore_path;
mod stream;

use std::collections::BTreeMap;

use crate::Database;
use crate::engine::{RedbBackend, StorageBackend};
use crate::error::TalaDbError;

use super::restore::{RestoreJob, RestoreOptions, Restored};
use super::{BackupStep, StepBudget, begin_backup};

pub(super) type Kv = BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>;

/// Every table, every entry, read through `backend` (decrypted if it is an
/// encrypted backend).
pub(super) fn dump_backend(backend: &dyn StorageBackend) -> Kv {
    let txn = backend.begin_read().expect("read");
    txn.list_tables()
        .expect("tables")
        .into_iter()
        .map(|t| {
            let rows = txn.scan_all(&t).expect("scan").into_iter().collect();
            (t, rows)
        })
        .collect()
}

pub(super) fn dump(db: &Database) -> Kv {
    dump_backend(db.backend())
}

/// Run a backup of `db` to completion with `budget`, returning the bytes and
/// the number of steps taken.
pub(super) fn backup_with(db: &Database, budget: StepBudget) -> (Vec<u8>, usize) {
    let mut job = begin_backup(db).expect("begin backup");
    let mut out = Vec::new();
    let mut steps = 0;
    loop {
        steps += 1;
        match job.step(&mut out, budget).expect("step") {
            BackupStep::Pending(_) => {}
            BackupStep::Finished(_) => return (out, steps),
        }
        assert!(steps < 10_000_000, "backup did not terminate");
    }
}

pub(super) fn backup(db: &Database) -> Vec<u8> {
    backup_with(db, StepBudget::default()).0
}

/// Restore `bytes` into a new in-memory database, in fragments of `frag`.
pub(super) fn restore_mem(bytes: &[u8], frag: usize) -> Result<Database, TalaDbError> {
    let mut job = RestoreJob::into_backend(
        Box::new(RedbBackend::open_in_memory()?),
        &RestoreOptions::default(),
    )?;
    for chunk in bytes.chunks(frag.max(1)) {
        job.push(chunk)?;
    }
    match job.finish()? {
        Restored::Database(db) => Ok(db),
        #[cfg(not(target_arch = "wasm32"))]
        Restored::Published { .. } => unreachable!("in-memory restore publishes nothing"),
    }
}

/// Restore `bytes` to a new file at `dest`.
pub(super) fn restore_path(
    bytes: &[u8],
    dest: &std::path::Path,
    options: &RestoreOptions,
    frag: usize,
) -> Result<Vec<std::path::PathBuf>, TalaDbError> {
    let mut job = RestoreJob::to_path(dest, options)?;
    for chunk in bytes.chunks(frag.max(1)) {
        job.push(chunk)?;
    }
    match job.finish()? {
        Restored::Published { leftovers } => Ok(leftovers),
        Restored::Database(_) => unreachable!("a path restore returns no handle"),
    }
}

/// Names in `dir`, sorted.
pub(super) fn dir_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Install a fault hook for the duration of `f`.
pub(super) fn with_hook<T>(
    hook: impl FnMut(super::restore::FaultPoint) -> std::io::Result<()> + 'static,
    f: impl FnOnce() -> T,
) -> T {
    super::restore::FAULT_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            super::restore::FAULT_HOOK.with(|h| *h.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    f()
}

pub(super) fn small_db() -> Database {
    use crate::Value;
    let db = Database::open_in_memory().expect("open");
    let c = db.collection("items").expect("col");
    c.create_index("n").expect("index");
    for n in 0..50 {
        c.insert(vec![
            ("n".into(), Value::Int(n)),
            ("s".into(), Value::Str(format!("item-{n}"))),
        ])
        .expect("insert");
    }
    db.collection("empty")
        .expect("col")
        .create_index("x")
        .expect("index");
    db
}
