use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Bound;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use redb::ReadableDatabase as _;
use redb::{Database, Durability, ReadableTable, TableDefinition, TableHandle};

use crate::error::TalaDbError;

// ---------------------------------------------------------------------------
// Storage abstraction — lets WASM swap in an OPFS backend
// ---------------------------------------------------------------------------

/// Key-value pairs returned from range/scan operations.
pub type KvPairs = Vec<(Vec<u8>, Vec<u8>)>;

/// What a [`ScanFn`] tells the scanner to do after each entry.
///
/// `Stop` exists so a bounded query (`find_one`, `count` with a limit) can quit
/// walking the B-tree the moment it has enough, instead of draining the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanFlow {
    Continue,
    Stop,
}

/// Callback invoked once per entry by [`ReadTxn::scan`], borrowing the key and
/// value straight out of storage — no `Vec` is allocated per entry.
pub type ScanFn<'f> = &'f mut dyn FnMut(&[u8], &[u8]) -> Result<ScanFlow, TalaDbError>;

/// A single mutation in a [`WriteTxn::apply_batch`] group.
pub enum KvOp<'a> {
    Put(&'a [u8], &'a [u8]),
    Delete(&'a [u8]),
}

pub trait StorageBackend: Send + Sync {
    fn begin_write(&self) -> Result<Box<dyn WriteTxn + '_>, TalaDbError>;
    fn begin_read(&self) -> Result<Box<dyn ReadTxn + '_>, TalaDbError>;
    /// Compact the underlying storage, reclaiming space from deleted/updated
    /// records. No-op on backends that manage compaction automatically.
    fn compact(&self) -> Result<(), TalaDbError> {
        Ok(())
    }
    /// Set write durability. `eventual = false` (default) fsyncs every commit;
    /// `true` batches commits for throughput, requiring [`flush`](Self::flush)
    /// to force a durable sync. No-op on backends without a durability knob.
    fn set_durability(&self, _eventual: bool) {}
    /// Force any batched (eventual) commits to durable storage. No-op on
    /// in-memory backends and when already committing immediately.
    fn flush(&self) -> Result<(), TalaDbError> {
        Ok(())
    }
    /// Release the underlying storage — its file handle and lock — now, even
    /// while other handles to this backend are still alive. Afterwards every
    /// `begin_read`/`begin_write`/`flush`/`compact` fails with
    /// [`TalaDbError::InvalidOperation`]. Transactions already started finish
    /// normally. Idempotent. No-op on backends that hold no such resource.
    fn close(&self) -> Result<(), TalaDbError> {
        Ok(())
    }

    /// Begin a read transaction that does not borrow the backend.
    ///
    /// [`begin_read`](Self::begin_read) returns a transaction tied to `&self`,
    /// which is right for a call that reads and returns. A job that reads in
    /// several steps (backup) must keep one transaction between calls, so it
    /// needs one that owns what it reads through. The snapshot is the same
    /// as `begin_read`'s: every commit before this call, none after.
    ///
    /// Defaulted so a backend written outside TalaDB keeps compiling. The
    /// default refuses: a backend that cannot hand out an owned transaction
    /// cannot be backed up by a steppable job, and says so instead of
    /// pretending.
    #[doc(hidden)]
    fn begin_owned_read(&self) -> Result<Box<dyn ReadTxn + Send>, TalaDbError> {
        Err(TalaDbError::InvalidOperation(
            "this storage backend does not support owned read transactions".into(),
        ))
    }

    /// Whether this backend encrypts what it stores: `Some(true)` for
    /// TalaDB's `EncryptedBackend`, `Some(false)` for a plain redb backend,
    /// `None` when unknown (the default, for any other backend or wrapper).
    ///
    /// The backup container uses it to keep an encrypted database from being
    /// restored unencrypted by accident, and treats `None` as the unsafe
    /// answer each time: an unknown source is recorded as encrypted, an
    /// unknown destination counts as plaintext. Internal to the backup engine
    /// (compiled only with it) until M4 decides the public shape.
    #[cfg(any(test, feature = "backup"))]
    #[doc(hidden)]
    fn encrypts_at_rest(&self) -> Option<bool> {
        None
    }
}

/// The error every operation on a closed backend returns.
pub(crate) fn closed_error() -> TalaDbError {
    TalaDbError::InvalidOperation("database is closed".into())
}

