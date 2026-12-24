//! Encrypted backup artifacts as files (v0.14.0 M4-B, shared from M4-C).
//!
//! The file layer the native bindings share: the C FFI (React Native, Swift,
//! Kotlin) and the Node.js binding call these functions, so every native
//! platform writes, publishes, reads and removes artifacts the same way.
//! Moved here from the FFI's `backup_tools.rs` in M4-C, so that the Node.js
//! binding gains no second implementation. Only argument parsing, job tables
//! and result encoding stay in each binding. Two deliberate differences from
//! the FFI's version: where there is no directory sync (Windows) a backup
//! reports `directory_synced: false` (it reported `true`), and a source that
//! is not a regular file is refused before it is opened (a FIFO could block
//! the open). Owner-only permissions (`0o600`) apply on Unix only; on Windows
//! files inherit the directory's access rules.
//!
//! - A backup writes `<directory>/<backup id>.tdbk.partial`, created
//!   exclusively and owner-only. Only after the engine reports the final chunk
//!   written and the file is synced does it get the finished name
//!   `<backup id>.tdbk`, by [`no_replace::publish`] (a hard link, or a
//!   no-replace rename on Android). That name is refused, never replaced, if
//!   it exists. A failed or cancelled backup removes its own partial file, and
//!   only while that name still holds the file it created.
//! - A restore creates a new database `restored-<26 base32 chars>` (128
//!   random bits) in the given directory through
//!   [`SecureRestoreJob::to_path`]: staging, authentication and validation,
//!   then no-replace publication. There is no check-then-rename fallback.
//! - An operation that fails or is cancelled reports a temporary file it
//!   could not remove (or could not confirm it removed) instead of its plain
//!   error: a `Storage` error whose message holds [`CLEANUP_FAILED_MARKER`]
//!   and names the files. It is checked only after the operation's engine
//!   job is gone and every cancel release has ended, so the answer is final.
//! - Backup and restore refuse at once, before key derivation or any file,
//!   where the platform cannot publish ([`no_replace::check_supported`]).
//! - [`remove_artifact`] deletes only a regular file named `*.tdbk` or
//!   `*.tdbk.partial` whose content is a TDBK artifact or the beginning of one.
//!
//! Paths are the caller's: this module does not resolve relative paths or
//! decide which directories are allowed. [`check_path`] refuses the
//! accidents both bindings refuse (a relative path, a `..` component).

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use zeroize::Zeroizing;

use super::container::{BackupKey, MAGIC};
use super::no_replace;
use super::publish::{CreatedNames, Leftover, remains};
use super::secure::{
    self, BackupManifest, BackupOptions, SecureBackupInfo, SecureBackupJob, SecureBackupStep,
    SecureRestoreJob, SecureRestoreOptions, SecureVerifier, UnverifiedHeader, VerifiedBackup,
    VerifyOptions,
};
use super::{BackupProgress, CancelToken, Restored, StepBudget};
use crate::Database;
use crate::error::TalaDbError;

/// Bytes read from an artifact per push.
const READ_BLOCK: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a file operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileError {
    /// The engine refused or failed (authentication, limits, storage). Keeps
    /// the engine's error, and so its code.
    Engine(TalaDbError),
    /// A file-level refusal or failure. The message is for the caller; it
    /// never holds key material.
    File(String),
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine(e) => e.fmt(f),
            Self::File(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for FileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Engine(e) => Some(e),
            Self::File(_) => None,
        }
    }
}

impl From<TalaDbError> for FileError {
    fn from(e: TalaDbError) -> Self {
        Self::Engine(e)
    }
}

impl From<String> for FileError {
    fn from(m: String) -> Self {
        Self::File(m)
    }
}

impl From<&str> for FileError {
    fn from(m: &str) -> Self {
        Self::File(m.to_owned())
    }
}

fn io_err(what: &str, e: &io::Error) -> FileError {
    FileError::File(format!("backup {what}: {e}"))
}

/// The message of a job cancelled by [`FileJob::cancel`]: it was cancelled
/// before it ended, published nothing and left nothing behind. The TypeScript
/// clients turn exactly this error into an `AbortError` and pass every other
/// one on.
pub const CANCELLED_MESSAGE: &str = "backup job was cancelled";

/// Part of the message of an operation that failed (or was cancelled) and
/// then could not remove, or could not confirm it removed, its own temporary
/// files: a backup's `.tdbk.partial` file, or a restore's `.restoring-`
/// staging files. Such an error is a [`TalaDbError::Storage`] error (code
/// `Storage`), whatever the original failure was, and its message names the
/// files. A restore's staging file can hold the restored data, unencrypted
/// when the restore has no destination passphrase.
pub const CLEANUP_FAILED_MARKER: &str = "could not remove its temporary files";

/// The error for an operation that failed with `original` and left `left`
/// behind, or may have. `what` says what the files may hold. Names files only:
/// never key material or content.
fn cleanup_failed(original: &FileError, left: &[Leftover], what: &str) -> FileError {
    let files = left
        .iter()
        .map(|(path, unchecked)| match unchecked {
            None => path.display().to_string(),
            Some(e) => format!("{} (may remain: {e})", path.display()),
        })
        .collect::<Vec<_>>()
        .join(", ");
    FileError::Engine(TalaDbError::Storage(format!(
        "{original}, but it {CLEANUP_FAILED_MARKER} ({files}). {what} Delete them; \
         no published file was affected"
    )))
}

/// The outcome of an operation that ended with `result`, and what it left
/// behind. Called once the operation's engine job is dropped and every release
/// a cancel started has ended ([`Settled`]), so nothing is still removing
/// files: a name that exists now stays.
///
/// `cancelled` says that a cancel was requested before the operation failed
/// and that it published nothing. With nothing left behind either, the
/// cancellation is the outcome, whatever error the operation stopped with: a
/// caller that cancels and then closes the database or deletes the directory
/// makes the operation fail in many ways, and cancelled it. A cancel that comes
/// later does not change an outcome.
fn check_cleanup<T>(
    result: Result<T, FileError>,
    cancelled: bool,
    left: impl FnOnce() -> Vec<Leftover>,
    what: &str,
) -> Result<T, FileError> {
    result.map_err(|e| {
        let left = left();
        if !left.is_empty() {
            cleanup_failed(&e, &left, what)
        } else if cancelled {
            CANCELLED_MESSAGE.into()
        } else {
            e
        }
    })
}

// ---------------------------------------------------------------------------
// Job state: progress and cancellation
// ---------------------------------------------------------------------------

/// Which operation a [`FileJob`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Backup,
    Verify,
    Restore,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Verify => "verify",
            Self::Restore => "restore",
        }
    }
}

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    token: Option<CancelToken>,
}

/// One running operation's progress counters and cancellation. A binding
/// creates one per operation, shares it (in an `Arc`) with whoever reports
/// progress or cancels, and passes it to the operation. It holds counters and
/// a cancel token, nothing else.
pub struct FileJob {
    stage: Stage,
    bytes: AtomicU64,
    /// `u64::MAX` while unknown.
    total_bytes: AtomicU64,
    tables_done: AtomicU64,
    tables_total: AtomicU64,
    entries_done: AtomicU64,
    cancel: Mutex<CancelState>,
    /// See [`FileJob::stopped_by_cancel`].
    stopped_by_cancel: OnceLock<bool>,
    /// Token releases still running on a `taladb-cancel` thread. Each
    /// operation waits for them before it returns ([`Settled`]), so a result
    /// is never reported while a cancelled restore's staging is still being
    /// removed.
    releases: Arc<Releases>,
}

/// A count of running releases and a condition to wait for none. Lock
/// order: `running` is taken inside [`FileJob`]'s `cancel` lock, never the
/// reverse.
#[derive(Default)]
struct Releases {
    running: Mutex<usize>,
    none: Condvar,
}

impl Releases {
    fn begin(&self) {
        *lock(&self.running) += 1;
    }

