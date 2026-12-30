//! Steppable restore job.
//!
//! Two destinations:
//!
//! - [`RestoreJob::into_backend`]: an empty, unmigrated backend the caller
//!   supplies (in memory; later the browser's OPFS staging file). The job
//!   loads, validates and migrates it and returns a [`Database`].
//! - [`RestoreJob::to_path`] (native): a new database file. The job loads a
//!   staging file next to the destination, validates and migrates it, closes
//!   it, and publishes it without replacing anything ([`super::publish`]).
//!
//! The caller feeds the stream in fragments with [`RestoreJob::push`]; each
//! push is one step, bounded by the fragment's size plus the commits it
//! triggers. [`RestoreJob::finish`] completes the job. Dropping the job, or
//! any error, publishes nothing. For a path, it also removes every file the
//! job created. For a caller's backend, it closes the backend, which may
//! then hold partial data: its storage belongs to the caller, who must
//! discard it (the browser binding will own its OPFS staging file the same
//! way the native path owns its staging file).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::Database;
use crate::engine::StorageBackend;
use crate::error::TalaDbError;

use super::load::{self, BatchLimits, LoadState, StepSink};
use super::reader::{TdbsLimits, TdbsReader};
use super::writer::cancelled_error;
use super::{CancelToken, Slot, lock};

/// Options for a restore.
#[derive(Clone, Default)]
pub struct RestoreOptions {
    pub limits: TdbsLimits,
    pub batch: BatchLimits,
    /// redb page cache for a native staging file. `None`: 32 MiB.
    pub staging_cache_bytes: Option<usize>,
    /// Encrypt the new database under this passphrase, with a fresh salt.
    /// `None`: a plaintext destination. Zeroized on drop (best effort: copies
    /// the caller made before handing it over are the caller's).
    pub destination_passphrase: Option<zeroize::Zeroizing<String>>,
    /// Native files only: called on each staging file of a restore to a path
    /// (the database, then an encrypted destination's salt) right after it is
    /// created and before anything is written to it. An error aborts the
    /// restore, and its staging files are removed. Publication keeps the file
    /// itself (a hard link, or on Android a rename), so whatever this sets on
    /// the file also holds under the published name. Platform bindings use it
    /// for attributes that must hold before any data exists, such as iOS's
    /// exclusion from device backup. `None`: nothing is called.
    pub prepare_staging_file: Option<PrepareStagingFile>,
}

/// See [`RestoreOptions::prepare_staging_file`].
pub type PrepareStagingFile = fn(&std::path::Path) -> std::io::Result<()>;

impl std::fmt::Debug for RestoreOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestoreOptions")
            .field("limits", &self.limits)
            .field("batch", &self.batch)
            .field("staging_cache_bytes", &self.staging_cache_bytes)
            .field(
                "destination_passphrase",
                &self.destination_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "prepare_staging_file",
                &self.prepare_staging_file.map(|_| "<fn>"),
            )
            .finish()
    }
}

/// The staging redb cache when none is given. Large enough that B-tree
/// interior pages stay cached during an append-ordered load, small next to
/// redb's 1 GiB default.
pub const DEFAULT_STAGING_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreProgress {
    pub bytes_read: u64,
    pub tables: u64,
    pub entries: u64,
}

enum Target {
    Backend,
    #[cfg(not(target_arch = "wasm32"))]
    Path(Box<super::publish::Staging>),
}

/// What a restore holds between steps: the destination backend and, for a
/// path, its staging files. Shared with the job's [`CancelToken`], so a
/// cancel from any thread releases it at once.
struct Resources {
    /// `None` once handed over (the restored database owns it) or closed.
    backend: Option<Arc<dyn StorageBackend>>,
    target: Option<Target>,
}

impl Drop for Resources {
    /// Released before completion: close the destination first (it holds the
    /// staging file open), then let the staging set remove its files.
    fn drop(&mut self) {
        if let Some(backend) = self.backend.take() {
            let _ = backend.close();
        }
        self.target = None;
    }
}

/// A restore in progress.
pub struct RestoreJob {
    resources: Slot<Resources>,
    reader: TdbsReader,
    state: LoadState,
    batch: BatchLimits,
    cancel: Arc<AtomicBool>,
    failed: bool,
}