pub trait WriteTxn {
    fn put(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError>;
    fn delete(&mut self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError>;
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError>;
    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError>;
    /// Stream the writer's snapshot. Native backends override this to avoid
    /// allocating a whole range before a bounded build batch can stop.
    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        for (k, v) in self.range(table, start, end)? {
            if f(&k, &v)? == ScanFlow::Stop {
                break;
            }
        }
        Ok(())
    }
    fn commit(self: Box<Self>) -> Result<(), TalaDbError>;

    /// Names of every table in the database, as seen from inside this write
    /// transaction. The read-side counterpart is [`ReadTxn::list_tables`].
    fn list_tables(&self) -> Result<Vec<String>, TalaDbError>;

    /// Create `table` if it does not exist, without writing an entry.
    ///
    /// Restore needs it so a table with no entries survives (G-01): an empty
    /// collection, or an index with nothing indexed yet, is a table whose
    /// existence is the data. Nothing else changes: no key, no revision.
    ///
    /// Defaulted so a backend written outside TalaDB keeps compiling. The
    /// default refuses rather than doing nothing, so a restore into such a
    /// backend fails instead of silently dropping empty tables.
    fn create_table(&mut self, table: &str) -> Result<(), TalaDbError> {
        let _ = table;
        Err(TalaDbError::InvalidOperation(
            "this storage backend cannot create an empty table".into(),
        ))
    }

    /// Drop `table` and everything in it. Returns whether it existed.
    ///
    /// This is table *removal*, not truncation: the storage is reclaimed at
    /// commit. Used by migrations that retire a table wholesale — deleting the
    /// keys one by one would leave the empty table (and its page allocations)
    /// behind.
    fn delete_table(&mut self, table: &str) -> Result<bool, TalaDbError>;

    /// Count without decoding values. Backends can override with table metadata.
    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
        Ok(self.range(table, Bound::Unbounded, Bound::Unbounded)?.len() as u64)
    }

    /// Fetch many keys from one table. Semantically `keys.map(|k| self.get(k))`.
    ///
    /// The point is that a backend can resolve the table **once** for the whole
    /// batch instead of once per key — on redb that is a ~2.3 µs `open_table`
    /// saved per key, which dominates a candidate re-fetch loop.
    fn get_many(&self, table: &str, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, TalaDbError> {
        keys.iter().map(|k| self.get(table, k)).collect()
    }

    /// Apply a group of mutations to one table, in order. Same one-open-per-batch
    /// rationale as [`get_many`](Self::get_many).
    fn apply_batch(&mut self, table: &str, ops: &[KvOp<'_>]) -> Result<(), TalaDbError> {
        for op in ops {
            match op {
                KvOp::Put(k, v) => self.put(table, k, v)?,
                KvOp::Delete(k) => {
                    self.delete(table, k)?;
                }
            }
        }
        Ok(())
    }
}

pub trait ReadTxn {
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError>;
    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError>;
    fn scan_all(&self, table: &str) -> Result<KvPairs, TalaDbError>;
    /// Return the names of every table in the database.
    fn list_tables(&self) -> Result<Vec<String>, TalaDbError>;
    /// Count entries in `table` without loading them. Returns 0 if the table
    /// does not exist. Used by `Collection::count(Filter::All)` to skip the
    /// load-and-deserialise-everything path.
    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError>;

    /// Fetch many keys from one table — see [`WriteTxn::get_many`].
    fn get_many(&self, table: &str, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, TalaDbError> {
        keys.iter().map(|k| self.get(table, k)).collect()
    }

    /// Walk `[start, end]` in key order, handing each entry to `f` as borrowed
    /// slices.
    ///
    /// This is the allocation-free counterpart to [`range`](Self::range), which
    /// copies every key and value into a freshly allocated `Vec` pair and
    /// materialises the entire result set before the caller sees the first
    /// entry. Returning [`ScanFlow::Stop`] ends the walk early.
    ///
    /// The default implementation falls back to `range`, so a backend that has
    /// no streaming primitive stays correct (just not faster).
    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        for (k, v) in self.range(table, start, end)? {
            if f(&k, &v)? == ScanFlow::Stop {
                break;
            }
        }
        Ok(())
    }
}

/// Read the current writer's snapshot without opening a separate transaction.
pub(crate) struct WriteView<'a>(pub &'a dyn WriteTxn);

impl ReadTxn for WriteView<'_> {
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
        self.0.get(table, key)
    }
    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError> {
        self.0.range(table, start, end)
    }
    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        self.0.scan(table, start, end, f)
    }
    fn scan_all(&self, table: &str) -> Result<KvPairs, TalaDbError> {
        self.0.range(table, Bound::Unbounded, Bound::Unbounded)
    }
    fn list_tables(&self) -> Result<Vec<String>, TalaDbError> {
        self.0.list_tables()
    }
    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
        self.0.count_entries(table)
    }
    fn get_many(&self, table: &str, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, TalaDbError> {
        self.0.get_many(table, keys)
    }
}

const REVISION_TABLE: &str = "meta::revisions";

pub(crate) fn revision(txn: &dyn ReadTxn, key: &str) -> Result<u64, TalaDbError> {
    match txn.get(REVISION_TABLE, key.as_bytes())? {
        None => Ok(0),
        Some(bytes) => {
            Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| {
                TalaDbError::Storage("invalid revision counter".into())
            })?))
        }
    }
}

pub(crate) fn bump_revision(txn: &mut dyn WriteTxn, key: &str) -> Result<u64, TalaDbError> {
    let next = revision(&WriteView(txn), key)?
        .checked_add(1)
        .ok_or_else(|| TalaDbError::Storage("revision counter exhausted".into()))?;
    txn.put(REVISION_TABLE, key.as_bytes(), &next.to_le_bytes())?;
    Ok(next)
}

// ---------------------------------------------------------------------------
// redb backend
// ---------------------------------------------------------------------------

