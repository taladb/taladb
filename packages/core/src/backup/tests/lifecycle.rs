//! Job lifecycle: cancellation, close, compaction, rekey, drop, failure.

use std::io::Write;
use std::sync::Arc;

use super::*;
use crate::Value;
use crate::backup::BackupJob;

fn file_db(dir: &tempfile::TempDir, name: &str) -> (Database, std::path::PathBuf) {
    let path = dir.path().join(name);
    let db = Database::open(&path).expect("open");
    let c = db.collection("c").expect("col");
    for n in 0..200 {
        c.insert(vec![("n".into(), Value::Int(n))]).expect("insert");
    }
    (db, path)
}

fn step_once(job: &mut BackupJob) -> Result<BackupStep, TalaDbError> {
    job.step(
        &mut std::io::sink(),
        StepBudget {
            max_bytes: usize::MAX,
            max_records: 5,
        },
    )
}

/// redb refuses to compact while a read transaction is live. A running backup
/// holds one; finishing, cancelling or dropping the job releases it.
#[test]
fn compaction_waits_for_the_backup_transaction_to_end() {
    let dir = tempfile::tempdir().expect("dir");
    let (db, _) = file_db(&dir, "compact.redb");

    for ending in ["finish", "cancel", "drop", "fail"] {
        let mut job = begin_backup(&db).expect("begin");
        step_once(&mut job).expect("step");
        assert!(db.compact().is_err(), "{ending}: compaction during backup");
        match ending {
            "finish" => while let BackupStep::Pending(_) = step_once(&mut job).expect("step") {},
            "cancel" => job.cancel(),
            "drop" => drop(job),
            _ => {
                struct Broken;
                impl Write for Broken {
                    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                        Err(std::io::Error::other("disk full"))
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }
                assert!(job.step(&mut Broken, StepBudget::default()).is_err());
                assert!(!job.holds_transaction());
            }
        }
        db.compact()
            .unwrap_or_else(|e| panic!("{ending}: compaction after the job ended: {e}"));
    }
}

/// Cancellation from another thread is noticed before the next record, and a
/// cancelled job cannot complete.
#[test]
fn cancellation_is_prompt_and_final() {
    let db = small_db();
    let mut job = begin_backup(&db).expect("begin");
    let token = job.cancel_token();
    step_once(&mut job).expect("step");
    std::thread::spawn(move || token.cancel())
        .join()
        .expect("thread");
    let err = step_once(&mut job).map(|_| ()).expect_err("cancelled");
    assert!(err.to_string().contains("cancelled"), "{err}");
    assert!(!job.holds_transaction());
    assert!(step_once(&mut job).is_err(), "no completion after cancel");
}

/// Closing the database ends a running backup at its next step with an error
/// and releases the transaction, so the file lock is free.
#[test]
fn close_ends_a_running_backup() {
    let dir = tempfile::tempdir().expect("dir");
    let (db, path) = file_db(&dir, "close.redb");
    let mut job = begin_backup(&db).expect("begin");
    step_once(&mut job).expect("step");
    assert!(job.holds_transaction());
    db.close().expect("close");
    // Released by `close` itself, before the job is stepped again.
    assert!(!job.holds_transaction(), "close released the transaction");
    let err = step_once(&mut job).map(|_| ()).expect_err("closed");
    assert!(err.to_string().contains("closed"), "{err}");
    assert!(!job.holds_transaction());
    // Nothing else holds the file: it reopens.
    let reopened = Database::open(&path).expect("reopen after close");
    assert_eq!(
        reopened
            .collection("c")
            .expect("c")
            .count(crate::Filter::All)
            .expect("n"),
        200
    );
    // A backup cannot begin on a closed handle.
    assert!(begin_backup(&db).is_err());
}

/// A closed database is reported as closed, not as a cancel nobody asked for,
/// by the encrypted job too. A cancel after that does not change it.
#[test]
fn a_close_is_not_reported_as_a_cancel() {
    use crate::backup::container::BackupKey;
    use crate::backup::secure::{BackupOptions, begin_secure_backup};
    let closed = "invalid operation: the database was closed during the backup";
    let db = small_db();
    let mut plain = begin_backup(&db).expect("begin");
    let options = BackupOptions::default();
    let mut secure = begin_secure_backup(&db, BackupKey::Raw(&[1u8; 32]), &options).expect("begin");
    db.close().expect("close");
    let e = secure
        .step(&mut Vec::new(), StepBudget::default())
        .map(|_| ())
        .expect_err("closed");
    assert_eq!(e.to_string(), closed);
    let e = secure
        .step(&mut Vec::new(), StepBudget::default())
        .map(|_| ())
        .expect_err("closed");
    assert_eq!(e.to_string(), closed, "a second step");
    for _ in 0..2 {
        let e = step_once(&mut plain).map(|_| ()).expect_err("closed");
        assert_eq!(e.to_string(), closed);
        plain.cancel_token().cancel();
    }
}

