//! Streaming backup and restore engine (v0.14.0 M1, M2, M4-A).
//!
//! The `backup` feature compiles the authenticated surface, [`secure`] and
//! [`container`], which the browser binding uses. Its Rust signatures are
//! provisional until v0.14.0 is released, so the module is hidden from the
//! docs. The plaintext M1 building blocks below are reachable from outside
//! the crate only with the unstable `backup-internals` feature, for TalaDB's
//! own fuzzers and benchmarks (RB-M2-03).
//!
//! The M1 jobs ([`writer`], [`restore`]) move the plaintext `TDBS` v1
//! key/value stream, with no authentication. They are building blocks: a
//! backup or restore offered to applications goes through [`secure`] (M2),
//! which wraps that stream in the encrypted and authenticated `TDBK`
//! container ([`container`]). The specification is
//! `docs/reports/v0.14.0/V014_M2_CONTAINER_SPECIFICATION.md` (internal).
//!
//! - [`writer`]: a steppable job that owns one read transaction and writes the
//!   `TDBS` stream to any [`std::io::Write`], byte-identical to
//!   `export_snapshot`.
//! - [`reader`]: a strict, incremental `TDBS` parser with explicit resource
//!   limits.
//! - [`load`]: writes a stream into an empty, unmigrated backend in bounded
//!   transactions, then validates and migrates it.
//! - [`restore`]: a steppable restore job into an empty backend, or (native)
//!   into a new database file through a staging file and no-clobber
//!   publication ([`publish`]).

// RB-M2-03 (v0.14.0 M4-A). The production `backup` feature exposes only the
// authenticated surface: `secure` (the jobs) and `container` (the TDBK
// format). The M1 plaintext jobs (`writer`, `restore`, `load`, `reader`,
// `publish`) stay crate-private there: a binding cannot reach an
// unauthenticated backup or restore. TalaDB's own tests, fuzz targets and
// benchmarks see them through `backup-internals`.
macro_rules! plaintext_module {
    ($(#[$attr:meta])* $name:ident) => {
        $(#[$attr])*
        #[cfg(any(test, feature = "backup-internals"))]
        pub mod $name;
        $(#[$attr])*
        #[cfg(not(any(test, feature = "backup-internals")))]
        pub(crate) mod $name;
    };
}

#[cfg(feature = "encryption")]
pub mod container;
/// Encrypted artifacts as files: backup into a directory, verify, inspect,
/// restore into a new database, remove. The native bindings' shared file
/// layer (FFI and Node.js).
#[cfg(all(feature = "backup", not(target_arch = "wasm32")))]
pub mod files;
/// Atomic no-replace publication of a file under a new name (hard link, or
/// `renameat2(RENAME_NOREPLACE)` on Android). Used by restore publication and
/// by the native bindings' artifact publication.
#[cfg(not(target_arch = "wasm32"))]
pub mod no_replace;
plaintext_module!(load);
plaintext_module!(
    #[cfg(not(target_arch = "wasm32"))]
    publish
);
plaintext_module!(reader);
plaintext_module!(restore);
#[cfg(feature = "encryption")]
pub mod secure;
plaintext_module!(writer);

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::Database;
use crate::error::TalaDbError;

// The option and progress types that the authenticated jobs' signatures use.
pub use load::BatchLimits;
pub use reader::TdbsLimits;
pub use restore::{DEFAULT_STAGING_CACHE_BYTES, RestoreOptions, RestoreProgress, Restored};
pub use writer::BackupProgress;
// The plaintext jobs and the raw TDBS parser: internal builds only.
#[cfg(any(test, feature = "backup-internals"))]
pub use reader::{Malformed, TdbsReader, TdbsSink, TdbsSummary};
#[cfg(any(test, feature = "backup-internals"))]
pub use restore::RestoreJob;
#[cfg(any(test, feature = "backup-internals"))]
pub use writer::{BackupJob, BackupStep};

pub(crate) const SNAPSHOT_MAGIC: &[u8; 4] = b"TDBS";
pub(crate) const SNAPSHOT_VERSION: u32 = 1;

/// The snapshot format's per-key and per-value ceiling, enforced by both
/// readers and, here, by the writer too: a backup never produces an entry
/// that restore would refuse.
pub(crate) const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// How much one step may do. A step stops at the first record boundary at or
/// past either bound, and always completes at least one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepBudget {
    pub max_bytes: usize,
    pub max_records: usize,
}

impl Default for StepBudget {
    /// 1 MiB or 4,096 records per step.
    fn default() -> Self {
        Self {
            max_bytes: 1024 * 1024,
            max_records: 4096,
        }
    }
}

/// Begin a steppable backup of `db`: everything committed before this call.
///
/// The job registers its read transaction with `db`, so `Database::close`
/// releases it at once even if the job is never stepped or dropped again.
#[cfg(any(test, feature = "backup-internals"))]
pub fn begin_backup(db: &Database) -> Result<writer::BackupJob, TalaDbError> {
    begin_plaintext_backup(db)
}

/// [`begin_backup`] for the authenticated job, which wraps it. Not reachable
/// from outside the crate in a production `backup` build (RB-M2-03).
pub(crate) fn begin_plaintext_backup(db: &Database) -> Result<writer::BackupJob, TalaDbError> {
    let job = writer::BackupJob::begin(db.backend(), Arc::clone(&db.closed))?;
    db.register_backup(job.slot());
    Ok(job)
}

/// What a job holds between steps, shared with its [`CancelToken`] (and, for
/// a backup, with its database) so that cancellation and close release it
/// immediately rather than at the job's next step or drop. A step holds the
/// lock for its duration. Releasing never waits for it: if a step is running
/// (possibly on the releasing thread itself, from inside the caller's sink),
/// the flags are already set and the step releases on its way out.
pub(crate) type Slot<T> = Arc<Mutex<Option<T>>>;

/// Empty `slot` unless a step holds it (see [`Slot`]).
pub(crate) fn release_if_idle<T>(slot: &Mutex<Option<T>>) {
    let released = match slot.try_lock() {
        Ok(mut guard) => guard.take(),
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().take(),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    drop(released);
}

/// Locking a slot never fails: a poisoned slot still holds either the
/// resource or nothing, and releasing it is always safe.
pub(crate) fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cancels a job from any thread: the job stops before its next record, and
/// what it holds (a read transaction; a restore's destination and staging
/// files) is released now, not at its next step.
#[derive(Clone)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    release: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.flag.load(Ordering::SeqCst))
            .finish()
    }
}

impl CancelToken {
    /// A token that sets `flag` and then empties `slot` (if the job still
    /// exists).
    pub(crate) fn new<T: Send + 'static>(flag: &Arc<AtomicBool>, slot: &Slot<T>) -> Self {
        let weak = Arc::downgrade(slot);
        Self {
            flag: Arc::clone(flag),
            release: Arc::new(move || {
                if let Some(slot) = weak.upgrade() {
                    release_if_idle(&slot);
                }
            }),
        }
    }

    /// A token that sets `flag` and then runs `release`.
    pub(crate) fn with_release(
        flag: &Arc<AtomicBool>,
        release: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            flag: Arc::clone(flag),
            release,
        }
    }

    pub fn cancel(&self) {
        self.request();
        (self.release)();
    }

    /// Only the request, without the release (which can take a while): the
    /// job knows from here on that it was cancelled.
    pub(crate) fn request(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
}
