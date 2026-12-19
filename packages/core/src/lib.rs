//! **TalaDB** — an embedded, local-first document database with built-in
//! vector search, for Rust apps. It runs inside your process and stores
//! everything in one file; the same engine powers TalaDB in the browser,
//! Node.js, React Native, Android and iOS.
//!
//! # Getting started
//!
//! ```
//! use serde::{Deserialize, Serialize};
//! use serde_json::json;
//!
//! #[derive(Serialize, Deserialize)]
//! struct Book {
//!     title: String,
//!     year: i64,
//! }
//!
//! # fn main() -> Result<(), taladb::TalaDbError> {
//! let db = taladb::Database::open_in_memory()?; // or taladb::open("app.db")
//! let books = db.typed::<Book>("books")?;
//!
//! books.insert(&Book { title: "Noli Me Tángere".into(), year: 1887 })?;
//! let found = books.find(json!({ "year": { "$gte": 1800 } }))?;
//! assert_eq!(found.len(), 1);
//! # Ok(())
//! # }
//! ```
//!
//! [`Database::typed`] gives a [`TypedCollection`] of your own serde types,
//! queried with the [JSON filter language](json) every TalaDB platform shares.
//! The untyped [`Collection`] underneath works with [`Value`]s and typed
//! [`Filter`]s directly.
//!
//! # What's in here
//!
//! - [`TypedCollection`] — serde-typed documents, JSON filters and updates, and
//!   typed live queries ([`TypedWatch`]).
//! - [`json`] — the JSON query language: documents, filters and updates.
//! - [`Database`] — open a database ([`Database::open`], [`Database::open_in_memory`],
//!   or [`Database::open_with_backend`] for a custom storage backend such as
//!   OPFS in the browser) and hand out [`Collection`]s.
//! - [`Collection`] — insert, query, update, and index documents.
//! - [`Filter`] and [`FindOptions`] — the query language: comparisons, logical
//!   combinators, sorting, pagination, and projection.
//! - [`vector`] — vector indexes and `find_nearest`, exact by default and
//!   persistent approximate (HNSW) on every platform.
//! - [`bm25`] / [`fts`] — full-text search over the same documents.
//! - [`TalaDbError`] — one error type for everything, carrying the originating
//!   storage error as a [`source`](std::error::Error::source).
//!
//! # Scope
//!
//! TalaDB is an *embedded* database: it owns on-device storage and retrieval,
//! and deliberately does not replicate. Applications that need to notify a
//! backend of local writes use the change webhook in the `taladb` TypeScript
//! client, which works identically on every runtime.
//!
//! # Runtime targets
//!
//! Native Rust, the browser (via `wasm32-unknown-unknown`), Node.js, React
//! Native, Android and iOS all run this crate. Anything that would bloat a
//! WASM bundle is feature-gated — see the `config-yaml`, `encryption` and
//! `legacy-migration` features.

// `unsafe` is confined to the Android publication module
// (`backup::no_replace`), which allows it explicitly.
#![deny(unsafe_code)]

pub mod aggregate;
pub mod audit;
// Encrypted, authenticated backup and restore (v0.14.0). Compiled with the
// `backup` feature (the browser binding enables it) and for TalaDB's own
// tests. Hidden from the docs while the Rust signatures are provisional; see
// the module docs.
#[cfg(any(test, feature = "backup"))]
#[doc(hidden)]
pub mod backup;
pub mod bm25;
pub mod collection;
pub mod config;
pub mod crypto;
pub mod document;
pub mod engine;
pub mod error;
pub mod fts;
pub mod index;
pub mod json;
pub mod json_depth;
pub mod migrate;
pub mod migration;
pub mod query;
pub mod time;
pub mod typed;
pub mod vector;
pub mod watch;

pub use aggregate::{Accumulator, GroupKey, Pipeline, Stage};
pub use audit::{AuditEntry, AuditOp, read_audit_log, read_audit_log_since};
pub use collection::{Collection, CollectionIndexInfo, Update};
pub use config::{
    DurabilityConfig, MAX_STORAGE_CACHE_BYTES, MIN_STORAGE_CACHE_BYTES, TalaDbConfig, load_auto,
    load_from_path, validate_storage_cache_bytes,
};
#[cfg(feature = "encryption")]
pub use crypto::{
    EncryptedBackend, EncryptionKey, MIN_PBKDF2_ITERATIONS, derive_key, migrate_encrypted_v0_to_v1,
    rekey,
};
pub use document::{Document, Value, derive_doc_id};
pub use engine::{RedbBackend, StorageBackend};
pub use error::TalaDbError;
pub use migration::{BUILTIN_MIGRATIONS, CURRENT_SCHEMA_VERSION, Migration, run_migrations};
pub use query::Filter;
pub use query::options::{FindOptions, SortDirection, SortSpec};
/// Re-exported because [`TalaDbError`]'s storage variants carry `redb` errors as
/// their [`source`](std::error::Error::source): downcasting to them requires
/// naming the same `redb` version the engine was built against.
pub use redb;
// Re-exported so a binding can implement redb 2's `StorageBackend` for its own
// storage and hand it to `migrate::migrate_backend_if_needed`, without having to
// depend on a second major of redb itself and risk the two versions drifting.
#[cfg(feature = "legacy-migration")]
pub use redb2;
pub use time::now_ms;
pub use typed::{Scored, TypedCollection, TypedWatch};
/// Re-exported so bindings can parse and construct document ids without taking a
/// direct `ulid` dependency (and risking a version skew against the engine's).
pub use ulid::Ulid;
pub use vector::{HnswOptions, VectorMetric, VectorSearchResult};

/// Re-exported so filters built with `taladb::serde_json::json!` always match
/// the `serde_json` version this crate's API takes.
pub use serde_json;

/// Open (or create) the database file at `path`. Shorthand for [`Database::open`].
pub fn open(path: impl AsRef<std::path::Path>) -> Result<Database, TalaDbError> {
    Database::open(path.as_ref())
}

use std::path::Path;
use std::sync::Arc;

/// Narrow a `u64` count to `usize`, saturating instead of wrapping.
///
/// `skip`, `limit`, and stored entry counts are `u64` in the public API but
/// index into `Vec`s, and `usize` is 32 bits on `wasm32` — the primary target.
/// A plain `as usize` there wraps: `skip = 2^32 + 5` silently becomes `5` and
/// returns the *first* page instead of an empty one. Saturating turns an absurd
/// value into "past the end", which every caller already handles.
pub(crate) fn clamp_to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

// Snapshot magic + version bytes written at the start of every snapshot.
const SNAPSHOT_MAGIC: &[u8; 4] = b"TDBS";
const SNAPSHOT_VERSION: u32 = 1;