pub struct RedbBackend {
    // `redb::Database::compact()` takes `&mut self`, so the handle sits behind
    // a lock; everything else redb offers takes `&self` and is thread-safe.
    // The transactions it returns are owned, so the guard is held only while a
    // transaction *starts*, never across its lifetime.
    //
    // An `RwLock`, not a `Mutex`: `begin_write` blocks inside redb while
    // another writer holds the single write slot. Under a `Mutex` that waiting
    // writer held the lock, so every `begin_read` — which only needs a
    // snapshot — queued behind it until the *active* writer committed (M1
    // measured a read going from 119 µs to 1.3 s). Shared guards let reads
    // start while a writer waits; only `compact` takes the exclusive guard.
    //
    // Lock order: this guard is always taken before redb's own write slot and
    // never while the caller holds a transaction from this backend. TalaDB's
    // own code never starts a transaction while holding another one; a caller
    // that does (through `Database::backend`) can deadlock against a waiting
    // `compact`, as it already deadlocked against a queued writer before.
    //
    // Writers additionally pass `write_gate` (below) first.
    //
    // `None` once [`close`](StorageBackend::close) has dropped the database:
    // `Collection`s and watches share this backend through an `Arc`, so the
    // only way to release the file while they live is to drop the handle
    // they all reach through.
    db: Arc<RwLock<Option<Database>>>,
    /// Lets at most one writer at a time wait for redb's write slot.
    ///
    /// redb hands its single write slot over through a condition variable and
    /// re-checks it under its own mutex. A writer that has just committed and
    /// immediately begins again usually re-takes the slot before the writer it
    /// woke gets to run, so with two or more busy writers one of them can be
    /// passed over for hundreds of commits (v0.13.4 M3 / C-01: waits of
    /// seconds on Linux at equal total throughput). A writer holds this gate
    /// while it waits for the slot, so the writer that has just committed
    /// cannot take the slot ahead of it: it queues here instead. With two
    /// writers they strictly alternate. With more, the order in which queued
    /// writers pass the gate is the OS mutex's, which is not guaranteed FIFO
    /// (strict turns were measured on Linux and macOS). The gate is released
    /// as soon as redb returns the transaction, so it never covers a
    /// transaction's work, and reads never take it.
    ///
    /// Lock order: `write_gate`, then the `db` guard, then redb's write slot.
    /// `compact` and `close` take only the `db` guard. So when `close` runs
    /// while writers are queued, the one holding the gate may still be
    /// admitted; writers still queued at the gate then find the database
    /// closed and get the closed error.
    write_gate: Mutex<()>,
    /// When true, write transactions commit with `Durability::None` (no sync
    /// until [`flush`](StorageBackend::flush) or `close`) instead of the
    /// default `Immediate`. Toggled by
    /// [`set_durability`](StorageBackend::set_durability).
    eventual: AtomicBool,
}

/// A redb builder with the page cache set when `cache_bytes` is given, after
/// checking it against the supported range. `None` leaves redb's default.
fn builder_with_cache(cache_bytes: Option<usize>) -> Result<redb::Builder, TalaDbError> {
    let mut builder = Database::builder();
    if let Some(bytes) = cache_bytes {
        builder.set_cache_size(crate::config::validate_storage_cache_bytes(bytes)?);
    }
    Ok(builder)
}

impl RedbBackend {
    pub fn open(path: &Path) -> Result<Self, TalaDbError> {
        Self::open_with_cache(path, None)
    }

    /// [`open`](Self::open) with a redb page cache of `cache_bytes`
    /// ([`TalaDbConfig::storage_cache_bytes`](crate::TalaDbConfig::storage_cache_bytes)).
    /// `None` is exactly `open`.
    pub fn open_with_cache(path: &Path, cache_bytes: Option<usize>) -> Result<Self, TalaDbError> {
        let builder = builder_with_cache(cache_bytes)?;
        // A database written before the redb 4 bump is in a format redb 4 refuses
        // outright. Bring it forward first — this is a no-op for a file that is
        // already current, and for one that does not exist yet.
        //
        // Without `legacy-migration` there is no reader for the old format, so the
        // open below fails; the error is translated further down rather than left
        // as redb's bare "manual upgrade required".
        #[cfg(all(feature = "legacy-migration", not(target_arch = "wasm32")))]
        crate::migrate::migrate_file_if_needed(path)?;

        let db = builder.create(path).map_err(|e| {
            let msg = e.to_string();
            if crate::migrate::is_legacy_format_error(&msg) {
                TalaDbError::Storage(crate::migrate::LEGACY_BACKEND_HELP.to_string())
            } else {
                TalaDbError::from(e)
            }
        })?;
        Ok(Self {
            db: Arc::new(RwLock::new(Some(db))),
            write_gate: Mutex::new(()),
            eventual: AtomicBool::new(false),
        })
    }

    pub fn open_in_memory() -> Result<Self, TalaDbError> {
        Self::open_in_memory_with_cache(None)
    }