/// A failed backup leaves the source usable, and a new backup succeeds.
#[test]
fn the_source_is_usable_after_a_failed_backup() {
    let db = small_db();
    struct FailAfter(usize);
    impl Write for FailAfter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0 < b.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "no space",
                ));
            }
            self.0 -= b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut job = begin_backup(&db).expect("begin");
    let err = loop {
        match job.step(&mut FailAfter(300), StepBudget::default()) {
            Ok(BackupStep::Pending(_)) => {}
            Ok(BackupStep::Finished(_)) => panic!("finished despite a failing sink"),
            Err(e) => break e,
        }
    };
    assert!(err.to_string().contains("no space"), "{err}");
    db.collection("items")
        .expect("c")
        .insert(vec![("n".into(), Value::Int(1000))])
        .expect("write after a failed backup");
    assert_eq!(backup(&db), db.export_snapshot().expect("export"));
}

/// Several jobs on one database at once each see their own snapshot.
#[test]
fn concurrent_jobs_each_keep_their_own_snapshot() {
    let db = small_db();
    let before = db.export_snapshot().expect("export");
    let mut a = begin_backup(&db).expect("a");
    let mut b = begin_backup(&db).expect("b");
    db.collection("items")
        .expect("c")
        .insert(vec![("n".into(), Value::Int(999))])
        .expect("insert between");
    let after = db.export_snapshot().expect("export");
    let mut c = begin_backup(&db).expect("c");
    let run = |job: &mut BackupJob| {
        let mut out = Vec::new();
        while let BackupStep::Pending(_) = job
            .step(
                &mut out,
                StepBudget {
                    max_bytes: 64,
                    max_records: 2,
                },
            )
            .expect("step")
        {}
        out
    };
    // Interleave a and c, then finish b on another thread.
    let mut oa = Vec::new();
    let mut oc = Vec::new();
    let (mut a_done, mut c_done) = (false, false);
    while !(a_done && c_done) {
        let budget = StepBudget {
            max_bytes: 64,
            max_records: 2,
        };
        if !a_done {
            a_done = matches!(a.step(&mut oa, budget).expect("a"), BackupStep::Finished(_));
        }
        if !c_done {
            c_done = matches!(c.step(&mut oc, budget).expect("c"), BackupStep::Finished(_));
        }
    }
    let ob = std::thread::spawn(move || run(&mut b))
        .join()
        .expect("thread");
    assert_eq!(oa, before);
    assert_eq!(ob, before);
    assert_eq!(oc, after);
}

/// Eventual-durability commits are visible to a backup that begins after
/// them, though not yet synced: the backup does not flush.
#[test]
fn backup_includes_acknowledged_but_unflushed_writes() {
    let dir = tempfile::tempdir().expect("dir");
    let (db, _) = file_db(&dir, "eventual.redb");
    db.set_durability(true);
    let c = db.collection("c").expect("c");
    let id = c
        .insert(vec![("n".into(), Value::Int(-1))])
        .expect("unflushed insert");
    let restored = restore_mem(&backup(&db), 4096).expect("restore");
    assert!(
        restored
            .collection("c")
            .expect("c")
            .find_by_id(id)
            .expect("find")
            .is_some()
    );
}

/// Rekey runs per table, so between tables the database holds two keys. A
/// backup read through the old key fails on the first table already moved,
/// and so can never complete from a mixed-key state. This is not a race the
/// test hopes to win: each table is moved in one transaction, and every value
/// in a moved table fails AES-GCM authentication under the old key.
#[cfg(feature = "encryption")]
#[test]
fn a_backup_never_completes_from_a_mixed_key_database() {
    use crate::crypto::{EncryptedBackend, EncryptionKey, decrypt, encrypt};
    let raw = Arc::new(RedbBackend::open_in_memory().expect("raw"));
    let old: EncryptionKey = zeroize::Zeroizing::new([1u8; 32]);
    let new: EncryptionKey = zeroize::Zeroizing::new([2u8; 32]);
    let db = Database::open_with_backend(Box::new(EncryptedBackend::new(
        Arc::clone(&raw) as Arc<dyn StorageBackend>,
        old.clone(),
    )))
    .expect("encrypted db");
    for col in ["a", "b", "c"] {
        let c = db.collection(col).expect("col");
        for n in 0..20 {
            c.insert(vec![("n".into(), Value::Int(n))]).expect("insert");
        }
    }
    let consistent = backup(&db);

    // A backup that began before any table moved keeps its snapshot and
    // completes with old-key data only.
    let mut early = begin_backup(&db).expect("early");

    // Move exactly one table to the new key, as an interrupted `rekey` would.
    {
        let txn = raw.begin_read().expect("r");
        let rows = txn.scan_all("docs::b").expect("rows");
        drop(txn);
        let mut w = raw.begin_write().expect("w");
        for (k, v) in rows {
            let plain = decrypt(&old, "docs::b", &k, &v).expect("old");
            w.put(
                "docs::b",
                &k,
                &encrypt(&new, "docs::b", &k, &plain).expect("new"),
            )
            .expect("put");
        }
        w.commit().expect("commit");
    }

    let mut out = Vec::new();
    while let BackupStep::Pending(_) = early
        .step(&mut out, StepBudget::default())
        .expect("early step")
    {}
    assert_eq!(
        out, consistent,
        "the early backup is the pre-rekey snapshot"
    );

    // A backup begun now, through the old key, fails at the moved table.
    let mut late = begin_backup(&db).expect("late");
    let err = loop {
        match late.step(&mut std::io::sink(), StepBudget::default()) {
            Ok(BackupStep::Pending(_)) => {}
            Ok(BackupStep::Finished(_)) => panic!("backup completed from a mixed-key database"),
            Err(e) => break e,
        }
    };
    assert_eq!(err.code(), "Encryption", "{err}");
    assert!(!late.holds_transaction());
}