/// Per-entry size cap for snapshot deserialization.
///
/// A crafted snapshot with a `u32::MAX`-length key or value would cause a
/// 4 GiB allocation before the total-size check has a chance to catch it.
/// This cap prevents that while being far larger than any real document.
const MAX_SNAPSHOT_ENTRY_BYTES: usize = 64 * 1024 * 1024; // 64 MiB

/// Length of the random salt stored beside an encrypted database.
#[cfg(feature = "encryption")]
const SALT_LEN: usize = 16;

#[cfg(feature = "encryption")]
fn missing_salt_error(salt_name: Option<&str>) -> TalaDbError {
    let file = salt_name.map(|n| format!(" `{n}`")).unwrap_or_default();
    TalaDbError::Encryption(format!(
        "this database is encrypted but its salt file{file} is missing; the key \
         cannot be derived without it. Restore the file. No stored data was changed"
    ))
}

/// Write a new salt sidecar so that it is complete and durable before any data
/// is encrypted under the key derived from it (E-01).
///
/// The bytes go to a temporary file, are synced, and are then renamed into
/// place, so the sidecar is either absent or whole, never short. On Unix the
/// directory is synced as well, unless the filesystem cannot do that (see
/// [`sync_parent_dir`]). Other platforms have no portable directory sync in
/// `std`; there the file's contents are synced but the rename's durability is
/// the filesystem's. If the directory sync fails, the open fails with the
/// whole salt in place, and the next open syncs it before encrypting anything
/// ([`sync_existing_salt`]).
///
/// The caller holds the database file's lock and found no salt under it, so no
/// other TalaDB open of this database can create one meanwhile. The rename is
/// still refused if a salt has appeared. The check and the rename are two
/// steps, so a salt file another program writes between them is replaced;
/// `std` has no portable rename that refuses to replace.
#[cfg(feature = "encryption")]
fn write_new_salt(salt_path: &Path, salt: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = salt_path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    // A temporary file from an interrupted attempt holds no salt anyone used.
    // Remove it so the new one is created with restricted permissions.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let placed = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // Scoped so the file is closed before the rename (Windows refuses to
        // rename an open file).
        {
            let mut file = options.open(&tmp)?;
            salt_fault(SaltStep::Write)?;
            file.write_all(salt)?;
            salt_fault(SaltStep::SyncFile)?;
            file.sync_all()?;
        }
        if salt_path.try_exists()? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "a salt file appeared while a new one was being created",
            ));
        }
        std::fs::rename(&tmp, salt_path)
    })();
    if let Err(e) = placed {
        // Report the original error. Removing the temporary file is best
        // effort: a leftover one is never read as a salt.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    salt_fault(SaltStep::SyncDir)?;
    sync_parent_dir(salt_path)
}

/// Make an existing salt durable before the first data is encrypted under it.
///
/// Called for a salt found beside a database that holds no data. That can be
/// a salt whose creation failed after the rename, when the directory sync
/// failed, or one an earlier release wrote without syncing. The open that
/// created it failed before writing, so this open is the first to encrypt
/// anything under it: sync its contents (Unix) and its directory entry first,
/// as [`write_new_salt`] does. The file is opened read-only and not changed.
#[cfg(feature = "encryption")]
fn sync_existing_salt(salt_path: &Path) -> std::io::Result<()> {
    // Windows needs write access to flush a file, and this path never opens
    // a salt for writing; there durability is the filesystem's, as for the
    // rename in `write_new_salt`.
    #[cfg(unix)]
    std::fs::File::open(salt_path)?.sync_all()?;
    salt_fault(SaltStep::SyncDir)?;
    sync_parent_dir(salt_path)
}

/// Make a new directory entry in `path`'s directory durable.
#[cfg(all(feature = "encryption", unix))]
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    // Some filesystems (network, FUSE, VM-shared folders) cannot open or sync
    // a directory and say so with EACCES, EINVAL or ENOTSUP. A directory this
    // process may write but not read (EACCES/EPERM on the open) cannot be
    // synced either. There the directory entry is as durable as the filesystem
    // makes it, as on platforms without a directory sync; failing the open
    // would not make it more durable, and every retry would fail the same way.
    // Every other error, such as EIO, fails the open.
    let unsupported = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::Unsupported
                | std::io::ErrorKind::PermissionDenied
        )
    };
    match std::fs::File::open(dir).and_then(|d| d.sync_all()) {
        Err(e) if unsupported(&e) => Ok(()),
        other => other,
    }
}

#[cfg(all(feature = "encryption", not(unix)))]
fn sync_parent_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The steps of [`write_new_salt`] a test can make fail.
#[cfg(feature = "encryption")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaltStep {
    Write,
    SyncFile,
    SyncDir,
}

#[cfg(all(feature = "encryption", not(test)))]
#[inline(always)]
fn salt_fault(_step: SaltStep) -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(feature = "encryption", test))]
thread_local! {
    static SALT_FAULT: std::cell::Cell<Option<SaltStep>> = const { std::cell::Cell::new(None) };
}

#[cfg(all(feature = "encryption", test))]
fn salt_fault(step: SaltStep) -> std::io::Result<()> {
    if SALT_FAULT.with(std::cell::Cell::get) == Some(step) {
        return Err(std::io::Error::other(format!("injected {step:?} failure")));
    }
    Ok(())
}

/// The main TalaDB database handle.
#[derive(Clone)]
pub struct Database {
    backend: Arc<dyn StorageBackend>,
    /// Index-definition cache shared by every Collection handle from this
    /// Database, so index DDL through one handle is visible to all others.
    index_cache: collection::SharedIndexCache,
    /// One watch registry per collection name, shared across handles so a
    /// watcher created through one handle observes writes made through any
    /// other handle of the same collection.
    watch_registries:
        Arc<std::sync::Mutex<std::collections::HashMap<String, watch::SharedRegistry>>>,
    /// Shared retained-memory budget for exact vectors and graph nodes.
    search_cache: search_cache::SharedSearchCache,
    /// Set by [`close`](Self::close), shared by every clone, so a watch
    /// registry first created after close starts closed.
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// Read transactions held by backup jobs, so `close` can release them at
    /// once even if a job is never stepped or dropped again (v0.14.0 M1).
    #[cfg(any(test, feature = "backup"))]
    backup_slots: Arc<std::sync::Mutex<Vec<std::sync::Weak<backup::writer::TxnSlotInner>>>>,
}