/// The result of a finished restore.
pub enum Restored {
    /// [`RestoreJob::into_backend`]: the restored database.
    Database(Database),
    /// [`RestoreJob::to_path`]: published; the paths are staging names that
    /// could not be removed afterwards (second names for the published files,
    /// safe to delete).
    #[cfg(not(target_arch = "wasm32"))]
    Published { leftovers: Vec<std::path::PathBuf> },
}

impl RestoreJob {
    /// Restore into `backend`, which must be empty and unmigrated.
    pub fn into_backend(
        backend: Box<dyn StorageBackend>,
        options: &RestoreOptions,
    ) -> Result<Self, TalaDbError> {
        let backend: Arc<dyn StorageBackend> = Arc::from(backend);
        load::require_empty(backend.as_ref())?;
        backend.set_durability(true);
        Ok(Self::new(backend, Target::Backend, options))
    }

    /// Restore into a new database file at `dest`. Refuses if `dest` or its
    /// salt sidecar exists. (The crate itself restores through
    /// `to_path_recorded`; this entry point is for tests and benchmarks.)
    #[cfg(all(not(target_arch = "wasm32"), any(test, feature = "backup-internals")))]
    pub fn to_path(dest: &std::path::Path, options: &RestoreOptions) -> Result<Self, TalaDbError> {
        Self::to_path_recorded(dest, options, None)
    }