    fn end(&self) {
        let mut n = lock(&self.running);
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.none.notify_all();
        }
    }

    fn wait(&self) {
        let mut n = lock(&self.running);
        while *n > 0 {
            n = self.none.wait(n).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Ends one counted release when dropped, so a release that panics still
/// ends and the operation waiting in [`Settled`] still returns.
struct EndRelease(Arc<Releases>);

impl Drop for EndRelease {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Held for the whole of an operation, and dropped last: the operation
/// returns (and its binding reports a result) only once every release a
/// cancel started has finished. A release never waits for the operation's
/// thread (it only takes what that thread does not hold), so this cannot
/// deadlock.
struct Settled<'a>(&'a FileJob);

impl Drop for Settled<'_> {
    fn drop(&mut self) {
        self.0.releases.wait();
    }
}

/// A snapshot of a [`FileJob`]'s counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileJobProgress {
    pub stage: Stage,
    /// Artifact bytes written (backup) or read (verify, restore) so far.
    pub bytes: u64,
    /// Artifact size, when known (verify, restore).
    pub total_bytes: Option<u64>,
    pub tables_done: u64,
    pub tables_total: u64,
    pub entries_done: u64,
    pub cancel_requested: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded value is a flag and an optional token, each updated by a
    // single assignment: a panic elsewhere cannot leave it half-written, so a
    // poisoned lock still holds a usable value.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FileJob {
    pub fn new(stage: Stage) -> Self {
        Self {
            stage,
            bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(u64::MAX),
            tables_done: AtomicU64::new(0),
            tables_total: AtomicU64::new(0),
            entries_done: AtomicU64::new(0),
            cancel: Mutex::new(CancelState::default()),
            stopped_by_cancel: OnceLock::new(),
            releases: Arc::default(),
        }
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    pub fn is_cancelled(&self) -> bool {
        lock(&self.cancel).cancelled
    }

    /// Whether a cancel was requested before the operation failed. Decided
    /// once, by the first call.
    fn stopped_by_cancel(&self) -> bool {
        *self.stopped_by_cancel.get_or_init(|| self.is_cancelled())
    }

    /// Decide that for `result` now, if it failed. For a failure followed by a
    /// clean-up that can take long: a cancel during it does not replace the
    /// failure. The others are decided as the operation returns.
    fn decided<T>(&self, result: Result<T, FileError>) -> Result<T, FileError> {
        if result.is_err() {
            self.stopped_by_cancel();
        }
        result
    }

    /// An error of a backup or restore engine job, which decides this itself:
    /// it cleans up before it returns, and its error is the cancellation
    /// exactly when a cancel came before the failure.
    fn engine_error(&self, e: TalaDbError) -> TalaDbError {
        self.stopped_by_cancel.get_or_init(
            || matches!(&e, TalaDbError::InvalidOperation(m) if m == CANCELLED_MESSAGE),
        );
        e
    }

    /// Request cancellation. The operation stops at its next check; a
    /// token already attached runs now, on a thread of its own when one can
    /// be started (it releases a read transaction or restore staging, which
    /// can close a redb file: a final write and sync), so a cancel from an
    /// event-loop thread does not wait for that. Idempotent.
    ///
    /// Key derivation (PBKDF2 for a passphrase) cannot be interrupted: a
    /// cancel during it takes effect as soon as it ends, before any snapshot
    /// is read or any file is written.
    pub fn cancel(&self) {
        let token = {
            let mut state = lock(&self.cancel);
            // Only the first cancel releases. A later one could release
            // nothing more (a release that found the resources busy leaves
            // them to the operation, which releases them as it stops), and
            // starting one per call would let a caller that cancels in a loop
            // keep the operation waiting in `Settled` for as long as it loops.
            if state.cancelled {
                return;
            }
            state.cancelled = true;
            // Counted in the same critical section that finds the token, and
            // before the thread starts: an operation that ends meanwhile still
            // waits for this release.
            if let Some(t) = &state.token {
                self.releases.begin();
                // The engine job knows of the cancel before this returns, not
                // only once the release's thread runs.
                t.request();
            }
            state.token.clone()
        };
        if let Some(t) = token {
            let spare = t.clone();
            let releases = Arc::clone(&self.releases);
            // The guard is made inside the thread: when no thread starts, the
            // closure is dropped without ending the release, which then runs
            // here and ends only once it has.
            if std::thread::Builder::new()
                .name("taladb-cancel".into())
                .spawn(move || {
                    let _end = EndRelease(releases);
                    spare.cancel();
                })
                .is_err()
            {
                let _end = EndRelease(Arc::clone(&self.releases));
                t.cancel();
            }
        }
    }

    /// Attach the engine job's token. Under the same lock as `cancel`, so a
    /// cancel either finds the token or is seen here: none is lost between
    /// the two. Returns `Err` when a cancel came first (the token has then
    /// been run).
    fn attach(&self, token: CancelToken) -> Result<(), FileError> {
        let cancelled = {
            let mut state = lock(&self.cancel);
            if !state.cancelled {
                state.token = Some(token.clone());
            }
            state.cancelled
        };
        if cancelled {
            token.cancel();
            return Err(CANCELLED_MESSAGE.into());
        }
        Ok(())
    }

    pub fn progress(&self) -> FileJobProgress {
        let total = self.total_bytes.load(Ordering::Relaxed);
        FileJobProgress {
            stage: self.stage,
            bytes: self.bytes.load(Ordering::Relaxed),
            total_bytes: (total != u64::MAX).then_some(total),
            tables_done: self.tables_done.load(Ordering::Relaxed),
            tables_total: self.tables_total.load(Ordering::Relaxed),
            entries_done: self.entries_done.load(Ordering::Relaxed),
            cancel_requested: self.is_cancelled(),
        }
    }

    fn store_progress(&self, p: BackupProgress) {
        self.tables_done.store(p.tables_done, Ordering::Relaxed);
        self.tables_total.store(p.tables_total, Ordering::Relaxed);
        self.entries_done.store(p.entries_done, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Paths and file helpers
// ---------------------------------------------------------------------------

/// Refuse a relative path or one with a `..` component. The caller is the
/// application itself (the same process); this refuses accidents, such as a
/// path resolved against an unknown working directory, not an adversary.
/// `name` names the argument in the message.
pub fn check_path(path: &Path, name: &str) -> Result<(), FileError> {
    if path.as_os_str().is_empty() {
        return Err(format!("{name} must be a nonempty path").into());
    }
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{name} must be an absolute path without '..'").into());
    }
    Ok(())
}

/// Refuse at once, before key derivation, a snapshot or any file, where this
/// platform cannot publish without risking a replacement (Android below API
/// 30). Verify and inspect publish nothing and are not restricted.
fn require_publication(what: &str) -> Result<(), FileError> {
    no_replace::check_supported()
        .map_err(|e| FileError::File(format!("{what} refused: {e}; nothing was created")))
}

fn require_directory(dir: &Path) -> Result<(), FileError> {
    match std::fs::metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err("backup directory is not a directory".into()),
        Err(e) => Err(io_err("directory", &e)),
    }
}

fn open_source(source: &Path) -> Result<(File, u64), FileError> {
    // Checked before opening too: opening a FIFO or some devices blocks until
    // a writer appears, which no cancel could interrupt.
    if !std::fs::metadata(source)
        .map_err(|e| io_err("source", &e))?
        .is_file()
    {
        return Err("backup source is not a regular file".into());
    }
    let file = File::open(source).map_err(|e| io_err("source", &e))?;
    let meta = file.metadata().map_err(|e| io_err("source", &e))?;
    if !meta.is_file() {
        return Err("backup source is not a regular file".into());
    }
    Ok((file, meta.len()))
}

fn read_some(input: &mut File, buf: &mut [u8]) -> Result<usize, FileError> {
    loop {
        match input.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_err("source", &e)),
        }
    }
}

/// Make `dir`'s entries durable. A filesystem that cannot sync a directory
/// says so; the entry is then as durable as that filesystem makes it.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        match File::open(dir).and_then(|d| d.sync_all()) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::Unsupported
                        | io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(())
            }
            other => other,
        }
    }
    #[cfg(not(unix))]
    {
        // Windows has no portable directory sync; report it as not done.
        let _ = dir;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn file_id(meta: &std::fs::Metadata) -> FileId {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        // No stable file identity in std elsewhere: every file compares
        // equal. On Windows the open handle keeps the name the job's instead
        // (`no_replace::create_held`, `no_replace::open_held`).
        let _ = meta;
        FileId {}
    }
}

/// A name this job created, removed on drop unless kept, and only while it
/// still names the job's own file.
struct OwnedName {
    path: PathBuf,
    id: FileId,
    keep: bool,
}

impl OwnedName {
    fn remove(&self) -> io::Result<()> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(m) if m.file_type().is_file() && file_id(&m) == self.id => {
                match std::fs::remove_file(&self.path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    other => other,
                }
            }
            _ => Ok(()),
        }
    }
}

impl Drop for OwnedName {
    fn drop(&mut self) {
        if !self.keep {
            // Best effort on a failure path: the caller already has the error
            // that matters. A leftover `.tdbk.partial` is never returned as
            // an artifact.
            let _ = self.remove();
        }
    }
}

/// Counts the artifact bytes the job writes, and stores them for progress.
struct CountingFile<'a> {
    file: &'a mut File,
    job: &'a FileJob,
    n: u64,
}

impl Write for CountingFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.n = self.n.saturating_add(n as u64);
        self.job.bytes.store(self.n, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Lowercase hex, for backup ids.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    s
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// A completed, published backup artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupFile {
    /// `<directory>/<backup id>.tdbk`.
    pub path: PathBuf,
    pub name: String,
    pub directory: PathBuf,
    pub size: u64,
    pub backup_id: [u8; 16],
    pub tables: u32,
    pub entries: u64,
    pub payload_bytes: u64,
    /// Whether the directory entry was synced. `false` only means the name
    /// may not survive a power loss; the artifact itself was synced.
    pub directory_synced: bool,
}