impl Database {
    /// Open a file-backed database with transparent authenticated encryption.
    #[cfg(feature = "encryption")]
    pub fn open_encrypted(path: &Path, passphrase: &str) -> Result<Self, TalaDbError> {
        Self::open_encrypted_with_storage_cache(path, passphrase, None)
    }

    /// [`open_encrypted`](Self::open_encrypted) with a redb page cache of
    /// `cache_bytes` ([`TalaDbConfig::storage_cache_bytes`]). `None` is
    /// exactly `open_encrypted`.
    #[cfg(feature = "encryption")]
    pub fn open_encrypted_with_storage_cache(
        path: &Path,
        passphrase: &str,
        cache_bytes: Option<usize>,
    ) -> Result<Self, TalaDbError> {
        if passphrase.is_empty() {
            return Err(TalaDbError::Config(
                "encryption passphrase must not be empty".into(),
            ));
        }
        let salt_path = path.with_extension(format!(
            "{}taladb-salt",
            path.extension()
                .and_then(|v| v.to_str())
                .map(|v| format!("{v}."))
                .unwrap_or_default()
        ));
        let salt_name = salt_path.file_name().map_or_else(
            || salt_path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        // Take the database file's lock before touching the salt. Every opener
        // of this file reads, and a new one creates, the salt only while
        // holding it, so two opens can never act on different salts.
        let raw = RedbBackend::open_with_cache(path, cache_bytes)?;
        // Classify the raw bytes before the salt is read, created, or used, and
        // before TalaDB writes anything (S1). `true` = a new database. A refused
        // open changes no stored data, but redb's own open and close still
        // rewrite bookkeeping pages of the file (an open flag, allocator state),
        // so its bytes can change (RB-M4B-11, `tests/refused_open_effects.rs`).
        let fresh = Self::classify_for_encryption(&raw)?;
        let existing_salt = match std::fs::read(&salt_path) {
            Ok(salt) if salt.len() == SALT_LEN => Some(salt),
            Ok(salt) => {
                // Only a release before 0.13.4 could leave a short salt. Beside
                // a database with no data, deleting it is safe.
                let hint = if fresh {
                    "; the database holds no data, so the salt file can be deleted to start over"
                } else {
                    ""
                };
                return Err(TalaDbError::Encryption(format!(
                    "invalid encryption salt file `{salt_name}` ({} bytes, expected {SALT_LEN}){hint}. \
                     No stored data was changed",
                    salt.len()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(TalaDbError::Storage(format!(
                    "cannot read encryption salt: {e}"
                )));
            }
        };
        // Create a missing salt only once the file is known to be new: a
        // sidecar invented for a plaintext file is left behind when the open
        // fails, and one invented for existing ciphertext derives a key that
        // can never decrypt it.
        let salt = match existing_salt {
            // Nothing is encrypted under this salt yet, and an earlier open
            // may have failed before making it durable: do that now.
            Some(salt) if fresh => {
                sync_existing_salt(&salt_path).map_err(|e| {
                    TalaDbError::Storage(format!("cannot sync encryption salt: {e}"))
                })?;
                salt
            }
            Some(salt) => salt,
            None if fresh => {
                let mut salt = vec![0u8; SALT_LEN];
                getrandom::fill(&mut salt).map_err(|e| TalaDbError::Encryption(e.to_string()))?;
                write_new_salt(&salt_path, &salt).map_err(|e| {
                    TalaDbError::Storage(format!("cannot write encryption salt: {e}"))
                })?;
                salt
            }
            None => {
                // On a filesystem that loses a rename in a crash, the salt can
                // survive only under its temporary name. Point at it.
                let mut tmp = salt_path.as_os_str().to_owned();
                tmp.push(".tmp");
                let err = missing_salt_error(Some(&salt_name));
                return Err(match (err, std::path::Path::new(&tmp).is_file()) {
                    (TalaDbError::Encryption(msg), true) => TalaDbError::Encryption(format!(
                        "{msg}. A file `{salt_name}.tmp` exists: if it is {SALT_LEN} bytes it \
                         may be the salt; rename it to `{salt_name}` and open again"
                    )),
                    (err, _) => err,
                });
            }
        };
        Self::open_encrypted_raw(Arc::new(raw), passphrase, &salt)
    }

    /// Open an encrypted database over a raw backend whose salt the caller
    /// stores itself, as the browser binding does with its OPFS sidecar.
    /// `salt` is `None` when the caller has none. Classifies the stored bytes
    /// first, exactly as [`open_encrypted`](Self::open_encrypted) does, so the
    /// same opens are refused with the same messages and TalaDB writes nothing
    /// before the key is known to be right. (The redb open behind `raw` keeps
    /// its own bookkeeping; a refusal changes no stored data, not no bytes.)
    ///
    /// The caller must create a salt only for storage that is brand new (holds
    /// no bytes at all), and must never replace one it cannot read.
    #[cfg(feature = "encryption")]
    #[doc(hidden)]
    pub fn open_encrypted_backend(
        raw: Box<dyn StorageBackend>,
        passphrase: &str,
        salt: Option<&[u8]>,
    ) -> Result<Self, TalaDbError> {
        if passphrase.is_empty() {
            return Err(TalaDbError::Config(
                "encryption passphrase must not be empty".into(),
            ));
        }
        let raw: Arc<dyn StorageBackend> = Arc::from(raw);
        let fresh = Self::classify_for_encryption(raw.as_ref())?;
        match salt {
            Some(salt) if salt.len() == SALT_LEN => Self::open_encrypted_raw(raw, passphrase, salt),
            Some(_) => Err(TalaDbError::Encryption(
                "invalid encryption salt file".into(),
            )),
            None if fresh => Err(TalaDbError::Encryption(
                "the encryption salt file is missing, and this database already exists \
                 (it holds no data). A new salt is created only together with a new \
                 database: restore the salt file, or delete the database to start over. \
                 No stored data was changed"
                    .into(),
            )),
            None => Err(missing_salt_error(None)),
        }
    }

    /// Classify a raw (undecrypted) backend for an encrypted open, before any
    /// salt is created or anything is written (S1). `Ok(true)` = a new, empty
    /// database; `Ok(false)` = one whose metadata is ciphertext. A plaintext,
    /// malformed or damaged database is an error.
    #[cfg(feature = "encryption")]
    fn classify_for_encryption(raw: &dyn StorageBackend) -> Result<bool, TalaDbError> {
        use migration::StoredState;
        let txn = raw.begin_read()?;
        match migration::stored_state(txn.as_ref())? {
            StoredState::Empty => Ok(true),
            // Ciphertext where plaintext metadata would be: encrypted.
            StoredState::Unreadable(TalaDbError::Encryption(_)) => Ok(false),
            // Malformed, but not ciphertext: no passphrase can help.
            StoredState::Unreadable(e) => Err(e),
            StoredState::Readable(_) => Err(TalaDbError::Encryption(
                match migration::probe_documents(txn.as_ref())? {
                    // A plaintext version record over encrypted documents is
                    // what an open without the passphrase in 0.13.1 and earlier
                    // leaves behind.
                    StoredState::Unreadable(_) => {
                        "this database's schema version record is not encrypted but \
                         its documents are: the damage an open without the passphrase \
                         causes in TalaDB 0.13.1 and earlier. The documents are intact; \
                         see the 0.13.2 release notes to repair it. No stored data was changed"
                    }
                    _ => {
                        "this database is not encrypted; open it without a passphrase. \
                         No stored data was changed"
                    }
                }
                .into(),
            )),
        }
    }

    /// Derive the key from `salt` and open `raw` through it.
    #[cfg(feature = "encryption")]
    fn open_encrypted_raw(
        raw: Arc<dyn StorageBackend>,
        passphrase: &str,
        salt: &[u8],
    ) -> Result<Self, TalaDbError> {
        let key = crypto::derive_key(passphrase, salt, crypto::MIN_PBKDF2_ITERATIONS)?;
        // The first read decrypts the schema metadata, so a wrong passphrase
        // fails here as an AEAD tag mismatch — reported by the cipher as just
        // "aead::Error". Say what it means; the code stays "Encryption".
        Self::open_with_backend(Box::new(crypto::EncryptedBackend::new(raw, key))).map_err(|e| {
            match e {
                TalaDbError::Encryption(detail) => TalaDbError::Encryption(format!(
                    "wrong passphrase, or the file was not encrypted with it ({detail})"
                )),
                other => other,
            }
        })
    }
    /// Build a `Database` around an already-constructed backend, running the
    /// built-in migration chain first.
    ///
    /// Every public constructor funnels through here so the cache set is
    /// declared exactly once — adding a cache field is otherwise a four-site
    /// edit that compiles fine if you miss one.
    fn from_backend(backend: Arc<dyn StorageBackend>) -> Result<Self, TalaDbError> {
        run_migrations(backend.as_ref(), BUILTIN_MIGRATIONS)?;
        Ok(Self {
            backend,
            index_cache: collection::new_shared_index_cache(),
            watch_registries: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            search_cache: search_cache::new_shared_search_cache(),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(any(test, feature = "backup"))]
            backup_slots: Arc::new(std::sync::Mutex::new(Vec::new())),
        })
    }

    /// Track a backup job's transaction for [`close`](Self::close).
    #[cfg(any(test, feature = "backup"))]
    pub(crate) fn register_backup(&self, slot: &backup::writer::TxnSlot) {
        let mut slots = self
            .backup_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `close` sets `closed` before it drains this registry, so checking
        // under the registry lock leaves no window: a job that began while
        // `close` ran is released here instead of registered too late.
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            drop(slots);
            backup::release_if_idle(slot);
            return;
        }
        slots.retain(|w| w.strong_count() > 0);
        slots.push(Arc::downgrade(slot));
    }

    /// Open a file-backed database at the given path.
    pub fn open(path: &Path) -> Result<Self, TalaDbError> {
        Self::from_backend(Arc::new(RedbBackend::open(path)?))
    }

    /// [`open`](Self::open) with a redb page cache of `cache_bytes`
    /// ([`TalaDbConfig::storage_cache_bytes`]). `None` is exactly `open`.
    pub fn open_with_storage_cache(
        path: &Path,
        cache_bytes: Option<usize>,
    ) -> Result<Self, TalaDbError> {
        Self::from_backend(Arc::new(RedbBackend::open_with_cache(path, cache_bytes)?))
    }

    /// Open a database with a custom storage backend (e.g. OPFS in WASM).
    pub fn open_with_backend(backend: Box<dyn StorageBackend>) -> Result<Self, TalaDbError> {
        Self::from_backend(Arc::from(backend))
    }

    /// Open an in-memory database (useful for tests).
    pub fn open_in_memory() -> Result<Self, TalaDbError> {
        Self::from_backend(Arc::new(RedbBackend::open_in_memory()?))
    }

    /// [`open_in_memory`](Self::open_in_memory) with a redb page cache of
    /// `cache_bytes`. `None` is exactly `open_in_memory`.
    pub fn open_in_memory_with_storage_cache(
        cache_bytes: Option<usize>,
    ) -> Result<Self, TalaDbError> {
        Self::from_backend(Arc::new(RedbBackend::open_in_memory_with_cache(
            cache_bytes,
        )?))
    }

    /// Open a database and run any pending migrations before returning.
    ///
    /// Built-in migrations run first, then the caller-supplied list.  User
    /// migrations must start at [`CURRENT_SCHEMA_VERSION`] so they pick up
    /// where the built-in chain ends.
    pub fn open_with_migrations(
        path: &Path,
        migrations: &[Migration],
    ) -> Result<Self, TalaDbError> {
        let db = Self::from_backend(Arc::new(RedbBackend::open(path)?))?;
        run_migrations(db.backend.as_ref(), migrations)?;
        Ok(db)
    }

    /// Set the shared decoded search-memory budget across retained caches,
    /// active graph loans, vector-block construction and ANN traversal scratch.
    /// Zero disables retention; a shared 64 KiB minimum workspace allows short
    /// ANN walks. Walks that cannot fit fall back to exact on the same snapshot.
    /// Existing loans finish under their original allowance after a reduction.
    /// Filters, results, single-record decoding, build scratch and storage-engine
    /// caches are separate; this is not a limit on process RAM.
    pub fn set_vector_cache_budget(&self, bytes: usize) {
        self.search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_budget(bytes);
    }

    pub fn vector_cache_stats(&self) -> VectorCacheStats {
        self.search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stats()
    }

    /// Use a host memory hint (bytes), with a conservative per-database cap.
    /// None restores the platform fallback. Reported pressure remains active
    /// until the host explicitly reports recovery. Zero is not a valid hint.
    pub fn set_vector_cache_adaptive(&self, memory_bytes: Option<u64>) -> Result<(), TalaDbError> {
        self.search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_adaptive(memory_bytes)
    }

    /// Reduce retention and new search admissions under host memory pressure.
    /// Existing loans finish under their original allowance. Normal restores
    /// the configured baseline; critical disables retention, keeping the shared
    /// 64 KiB ANN workspace and same-snapshot exact fallback.
    pub fn notify_memory_pressure(&self, pressure: MemoryPressure) {
        self.search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .notify_pressure(pressure);
    }

    /// Access the raw storage backend.
    ///
    /// Useful for calling lower-level APIs such as [`read_audit_log`] and
    /// [`rekey`] that operate directly on the backend rather than through a
    /// `Collection` handle.
    pub fn backend(&self) -> &dyn StorageBackend {
        self.backend.as_ref()
    }

    /// Set write durability. `eventual = false` (default) fsyncs every commit;
    /// `true` batches commits (higher write throughput) and requires
    /// [`flush`](Self::flush) to force a durable sync. Maps to a
    /// [`DurabilityConfig`]'s `flush_every_write` (`eventual = !flush_every_write`).
    pub fn set_durability(&self, eventual: bool) {
        self.backend.set_durability(eventual);
    }

    /// Force any batched (eventual) writes to durable storage. A no-op when
    /// committing immediately or on in-memory backends.
    pub fn flush(&self) -> Result<(), TalaDbError> {
        self.backend.flush()
    }

    /// Get a collection handle by name.
    ///
    /// # Errors
    /// Returns [`TalaDbError::InvalidName`] if `name` is empty, longer than 128
    /// characters, or contains the `"::"` separator reserved for internal table
    /// naming.
    pub fn collection(&self, name: &str) -> Result<Collection, TalaDbError> {
        collection::validate_collection_name(name)?;
        let registry = {
            let mut map = self
                .watch_registries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(map.entry(name.to_string()).or_insert_with(|| {
                let registry = watch::new_registry();
                if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    watch::close(&registry);
                }
                registry
            }))
        };
        let col = Collection::new(name, Arc::clone(&self.backend))
            .with_index_cache(Arc::clone(&self.index_cache))
            .with_watch_registry(registry)
            .with_search_cache(Arc::clone(&self.search_cache));
        Ok(col)
    }

    /// Rebuild configured HNSW indexes for maintenance or legacy migration.
    /// Persistent graphs need no startup warm-up. For large indexes use the
    /// collection batch-build API instead.
    ///
    /// Indexes are found from their vector index definitions, which record
    /// their collection and field, rather than by splitting the `"{collection}
    /// ::{field}"` HNSW key: a collection named `b:` has the key `"b:::v"`,
    /// which splits as collection `b`, field `:v` (v0.13.4 M1 / N-02).
    pub fn rebuild_hnsw_indexes(&self) -> Result<(), TalaDbError> {
        let txn = self.backend.begin_read()?;
        let mut targets = Vec::new();
        for (_, v) in txn.scan_all(vector::META_VECTOR_TABLE)? {
            let def: vector::VectorDef = postcard::from_bytes(&v)?;
            let key = vector::vec_meta_key(&def.collection, &def.field);
            if txn.get(vector::META_HNSW_TABLE, key.as_bytes())?.is_some() {
                targets.push(def);
            }
        }
        drop(txn);

        for def in targets {
            self.collection(&def.collection)?
                .upgrade_vector_index(&def.field)?;
        }
        Ok(())
    }

    /// Close the database: release its storage — file handle and lock — now,
    /// even while `Collection` or [`WatchHandle`](watch::WatchHandle) objects
    /// obtained from it (or clones of this `Database`) are still alive.
    ///
    /// Afterwards:
    /// - every operation through this database, its clones or any retained
    ///   handle fails with [`TalaDbError::InvalidOperation`] ("database is
    ///   closed") without touching storage — a reopened database at the same
    ///   path is never reached through an old handle;
    /// - every watch from it returns [`TalaDbError::WatchClosed`], including a
    ///   `next()` already blocked waiting, and a new watch is closed from the
    ///   start;
    /// - retained vector-search memory is released.
    ///
    /// Transactions already running on other threads finish normally; the
    /// file lock is released when the last of them ends. Idempotent.
    ///
    /// Dropping a `Database` without calling `close` keeps its old meaning:
    /// the storage stays open until every handle sharing it is dropped.
    ///
    /// # Errors
    ///
    /// Under eventual durability (`set_durability(true)` /
    /// `flush_every_write: false`), `close` first flushes the batched writes
    /// and returns a storage error if that fails: writes since the last
    /// successful [`flush`](Self::flush) may not be durable. The database is
    /// closed regardless, and a second `close` returns `Ok`.
    pub fn close(&self) -> Result<(), TalaDbError> {
        // The backend is closed even when its final flush fails, so finish
        // closing this handle before reporting that failure.
        let closed = self.backend.close();
        // Set before the registries are read, under the same lock
        // `collection` takes, so no registry is created unclosed after it.
        let registries: Vec<watch::SharedRegistry> = {
            let map = self
                .watch_registries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            map.values().cloned().collect()
        };
        for registry in &registries {
            watch::close(registry);
        }
        self.search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .evict_all();
        // Release every backup job's read transaction now. Collected first so
        // no two locks are held at once.
        #[cfg(any(test, feature = "backup"))]
        {
            let slots: Vec<_> = self
                .backup_slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect();
            for slot in slots.iter().filter_map(std::sync::Weak::upgrade) {
                // A step in progress (even one whose sink called `close` on
                // this thread) is not waited for: it sees `closed` and
                // releases on its way out.
                backup::release_if_idle(&slot);
            }
        }
        closed
    }

    /// Compact the underlying storage file, reclaiming space freed by deletes
    /// and updates. Useful after bulk deletes.
    ///
    /// This is a blocking operation proportional to database size; call it
    /// during idle periods (e.g. at startup).
    ///
    /// No-op on in-memory backends.
    pub fn compact(&self) -> Result<(), TalaDbError> {
        self.backend.compact()
    }

    /// Return the names of all collections stored in this database.
    ///
    /// Derived by scanning table names for the `docs::` prefix used by the
    /// document storage layer. System collections (names starting with `_`,
    /// e.g. the `_audit` log) are excluded — they are not addressable via
    /// [`Database::collection`] and have their own read APIs.
    pub fn list_collection_names(&self) -> Result<Vec<String>, TalaDbError> {
        let txn = self.backend.begin_read()?;
        let mut names: Vec<String> = txn
            .list_tables()?
            .into_iter()
            .filter_map(|t| t.strip_prefix("docs::").map(str::to_string))
            .filter(|name| !name.starts_with('_'))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Read the current **application** migration version (0 if never set).
    ///
    /// This is the version advanced by user-defined `openDB({ migrations })`
    /// runners, kept separate from the engine storage-schema version so the two
    /// never collide. See [`set_user_version`](Self::set_user_version).
    pub fn user_version(&self) -> Result<u32, TalaDbError> {
        let rtxn = self.backend.begin_read()?;
        match rtxn.get(
            crate::index::META_USER_VERSION_TABLE,
            crate::index::META_VERSION_KEY,
        )? {
            Some(bytes) => Ok(postcard::from_bytes(&bytes)?),
            None => Ok(0),
        }
    }

    /// Persist the application migration version. A migration runner calls this
    /// after each migration's body succeeds, so a crash mid-run leaves the
    /// counter at the last fully-applied migration (checkpoint-per-version).
    pub fn set_user_version(&self, version: u32) -> Result<(), TalaDbError> {
        let bytes = postcard::to_allocvec(&version)?;
        let mut wtxn = self.backend.begin_write()?;
        wtxn.put(
            crate::index::META_USER_VERSION_TABLE,
            crate::index::META_VERSION_KEY,
            &bytes,
        )?;
        wtxn.commit()?;
        Ok(())
    }

    /// Serialize the entire database state to a compact binary snapshot.
    ///
    /// The snapshot can be stored anywhere (e.g. OPFS) and later passed to
    /// [`Database::restore_from_snapshot`] to recreate an identical in-memory
    /// database. Intended for explicit export/backup and the bounded IndexedDB
    /// fallback; OPFS-backed databases write pages directly.
    ///
    /// **The snapshot is plaintext, even for an encrypted database.** Values
    /// are read through the decrypting backend, so a snapshot of a database
    /// opened with [`open_encrypted`](Self::open_encrypted) holds every document
    /// unencrypted and restores without a passphrase. Store and transfer it as
    /// sensitive data. To back up an encrypted database and keep it encrypted,
    /// copy the closed database file together with its `.taladb-salt` sidecar.
    ///
    /// Format: `TDBS` magic (4 B) + version u32 LE (4 B) + table count u32 LE,
    /// then for each table: name length u32 LE, name bytes, entry count u64 LE,
    /// then for each entry: key length u32 LE, key bytes, value length u32 LE,
    /// value bytes.
    #[tracing::instrument(skip(self))]
    pub fn export_snapshot(&self) -> Result<Vec<u8>, TalaDbError> {
        self.export_snapshot_with_limit(usize::MAX)
    }

    /// Export one consistent snapshot while limiting output allocation.
    pub fn export_snapshot_with_limit(&self, max_bytes: usize) -> Result<Vec<u8>, TalaDbError> {
        if max_bytes < 12 {
            return Err(TalaDbError::InvalidSnapshot);
        }
        let txn = self.backend.begin_read()?;
        let table_names = txn.list_tables()?;

        let mut buf = Vec::new();
        buf.extend_from_slice(SNAPSHOT_MAGIC);
        buf.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());

        // The table count is known from `list_tables` alone, so each table can
        // be scanned and written straight into `buf` instead of being collected
        // into an intermediate that holds the entire database alongside the
        // output. This is the API the bounded IndexedDB fallback calls, where
        // peak heap is the constraint.
        // Every length prefix is written through `len_prefix`, which fails
        // rather than saturating. A saturated prefix would claim `u32::MAX`
        // bytes while the real (shorter) bytes are still appended, so the
        // reader would run off into the next field — producing a snapshot that
        // restores as corrupt instead of one that refuses to be written.
        buf.extend_from_slice(&len_prefix(table_names.len())?);
        for name in &table_names {
            let name_bytes = name.as_bytes();
            if buf
                .len()
                .saturating_add(name_bytes.len())
                .saturating_add(12)
                > max_bytes
            {
                return Err(TalaDbError::Storage(
                    "snapshot exceeds configured byte limit".into(),
                ));
            }
            buf.extend_from_slice(&len_prefix(name_bytes.len())?);
            buf.extend_from_slice(name_bytes);
            buf.extend_from_slice(&txn.count_entries(name)?.to_le_bytes());
            txn.scan(
                name,
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
                &mut |key, val| {
                    if buf
                        .len()
                        .saturating_add(key.len())
                        .saturating_add(val.len())
                        .saturating_add(8)
                        > max_bytes
                    {
                        return Err(TalaDbError::Storage(
                            "snapshot exceeds configured byte limit".into(),
                        ));
                    }
                    buf.extend_from_slice(&len_prefix(key.len())?);
                    buf.extend_from_slice(key);
                    buf.extend_from_slice(&len_prefix(val.len())?);
                    buf.extend_from_slice(val);
                    Ok(crate::engine::ScanFlow::Continue)
                },
            )?;
        }
        Ok(buf)
    }

    /// Restore a database from a snapshot produced by [`Database::export_snapshot`].
    ///
    /// Returns an in-memory database pre-loaded with all data from the snapshot
    /// and brought to the current storage schema exactly as [`Database::open`]
    /// would bring a file: the built-in migrations run from the version stored
    /// in the snapshot (0 when it has none). A version past the built-in chain
    /// is kept as stored, as file open keeps it.
    ///
    /// Returns [`TalaDbError::InvalidSnapshot`] if the data is corrupt or from an
    /// incompatible snapshot version, and the migration's error if the restored
    /// data cannot be migrated; no partially migrated database is returned.
    pub fn restore_from_snapshot(data: &[u8]) -> Result<Self, TalaDbError> {
        Self::restore_from_snapshot_with_storage_cache(data, None)
    }

    /// [`restore_from_snapshot`](Self::restore_from_snapshot) into an
    /// in-memory database whose redb page cache is `cache_bytes`. `None` is
    /// exactly `restore_from_snapshot`.
    pub fn restore_from_snapshot_with_storage_cache(
        data: &[u8],
        cache_bytes: Option<usize>,
    ) -> Result<Self, TalaDbError> {
        /// Hard cap — prevents OOM from corrupted or crafted snapshots.
        /// 2 GiB on 32-bit targets (WASM), 10 GiB on 64-bit targets.
        #[cfg(target_pointer_width = "32")]
        const MAX_SNAPSHOT_SIZE: usize = 2 * 1024 * 1024 * 1024; // 2 GiB fits in u32
        #[cfg(not(target_pointer_width = "32"))]
        const MAX_SNAPSHOT_SIZE: usize = 10 * 1024 * 1024 * 1024; // 10 GiB
        if data.len() > MAX_SNAPSHOT_SIZE {
            return Err(TalaDbError::InvalidSnapshot);
        }
        if data.len() < 12 || &data[..4] != SNAPSHOT_MAGIC {
            return Err(TalaDbError::InvalidSnapshot);
        }
        let version = u32::from_le_bytes(
            data[4..8]
                .try_into()
                .map_err(|_| TalaDbError::InvalidSnapshot)?,
        );
        if version != SNAPSHOT_VERSION {
            return Err(TalaDbError::InvalidSnapshot);
        }

        // Load into a bare backend and migrate afterwards. Migrating an empty
        // database first (as `open_in_memory` does) and then copying the
        // snapshot over it overwrote the version key with the snapshot's own,
        // so no built-in migration ever ran against restored data.
        let backend: Arc<dyn StorageBackend> =
            Arc::new(RedbBackend::open_in_memory_with_cache(cache_bytes)?);
        let mut cursor: usize = 8;

        let table_count = read_u32(data, &mut cursor)? as usize;
        // A table requires a name prefix, a nonempty name and an entry count.
        if table_count > (data.len() - cursor) / 13 {
            return Err(TalaDbError::InvalidSnapshot);
        }
        for _ in 0..table_count {
            let name_len = read_u32(data, &mut cursor)? as usize;
            // redb documents "name must not be empty" as an invariant of
            // `TableDefinition::new` and enforces it with an `assert!`, so an
            // empty name reaches it as a *panic* — inside a function whose entire
            // contract is to return `Err(InvalidSnapshot)` for bad input, and
            // which exists to be pointed at bytes from disk or the network. The
            // export side never writes one, so this only ever means a corrupt or
            // crafted snapshot.
            //
            // No upper bound is needed alongside it: `read_slice` bounds `len`
            // against the buffer and returns a borrowed slice, so an absurd
            // `name_len` already fails without allocating. A length cap here
            // could only start rejecting valid snapshots — internal table names
            // are built from collection and field names and have no fixed
            // ceiling of their own.
            if name_len == 0 {
                return Err(TalaDbError::InvalidSnapshot);
            }
            let name = std::str::from_utf8(read_slice(data, &mut cursor, name_len)?)
                .map_err(|_| TalaDbError::InvalidSnapshot)?;

            let entry_count = usize::try_from(read_u64(data, &mut cursor)?)
                .map_err(|_| TalaDbError::InvalidSnapshot)?;
            // Even an empty key/value pair consumes two length prefixes.
            if entry_count > (data.len() - cursor) / 8 {
                return Err(TalaDbError::InvalidSnapshot);
            }

            // Write all entries for this table in a single transaction.
            let mut wtxn = backend.begin_write()?;
            // Create the table before its entries, so one with none survives
            // (G-01): an emptied collection, or an index with nothing indexed
            // yet. Up to 0.13.4 a table existed only once a key was put into
            // it, so these vanished while their definitions in `meta::*`
            // remained. The bytes were always in the snapshot; no format change.
            wtxn.create_table(name)?;
            for _ in 0..entry_count {
                let key_len = read_u32(data, &mut cursor)? as usize;
                if key_len > MAX_SNAPSHOT_ENTRY_BYTES {
                    return Err(TalaDbError::InvalidSnapshot);
                }
                let key = read_slice(data, &mut cursor, key_len)?;
                let val_len = read_u32(data, &mut cursor)? as usize;
                if val_len > MAX_SNAPSHOT_ENTRY_BYTES {
                    return Err(TalaDbError::InvalidSnapshot);
                }
                let val = read_slice(data, &mut cursor, val_len)?;
                wtxn.put(name, key, val)?;
            }
            wtxn.commit()?;
        }

        if cursor != data.len() {
            return Err(TalaDbError::InvalidSnapshot);
        }
        // Same chain, same version handling as every file open.
        Self::from_backend(backend)
    }
}

// ---------------------------------------------------------------------------
// Snapshot binary helpers
// ---------------------------------------------------------------------------

/// Encode a length as the little-endian `u32` prefix the snapshot format uses,
/// refusing anything that does not fit.
///
/// The write side must never emit a prefix that disagrees with the bytes that
/// follow it: the reader trusts the prefix to find the *next* field, so a
/// wrong one desynchronises the whole remaining stream rather than corrupting
/// one entry. Failing here keeps `restore_from_snapshot`'s strict bounds
/// checking meaningful — the two sides agree on what is representable.
fn len_prefix(len: usize) -> Result<[u8; 4], TalaDbError> {
    u32::try_from(len)
        .map(u32::to_le_bytes)
        .map_err(|_| TalaDbError::InvalidSnapshot)
}

fn read_u32(data: &[u8], cursor: &mut usize) -> Result<u32, TalaDbError> {
    let end = cursor.checked_add(4).ok_or(TalaDbError::InvalidSnapshot)?;
    if end > data.len() {
        return Err(TalaDbError::InvalidSnapshot);
    }
    let val = u32::from_le_bytes(
        data[*cursor..end]
            .try_into()
            .map_err(|_| TalaDbError::InvalidSnapshot)?,
    );
    *cursor = end;
    Ok(val)
}

fn read_u64(data: &[u8], cursor: &mut usize) -> Result<u64, TalaDbError> {
    let end = cursor.checked_add(8).ok_or(TalaDbError::InvalidSnapshot)?;
    if end > data.len() {
        return Err(TalaDbError::InvalidSnapshot);
    }
    let val = u64::from_le_bytes(
        data[*cursor..end]
            .try_into()
            .map_err(|_| TalaDbError::InvalidSnapshot)?,
    );
    *cursor = end;
    Ok(val)
}

fn read_slice<'a>(data: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], TalaDbError> {
    let end = cursor
        .checked_add(len)
        .ok_or(TalaDbError::InvalidSnapshot)?;
    if end > data.len() {
        return Err(TalaDbError::InvalidSnapshot);
    }
    let slice = &data[*cursor..end];
    *cursor = end;
    Ok(slice)
}