    /// Restore into a new database file at `dest`, recording every name it
    /// creates in `record` (see [`super::publish::CreatedNames`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn to_path_recorded(
        dest: &std::path::Path,
        options: &RestoreOptions,
        record: Option<Arc<super::publish::CreatedNames>>,
    ) -> Result<Self, TalaDbError> {
        use super::publish::Staging;
        use crate::engine::RedbBackend;

        let salt = match &options.destination_passphrase {
            None => None,
            Some(p) if p.is_empty() => {
                return Err(TalaDbError::Config(
                    "encryption passphrase must not be empty".into(),
                ));
            }
            Some(_) => {
                let mut salt = [0u8; 16];
                getrandom::fill(&mut salt).map_err(|e| TalaDbError::Encryption(e.to_string()))?;
                Some(salt)
            }
        };
        let (staging, file) = Staging::create(
            dest,
            salt.as_ref().map(<[u8; 16]>::as_slice),
            options.prepare_staging_file,
            record,
        )?;
        let cache = options
            .staging_cache_bytes
            .unwrap_or(DEFAULT_STAGING_CACHE_BYTES);
        // On any error from here, dropping `staging` removes its files.
        let raw: Arc<dyn StorageBackend> = Arc::new(RedbBackend::create_staging(file, cache)?);
        let backend: Arc<dyn StorageBackend> = match (&options.destination_passphrase, salt) {
            (Some(passphrase), Some(salt)) => encrypted(raw, passphrase, &salt)?,
            _ => raw,
        };
        backend.set_durability(true);
        Ok(Self::new(backend, Target::Path(Box::new(staging)), options))
    }

    fn new(backend: Arc<dyn StorageBackend>, target: Target, options: &RestoreOptions) -> Self {
        Self {
            resources: Arc::new(Mutex::new(Some(Resources {
                backend: Some(backend),
                target: Some(target),
            }))),
            reader: TdbsReader::new(options.limits),
            state: LoadState::default(),
            batch: options.batch,
            cancel: load::new_cancel(),
            failed: false,
        }
    }

    pub fn cancel_token(&self) -> CancelToken {
        CancelToken::new(&self.cancel, &self.resources)
    }

    #[cfg(any(test, feature = "backup-internals"))]
    pub fn progress(&self) -> RestoreProgress {
        RestoreProgress {
            bytes_read: self.reader.bytes_read(),
            tables: self.state.tables.len() as u64,
            entries: self.state.entries,
        }
    }

    /// Whether the job still holds its destination (tests and diagnostics).
    pub fn holds_resources(&self) -> bool {
        lock(&self.resources).is_some()
    }

    /// Where a native staging file is (tests and diagnostics).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn staging_path(&self) -> Option<std::path::PathBuf> {
        match lock(&self.resources)
            .as_ref()
            .and_then(|r| r.target.as_ref())
        {
            Some(Target::Path(s)) => Some(s.staging_db_path().to_path_buf()),
            _ => None,
        }
    }

    /// From now on, fail like a killed process: no rollback, no clean-up.
    /// Tests only (crash-state tests).
    #[cfg(test)]
    pub(crate) fn abandon_on_failure(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(Target::Path(staging)) = lock(&self.resources)
            .as_mut()
            .and_then(|r| r.target.as_mut())
        {
            staging.abandon();
        }
    }

    /// Cancel: release the destination and remove everything created.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.abort();
    }

    /// End the job with nothing published (see [`Resources`]'s drop).
    fn abort(&mut self) {
        self.failed = true;
        let released = lock(&self.resources).take();
        drop(released);
    }

    fn check_live(&self) -> Result<(), TalaDbError> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        if self.failed {
            return Err(TalaDbError::InvalidOperation(
                "restore job has already ended".into(),
            ));
        }
        Ok(())
    }

    #[cfg(any(test, feature = "backup-internals"))]
    /// One step: parse `fragment` and write every complete record in it.
    pub fn push(&mut self, fragment: &[u8]) -> Result<RestoreProgress, TalaDbError> {
        let result = self.check_live().and_then(|()| self.push_inner(fragment));
        match result {
            // Cancelled during the step after its last check: the token could
            // not release a held slot, so release here.
            Ok(()) if self.cancel.load(Ordering::SeqCst) => {
                self.abort();
                Err(cancelled_error())
            }
            Ok(()) => Ok(self.progress()),
            Err(e) => {
                self.abort();
                Err(e)
            }
        }
    }

    #[cfg(any(test, feature = "backup-internals"))]
    fn push_inner(&mut self, fragment: &[u8]) -> Result<(), TalaDbError> {
        self.load(fragment, false).map(|_| ())
    }

    /// One step of a `TDBS` stream that is followed by more data (the
    /// authenticated container's trailer): loads up to the stream's end and
    /// returns how many bytes of `fragment` that took. An error ends the job,
    /// but its resources stay until it is dropped: the caller first decides
    /// whether a cancel came before the failure, and closing them takes time.
    pub(crate) fn push_partial(&mut self, fragment: &[u8]) -> Result<usize, TalaDbError> {
        let result = self.check_live().and_then(|()| self.load(fragment, true));
        match result {
            Ok(_) if self.cancel.load(Ordering::SeqCst) => {
                self.abort();
                Err(cancelled_error())
            }
            Ok(used) => Ok(used),
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }

    /// Whether the `TDBS` stream has ended.
    pub(crate) fn stream_done(&self) -> bool {
        self.reader.is_done()
    }

    /// Totals of the `TDBS` stream read so far.
    pub(crate) fn stream_totals(&self) -> (u32, u64, u64) {
        let tables = u32::try_from(self.state.tables.len()).unwrap_or(u32::MAX);
        (tables, self.state.entries, self.reader.bytes_read())
    }

    /// Require the loaded version record to equal `version` (the container
    /// manifest's storage schema) before migrations run.
    pub(crate) fn expect_schema(&mut self, version: u32) {
        self.state.expected_version = Some(version);
    }

    fn load(&mut self, fragment: &[u8], partial: bool) -> Result<usize, TalaDbError> {
        // Held for the step: a cancel token waits for the current record.
        let slot = Arc::clone(&self.resources);
        let guard = lock(&slot);
        let backend = guard
            .as_ref()
            .and_then(|r| r.backend.as_ref())
            .ok_or_else(cancelled_error)?;
        let mut sink = StepSink::new(backend.as_ref(), &mut self.state, self.batch, &self.cancel);
        let used = if partial {
            self.reader.push_partial(fragment, &mut sink)?
        } else {
            self.reader.push(fragment, &mut sink)?;
            fragment.len()
        };
        sink.commit()?;
        Ok(used)
    }

    /// Complete the restore: the stream must have ended exactly; then
    /// validation, migration, a durable flush and, for a path, close and
    /// publication. A cancel during validation or migration is honoured
    /// before publication; one that arrives after publication has begun
    /// does not undo it.
    #[cfg(any(test, feature = "backup-internals"))]
    pub fn finish(mut self) -> Result<Restored, TalaDbError> {
        let result = self.complete();
        if result.is_err() {
            self.abort();
        }
        result
    }

    /// Complete the restore, as `finish` documents, except that after an error
    /// the resources stay until the job is dropped (see
    /// [`push_partial`](Self::push_partial)).
    pub(crate) fn complete(&mut self) -> Result<Restored, TalaDbError> {
        let result = self.check_live().and_then(|()| self.finish_inner());
        self.failed |= result.is_err();
        result
    }

    fn finish_inner(&mut self) -> Result<Restored, TalaDbError> {
        self.reader.finish()?;
        let slot = Arc::clone(&self.resources);
        let mut guard = lock(&slot);
        let res = guard.as_mut().ok_or_else(cancelled_error)?;
        let backend = res.backend.clone().ok_or_else(cancelled_error)?;
        load::validate_and_migrate(&backend, &self.state)?;
        backend.set_durability(false);
        // Last point at which a cancel is honoured: publication, once begun,
        // runs to its end (a token cannot release the slot meanwhile; it only
        // sets the flag, which is checked here).
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        match res.target.as_mut() {
            Some(Target::Backend) => {
                // Hand the backend over: `Resources` must not close it now.
                res.backend = None;
                res.target = None;
                drop(guard);
                // `from_backend` runs the (now no-op) migration chain and
                // builds the handle around the restored backend.
                Ok(Restored::Database(Database::from_backend(backend)?))
            }
            #[cfg(not(target_arch = "wasm32"))]
            Some(Target::Path(staging)) => {
                fault(FaultPoint::Close)?;
                // Close before publishing: the data is durable (flushed), the
                // file lock is released, and on Windows the file can be linked.
                res.backend = None;
                backend.close()?;
                drop(backend);
                staging.publish()?;
                let leftovers = staging.leftovers();
                Ok(Restored::Published { leftovers })
            }
            None => Err(cancelled_error()),
        }
    }
}

