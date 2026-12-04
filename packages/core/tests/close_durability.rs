//! v0.13.4 M1 / N-03: `close()` reports a failure to make batched writes
//! durable.
//!
//! Under eventual durability (`set_durability(true)`, redb
//! `Durability::None`) commits are not synced. Up to v0.13.3 `close()` only
//! dropped the redb database, whose own final commit persisted them, and redb
//! logs and discards an error there, so `close()` returned `Ok` while the
//! batched writes were lost. `close()` now flushes first and returns that
//! error.
//!
//! Defined behaviour of a failed close: the handle is closed anyway (storage
//! released, every later operation fails with "database is closed", a second
//! `close()` returns `Ok`), and the error says the batched writes since the
//! last successful flush may not be durable. Retrying is not offered: after a
//! failed sync redb refuses further I/O on that file until it is reopened.
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use taladb::redb::{StorageBackend as RedbStorage, backends::InMemoryBackend};
use taladb::{Database, Filter, RedbBackend, TalaDbError, Value};

/// redb's in-memory backend with a switch that makes `sync_data` fail, and a
/// record of whether redb closed it (which is what releases a file lock).
#[derive(Debug)]
struct SyncFails {
    inner: InMemoryBackend,
    fail_sync: Arc<AtomicBool>,
    syncs: Arc<std::sync::atomic::AtomicUsize>,
    closed: Arc<AtomicBool>,
}

impl RedbStorage for SyncFails {
    fn len(&self) -> Result<u64, io::Error> {
        self.inner.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), io::Error> {
        self.inner.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), io::Error> {
        self.inner.set_len(len)
    }
    fn sync_data(&self) -> Result<(), io::Error> {
        self.syncs.fetch_add(1, Ordering::SeqCst);
        if self.fail_sync.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected: no space left on device"));
        }
        self.inner.sync_data()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), io::Error> {
        self.inner.write(offset, data)
    }
    fn close(&self) -> Result<(), io::Error> {
        self.closed.store(true, Ordering::SeqCst);
        self.inner.close()
    }
}

struct Probe {
    db: Database,
    fail_sync: Arc<AtomicBool>,
    syncs: Arc<std::sync::atomic::AtomicUsize>,
    closed: Arc<AtomicBool>,
}

/// A real `RedbBackend` (the production close path) over the faulty storage.
fn open(eventual: bool) -> Probe {
    let fail_sync = Arc::new(AtomicBool::new(false));
    let syncs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let backend = RedbBackend::open_with_redb_backend(SyncFails {
        inner: InMemoryBackend::new(),
        fail_sync: Arc::clone(&fail_sync),
        syncs: Arc::clone(&syncs),
        closed: Arc::clone(&closed),
    })
    .unwrap();
    let db = Database::open_with_backend(Box::new(backend)).unwrap();
    db.set_durability(eventual);
    Probe {
        db,
        fail_sync,
        syncs,
        closed,
    }
}

fn x(i: i64) -> Vec<(String, Value)> {
    vec![("x".into(), Value::Int(i))]
}

fn is_closed_error<T: std::fmt::Debug>(r: Result<T, TalaDbError>) -> bool {
    matches!(r, Err(TalaDbError::InvalidOperation(ref m)) if m.contains("closed"))
}

#[test]
fn a_failed_flush_on_close_is_reported_for_eventual_writes() {
    let p = open(true);
    let col = p.db.collection("c").unwrap();
    col.insert(x(1)).unwrap();
    col.insert(x(2)).unwrap();
    p.fail_sync.store(true, Ordering::SeqCst);
    let err =
        p.db.close()
            .expect_err("the batched writes were not made durable");
    assert!(err.is_storage(), "{err:?}");
    assert!(err.to_string().contains("no space left on device"), "{err}");
    // The handle is closed regardless, and storage was released.
    assert!(p.closed.load(Ordering::SeqCst), "redb closed its storage");
    assert!(is_closed_error(col.count(Filter::All)));
    assert!(is_closed_error(p.db.collection("c").unwrap().insert(x(3))));
    // Close stays idempotent.
    p.db.close().unwrap();
}

#[test]
fn eventual_close_flushes_once_and_succeeds_when_storage_is_healthy() {
    let p = open(true);
    let col = p.db.collection("c").unwrap();
    col.insert(x(1)).unwrap();
    let before = p.syncs.load(Ordering::SeqCst);
    p.db.close().unwrap();
    assert!(
        p.syncs.load(Ordering::SeqCst) > before,
        "close made the writes durable"
    );
    assert!(p.closed.load(Ordering::SeqCst));
    p.db.close().unwrap();
}

#[test]
fn immediate_durability_close_is_unchanged() {
    let p = open(false);
    let col = p.db.collection("c").unwrap();
    col.insert(x(1)).unwrap();
    // Every commit was already synced; close needs no extra flush, so a sync
    // failure now cannot have lost an acknowledged write.
    p.fail_sync.store(true, Ordering::SeqCst);
    p.db.close().unwrap();
    assert!(p.closed.load(Ordering::SeqCst));
    assert!(is_closed_error(col.count(Filter::All)));
}

#[test]
fn eventual_writes_survive_close_and_reopen_of_a_file_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("eventual.db");
    {
        let db = Database::open(&path).unwrap();
        db.set_durability(true);
        let col = db.collection("c").unwrap();
        for i in 0..50 {
            col.insert(x(i)).unwrap();
        }
        let retained = db.collection("c").unwrap();
        db.close().unwrap();
        assert!(is_closed_error(retained.count(Filter::All)));
        db.close().unwrap();
    }
    // The file lock is released by close, and every batched write is there.
    let db = Database::open(&path).unwrap();
    assert_eq!(db.collection("c").unwrap().count(Filter::All).unwrap(), 50);
}

#[test]
fn close_while_eventual_writers_are_active_neither_deadlocks_nor_loses_acknowledged_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.db");
    let db = Database::open(&path).unwrap();
    db.set_durability(true);
    let (done_tx, done_rx) = mpsc::channel();
    let writers: Vec<_> = (0..3)
        .map(|t| {
            let col = db.collection("c").unwrap();
            std::thread::spawn(move || {
                let mut acked = 0i64;
                for i in 0..10_000 {
                    match col.insert(x(t * 100_000 + i)) {
                        Ok(_) => acked += 1,
                        Err(e) => {
                            assert!(
                                matches!(e, TalaDbError::InvalidOperation(ref m) if m.contains("closed")),
                                "a write racing close fails only as closed: {e:?}"
                            );
                            break;
                        }
                    }
                }
                acked
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(30));
    let closer = {
        let db = db.clone();
        std::thread::spawn(move || {
            let r = db.close();
            done_tx.send(()).unwrap();
            r
        })
    };
    done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("close returned without deadlocking");
    closer.join().unwrap().unwrap();
    let acked: i64 = writers.into_iter().map(|w| w.join().unwrap()).sum();
    drop(db);
    let reopened = Database::open(&path).unwrap();
    let count = reopened
        .collection("c")
        .unwrap()
        .count(Filter::All)
        .unwrap();
    assert_eq!(
        i64::try_from(count).unwrap(),
        acked,
        "every acknowledged eventual write is durable after a successful close"
    );
}