#[cfg(test)]
mod snapshot_encoding_tests {
    use super::*;

    /// The write side must refuse a length it cannot encode rather than
    /// saturating. A saturated prefix claims `u32::MAX` bytes while the real
    /// (shorter) bytes follow, so the reader walks off into the next field and
    /// the whole remaining stream desynchronises — a snapshot that restores as
    /// corrupt rather than one that refuses to be written.
    #[test]
    fn len_prefix_round_trips_and_rejects_the_unrepresentable() {
        assert_eq!(len_prefix(0).unwrap(), 0u32.to_le_bytes());
        assert_eq!(len_prefix(16).unwrap(), 16u32.to_le_bytes());
        assert_eq!(
            len_prefix(u32::MAX as usize).unwrap(),
            u32::MAX.to_le_bytes()
        );

        // Only reachable on 64-bit targets; on wasm32 `usize` is 32 bits and
        // every value is representable, which is itself the correct outcome.
        #[cfg(not(target_pointer_width = "32"))]
        {
            let too_big = u32::MAX as usize + 1;
            assert!(
                matches!(len_prefix(too_big), Err(TalaDbError::InvalidSnapshot)),
                "an unencodable length must be an error, not a saturated prefix"
            );
        }
    }

    /// A prefix written by `len_prefix` is exactly what `read_u32` expects.
    #[test]
    fn len_prefix_is_readable_by_the_snapshot_reader() {
        let encoded = len_prefix(1234).unwrap();
        let mut cursor = 0usize;
        assert_eq!(read_u32(&encoded, &mut cursor).unwrap(), 1234);
        assert_eq!(cursor, 4);
    }
}