    /// [`open_in_memory`](Self::open_in_memory) with a redb page cache of
    /// `cache_bytes`. `None` is exactly `open_in_memory`.
    pub fn open_in_memory_with_cache(cache_bytes: Option<usize>) -> Result<Self, TalaDbError> {
        let db = builder_with_cache(cache_bytes)?
            .create_with_backend(redb::backends::InMemoryBackend::new())?;
        Ok(Self {
            db: Arc::new(RwLock::new(Some(db))),
            write_gate: Mutex::new(()),
            eventual: AtomicBool::new(false),
        })
    }

    /// Open a database using any `redb::StorageBackend` (e.g. OPFS in WASM).
    pub fn open_with_redb_backend<B: redb::StorageBackend + 'static>(
        backend: B,
    ) -> Result<Self, TalaDbError> {
        Self::open_with_redb_backend_and_cache(backend, None)
    }

    /// [`open_with_redb_backend`](Self::open_with_redb_backend) with a redb
    /// page cache of `cache_bytes`. `None` is exactly `open_with_redb_backend`.
    pub fn open_with_redb_backend_and_cache<B: redb::StorageBackend + 'static>(
        backend: B,
        cache_bytes: Option<usize>,
    ) -> Result<Self, TalaDbError> {
        let builder = builder_with_cache(cache_bytes)?;
        // A custom backend (OPFS in the browser, anything host-supplied) has no
        // filesystem to copy and rename, so the migration that `open` performs is
        // not available here. Translate redb's "manual upgrade required", which
        // does not say *how*, into something the caller can act on.
        let db = builder.create_with_backend(backend).map_err(|e| {
            let msg = e.to_string();
            if crate::migrate::is_legacy_format_error(&msg) {
                TalaDbError::Storage(crate::migrate::LEGACY_BACKEND_HELP.to_string())
            } else {
                TalaDbError::from(e)
            }
        })?;
        Ok(Self {
            db: Arc::new(RwLock::new(Some(db))),
            write_gate: Mutex::new(()),
            eventual: AtomicBool::new(false),
        })
    }

    /// Open a restore staging database in `file`, which the caller has just
    /// created exclusively (empty), with a page cache of `cache_bytes`.
    ///
    /// Staging is written once, sequentially, and never read back except for
    /// validation, so redb's 1 GiB default cache would only raise peak memory
    /// (M0 R-03). The legacy-format migration is skipped: an empty file the
    /// caller created has no legacy format to migrate.
    #[cfg(all(not(target_arch = "wasm32"), any(test, feature = "backup")))]
    pub(crate) fn create_staging(
        file: std::fs::File,
        cache_bytes: usize,
    ) -> Result<Self, TalaDbError> {
        let db = Database::builder()
            .set_cache_size(cache_bytes)
            .create_file(file)?;
        Ok(Self {
            db: Arc::new(RwLock::new(Some(db))),
            write_gate: Mutex::new(()),
            eventual: AtomicBool::new(false),
        })
    }

    /// Wait for redb's write slot through `write_gate`, so writers are admitted
    /// in turn (see the field). The gate guards no data, so a poisoned gate is
    /// still a valid gate.
    fn begin_redb_write(&self) -> Result<redb::WriteTransaction, TalaDbError> {
        let _admission = self
            .write_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let txn = self
            .db
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .ok_or_else(closed_error)?
            .begin_write()?;
        Ok(txn)
    }
}

impl StorageBackend for RedbBackend {
    #[cfg(any(test, feature = "backup"))]
    fn encrypts_at_rest(&self) -> Option<bool> {
        Some(false)
    }