/// A cancel token releases an idle job's transaction immediately: no further
/// step or drop is needed for compaction to succeed.
#[test]
fn a_token_releases_an_idle_backup_at_once() {
    let dir = tempfile::tempdir().expect("dir");
    let (db, _) = file_db(&dir, "idle.redb");
    let mut job = begin_backup(&db).expect("begin");
    step_once(&mut job).expect("step");
    assert!(db.compact().is_err());
    let token = job.cancel_token();
    std::thread::spawn(move || token.cancel())
        .join()
        .expect("thread");
    assert!(!job.holds_transaction());
    db.compact()
        .expect("compaction right after the token, job still alive");
    assert!(step_once(&mut job).is_err());
    drop(job);
}

/// The real `rekey`, interrupted after its first table by a backend whose
/// writes start failing: the database is left mixed-key, and a backup read
/// through the old key fails instead of completing.
#[cfg(feature = "encryption")]
#[test]
fn a_backup_after_an_interrupted_rekey_fails() {
    use crate::crypto::{EncryptedBackend, EncryptionKey, rekey};
    use crate::engine::{ReadTxn, WriteTxn};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailAfter {
        inner: Arc<RedbBackend>,
        commits_left: AtomicUsize,
    }
    impl StorageBackend for FailAfter {
        fn begin_write(&self) -> Result<Box<dyn WriteTxn + '_>, TalaDbError> {
            if self
                .commits_left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_err()
            {
                return Err(TalaDbError::Storage("injected: disk gone".into()));
            }
            self.inner.begin_write()
        }
        fn begin_read(&self) -> Result<Box<dyn ReadTxn + '_>, TalaDbError> {
            self.inner.begin_read()
        }
    }

    let raw = Arc::new(RedbBackend::open_in_memory().expect("raw"));
    let old: EncryptionKey = zeroize::Zeroizing::new([1u8; 32]);
    let new: EncryptionKey = zeroize::Zeroizing::new([2u8; 32]);
    let db = Database::open_with_backend(Box::new(EncryptedBackend::new(
        Arc::clone(&raw) as Arc<dyn StorageBackend>,
        old.clone(),
    )))
    .expect("encrypted db");
    for col in ["a", "b", "c"] {
        let c = db.collection(col).expect("col");
        for n in 0..10 {
            c.insert(vec![("n".into(), Value::Int(n))]).expect("insert");
        }
    }
    let failing = FailAfter {
        inner: Arc::clone(&raw),
        commits_left: AtomicUsize::new(1),
    };
    assert!(
        rekey(&failing, &old, &new).is_err(),
        "rekey was interrupted"
    );

    let mut job = begin_backup(&db).expect("begin");
    let err = loop {
        match job.step(&mut std::io::sink(), StepBudget::default()) {
            Ok(BackupStep::Pending(_)) => {}
            Ok(BackupStep::Finished(_)) => panic!("backup completed from a mixed-key database"),
            Err(e) => break e,
        }
    };
    assert_eq!(err.code(), "Encryption", "{err}");
}

/// A sink that cancels (or closes the database) from inside a step, on the
/// step's own thread, must not deadlock; the job ends and releases.
#[test]
fn cancel_or_close_from_inside_the_sink_does_not_deadlock() {
    use std::io::Write;
    struct Trigger<F: FnMut()>(Option<F>);
    impl<F: FnMut()> Write for Trigger<F> {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if let Some(mut f) = self.0.take() {
                f();
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let db = small_db();
    let mut job = begin_backup(&db).expect("begin");
    let token = job.cancel_token();
    let r = job.step(
        &mut Trigger(Some(move || token.cancel())),
        StepBudget::default(),
    );
    assert!(r.is_err() || !job.holds_transaction());
    assert!(
        !job.holds_transaction(),
        "released on the way out of the step"
    );

    let dir = tempfile::tempdir().expect("dir");
    let (db, _) = file_db(&dir, "inside.redb");
    let mut job = begin_backup(&db).expect("begin");
    let closer = db;
    let r = job.step(
        &mut Trigger(Some(move || closer.close().expect("close"))),
        StepBudget::default(),
    );
    assert!(r.is_err() || !job.holds_transaction());
    assert!(
        !job.holds_transaction(),
        "released on the way out of the step"
    );
}