/// Back up `db` (everything committed when the snapshot is taken, after key
/// derivation) into a new artifact in `directory`.
///
/// # Errors
/// Refused before anything is created where the platform cannot publish or
/// `directory` is not a directory; an engine error (key, limits, database
/// closed); an I/O error; [`CANCELLED_MESSAGE`] after [`FileJob::cancel`].
/// On every error the partial file is removed; when that fails (or cannot be
/// confirmed), the error is a `Storage` error naming the file (see
/// [`CLEANUP_FAILED_MARKER`]).
pub fn backup_to_directory(
    db: &Database,
    directory: &Path,
    key: BackupKey<'_>,
    options: &BackupOptions,
    budget: StepBudget,
    job: &FileJob,
) -> Result<BackupFile, FileError> {
    // Set once the partial file exists: (its path, its identity).
    let mut created = None;
    let (result, cancelled) = {
        let _settled = Settled(job);
        let result = backup_inner(db, directory, key, options, budget, job, &mut created);
        // Every error of a backup comes before its publication.
        (result, job.stopped_by_cancel())
    };
    check_cleanup(
        result,
        cancelled,
        || {
            created
                .and_then(|(path, id)| remains(path, |m| id.is_none_or(|id| file_id(m) == id)))
                .into_iter()
                .collect()
        },
        "It is an incomplete, encrypted backup artifact.",
    )
}

/// Write the whole artifact to `file` and sync it.
fn write_artifact(
    backup: &mut SecureBackupJob,
    file: &mut File,
    budget: StepBudget,
    job: &FileJob,
) -> Result<SecureBackupInfo, FileError> {
    let mut out = CountingFile { file, job, n: 0 };
    let info = loop {
        if job.is_cancelled() {
            backup.cancel();
            return Err(CANCELLED_MESSAGE.into());
        }
        let step = backup.step(&mut out, budget);
        match step.map_err(|e| job.engine_error(e))? {
            SecureBackupStep::Pending(p) => job.store_progress(p),
            SecureBackupStep::Finished(info) => break info,
        }
    };
    out.file.sync_all().map_err(|e| io_err("output", &e))?;
    Ok(info)
}

/// Give the finished file its final name, replacing nothing: a hard link (the
/// partial name stays as a second name), or on Android a no-replace rename
/// (the partial name is gone).
fn publish_artifact(partial: &Path, dest: &Path) -> Result<(), FileError> {
    no_replace::publish(partial, dest).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            FileError::File(format!(
                "backup artifact {} already exists; nothing was replaced",
                dest.display()
            ))
        } else {
            io_err("publication", &e)
        }
    })
}

fn backup_inner(
    db: &Database,
    directory: &Path,
    key: BackupKey<'_>,
    options: &BackupOptions,
    budget: StepBudget,
    job: &FileJob,
    created: &mut Option<(PathBuf, Option<FileId>)>,
) -> Result<BackupFile, FileError> {
    require_publication("backup")?;
    require_directory(directory)?;
    // Key derivation (PBKDF2 for a passphrase) runs here, on this thread,
    // before the snapshot is taken.
    let mut backup = secure::begin_secure_backup(db, key, options)?;
    job.attach(backup.cancel_token())?;

    let id = hex(&backup.backup_id());
    let partial_path = directory.join(format!("{id}.tdbk.partial"));
    let final_path = directory.join(format!("{id}.tdbk"));
    let file = no_replace::create_held(&partial_path).map_err(|e| io_err("output", &e))?;
    // Recorded before anything else can fail, without an identity until it
    // is known: any regular file under the name then counts as the job's.
    *created = Some((partial_path.clone(), None));
    let partial = match file.metadata() {
        Ok(m) => OwnedName {
            id: file_id(&m),
            path: partial_path,
            keep: false,
        },
        Err(e) => {
            // Created a moment ago; nothing else knows the name.
            drop(file);
            let _ = std::fs::remove_file(&partial_path);
            return Err(io_err("output", &e));
        }
    };
    *created = Some((partial.path.clone(), Some(partial.id)));
    // Declared after `partial`, so that on every return it is closed first: on
    // Windows the name cannot be removed (or replaced) while it is open.
    let mut file = file;
    // Refuse a location that cannot publish without risking a replacement
    // now, before the snapshot is read, not after the whole backup.
    no_replace::probe(&partial.path).map_err(|e| {
        if no_replace::is_unsupported(&e) {
            FileError::File(format!(
                "backup refused: this directory cannot give the finished file its name \
                 without risking replacing another ({e}); nothing was written"
            ))
        } else {
            io_err("output", &e)
        }
    })?;

    // Each failure is decided before `file` is closed and `partial` removed.
    let info = job.decided(write_artifact(&mut backup, &mut file, budget, job))?;
    // RB-M2-04: published only after `Finished` and a successful sync, and
    // while `file` still keeps the partial name this job's.
    job.decided(publish_artifact(&partial.path, &final_path))?;
    drop(file);
    // From here the artifact is complete under its final name. The partial
    // name is a second name for the same file; its removal cannot affect it.
    drop(partial);
    // The artifact is complete and published; a failed directory sync only
    // means its name may not survive a power loss. Returned, not an error, so
    // the caller does not lose track of a valid artifact.
    let directory_synced = sync_dir(directory).is_ok();
    job.tables_done
        .store(u64::from(info.tables), Ordering::Relaxed);
    job.tables_total
        .store(u64::from(info.tables), Ordering::Relaxed);
    job.entries_done.store(info.entries, Ordering::Relaxed);
    Ok(BackupFile {
        path: final_path,
        name: format!("{id}.tdbk"),
        directory: directory.to_path_buf(),
        size: info.artifact_bytes,
        backup_id: info.backup_id,
        tables: info.tables,
        entries: info.entries,
        payload_bytes: info.tdbs_bytes,
        directory_synced,
    })
}

/// Authenticate the artifact at `source` completely and check its structure,
/// writing nothing.
///
/// # Errors
/// An engine error (wrong key, tampering, truncation, limits), an I/O error,
/// or [`CANCELLED_MESSAGE`].
pub fn verify_file(
    source: &Path,
    key: BackupKey<'_>,
    options: &VerifyOptions,
    job: &FileJob,
) -> Result<VerifiedBackup, FileError> {
    let (result, cancelled) = {
        let _settled = Settled(job);
        let result = verify_inner(source, key, options, job);
        (result, job.stopped_by_cancel())
    };
    check_cleanup(result, cancelled, Vec::new, "")
}

fn verify_inner(
    source: &Path,
    key: BackupKey<'_>,
    options: &VerifyOptions,
    job: &FileJob,
) -> Result<VerifiedBackup, FileError> {
    let (mut input, total) = open_source(source)?;
    job.total_bytes.store(total, Ordering::Relaxed);
    let mut verifier = SecureVerifier::new(key, options)?;
    job.attach(verifier.cancel_token())?;
    let mut buf = Zeroizing::new(vec![0u8; READ_BLOCK]);
    let mut read = 0u64;
    loop {
        if job.is_cancelled() {
            return Err(CANCELLED_MESSAGE.into());
        }
        let n = read_some(&mut input, &mut buf)?;
        if n == 0 {
            break;
        }
        verifier.push(buf.get(..n).unwrap_or_default())?;
        read = read.saturating_add(n as u64);
        job.bytes.store(read, Ordering::Relaxed);
    }
    Ok(verifier.finish()?)
}

/// `restored-` and 26 lowercase Crockford base32 characters carrying 128
/// bits from the operating system's CSPRNG: the browser binding's format.
///
/// # Errors
/// When the operating system's random source fails.
pub fn restored_name() -> Result<String, FileError> {
    const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| FileError::File(format!("restore name: {e}")))?;
    let v = u128::from_be_bytes(bytes);
    let mut name = String::with_capacity(35);
    name.push_str("restored-");
    for i in (0..26u32).rev() {
        let digit = (v >> (5 * i)) & 31;
        // `digit` < 32 by the mask.
        let c = CROCKFORD
            .get(usize::try_from(digit).unwrap_or_default())
            .copied()
            .unwrap_or(b'0');
        name.push(char::from(c));
    }
    Ok(name)
}

/// A database restored and published by [`restore_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredFile {
    /// `restored-…`, the new database's file name.
    pub name: String,
    pub path: PathBuf,
    pub manifest: BackupManifest,
    /// Staging names that could not be removed after publication: second
    /// names for the published files, safe to delete. Usually empty.
    pub leftovers: Vec<PathBuf>,
}