impl Drop for RestoreJob {
    /// Dropped before [`finish`](RestoreJob::finish) succeeded: nothing is
    /// published, and everything the job created is released.
    fn drop(&mut self) {
        self.abort();
    }
}

/// Derive the destination key from a fresh salt and wrap the staging backend,
/// without migrating it (the stream supplies the version record).
#[cfg(not(target_arch = "wasm32"))]
fn encrypted(
    raw: Arc<dyn StorageBackend>,
    passphrase: &str,
    salt: &[u8],
) -> Result<Arc<dyn StorageBackend>, TalaDbError> {
    #[cfg(feature = "encryption")]
    {
        let key =
            crate::crypto::derive_key(passphrase, salt, crate::crypto::MIN_PBKDF2_ITERATIONS)?;
        Ok(Arc::new(crate::crypto::EncryptedBackend::new(raw, key)))
    }
    #[cfg(not(feature = "encryption"))]
    {
        let _ = (raw, passphrase, salt);
        Err(TalaDbError::Encryption(
            "an encrypted restore destination needs the `encryption` feature".into(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Fault injection (tests only)
// ---------------------------------------------------------------------------

/// Points where a test can make a restore fail, or simulate a crash.
// The staging, link and salt points belong to native file publication, which
// wasm32 does not compile; they are never constructed there.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPoint {
    #[cfg(test)]
    ReadSource,
    CreateStaging,
    LinkProbe,
    WriteSalt,
    BeginWrite,
    Commit,
    Migrate,
    Flush,
    Close,
    LinkDatabase,
    #[cfg(windows)]
    HoldDatabase,
    SyncDirAfterDatabase,
    LinkSalt,
    SyncDir,
    RemoveStaging,
    Cleanup,
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn fault_io(_point: FaultPoint) -> std::io::Result<()> {
    Ok(())
}

/// A test's hook, called at each fault point on this thread. It may act
/// (create a competing file) and may return an error to inject.
#[cfg(test)]
pub(crate) type FaultHook = Box<dyn FnMut(FaultPoint) -> std::io::Result<()>>;

#[cfg(test)]
thread_local! {
    pub(crate) static FAULT_HOOK: std::cell::RefCell<Option<FaultHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn fault_io(point: FaultPoint) -> std::io::Result<()> {
    FAULT_HOOK.with(|h| match h.borrow_mut().as_mut() {
        Some(hook) => hook(point),
        None => Ok(()),
    })
}

pub(crate) fn fault(point: FaultPoint) -> Result<(), TalaDbError> {
    fault_io(point).map_err(|e| TalaDbError::Storage(format!("restore: {e}")))
}