    fn begin_write(&self) -> Result<Box<dyn WriteTxn + '_>, TalaDbError> {
        let mut txn = self.begin_redb_write()?;
        // redb 4 removed `Durability::Eventual`, leaving `None` and `Immediate`.
        // `None` is the closest match and is consistent with what this API already
        // promises: `set_durability(true)` is documented as batching writes and
        // *requiring* `flush()` to make them durable, and `flush` issues an empty
        // `Immediate` commit — exactly what `None` needs to be persisted.
        //
        // What changes: redb 2's `Eventual` also persisted on its own eventually,
        // so an unflushed write usually survived. Under `None` it does not — an
        // unflushed write is lost on crash, and redb notes that commits at this
        // level never free pages, so a caller who never flushes also grows the
        // file. Both are addressed by the `flush()` the docs already require.
        // redb 4 made this fallible: it refuses a non-`Immediate` durability when
        // a persistent savepoint has been created or deleted in this transaction.
        // TalaDB never uses savepoints, so this cannot fire today — but swallowing
        // it would mean a future caller silently getting durability they did not
        // ask for, which for `Immediate` is a data-safety promise, not a hint.
        let wanted = if self.eventual.load(Ordering::Relaxed) {
            Durability::None
        } else {
            Durability::Immediate
        };
        txn.set_durability(wanted)
            .map_err(|e| TalaDbError::Storage(format!("could not set write durability: {e}")))?;
        Ok(Box::new(RedbWriteTxn { txn }))
    }

    fn begin_read(&self) -> Result<Box<dyn ReadTxn + '_>, TalaDbError> {
        let txn = self
            .db
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .ok_or_else(closed_error)?
            .begin_read()?;
        Ok(Box::new(RedbReadTxn {
            txn,
            open: RefCell::new(HashMap::new()),
        }))
    }

    /// redb's `ReadTransaction` already owns its snapshot (it holds an `Arc`
    /// to redb's storage, not a borrow of the `Database`), so this needs no
    /// lifetime tricks: the same `begin_read`, wrapped in a type without the
    /// per-transaction `Rc` table cache, which is what makes it `Send`.
    ///
    /// Like any redb read transaction it keeps redb's storage (the file
    /// descriptor and the page cache) alive, and its pages pinned against
    /// reuse, until dropped. After [`close`](Self::close) redb releases the
    /// file lock and fails uncached reads, but the descriptor and cache stay
    /// with the transaction. Owners must drop it promptly; the backup job
    /// releases it on completion, failure, cancellation, and at once when its
    /// database closes.
    fn begin_owned_read(&self) -> Result<Box<dyn ReadTxn + Send>, TalaDbError> {
        let txn = self
            .db
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .ok_or_else(closed_error)?
            .begin_read()?;
        Ok(Box::new(OwnedRedbReadTxn { txn }))
    }

    fn compact(&self) -> Result<(), TalaDbError> {
        self.db
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .ok_or_else(closed_error)?
            .compact()
            .map_err(|e| TalaDbError::Storage(e.to_string()))?;
        Ok(())
    }

    fn set_durability(&self, eventual: bool) {
        self.eventual.store(eventual, Ordering::Relaxed);
    }

    fn flush(&self) -> Result<(), TalaDbError> {
        commit_durably(self.begin_redb_write()?)
    }

    fn close(&self) -> Result<(), TalaDbError> {
        // Take the database out under the exclusive guard, which waits only
        // for in-flight `begin_*` calls, then flush and drop it after releasing
        // the guard. redb's own close (final allocator-state write and fsync)
        // runs in that drop — or, if a write transaction is still live on
        // another thread, when that transaction ends — and releases the file
        // lock.
        let db = self
            .db
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(db) = db else {
            return Ok(()); // already closed: idempotent
        };
        // Under eventual durability, commits since the last flush are not
        // synced, and redb's close discards a failure to persist them. Flush
        // explicitly so that failure reaches the caller (v0.13.4 M1 / N-03).
        // `begin_write` waits for a write transaction still running on another
        // thread, so its commit is included. No TalaDB lock is held here, and
        // none is taken by a transaction once it has begun, so this cannot
        // deadlock. The database is dropped (and storage released) either way:
        // a failed close is not retryable, because redb refuses further I/O on
        // a file whose sync failed.
        let flushed = if self.eventual.load(Ordering::Relaxed) {
            db.begin_write()
                .map_err(TalaDbError::from)
                .and_then(commit_durably)
                .map_err(|e| {
                    TalaDbError::Storage(format!(
                        "close could not make batched (eventual durability) writes durable; \
                     writes since the last successful flush may be lost: {e}"
                    ))
                })
        } else {
            Ok(())
        };
        drop(db);
        flushed
    }
}

/// Commit `txn` (empty) with `Immediate` durability, which syncs the file and
/// so persists every earlier non-durable commit.
///
/// This matters more under redb 4 than it did under redb 2: `Durability::None`
/// — what `set_durability(true)` now maps to — never persists on its own, where
/// redb 2's `Eventual` eventually would. This commit is the only thing that
/// makes a batched write durable. Cheap when commits are already immediate.
fn commit_durably(mut txn: redb::WriteTransaction) -> Result<(), TalaDbError> {
    txn.set_durability(Durability::Immediate)
        .map_err(|e| TalaDbError::Storage(format!("could not force durable flush: {e}")))?;
    txn.commit()?;
    Ok(())
}

// --- Write transaction ---

struct RedbWriteTxn {
    txn: redb::WriteTransaction,
}

/// A table definition borrowing `name` for the length of one call.
///
/// redb 4's `TableDefinition<'a, ..>` takes any lifetime, and an opened table
/// keeps its own copy of the name. Up to v0.13.3 every name was leaked into a
/// process-wide set capped at 4096 entries, which HNSW rebuilds (each minting a
/// new graph table name) and large snapshot restores used up for every database
/// in the process (v0.13.4 M1 / N-01).
///
/// redb asserts a non-empty name; refuse it here as an error instead.
fn table_def(name: &str) -> Result<TableDefinition<'_, &'static [u8], &'static [u8]>, TalaDbError> {
    if name.is_empty() {
        return Err(TalaDbError::InvalidName(
            "table name must not be empty".into(),
        ));
    }
    Ok(TableDefinition::new(name))
}