/// Restore the artifact at `source` into a new database in `directory`. The
/// name is generated (see [`restored_name`]); an existing database or salt
/// is never replaced.
///
/// # Errors
/// Refused before anything is created where the platform cannot publish;
/// an engine error (wrong key, tampering, truncation, limits, refused
/// destination); an I/O error; [`CANCELLED_MESSAGE`]. Nothing is then
/// published and the job's own staging files are removed; when that fails
/// (or cannot be confirmed), the error is a `Storage` error naming them (see
/// [`CLEANUP_FAILED_MARKER`]). The one exception is a failure to sync the
/// directory after publication: its error says that the database was published.
pub fn restore_file(
    source: &Path,
    directory: &Path,
    key: BackupKey<'_>,
    options: &SecureRestoreOptions,
    job: &FileJob,
) -> Result<RestoredFile, FileError> {
    // The record of every name the restore creates, once it can create any.
    let mut created: Option<Arc<CreatedNames>> = None;
    let (result, cancelled) = {
        let _settled = Settled(job);
        let result = restore_inner(source, directory, key, options, job, &mut created);
        let published = created.as_ref().is_some_and(|c| c.published());
        (result, job.stopped_by_cancel() && !published)
    };
    check_cleanup(
        result,
        cancelled,
        || match created {
            // Published: its names are the caller's database now (the error
            // says so), and staging names are second names for it.
            Some(c) if c.published() => Vec::new(),
            Some(c) => c.remaining(),
            None => Vec::new(),
        },
        "A restore's staging files can hold the restored data, unencrypted unless the \
         restore had a destination passphrase. A `restored-…` name without \
         `.restoring-` is a database that could not be unpublished: it has no salt, so it \
         cannot be opened (unless another program created that file: then keep it).",
    )
}