mod search_cache;
mod vector_graph;
pub use collection::{
    VectorBuildProgress, VectorExecution, VectorIndexStatus, VectorQueryOptions, VectorQueryResult,
    VectorSearchMode,
};
pub use search_cache::{MemoryPressure, VectorCachePolicy, VectorCacheStats};
pub use vector_graph::{GraphOptions, Quantization};

/// E-01: a new salt is complete and durable before any data is encrypted under
/// it. Each failure point of [`write_new_salt`] is injected in turn.
#[cfg(all(test, feature = "encryption"))]
mod salt_durability_tests {
    use super::*;

    const PASS: &str = "salt-durability-test";

    fn salt_path(db: &Path) -> std::path::PathBuf {
        db.with_extension("redb.taladb-salt")
    }

    fn tmp_path(db: &Path) -> std::path::PathBuf {
        db.with_extension("redb.taladb-salt.tmp")
    }

    /// Nothing TalaDB writes is in the file: no tables, no version record.
    fn assert_no_data(db: &Path) {
        let raw = RedbBackend::open(db).unwrap();
        let txn = raw.begin_read().unwrap();
        assert_eq!(txn.list_tables().unwrap(), Vec::<String>::new());
        assert_eq!(migration::read_version(txn.as_ref()).unwrap(), 0);
    }