impl WriteTxn for RedbWriteTxn {
    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
        use redb::ReadableTableMetadata;
        match self.txn.open_table(table_def(table)?) {
            Ok(tbl) => Ok(tbl.len()?),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    fn put(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError> {
        let mut tbl = self.txn.open_table(table_def(table)?)?;
        tbl.insert(key, value)?;
        Ok(())
    }

    fn delete(&mut self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
        let mut tbl = self.txn.open_table(table_def(table)?)?;
        let old = tbl.remove(key)?.map(|v| v.value().to_vec());
        Ok(old)
    }

    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
        match self.txn.open_table(table_def(table)?) {
            Ok(tbl) => Ok(tbl.get(key)?.map(|v| v.value().to_vec())),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError> {
        match self.txn.open_table(table_def(table)?) {
            Ok(tbl) => {
                let iter = tbl.range::<&[u8]>((start, end))?;
                let mut out = Vec::new();
                for entry in iter {
                    let (k, v) = entry?;
                    out.push((k.value().to_vec(), v.value().to_vec()));
                }
                Ok(out)
            }
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        let tbl = match self.txn.open_table(table_def(table)?) {
            Ok(tbl) => tbl,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry in tbl.range::<&[u8]>((start, end))? {
            let (k, v) = entry?;
            if f(k.value(), v.value())? == ScanFlow::Stop {
                break;
            }
        }
        Ok(())
    }
    fn commit(self: Box<Self>) -> Result<(), TalaDbError> {
        self.txn.commit()?;
        Ok(())
    }

    fn list_tables(&self) -> Result<Vec<String>, TalaDbError> {
        Ok(self
            .txn
            .list_tables()?
            .map(|t| t.name().to_string())
            .collect())
    }

    fn delete_table(&mut self, table: &str) -> Result<bool, TalaDbError> {
        Ok(self.txn.delete_table(table_def(table)?)?)
    }

    /// redb's `open_table` on a write transaction creates a missing table and
    /// writes nothing into it.
    fn create_table(&mut self, table: &str) -> Result<(), TalaDbError> {
        self.txn.open_table(table_def(table)?)?;
        Ok(())
    }

    /// One `open_table` for the whole batch instead of one per key.
    fn get_many(&self, table: &str, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, TalaDbError> {
        match self.txn.open_table(table_def(table)?) {
            Ok(tbl) => {
                let mut out = Vec::with_capacity(keys.len());
                for key in keys {
                    out.push(tbl.get(*key)?.map(|v| v.value().to_vec()));
                }
                Ok(out)
            }
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(vec![None; keys.len()]),
            Err(e) => Err(e.into()),
        }
    }

    /// One `open_table` for the whole batch instead of one per mutation.
    fn apply_batch(&mut self, table: &str, ops: &[KvOp<'_>]) -> Result<(), TalaDbError> {
        if ops.is_empty() {
            return Ok(());
        }
        let mut tbl = self.txn.open_table(table_def(table)?)?;
        for op in ops {
            match op {
                KvOp::Put(k, v) => {
                    tbl.insert(*k, *v)?;
                }
                KvOp::Delete(k) => {
                    tbl.remove(*k)?;
                }
            }
        }
        Ok(())
    }
}

// --- Read transaction ---

type RedbTable = redb::ReadOnlyTable<&'static [u8], &'static [u8]>;

struct RedbReadTxn {
    txn: redb::ReadTransaction,
    /// Tables already opened in this transaction.
    ///
    /// `ReadTransaction::open_table` costs ~2.3 µs — dwarfing the ~0.8 µs of an
    /// actual point lookup — and the document-fetch path performs one lookup
    /// per result. Caching per transaction makes that cost O(tables) instead of
    /// O(keys). `None` records a table that does not exist, so a miss is not
    /// re-probed on every call.
    ///
    /// `RefCell` (not `Mutex`) because a `ReadTxn` is used by one thread at a
    /// time: it is handed out as `Box<dyn ReadTxn + '_>` and never shared.
    open: RefCell<HashMap<Box<str>, Option<Rc<RedbTable>>>>,
}

impl RedbReadTxn {
    /// Resolve `table` through the per-transaction cache.
    fn table(&self, name: &str) -> Result<Option<Rc<RedbTable>>, TalaDbError> {
        if let Some(hit) = self.open.borrow().get(name) {
            return Ok(hit.clone());
        }
        let opened = match self.txn.open_table(table_def(name)?) {
            Ok(tbl) => Some(Rc::new(tbl)),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(e.into()),
        };
        self.open.borrow_mut().insert(name.into(), opened.clone());
        Ok(opened)
    }
}

impl ReadTxn for RedbReadTxn {
    fn list_tables(&self) -> Result<Vec<String>, TalaDbError> {
        let names = self
            .txn
            .list_tables()?
            .map(|t| t.name().to_string())
            .collect();
        Ok(names)
    }

    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
        match self.table(table)? {
            Some(tbl) => Ok(tbl.get(key)?.map(|v| v.value().to_vec())),
            None => Ok(None),
        }
    }

    fn get_many(&self, table: &str, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, TalaDbError> {
        let Some(tbl) = self.table(table)? else {
            return Ok(vec![None; keys.len()]);
        };
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            out.push(tbl.get(*key)?.map(|v| v.value().to_vec()));
        }
        Ok(out)
    }

    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError> {
        let Some(tbl) = self.table(table)? else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        for entry in tbl.range::<&[u8]>((start, end))? {
            let (k, v) = entry?;
            out.push((k.value().to_vec(), v.value().to_vec()));
        }
        Ok(out)
    }

    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        let Some(tbl) = self.table(table)? else {
            return Ok(());
        };
        for entry in tbl.range::<&[u8]>((start, end))? {
            let (k, v) = entry?;
            // Borrowed straight out of the page cache — no per-entry Vec.
            if f(k.value(), v.value())? == ScanFlow::Stop {
                break;
            }
        }
        Ok(())
    }

    fn scan_all(&self, table: &str) -> Result<KvPairs, TalaDbError> {
        let Some(tbl) = self.table(table)? else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        for entry in tbl.iter()? {
            let (k, v) = entry?;
            out.push((k.value().to_vec(), v.value().to_vec()));
        }
        Ok(out)
    }

    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
        use redb::ReadableTableMetadata;
        match self.table(table)? {
            Some(tbl) => Ok(tbl.len()?),
            None => Ok(0),
        }
    }
}

/// A read transaction that owns its snapshot, for jobs that read across calls
/// ([`StorageBackend::begin_owned_read`]).
///
/// Unlike [`RedbReadTxn`] it keeps no table cache: the cache's `Rc` handles
/// are what make that type `!Send`, and a job opens each table once per step,
/// where the ~2.3 µs `open_table` is noise. `RedbReadTxn`, on the query hot
/// path, is left as it is.
struct OwnedRedbReadTxn {
    txn: redb::ReadTransaction,
}

impl OwnedRedbReadTxn {
    fn table(&self, name: &str) -> Result<Option<RedbTable>, TalaDbError> {
        match self.txn.open_table(table_def(name)?) {
            Ok(tbl) => Ok(Some(tbl)),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

impl ReadTxn for OwnedRedbReadTxn {
    fn list_tables(&self) -> Result<Vec<String>, TalaDbError> {
        Ok(self
            .txn
            .list_tables()?
            .map(|t| t.name().to_string())
            .collect())
    }

    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
        match self.table(table)? {
            Some(tbl) => Ok(tbl.get(key)?.map(|v| v.value().to_vec())),
            None => Ok(None),
        }
    }

    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError> {
        let mut out = Vec::new();
        self.scan(table, start, end, &mut |k, v| {
            out.push((k.to_vec(), v.to_vec()));
            Ok(ScanFlow::Continue)
        })?;
        Ok(out)
    }

    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        let Some(tbl) = self.table(table)? else {
            return Ok(());
        };
        for entry in tbl.range::<&[u8]>((start, end))? {
            let (k, v) = entry?;
            if f(k.value(), v.value())? == ScanFlow::Stop {
                break;
            }
        }
        Ok(())
    }

    fn scan_all(&self, table: &str) -> Result<KvPairs, TalaDbError> {
        self.range(table, Bound::Unbounded, Bound::Unbounded)
    }

    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
        use redb::ReadableTableMetadata;
        match self.table(table)? {
            Some(tbl) => Ok(tbl.len()?),
            None => Ok(0),
        }
    }
}

#[cfg(test)]
mod owned_read_tests {
    use super::*;

    /// Gate A, compile time: the owned transaction is `Send + 'static`, so a
    /// job holding it can move between threads and outlive the call that
    /// began it. (The trait's return type already guarantees this; the test
    /// pins the signature against an accidental change.)
    #[test]
    fn owned_read_is_send_and_static() {
        fn assert_send_static<T: Send + 'static>(_: &T) {}
        let backend = RedbBackend::open_in_memory().expect("open");
        let txn = backend.begin_owned_read().expect("owned read");
        assert_send_static(&txn);
    }

    /// Gate A, runtime: the owned transaction sees exactly the commits before
    /// it began, keeps seeing them after later commits, after the backend
    /// value that created it is dropped, and from another thread.
    #[test]
    fn owned_read_keeps_one_snapshot_across_threads_and_backend_drop() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("owned.redb");
        let backend = RedbBackend::open(&path).expect("open");
        let mut w = backend.begin_write().expect("w");
        w.put("t", b"a", b"1").expect("put");
        w.commit().expect("commit");

        let txn = backend.begin_owned_read().expect("owned read");
        let mut w = backend.begin_write().expect("w");
        w.put("t", b"b", b"2").expect("put");
        w.commit().expect("commit");
        drop(backend);

        let seen = std::thread::spawn(move || {
            let n = txn.count_entries("t").expect("count");
            let a = txn.get("t", b"a").expect("get");
            let b = txn.get("t", b"b").expect("get");
            (n, a, b)
        })
        .join()
        .expect("thread");
        assert_eq!(seen, (1, Some(b"1".to_vec()), None));
    }

    /// `close` refuses new owned reads, like every other operation.
    #[test]
    fn owned_read_refused_after_close() {
        let backend = RedbBackend::open_in_memory().expect("open");
        backend.close().expect("close");
        let err = backend.begin_owned_read().err().expect("refused");
        assert!(err.to_string().contains("closed"), "{err}");
    }

    /// A backend that does not override the method refuses instead of
    /// handing out something borrowed.
    #[test]
    fn default_owned_read_refuses() {
        struct Custom(RedbBackend);
        impl StorageBackend for Custom {
            fn begin_write(&self) -> Result<Box<dyn WriteTxn + '_>, TalaDbError> {
                self.0.begin_write()
            }
            fn begin_read(&self) -> Result<Box<dyn ReadTxn + '_>, TalaDbError> {
                self.0.begin_read()
            }
        }
        let custom = Custom(RedbBackend::open_in_memory().expect("open"));
        assert!(custom.begin_owned_read().is_err());
    }

    /// `create_table` makes an empty table visible to readers and writes no
    /// entry.
    #[test]
    fn create_table_writes_no_entry() {
        let backend = RedbBackend::open_in_memory().expect("open");
        let mut w = backend.begin_write().expect("w");
        w.create_table("docs::empty").expect("create");
        w.create_table("docs::empty").expect("create is idempotent");
        w.commit().expect("commit");
        let r = backend.begin_read().expect("r");
        assert_eq!(r.list_tables().expect("list"), ["docs::empty"]);
        assert_eq!(r.count_entries("docs::empty").expect("count"), 0);
    }
}

#[cfg(test)]
mod writer_admission_tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    fn backends() -> Vec<(&'static str, RedbBackend, Option<tempfile::TempDir>)> {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = RedbBackend::open(&dir.path().join("admission.redb")).expect("open file");
        vec![
            (
                "memory",
                RedbBackend::open_in_memory().expect("open memory"),
                None,
            ),
            ("file", file, Some(dir)),
        ]
    }