/// Read the whole of `input` into `restore`.
fn feed(restore: &mut SecureRestoreJob, input: &mut File, job: &FileJob) -> Result<(), FileError> {
    let mut buf = Zeroizing::new(vec![0u8; READ_BLOCK]);
    let mut read = 0u64;
    loop {
        if job.is_cancelled() {
            restore.cancel();
            return Err(CANCELLED_MESSAGE.into());
        }
        #[cfg(test)]
        super::restore::fault_io(super::restore::FaultPoint::ReadSource)
            .map_err(|e| io_err("source", &e))?;
        let n = read_some(input, &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        restore
            .push(buf.get(..n).unwrap_or_default())
            .map_err(|e| job.engine_error(e))?;
        read = read.saturating_add(n as u64);
        job.bytes.store(read, Ordering::Relaxed);
    }
}

fn restore_inner(
    source: &Path,
    directory: &Path,
    key: BackupKey<'_>,
    options: &SecureRestoreOptions,
    job: &FileJob,
    created: &mut Option<Arc<CreatedNames>>,
) -> Result<RestoredFile, FileError> {
    require_publication("restore")?;
    require_directory(directory)?;
    let (mut input, total) = open_source(source)?;
    job.total_bytes.store(total, Ordering::Relaxed);
    let name = restored_name()?;
    let dest = directory.join(&name);
    // Refuses at once if the name or its salt exists; publication refuses
    // again, atomically.
    let mut restore = SecureRestoreJob::to_path(&dest, key, options)?;
    // Staging is created later, on a push, and recorded as it is.
    *created = Some(restore.created_names());
    job.attach(restore.cancel_token())?;
    // A failure is decided before `restore` is dropped.
    job.decided(feed(&mut restore, &mut input, job))?;
    let (manifest, restored) = restore.finish().map_err(|e| job.engine_error(e))?;
    let leftovers = match restored {
        Restored::Published { leftovers } => leftovers,
        Restored::Database(_) => Vec::new(),
    };
    Ok(RestoredFile {
        name,
        path: dest,
        manifest,
        leftovers,
    })
}

/// Read the artifact's outer header only. **Unauthenticated.**
///
/// # Errors
/// An I/O error, or a header the engine does not recognise.
pub fn inspect_file(source: &Path) -> Result<UnverifiedHeader, FileError> {
    let (mut input, _) = open_source(source)?;
    Ok(secure::inspect_backup(&mut input)?)
}

/// Delete one artifact file: a regular file named `*.tdbk` or `*.tdbk.partial`
/// whose content is a TDBK artifact or the beginning of one. It must start
/// with the `TDBK` signature, or be shorter than it and match as far as it
/// goes (an empty partial file or download). A file with the name but other
/// content is refused, so an unrelated file that happens to be named `.tdbk`,
/// a database or a salt cannot be removed through this. A symbolic link is
/// refused, not followed. The file is checked to be the one that was read
/// immediately before it is unlinked (on Windows, where `std` has no file
/// identity, only to be a regular file; no other process can replace it while
/// it is read). Returns `false` if it was already gone.
///
/// # Errors
/// Any other name, kind or content; an I/O error.
pub fn remove_artifact(path: &Path) -> Result<bool, FileError> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("artifact path has no file name")?;
    if !(name.ends_with(".tdbk") || name.ends_with(".tdbk.partial")) {
        return Err("only a backup artifact (*.tdbk or *.tdbk.partial) can be removed".into());
    }
    let named = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_err("remove", &e)),
        Ok(m) if !m.file_type().is_file() => {
            return Err("backup artifact is not a regular file".into());
        }
        Ok(m) => file_id(&m),
    };
    let mut file = match no_replace::open_held(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_err("remove", &e)),
        Ok(f) => f,
    };
    let opened = file.metadata().map_err(|e| io_err("remove", &e))?;
    if !opened.is_file() || file_id(&opened) != named {
        return Err(
            "backup artifact changed while it was being removed; nothing was removed".into(),
        );
    }
    let mut head = [0u8; MAGIC.len()];
    let mut got = 0;
    while got < head.len() {
        match file.read(head.get_mut(got..).unwrap_or_default()) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_err("remove", &e)),
        }
    }
    drop(file);
    if head.get(..got) != MAGIC.get(..got) {
        return Err(
            "not a backup artifact (it does not start with the TDBK signature); nothing was removed"
                .into(),
        );
    }
    // Still the file that was read: not replaced by another in between.
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() && file_id(&m) == named => {}
        Ok(_) => {
            return Err(
                "backup artifact changed while it was being removed; nothing was removed".into(),
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_err("remove", &e)),
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_err("remove", &e)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::backup::container::Kdf;

    #[test]
    fn restored_names_match_the_browser_format() {
        let a = restored_name().unwrap();
        let b = restored_name().unwrap();
        assert_ne!(a, b);
        let suffix = a.strip_prefix("restored-").unwrap();
        assert_eq!(suffix.len(), 26);
        assert!(
            suffix
                .bytes()
                .all(|c| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&c))
        );
    }

    #[test]
    fn hex_encodes_lowercase() {
        assert_eq!(hex(&[0, 1, 0xab, 0xff]), "0001abff");
    }

    #[test]
    fn a_cancel_before_attach_is_not_lost() {
        let job = FileJob::new(Stage::Verify);
        job.cancel();
        let key = [7u8; 32];
        let mut verifier =
            SecureVerifier::new(BackupKey::Raw(&key), &VerifyOptions::default()).unwrap();
        assert!(job.attach(verifier.cancel_token()).is_err());
        // The late token ran: the verifier is cancelled.
        assert!(verifier.push(b"TDBK").is_err());
        assert!(job.progress().cancel_requested);
    }

    /// A cancel releases the engine job's resources (a restore's staging) on
    /// a thread of its own. The operation must not return before that
    /// release ends, or its caller sees the result while staging files
    /// still exist.
    #[test]
    fn an_operation_returns_only_after_a_cancel_release_ends() {
        use std::sync::atomic::AtomicBool;
        let job = FileJob::new(Stage::Restore);
        let flag = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&released);
        let token = CancelToken::with_release(
            &flag,
            Arc::new(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                done.store(true, Ordering::SeqCst);
            }),
        );
        job.attach(token).unwrap();
        let settled = Settled(&job);
        job.cancel(); // returns at once; the release runs on its own thread
        assert!(!released.load(Ordering::SeqCst));
        drop(settled); // what every operation does last
        assert!(
            released.load(Ordering::SeqCst),
            "returned before the release ended"
        );
        drop(Settled(&job)); // nothing running: returns at once
    }

    /// A release that panics on its thread still ends: the operation
    /// returns instead of waiting for it forever (which would also keep the
    /// binding's job slot).
    #[test]
    fn an_operation_returns_when_a_cancel_release_panics() {
        use std::sync::atomic::AtomicBool;
        let job = Arc::new(FileJob::new(Stage::Restore));
        let flag = Arc::new(AtomicBool::new(false));
        let token = CancelToken::with_release(
            &flag,
            Arc::new(|| panic!("injected release panic (expected in this test)")),
        );
        job.attach(token).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let op = Arc::clone(&job);
        std::thread::spawn(move || {
            let settled = Settled(&op);
            op.cancel();
            drop(settled);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "the operation never returned after its release panicked"
        );
    }

    /// A caller that cancels in a loop until the job stops running must not
    /// keep it running: only the first cancel starts a release, so the
    /// operation's wait ends once that one has.
    #[test]
    fn repeated_cancels_do_not_keep_an_operation_waiting() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::{Duration, Instant};
        let job = Arc::new(FileJob::new(Stage::Restore));
        let flag = Arc::new(AtomicBool::new(false));
        let releases = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&releases);
        let token = CancelToken::with_release(
            &flag,
            Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
            }),
        );
        job.attach(token).unwrap();
        let returned = Arc::new(AtomicBool::new(false));
        let (canceller, stop) = (Arc::clone(&job), Arc::clone(&returned));
        // Cancels until the operation returns, or for 5 s at most.
        let looping = std::thread::spawn(move || {
            let t0 = Instant::now();
            while !stop.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
                canceller.cancel();
            }
        });
        while !job.is_cancelled() {
            std::thread::yield_now();
        }
        let t0 = Instant::now();
        drop(Settled(&job)); // what the operation does last
        let waited = t0.elapsed();
        returned.store(true, Ordering::SeqCst);
        looping.join().unwrap();
        assert!(
            waited < Duration::from_secs(2),
            "the operation waited {waited:?} while cancels kept coming"
        );
        assert_eq!(releases.load(Ordering::SeqCst), 1, "one release per job");
    }

    #[test]
    fn paths_must_be_absolute_without_parent_components() {
        assert!(check_path(Path::new(""), "source").is_err());
        assert!(check_path(Path::new("relative/x.tdbk"), "source").is_err());
        let abs = std::env::temp_dir();
        assert!(check_path(&abs, "directory").is_ok());
        assert!(check_path(&abs.join("..").join("x"), "directory").is_err());
    }

    #[test]
    fn backup_verify_inspect_restore_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("src.redb")).unwrap();
        let col = db.collection("notes").unwrap();
        col.insert(vec![("n".into(), crate::Value::Int(1))])
            .unwrap();
        let key = [9u8; 32];
        let job = FileJob::new(Stage::Backup);
        let out = backup_to_directory(
            &db,
            dir.path(),
            BackupKey::Raw(&key),
            &BackupOptions::default(),
            StepBudget::default(),
            &job,
        )
        .unwrap();
        assert!(out.path.exists());
        assert!(!dir.path().join(format!("{}.partial", out.name)).exists());
        assert_eq!(job.progress().bytes, out.size);

        let header = inspect_file(&out.path).unwrap();
        assert_eq!(header.backup_id, out.backup_id);
        assert_eq!(header.kdf, Kdf::RawKey);

        let v = verify_file(
            &out.path,
            BackupKey::Raw(&key),
            &VerifyOptions::default(),
            &FileJob::new(Stage::Verify),
        )
        .unwrap();
        assert_eq!(v.backup_id, out.backup_id);
        assert!(
            verify_file(
                &out.path,
                BackupKey::Raw(&[1u8; 32]),
                &VerifyOptions::default(),
                &FileJob::new(Stage::Verify),
            )
            .is_err()
        );

        let restored = restore_file(
            &out.path,
            dir.path(),
            BackupKey::Raw(&key),
            &SecureRestoreOptions::default(),
            &FileJob::new(Stage::Restore),
        )
        .unwrap();
        let back = Database::open(&restored.path).unwrap();
        assert_eq!(
            back.collection("notes")
                .unwrap()
                .count(crate::Filter::All)
                .unwrap(),
            1
        );

        // Not an artifact by name, or by content: refused.
        assert!(remove_artifact(&restored.path).is_err());
        let fake = dir.path().join("fake.tdbk");
        std::fs::write(&fake, b"not a backup").unwrap();
        assert!(remove_artifact(&fake).is_err());
        assert!(fake.exists());
        assert!(remove_artifact(&out.path).unwrap());
        assert!(!remove_artifact(&out.path).unwrap());
    }

    #[test]
    fn a_cancelled_backup_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("src.redb")).unwrap();
        let col = db.collection("c").unwrap();
        for i in 0..200 {
            col.insert(vec![("i".into(), crate::Value::Int(i))])
                .unwrap();
        }
        let out = tempfile::tempdir().unwrap();
        let job = FileJob::new(Stage::Backup);
        job.cancel();
        let e = backup_to_directory(
            &db,
            out.path(),
            BackupKey::Raw(&[3u8; 32]),
            &BackupOptions::default(),
            StepBudget::default(),
            &job,
        )
        .unwrap_err();
        assert_eq!(e.to_string(), CANCELLED_MESSAGE);
        assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);
    }

    // -----------------------------------------------------------------------
    // RB-M4CF-02: a temporary file that cannot be removed is reported.
    // -----------------------------------------------------------------------

    /// A database with `n` documents of about 100 bytes each.
    fn filled_db(dir: &Path, n: i64) -> Database {
        let db = Database::open(&dir.join("src.redb")).unwrap();
        let col = db.collection("c").unwrap();
        let text = "x".repeat(100);
        // One transaction: a durable commit per document is slow in debug.
        col.insert_many(
            (0..n)
                .map(|i| {
                    vec![
                        ("i".into(), crate::Value::Int(i)),
                        ("t".into(), crate::Value::Str(text.clone())),
                    ]
                })
                .collect(),
        )
        .unwrap();
        db
    }

    fn artifact(dir: &Path, n: i64, key: &[u8; 32]) -> PathBuf {
        let db = filled_db(dir, n);
        backup_to_directory(
            &db,
            dir,
            BackupKey::Raw(key),
            &BackupOptions::default(),
            StepBudget::default(),
            &FileJob::new(Stage::Backup),
        )
        .unwrap()
        .path
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    fn set_mode(dir: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Makes the staging file's directory read-only as soon as the file is
    /// created, so that removing it later fails (`EACCES`). Writing to the
    /// open file still works.
    #[cfg(unix)]
    fn lock_staging_dir(path: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500))
    }

    /// Whether a read-only directory really refuses changes here (not when
    /// the tests run as root).
    #[cfg(unix)]
    fn read_only_dirs_hold() -> bool {
        let dir = tempfile::tempdir().unwrap();
        set_mode(dir.path(), 0o500);
        let refused = File::create(dir.path().join("probe")).is_err();
        set_mode(dir.path(), 0o700);
        if !refused {
            eprintln!("skipped: read-only directories do not hold for this user (root?)");
        }
        refused
    }

    fn assert_cleanup_error(e: &FileError, says: &str, files: &[PathBuf]) {
        let FileError::Engine(engine) = e else {
            panic!("expected an engine Storage error, got {e}");
        };
        assert_eq!(engine.code(), "Storage", "{e}");
        let m = e.to_string();
        assert!(m.contains(says), "{m}");
        assert!(m.contains(CLEANUP_FAILED_MARKER), "{m}");
        assert!(!files.is_empty());
        // Whole list items: one path can be a prefix of another (a
        // destination and its staging name).
        for f in files {
            let f = f.display().to_string();
            assert!(
                m.contains(&format!("{f}, ")) || m.contains(&format!("{f})")),
                "{m} does not name {f}"
            );
        }
    }

    /// A restore that fails after its staging exists (a tampered final
    /// chunk), and whose staging cannot be removed, says so and names it.
    #[cfg(unix)]
    #[test]
    fn a_failed_restore_reports_staging_it_could_not_remove() {
        if !read_only_dirs_hold() {
            return;
        }
        let key = [5u8; 32];
        let src = tempfile::tempdir().unwrap();
        // Several chunks: the first (the manifest) authenticates and staging
        // is created before the tampered last one fails.
        let path = artifact(src.path(), 20_000, &key);
        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes.len() - 40;
        bytes[at] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();

        let dest = tempfile::tempdir().unwrap();
        let mut options = SecureRestoreOptions::default();
        options.restore.prepare_staging_file = Some(lock_staging_dir);
        let e = restore_file(
            &path,
            dest.path(),
            BackupKey::Raw(&key),
            &options,
            &FileJob::new(Stage::Restore),
        )
        .unwrap_err();
        set_mode(dest.path(), 0o700);
        let left = entries(dest.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].contains(".restoring-"), "{left:?}");
        assert_cleanup_error(&e, "", &[dest.path().join(&left[0])]);
        // The original failure is kept in the message.
        assert!(e.to_string().len() > CLEANUP_FAILED_MARKER.len() + 40);
    }

    /// Runs `restore`, cancelling `job` `times` times when the restore first
    /// writes to its staging database. The cancel comes from the restore's own
    /// thread (each still releases on `taladb-cancel`), with most of the
    /// artifact unread: from another thread it could arrive too late, after
    /// publication.
    fn cancelled_mid_restore<T>(
        job: &Arc<FileJob>,
        times: usize,
        restore: impl FnOnce() -> T,
    ) -> T {
        let canceller = Arc::clone(job);
        crate::backup::tests::with_hook(
            move |p| {
                if p == crate::backup::restore::FaultPoint::BeginWrite {
                    for _ in 0..times {
                        canceller.cancel();
                    }
                }
                Ok(())
            },
            restore,
        )
    }

    /// The same for a cancel arriving mid-stream, with repeated cancels: the error is the
    /// cancellation's, extended, never a plain cancellation.
    #[cfg(unix)]
    #[test]
    fn a_cancelled_restore_reports_staging_it_could_not_remove() {
        if !read_only_dirs_hold() {
            return;
        }
        let key = [6u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 20_000, &key);
        let dest = tempfile::tempdir().unwrap();
        let mut options = SecureRestoreOptions::default();
        options.restore.prepare_staging_file = Some(lock_staging_dir);
        let job = Arc::new(FileJob::new(Stage::Restore));
        let e = cancelled_mid_restore(&job, 3, || {
            restore_file(&path, dest.path(), BackupKey::Raw(&key), &options, &job)
        })
        .unwrap_err();
        set_mode(dest.path(), 0o700);
        let left = entries(dest.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].contains(".restoring-"), "{left:?}");
        assert_cleanup_error(
            &e,
            &format!("{CANCELLED_MESSAGE}, but it {CLEANUP_FAILED_MARKER}"),
            &[dest.path().join(&left[0])],
        );
    }

    /// A cancelled restore whose staging is removed keeps the plain
    /// cancellation error, and leaves nothing.
    #[test]
    fn a_cancelled_restore_with_removed_staging_reports_a_plain_cancel() {
        let key = [8u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 20_000, &key);
        let dest = tempfile::tempdir().unwrap();
        let job = Arc::new(FileJob::new(Stage::Restore));
        let options = SecureRestoreOptions::default();
        let e = cancelled_mid_restore(&job, 1, || {
            restore_file(&path, dest.path(), BackupKey::Raw(&key), &options, &job)
        })
        .unwrap_err();
        let m = e.to_string();
        assert!(m.contains(CANCELLED_MESSAGE), "{m}");
        assert!(!m.contains(CLEANUP_FAILED_MARKER), "{m}");
        assert!(entries(dest.path()).is_empty());
    }

    /// A storage backend that calls `act` before every table scan, on the
    /// backup's own thread: what it does happens mid-backup. From another
    /// thread, the backup could reach publication first (seen on a CI
    /// emulator). An error it returns is the scan's.
    struct MidRead {
        inner: crate::engine::RedbBackend,
        act: Act,
        /// Called as the read transaction is released.
        released: Arc<dyn Fn() + Send + Sync>,
    }

    type Act = Arc<dyn Fn() -> Result<(), TalaDbError> + Send + Sync>;

    struct MidReadTxn {
        inner: Box<dyn crate::engine::ReadTxn + Send>,
        act: Act,
        released: Arc<dyn Fn() + Send + Sync>,
    }

    impl Drop for MidReadTxn {
        fn drop(&mut self) {
            (self.released)();
        }
    }

    impl crate::engine::StorageBackend for MidRead {
        fn begin_write(&self) -> Result<Box<dyn crate::engine::WriteTxn + '_>, TalaDbError> {
            self.inner.begin_write()
        }
        fn begin_read(&self) -> Result<Box<dyn crate::engine::ReadTxn + '_>, TalaDbError> {
            self.inner.begin_read()
        }
        fn begin_owned_read(&self) -> Result<Box<dyn crate::engine::ReadTxn + Send>, TalaDbError> {
            Ok(Box::new(MidReadTxn {
                inner: self.inner.begin_owned_read()?,
                act: Arc::clone(&self.act),
                released: Arc::clone(&self.released),
            }))
        }
    }

    impl crate::engine::ReadTxn for MidReadTxn {
        fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
            self.inner.get(table, key)
        }
        fn range(
            &self,
            table: &str,
            start: std::ops::Bound<&[u8]>,
            end: std::ops::Bound<&[u8]>,
        ) -> Result<crate::engine::KvPairs, TalaDbError> {
            self.inner.range(table, start, end)
        }
        fn scan_all(&self, table: &str) -> Result<crate::engine::KvPairs, TalaDbError> {
            self.inner.scan_all(table)
        }
        fn list_tables(&self) -> Result<Vec<String>, TalaDbError> {
            self.inner.list_tables()
        }
        fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
            self.inner.count_entries(table)
        }
        fn scan(
            &self,
            table: &str,
            start: std::ops::Bound<&[u8]>,
            end: std::ops::Bound<&[u8]>,
            f: crate::engine::ScanFn<'_>,
        ) -> Result<(), TalaDbError> {
            (self.act)()?;
            self.inner.scan(table, start, end, f)
        }
    }

    /// A cancelled backup whose partial file cannot be removed says so.
    #[cfg(unix)]
    #[test]
    fn a_cancelled_backup_reports_a_partial_file_it_could_not_remove() {
        if !read_only_dirs_hold() {
            return;
        }
        let src = tempfile::tempdir().unwrap();
        drop(filled_db(src.path(), 5_000));
        let out = tempfile::tempdir().unwrap();
        let job = Arc::new(FileJob::new(Stage::Backup));
        let (canceller, dir) = (Arc::clone(&job), out.path().to_path_buf());
        let db = Database::open_with_backend(Box::new(MidRead {
            inner: crate::engine::RedbBackend::open(&src.path().join("src.redb")).unwrap(),
            act: Arc::new(move || {
                // At the first read after the backup wrote its first bytes,
                // with most of the database unread.
                if canceller.progress().bytes > 0 && !canceller.is_cancelled() {
                    set_mode(&dir, 0o500);
                    canceller.cancel();
                    canceller.cancel();
                }
                Ok(())
            }),
            released: Arc::new(|| {}),
        }))
        .unwrap();
        let e = backup_to_directory(
            &db,
            out.path(),
            BackupKey::Raw(&[4u8; 32]),
            &BackupOptions::default(),
            StepBudget {
                max_bytes: 1024,
                max_records: 8,
            },
            &job,
        )
        .unwrap_err();
        set_mode(out.path(), 0o700);
        let left = entries(out.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].ends_with(".tdbk.partial"), "{left:?}");
        assert_cleanup_error(
            &e,
            &format!("{CANCELLED_MESSAGE}, but it {CLEANUP_FAILED_MARKER}"),
            &[out.path().join(&left[0])],
        );
        // Still removable once the directory allows it, through the API.
        assert!(remove_artifact(&out.path().join(&left[0])).unwrap());
    }

    /// A refusal before anything is created is reported unchanged.
    #[test]
    fn a_refusal_before_any_file_is_unchanged() {
        let src = tempfile::tempdir().unwrap();
        let db = filled_db(src.path(), 1);
        let not_dir = src.path().join("src.redb");
        let e = backup_to_directory(
            &db,
            &not_dir,
            BackupKey::Raw(&[4u8; 32]),
            &BackupOptions::default(),
            StepBudget::default(),
            &FileJob::new(Stage::Backup),
        )
        .unwrap_err();
        assert!(!e.to_string().contains(CLEANUP_FAILED_MARKER));
        let e = restore_file(
            &src.path().join("missing.tdbk"),
            src.path(),
            BackupKey::Raw(&[4u8; 32]),
            &SecureRestoreOptions::default(),
            &FileJob::new(Stage::Restore),
        )
        .unwrap_err();
        assert!(!e.to_string().contains(CLEANUP_FAILED_MARKER));
    }

    /// Review R1: a directory that can be written but not listed (mode
    /// 0300) does not turn a removed staging file into a reported one.
    #[cfg(unix)]
    #[test]
    fn a_removed_staging_file_is_not_reported_in_an_unlistable_directory() {
        if !read_only_dirs_hold() {
            return;
        }
        let key = [5u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 20_000, &key);
        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes.len() - 40;
        bytes[at] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();
        let dest = tempfile::tempdir().unwrap();
        set_mode(dest.path(), 0o300);
        let e = restore_file(
            &path,
            dest.path(),
            BackupKey::Raw(&key),
            &SecureRestoreOptions::default(),
            &FileJob::new(Stage::Restore),
        )
        .unwrap_err();
        set_mode(dest.path(), 0o700);
        assert!(!e.to_string().contains(CLEANUP_FAILED_MARKER), "{e}");
        assert!(entries(dest.path()).is_empty());
    }

    /// RB-M5A-01: when the directory also loses search permission, a staging
    /// file's status cannot be read. It is still named, with the reason.
    #[cfg(unix)]
    #[test]
    fn a_staging_file_whose_status_cannot_be_read_is_named() {
        if !read_only_dirs_hold() {
            return;
        }
        fn no_search(path: &Path) -> io::Result<()> {
            let dir = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
            set_mode(dir, 0o600);
            Ok(())
        }
        let key = [5u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 20_000, &key);
        let dest = tempfile::tempdir().unwrap();
        let mut options = SecureRestoreOptions::default();
        options.restore.prepare_staging_file = Some(no_search);
        let job = Arc::new(FileJob::new(Stage::Restore));
        let e = cancelled_mid_restore(&job, 1, || {
            restore_file(&path, dest.path(), BackupKey::Raw(&key), &options, &job)
        })
        .unwrap_err();
        set_mode(dest.path(), 0o700);
        let left = entries(dest.path());
        assert_eq!(left.len(), 1, "{left:?}");
        let named = format!("({} (may remain: ", dest.path().join(&left[0]).display());
        let m = e.to_string();
        assert!(
            m.contains(CLEANUP_FAILED_MARKER) && m.contains(&named),
            "{m}"
        );
    }

    /// RB-08: on Windows nobody can delete, rename or replace a backup's
    /// partial file while the backup runs.
    #[cfg(windows)]
    #[test]
    fn windows_nobody_can_take_a_running_backups_partial_file() {
        let src = tempfile::tempdir().unwrap();
        drop(filled_db(src.path(), 500));
        let out = tempfile::tempdir().unwrap();
        let dir = out.path().to_path_buf();
        let tried = Arc::new(AtomicU64::new(0));
        let tries = Arc::clone(&tried);
        let db = Database::open_with_backend(Box::new(MidRead {
            inner: crate::engine::RedbBackend::open(&src.path().join("src.redb")).unwrap(),
            act: Arc::new(move || {
                for name in entries(&dir) {
                    let partial = dir.join(name);
                    let other = src.path().join("other");
                    std::fs::write(&other, b"not yours").unwrap();
                    assert!(std::fs::remove_file(&partial).is_err());
                    assert!(std::fs::rename(&partial, dir.join("aside")).is_err());
                    assert!(std::fs::rename(&other, &partial).is_err());
                    tries.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }),
            released: Arc::new(|| {}),
        }))
        .unwrap();
        let key = [4u8; 32];
        let made = backup_to_directory(
            &db,
            out.path(),
            BackupKey::Raw(&key),
            &BackupOptions::default(),
            StepBudget::default(),
            &FileJob::new(Stage::Backup),
        )
        .unwrap();
        assert!(tried.load(Ordering::SeqCst) > 0);
        assert_eq!(entries(out.path()), [made.name.as_str()]);
        verify_file(
            &made.path,
            BackupKey::Raw(&key),
            &VerifyOptions::default(),
            &FileJob::new(Stage::Verify),
        )
        .unwrap();
    }

    /// A staging file that another process holds open without sharing delete
    /// (a scanner, a backup agent) cannot be removed: the restore names it.
    #[cfg(windows)]
    #[test]
    fn windows_a_staging_file_in_use_elsewhere_is_named() {
        use std::os::windows::fs::OpenOptionsExt;
        let key = [6u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 20_000, &key);
        let dest = tempfile::tempdir().unwrap();
        let job = Arc::new(FileJob::new(Stage::Restore));
        let held = Arc::new(Mutex::new(None));
        let (canceller, holder, dir) = (
            Arc::clone(&job),
            Arc::clone(&held),
            dest.path().to_path_buf(),
        );
        let e = crate::backup::tests::with_hook(
            move |p| {
                if p == crate::backup::restore::FaultPoint::BeginWrite {
                    let staging = dir.join(&entries(&dir)[0]);
                    let mut read = std::fs::OpenOptions::new();
                    read.read(true).share_mode(0x1 | 0x2);
                    lock(&holder).get_or_insert_with(|| read.open(staging).unwrap());
                    canceller.cancel();
                }
                Ok(())
            },
            || {
                restore_file(
                    &path,
                    dest.path(),
                    BackupKey::Raw(&key),
                    &SecureRestoreOptions::default(),
                    &job,
                )
            },
        )
        .unwrap_err();
        let left = entries(dest.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert_cleanup_error(&e, CANCELLED_MESSAGE, &[dest.path().join(&left[0])]);
        lock(&held).take();
        std::fs::remove_file(dest.path().join(&left[0])).unwrap();
    }

    /// `remove_artifact` never follows or removes a symbolic link.
    #[cfg(windows)]
    #[test]
    fn windows_a_linked_artifact_is_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let real = artifact(dir.path(), 5, &[1u8; 32]);
        let link = dir.path().join("link.tdbk");
        if let Err(e) = std::os::windows::fs::symlink_file(&real, &link) {
            // In CI a skip would read as a pass: cargo hides this output.
            assert!(std::env::var_os("CI").is_none(), "no symbolic links: {e}");
            eprintln!("skipped: this user cannot create symbolic links ({e})");
            return;
        }
        assert!(remove_artifact(&link).is_err());
        // Also when the link takes the name after the first check: it is
        // opened itself, and is not a regular file.
        let opened = no_replace::open_held(&link).unwrap().metadata().unwrap();
        assert!(!opened.is_file());
        assert!(real.exists() && link.symlink_metadata().is_ok());
        assert!(remove_artifact(&real).unwrap());
    }

    /// Review R3: publication fails after the database got its name (the
    /// salt link fails) and the rollback cannot remove that name: the
    /// destination name is reported with the staging names.
    #[cfg(unix)]
    #[test]
    fn a_rollback_that_cannot_remove_the_linked_database_reports_it() {
        use crate::backup::restore::FaultPoint;
        if !read_only_dirs_hold() {
            return;
        }
        let key = [6u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 50, &key);
        let dest = tempfile::tempdir().unwrap();
        let locked = dest.path().to_path_buf();
        let mut options = SecureRestoreOptions::default();
        options.restore.destination_passphrase = Some("new pass".to_owned().into());
        let e = crate::backup::tests::with_hook(
            move |p| {
                if p == FaultPoint::LinkSalt {
                    set_mode(&locked, 0o500);
                    return Err(io::Error::other("injected salt link failure"));
                }
                Ok(())
            },
            || {
                restore_file(
                    &path,
                    dest.path(),
                    BackupKey::Raw(&key),
                    &options,
                    &FileJob::new(Stage::Restore),
                )
            },
        )
        .unwrap_err();
        set_mode(dest.path(), 0o700);
        let left = entries(dest.path());
        // The destination name, the staging salt, and (where publication is a
        // hard link) the staging database name. On Android publication is a
        // no-replace rename, so the staging database name is already gone.
        let expected = if cfg!(target_os = "android") { 2 } else { 3 };
        assert_eq!(left.len(), expected, "{left:?}");
        let linked: Vec<_> = left.iter().filter(|n| !n.contains(".restoring-")).collect();
        assert_eq!(linked.len(), 1, "{left:?}");
        assert!(linked[0].starts_with("restored-"));
        let files: Vec<PathBuf> = left.iter().map(|n| dest.path().join(n)).collect();
        assert_cleanup_error(&e, "injected salt link failure", &files);
        assert!(!e.to_string().contains("new pass"));
    }

    /// Review R2: a restore that published and then failed (its directory
    /// sync), and could not remove its staging names, keeps its own error:
    /// the database is the caller's and the staging names are second names
    /// for it.
    #[cfg(unix)]
    #[test]
    fn a_published_restore_keeps_its_own_error() {
        use crate::backup::restore::FaultPoint;
        let key = [7u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 50, &key);
        let dest = tempfile::tempdir().unwrap();
        let e = crate::backup::tests::with_hook(
            |p| match p {
                FaultPoint::SyncDir => Err(io::Error::other("injected sync failure")),
                FaultPoint::RemoveStaging => Err(io::Error::other("injected removal failure")),
                _ => Ok(()),
            },
            || {
                restore_file(
                    &path,
                    dest.path(),
                    BackupKey::Raw(&key),
                    &SecureRestoreOptions {
                        allow_plaintext_destination: true,
                        ..SecureRestoreOptions::default()
                    },
                    &FileJob::new(Stage::Restore),
                )
            },
        )
        .unwrap_err();
        let m = e.to_string();
        assert!(m.contains("published the database"), "{m}");
        assert!(!m.contains(CLEANUP_FAILED_MARKER), "{m}");
        let left = entries(dest.path());
        assert!(
            left.iter()
                .any(|n| n.starts_with("restored-") && !n.contains(".restoring-")),
            "{left:?}"
        );
    }

    // -----------------------------------------------------------------------
    // RB-M5A-02: which error an operation reports when a cancel races it. The
    // TypeScript clients turn only the exact cancellation texts into an
    // `AbortError`.
    // -----------------------------------------------------------------------

    fn run_backup(db: &Database, out: &Path, job: &FileJob) -> Result<BackupFile, FileError> {
        backup_to_directory(
            db,
            out,
            BackupKey::Raw(&[3u8; 32]),
            &BackupOptions::default(),
            StepBudget::default(),
            job,
        )
    }

    /// A cancel, and then the teardown a caller does next (the database
    /// closed, the directory or the source gone): the operation stops with
    /// whatever fails first, and reports the cancellation. Without the cancel
    /// it reports that failure.
    #[test]
    fn a_cancelled_operation_whose_surroundings_went_away_reports_the_cancel() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let key = [3u8; 32];
        let path = artifact(src.path(), 10, &key);
        let open = Database::open_in_memory().unwrap();
        let closed = Database::open_in_memory().unwrap();
        closed.close().unwrap();
        let missing = out.path().join("missing");
        let verify = |p: &Path, key: &[u8; 32], job: &FileJob| {
            verify_file(p, BackupKey::Raw(key), &VerifyOptions::default(), job).map(|_| ())
        };
        let restore = |p: &Path, dir: &Path, job: &FileJob| {
            restore_file(
                p,
                dir,
                BackupKey::Raw(&key),
                &SecureRestoreOptions::default(),
                job,
            )
            .map(|_| ())
        };
        type Run<'a> = &'a dyn Fn(&FileJob) -> Result<(), FileError>;
        let cases: [(&str, Run<'_>, &str); 6] = [
            (
                "closed database",
                &|j| run_backup(&closed, out.path(), j).map(|_| ()),
                "closed",
            ),
            (
                "backup directory",
                &|j| run_backup(&open, &missing, j).map(|_| ()),
                "backup directory",
            ),
            (
                "verify source",
                &|j| verify(&missing, &key, j),
                "backup source",
            ),
            ("wrong key", &|j| verify(&path, &[4u8; 32], j), "key check"),
            (
                "restore source",
                &|j| restore(&missing, out.path(), j),
                "backup source",
            ),
            (
                "restore directory",
                &|j| restore(&path, &missing, j),
                "backup directory",
            ),
        ];
        for (what, run, own) in cases {
            let cancelled = FileJob::new(Stage::Backup);
            cancelled.cancel();
            let e = run(&cancelled).unwrap_err().to_string();
            assert_eq!(e, "backup job was cancelled", "{what}");
            let job = FileJob::new(Stage::Backup);
            let e = run(&job).unwrap_err().to_string();
            assert!(e.contains(own) && !e.contains("cancelled"), "{what}: {e}");
            // Too late: the outcome was returned.
            job.cancel();
        }
        assert!(entries(out.path()).is_empty());
    }

    /// A cancel during the clean-up after a failure came too late: the caller
    /// still learns that the backup is damaged, or what else went wrong.
    #[test]
    fn a_cancel_during_the_cleanup_keeps_the_failure() {
        use crate::backup::restore::FaultPoint;
        let key = [7u8; 32];
        let src = tempfile::tempdir().unwrap();
        // Several chunks: the staging file exists when the last one, damaged
        // below, is read.
        let good = artifact(src.path(), 2000, &key);
        let damaged = src.path().join("damaged.tdbk");
        let mut bytes = std::fs::read(&good).unwrap();
        let at = bytes.len() - 40;
        bytes[at] ^= 0x55;
        std::fs::write(&damaged, bytes).unwrap();
        // (source, injected failure, error text)
        let cases = [
            (&damaged, None, "authentication"),
            (
                &good,
                Some(FaultPoint::ReadSource),
                "backup source: injected failure",
            ),
            (&good, Some(FaultPoint::Commit), "injected failure"),
            (&good, Some(FaultPoint::Flush), "injected failure"),
            (&good, Some(FaultPoint::LinkDatabase), "injected failure"),
        ];
        for (path, fails, text) in cases {
            let dest = tempfile::tempdir().unwrap();
            let job = Arc::new(FileJob::new(Stage::Restore));
            let canceller = Arc::clone(&job);
            let out = dest.path().to_path_buf();
            let e = crate::backup::tests::with_hook(
                move |p| {
                    if p == FaultPoint::Cleanup {
                        canceller.cancel();
                    }
                    // The first reads come before the staging file exists.
                    if Some(p) == fails && !entries(&out).is_empty() {
                        return Err(io::Error::other("injected failure"));
                    }
                    Ok(())
                },
                || {
                    restore_file(
                        path,
                        dest.path(),
                        BackupKey::Raw(&key),
                        &SecureRestoreOptions::default(),
                        &job,
                    )
                },
            )
            .unwrap_err()
            .to_string();
            assert!(job.is_cancelled(), "{fails:?}: the cancel never ran");
            assert!(e.contains(text), "{fails:?}: {e}");
            assert!(entries(dest.path()).is_empty(), "{fails:?}");
        }
    }

    /// The storage fails in the middle of a step, as when the database is
    /// closed while a record is read. After a cancel that is a cancellation.
    /// Without one, or with one that comes only as the job releases its read
    /// transaction, it is the storage's error. Either way nothing is left.
    #[test]
    fn a_storage_failure_mid_step_is_a_cancellation_only_after_a_cancel() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Cancel {
            Before,
            Never,
            DuringRelease,
        }
        let src = tempfile::tempdir().unwrap();
        drop(filled_db(src.path(), 100));
        for cancel in [Cancel::Before, Cancel::Never, Cancel::DuringRelease] {
            let out = tempfile::tempdir().unwrap();
            let job = Arc::new(FileJob::new(Stage::Backup));
            let (reading, releasing) = (Arc::clone(&job), Arc::clone(&job));
            let db = Database::open_with_backend(Box::new(MidRead {
                inner: crate::engine::RedbBackend::open(&src.path().join("src.redb")).unwrap(),
                act: Arc::new(move || {
                    // Past the start: the header was written.
                    if reading.progress().bytes == 0 {
                        return Ok(());
                    }
                    if cancel == Cancel::Before {
                        reading.cancel();
                    }
                    Err(TalaDbError::Storage("Database has been closed".into()))
                }),
                released: Arc::new(move || {
                    if cancel == Cancel::DuringRelease && releasing.progress().bytes > 0 {
                        releasing.cancel();
                    }
                }),
            }))
            .unwrap();
            let e = run_backup(&db, out.path(), &job).unwrap_err().to_string();
            assert_eq!(job.is_cancelled(), cancel != Cancel::Never);
            if cancel == Cancel::Before {
                assert_eq!(e, "backup job was cancelled");
            } else {
                assert_eq!(e, "storage error: Database has been closed", "{cancel:?}");
            }
            assert!(entries(out.path()).is_empty());
        }
    }

    /// Cancels (three times) that arrive once publication has begun do not
    /// undo it: the restore succeeds, and one that published and then failed
    /// reports its own error. Only a publication that failed, and so
    /// published nothing, ends as the cancellation. Both destinations, at every
    /// publication step.
    #[test]
    fn cancels_during_publication_keep_its_outcome() {
        use crate::backup::restore::FaultPoint;
        let key = [7u8; 32];
        let src = tempfile::tempdir().unwrap();
        let path = artifact(src.path(), 50, &key);
        // (cancel at, destination passphrase, publication fails, error text)
        let cases = [
            (FaultPoint::LinkDatabase, false, false, ""),
            (FaultPoint::LinkSalt, true, false, ""),
            (FaultPoint::SyncDir, false, false, ""),
            (FaultPoint::RemoveStaging, false, false, ""),
            (FaultPoint::LinkDatabase, false, true, CANCELLED_MESSAGE),
            (FaultPoint::LinkSalt, true, true, CANCELLED_MESSAGE),
            (FaultPoint::SyncDir, false, true, "published the database"),
            (FaultPoint::SyncDir, true, true, "published the database"),
        ];
        for (at, encrypted, fails, text) in cases {
            let dest = tempfile::tempdir().unwrap();
            let mut options = SecureRestoreOptions::default();
            options.restore.destination_passphrase =
                encrypted.then(|| "new pass".to_owned().into());
            let job = Arc::new(FileJob::new(Stage::Restore));
            let canceller = Arc::clone(&job);
            let result = crate::backup::tests::with_hook(
                move |p| {
                    if p == at {
                        for _ in 0..3 {
                            canceller.cancel();
                        }
                        if fails {
                            return Err(io::Error::other("injected failure"));
                        }
                    }
                    Ok(())
                },
                || restore_file(&path, dest.path(), BackupKey::Raw(&key), &options, &job),
            );
            assert!(job.is_cancelled(), "{at:?}: the cancel never ran");
            let published = entries(dest.path())
                .iter()
                .any(|n| n.starts_with("restored-") && !n.contains(".restoring-"));
            match result {
                Ok(r) => {
                    assert!(!fails, "{at:?}");
                    assert!(r.path.exists());
                }
                Err(e) => {
                    let m = e.to_string();
                    assert!(fails && m.contains(text), "{at:?}: {m}");
                    assert_eq!(m != CANCELLED_MESSAGE, published, "{at:?}: {m}");
                    assert_eq!(published, at == FaultPoint::SyncDir, "{at:?}");
                }
            }
        }
    }
}