    fn open_with_fault(db: &Path, step: SaltStep) -> Result<Database, TalaDbError> {
        SALT_FAULT.with(|f| f.set(Some(step)));
        let result = Database::open_encrypted(db, PASS);
        SALT_FAULT.with(|f| f.set(None));
        result
    }

    fn assert_opens_and_writes(db: &Path) {
        let d = Database::open_encrypted(db, PASS).unwrap();
        d.collection("c")
            .unwrap()
            .insert(vec![("n".into(), Value::Int(1))])
            .unwrap();
        d.close().unwrap();
        let d = Database::open_encrypted(db, PASS).unwrap();
        assert_eq!(
            d.collection("c").unwrap().find(Filter::All).unwrap().len(),
            1
        );
    }

    #[test]
    fn a_failed_salt_write_or_file_sync_leaves_no_salt_and_no_data() {
        for step in [SaltStep::Write, SaltStep::SyncFile] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("new.redb");
            let err = open_with_fault(&db, step)
                .err()
                .unwrap_or_else(|| panic!("{step:?}: the open must fail"));
            assert_eq!(err.code(), "Storage", "{step:?}: {err}");
            assert!(
                err.to_string().contains("cannot write encryption salt"),
                "{err}"
            );
            assert!(!salt_path(&db).exists(), "{step:?}: no partial salt");
            assert!(!tmp_path(&db).exists(), "{step:?}: temporary file removed");
            assert_no_data(&db);
            // Nothing was encrypted under a salt that was never stored, so the
            // next open is a fresh one and creates a salt of its own.
            assert_opens_and_writes(&db);
            assert_eq!(std::fs::read(salt_path(&db)).unwrap().len(), SALT_LEN);
        }
    }

    #[test]
    fn a_failed_directory_sync_fails_the_open_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("new.redb");
        let err = open_with_fault(&db, SaltStep::SyncDir).err().unwrap();
        assert_eq!(err.code(), "Storage", "{err}");
        assert_no_data(&db);
        // The salt's contents were synced before the rename, so it is whole.
        // The database holds no data, so the next open syncs it and uses it.
        let salt = std::fs::read(salt_path(&db)).unwrap();
        assert_eq!(salt.len(), SALT_LEN);
        assert_opens_and_writes(&db);
        assert_eq!(std::fs::read(salt_path(&db)).unwrap(), salt);
    }

    /// The rename succeeded and only the directory sync failed, so the salt is
    /// in place but its name may not be durable. A retry must not encrypt
    /// anything under it until that sync has succeeded.
    #[test]
    fn a_retry_after_a_failed_directory_sync_syncs_before_the_first_commit() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("new.redb");

        // Write, file sync and rename succeed; the directory sync fails.
        let err = open_with_fault(&db, SaltStep::SyncDir).err().unwrap();
        assert!(
            err.to_string().contains("cannot write encryption salt"),
            "{err}"
        );
        let salt = std::fs::read(salt_path(&db)).unwrap();
        assert_eq!(salt.len(), SALT_LEN, "the renamed salt is whole");
        assert!(!tmp_path(&db).exists());
        assert_no_data(&db);

        // A retry finds the salt beside a database with no data. It reuses the
        // salt and syncs it first: while that sync fails, the open fails and
        // nothing is written.
        let err = open_with_fault(&db, SaltStep::SyncDir).err().unwrap();
        assert_eq!(err.code(), "Storage", "{err}");
        assert!(
            err.to_string().contains("cannot sync encryption salt"),
            "{err}"
        );
        assert_eq!(
            std::fs::read(salt_path(&db)).unwrap(),
            salt,
            "never replaced"
        );
        assert_no_data(&db);

        // Once the sync succeeds, the open encrypts under the original salt,
        // and the database reopens with the same passphrase.
        assert_opens_and_writes(&db);
        assert_eq!(std::fs::read(salt_path(&db)).unwrap(), salt);

        // With data in the database, the salt was synced before that data was
        // written, so later opens do not sync it again.
        let d = open_with_fault(&db, SaltStep::SyncDir).unwrap();
        assert_eq!(
            d.collection("c").unwrap().find(Filter::All).unwrap().len(),
            1
        );
    }

    #[test]
    fn a_leftover_temporary_salt_is_replaced_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("new.redb");
        std::fs::write(tmp_path(&db), b"abc").unwrap();
        assert_opens_and_writes(&db);
        assert!(!tmp_path(&db).exists());
        let salt = std::fs::read(salt_path(&db)).unwrap();
        assert_eq!(salt.len(), SALT_LEN);
        assert_ne!(&salt[..3], b"abc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(salt_path(&db))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

// Compiles the README's examples as doctests, so the crates.io page cannot
// drift from the API it describes.
#[doc = include_str!("../README.md")]
#[cfg(doctest)]
pub struct ReadmeDoctests;