    /// Returns once another thread is inside `begin_write` holding the shared
    /// `db` guard, which it keeps until redb hands it the write slot. While the
    /// test holds a write transaction, that means it is queued for the slot.
    /// Not a timing assumption: the deadline only turns a hang into a failure.
    fn wait_until_a_writer_is_queued(backend: &RedbBackend) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while backend.db.try_write().is_ok() {
            assert!(Instant::now() < deadline, "the second writer never queued");
            thread::yield_now();
        }
    }

    /// C-01: a writer that commits and immediately begins again must not take
    /// the slot ahead of a writer already waiting for it. Without the gate the
    /// committing thread almost always wins redb's condvar race.
    #[test]
    fn a_queued_writer_is_admitted_before_the_writer_that_just_committed() {
        for (kind, backend, _dir) in backends() {
            let backend = Arc::new(backend);
            for round in 0..20 {
                let order = Arc::new(Mutex::new(Vec::new()));
                let first = backend.begin_write().expect("A begins");
                let queued = {
                    let backend = Arc::clone(&backend);
                    let order = Arc::clone(&order);
                    thread::spawn(move || {
                        let mut txn = backend.begin_write().expect("B begins");
                        order.lock().expect("order").push("B");
                        txn.put("admission", b"b", b"1").expect("B writes");
                        txn.commit().expect("B commits");
                    })
                };
                wait_until_a_writer_is_queued(&backend);
                first.commit().expect("A commits");
                let mut again = backend.begin_write().expect("A begins again");
                order.lock().expect("order").push("A again");
                again.put("admission", b"a", b"2").expect("A writes");
                again.commit().expect("A commits again");
                queued.join().expect("B thread");
                assert_eq!(
                    *order.lock().expect("order"),
                    ["B", "A again"],
                    "{kind} round {round}: the committing writer barged ahead of the queued one"
                );
            }
        }
    }

    /// The gate sits in front of the `db` guard, and `close` takes only the
    /// guard. Closing while one writer is live and another is queued must not
    /// deadlock, must not lose an acknowledged commit, and must refuse later
    /// writers. This is a regression check for the lock order, not a test of
    /// the barging fix: it also passes without the gate.
    #[test]
    fn close_while_a_writer_is_queued_does_not_deadlock() {
        for eventual in [false, true] {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("close.redb");
            let backend = Arc::new(RedbBackend::open(&path).expect("open"));
            backend.set_durability(eventual);
            let mut first = backend.begin_write().expect("A begins");
            first.put("admission", b"a", b"1").expect("A writes");
            let queued = {
                let backend = Arc::clone(&backend);
                thread::spawn(move || {
                    // Either outcome is valid: admitted before `close` took the
                    // database, or refused because it already had.
                    match backend.begin_write() {
                        Ok(mut txn) => {
                            txn.put("admission", b"b", b"1").expect("B writes");
                            txn.commit().expect("B commits");
                            true
                        }
                        Err(e) => {
                            assert!(e.to_string().contains("closed"), "unexpected error: {e}");
                            false
                        }
                    }
                })
            };
            wait_until_a_writer_is_queued(&backend);
            let closer = {
                let backend = Arc::clone(&backend);
                thread::spawn(move || backend.close())
            };
            first.commit().expect("A commits");
            let b_committed = queued.join().expect("B thread");
            closer.join().expect("close thread").expect("close");
            assert!(
                backend.begin_write().is_err(),
                "writes after close must fail"
            );
            drop(backend);

            let reopened = RedbBackend::open(&path).expect("reopen");
            let read = reopened.begin_read().expect("read");
            assert_eq!(
                read.get("admission", b"a").expect("get a"),
                Some(b"1".to_vec())
            );
            assert_eq!(
                read.get("admission", b"b").expect("get b").is_some(),
                b_committed,
                "eventual={eventual}: B's acknowledged commit must survive close"
            );
        }
    }
}
