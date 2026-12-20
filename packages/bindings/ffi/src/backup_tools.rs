//! Encrypted backup and restore for the native bindings (v0.14.0 M4-B).
//!
//! These are JSON operations of `taladb_call` and `taladb_call_start`, like
//! every other dispatch operation. They move only file paths and small JSON
//! results across the boundary: artifact bytes go from the engine to a file
//! and back, never through the caller.
//!
//! **Handle-less operations (ADR-010, D-08).** Restoring onto a new device
//! happens before any database is open, so a fixed whitelist of operations
//! accepts a NULL database handle: [`HANDLE_LESS_OPS`]. Every other operation
//! still refuses one, with the same message as before. No new C symbol: the
//! ABI stays 2, and a library without these operations refuses a NULL handle
//! as it always did.
//!
//! **Jobs.** The work runs on the existing job executor (`taladb_call_start`,
//! one thread per job under the shared cap) or on the caller's own thread
//! (`taladb_call`). A caller that wants progress or cancellation passes a
//! `jobId`; the operation then registers in a small bounded table that
//! `toolJobStatus` and `toolJobCancel` read. The table holds progress counters
//! and a cancel token, nothing else, and an entry lives exactly as long as its
//! operation runs. It is not a second job framework: results still come back
//! through the job handle or the synchronous return.
//!
//! **Files.**
//! - A backup writes `<directory>/<backup id>.tdbk.partial`, created
//!   exclusively and owner-only, and only after the engine reports the final
//!   chunk written and the file is synced does it give it the finished name
//!   `<backup id>.tdbk` (a hard link, or a no-replace rename on Android;
//!   refused, never replaced, if that name exists). A
//!   failed or cancelled backup removes its own partial file.
//! - A restore creates a new database `restored-<26 base32 chars>` (128
//!   random bits) in the given directory through the core's staging and
//!   no-replace publication (a hard link, or on Android a no-replace rename),
//!   which refuses rather than replaces and has no
//!   check-then-rename fallback.
//! - With `excludeFromBackup` (Apple platforms only), a restore excludes its
//!   staging files from device backup as soon as they exist, so the published
//!   database and salt are never eligible (RB-M4B-06).
//! - Backup and restore refuse at once, before key derivation or any file,
//!   where the platform cannot publish (Android below API 30).
//! - `removeBackupArtifact` deletes only a regular file whose name ends in
//!   `.tdbk` or `.tdbk.partial` and whose content is a TDBK artifact or the
//!   beginning of one.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use serde_json::{Value as Json, json};
use taladb_core::backup::container::{BackupKey, Kdf, KdfLimits};
use taladb_core::backup::no_replace;
use taladb_core::backup::secure::{
    self, BackupManifest, BackupOptions, SecureBackupStep, SecureRestoreJob, SecureRestoreOptions,
    SecureVerifier, VerifyOptions,
};
use taladb_core::backup::{BackupProgress, CancelToken, Restored, StepBudget, TdbsLimits};
use zeroize::{Zeroize, Zeroizing};

use crate::{TalaDbHandle, backup_exclusion, engine_error};

/// Operations that accept a NULL database handle. Nothing else does.
pub(crate) const HANDLE_LESS_OPS: &[&str] = &[
    "inspectBackup",
    "verifyBackup",
    "restoreBackup",
    "toolJobStatus",
    "toolJobCancel",
    "removeBackupArtifact",
];

/// Backup operations that need an open database.
const HANDLE_OPS: &[&str] = &["backupToFile"];

pub(crate) fn is_handle_less(op: &str) -> bool {
    HANDLE_LESS_OPS.contains(&op)
}

pub(crate) fn is_tool_op(op: &str) -> bool {
    is_handle_less(op) || HANDLE_OPS.contains(&op)
}

/// Live operations with a job id, at most. A caller that starts more gets an
/// error, not a wait (the same backpressure rule as the job executor).
const MAX_TOOL_JOBS: usize = 16;
/// Bytes read from an artifact per push.
const READ_BLOCK: usize = 64 * 1024;
const MAX_JOB_ID_LEN: usize = 64;

// ---------------------------------------------------------------------------
// Job table
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    token: Option<CancelToken>,
}

/// One running operation's progress and cancellation.
struct ToolJob {
    stage: &'static str,
    bytes: AtomicU64,
    /// `u64::MAX` while unknown.
    total_bytes: AtomicU64,
    tables_done: AtomicU64,
    tables_total: AtomicU64,
    entries_done: AtomicU64,
    cancel: Mutex<CancelState>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded values are plain flags, counters and maps whose every
    // update is a single assignment: a panic elsewhere cannot leave them
    // half-written, so a poisoned lock still holds a usable value.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ToolJob {
    fn new(stage: &'static str) -> Self {
        Self {
            stage,
            bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(u64::MAX),
            tables_done: AtomicU64::new(0),
            tables_total: AtomicU64::new(0),
            entries_done: AtomicU64::new(0),
            cancel: Mutex::new(CancelState::default()),
        }
    }

    fn is_cancelled(&self) -> bool {
        lock(&self.cancel).cancelled
    }

    /// Request cancellation. A token already attached runs now, outside the
    /// lock (it releases a read transaction or restore staging).
    fn cancel(&self) {
        let token = {
            let mut state = lock(&self.cancel);
            state.cancelled = true;
            state.token.clone()
        };
        if let Some(t) = token {
            // The token releases what the job holds, which for a restore can
            // close a redb file (a final write and fsync) and unlink staging.
            // A cancel often comes from the JavaScript thread, so do that on
            // a thread of its own; only if none can be started, here.
            let spare = t.clone();
            if std::thread::Builder::new()
                .name("taladb-cancel".into())
                .spawn(move || spare.cancel())
                .is_err()
            {
                t.cancel();
            }
        }
    }

    /// Attach the engine job's token. Under the same lock as `cancel`, so a
    /// cancel either finds the token or is seen here: none is lost between
    /// the two. Returns `Err` when a cancel came first (the token has then
    /// been run).
    fn attach(&self, token: CancelToken) -> Result<(), String> {
        let cancelled = {
            let mut state = lock(&self.cancel);
            if !state.cancelled {
                state.token = Some(token.clone());
            }
            state.cancelled
        };
        if cancelled {
            token.cancel();
            return Err(cancelled_message().into());
        }
        Ok(())
    }

    fn status(&self) -> Json {
        let total = self.total_bytes.load(Ordering::Relaxed);
        let mut v = json!({
            "state": "running",
            "stage": self.stage,
            "bytes": self.bytes.load(Ordering::Relaxed),
            "totalBytes": if total == u64::MAX { Json::Null } else { json!(total) },
            "cancelRequested": self.is_cancelled(),
        });
        if self.stage == "backup"
            && let Some(o) = v.as_object_mut()
        {
            o.insert(
                "tablesDone".into(),
                json!(self.tables_done.load(Ordering::Relaxed)),
            );
            o.insert(
                "tablesTotal".into(),
                json!(self.tables_total.load(Ordering::Relaxed)),
            );
            o.insert(
                "entriesDone".into(),
                json!(self.entries_done.load(Ordering::Relaxed)),
            );
        }
        v
    }
}

fn cancelled_message() -> &'static str {
    "backup job was cancelled"
}

fn table() -> &'static Mutex<HashMap<String, Arc<ToolJob>>> {
    static TABLE: OnceLock<Mutex<HashMap<String, Arc<ToolJob>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// An entry in the job table, removed when dropped: when the operation ends
/// by any path, including an unwind on its thread.
pub(crate) struct Registration {
    id: String,
    job: Arc<ToolJob>,
}

impl Registration {
    fn new(id: String, stage: &'static str) -> Result<Self, String> {
        let mut t = lock(table());
        if t.contains_key(&id) {
            return Err(format!(
                "a backup job with id {id:?} is already running; use a new id"
            ));
        }
        if t.len() >= MAX_TOOL_JOBS {
            return Err(format!(
                "too many backup jobs in flight (limit {MAX_TOOL_JOBS}); wait for one to end"
            ));
        }
        let job = Arc::new(ToolJob::new(stage));
        t.insert(id.clone(), Arc::clone(&job));
        Ok(Self { id, job })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut t = lock(table());
        if t.get(&self.id).is_some_and(|j| Arc::ptr_eq(j, &self.job)) {
            t.remove(&self.id);
        }
    }
}

/// The job of an operation, or a detached one when the caller passed no id
/// (progress then goes nowhere and only closing the database cancels).
fn job_of(reg: Option<&Registration>) -> Arc<ToolJob> {
    reg.map_or_else(
        || Arc::new(ToolJob::new("detached")),
        |r| Arc::clone(&r.job),
    )
}

fn valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_JOB_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn job_id_arg(v: &Json) -> Result<String, String> {
    match v.as_str() {
        Some(id) if valid_job_id(id) => Ok(id.to_owned()),
        _ => Err(format!(
            "jobId must be 1 to {MAX_JOB_ID_LEN} characters of A-Z, a-z, 0-9, '-' or '_'"
        )),
    }
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

/// The caller's key, owned and zeroized on drop.
pub(crate) enum OwnedKey {
    Passphrase(Zeroizing<String>),
    Raw(Zeroizing<[u8; 32]>),
}

impl OwnedKey {
    fn as_key(&self) -> BackupKey<'_> {
        match self {
            Self::Passphrase(p) => BackupKey::Passphrase(p.as_str()),
            Self::Raw(k) => BackupKey::Raw(&k[..]),
        }
    }
}

/// Move a string out of `o[name]`, so the parsed tree keeps no copy.
fn take_secret(
    o: &mut serde_json::Map<String, Json>,
    name: &str,
) -> Result<Option<Zeroizing<String>>, String> {
    match o.remove(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(Zeroizing::new(s))),
        Some(_) => Err(format!("{name} must be a string")),
    }
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn raw_key_from_hex(hex: &str) -> Result<Zeroizing<[u8; 32]>, String> {
    let mut key = Zeroizing::new([0u8; 32]);
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err("a raw backup key must be exactly 32 bytes (64 hex characters)".into());
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    for (out, &[hi, lo]) in key.iter_mut().zip(pairs) {
        match (hex_digit(hi), hex_digit(lo)) {
            (Some(h), Some(l)) => *out = (h << 4) | l,
            _ => return Err("a raw backup key must be hex".into()),
        }
    }
    Ok(key)
}

fn key_arg(o: &mut serde_json::Map<String, Json>) -> Result<OwnedKey, String> {
    let passphrase = take_secret(o, "passphrase")?;
    let raw = take_secret(o, "rawKeyHex")?;
    match (passphrase, raw) {
        (Some(p), None) if !p.is_empty() => Ok(OwnedKey::Passphrase(p)),
        (Some(_), None) => Err("passphrase must be a nonempty string".into()),
        (None, Some(hex)) => raw_key_from_hex(&hex).map(OwnedKey::Raw),
        (Some(_), Some(_)) => Err("pass either a passphrase or a raw key, not both".into()),
        (None, None) => Err("a backup passphrase or raw key is required".into()),
    }
}

/// An absolute path with no `..` component. The caller is the application
/// itself (the same process); this refuses accidents, such as a relative
/// path resolved against an unknown working directory, not an adversary.
fn path_arg(o: &serde_json::Map<String, Json>, name: &str) -> Result<PathBuf, String> {
    let s = o
        .get(name)
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{name} must be a nonempty path"))?;
    let p = PathBuf::from(s);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{name} must be an absolute path without '..'"));
    }
    Ok(p)
}

fn optional_u64(o: &serde_json::Map<String, Json>, name: &str) -> Result<Option<u64>, String> {
    match o.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{name} must be a nonnegative integer")),
    }
}

fn optional_u32(o: &serde_json::Map<String, Json>, name: &str) -> Result<Option<u32>, String> {
    optional_u64(o, name)?
        .map(|n| u32::try_from(n).map_err(|_| format!("{name} is too large")))
        .transpose()
}

fn kdf_limits(max_iterations: Option<u32>) -> KdfLimits {
    let mut limits = KdfLimits::default();
    if let Some(m) = max_iterations {
        limits.max_iterations = limits.max_iterations.min(m);
    }
    limits
}

fn tdbs_limits(max_bytes: Option<u64>) -> TdbsLimits {
    let mut limits = TdbsLimits::default();
    if let Some(n) = max_bytes {
        // Only lowers the default ceiling.
        limits.max_input_bytes = limits.max_input_bytes.min(n);
    }
    limits
}

fn optional_job(
    o: &serde_json::Map<String, Json>,
    stage: &'static str,
) -> Result<Option<Registration>, String> {
    match o.get("jobId") {
        None | Some(Json::Null) => Ok(None),
        Some(v) => Registration::new(job_id_arg(v)?, stage).map(Some),
    }
}

// ---------------------------------------------------------------------------
// Prepared operations
// ---------------------------------------------------------------------------

/// An operation whose arguments are parsed and checked, whose key material
/// is owned (zeroized on drop) and whose job, if any, is registered. Built on
/// the caller's thread, so a `toolJobStatus` or `toolJobCancel` right after
/// `taladb_call_start` returns already finds the job.
pub(crate) enum Prepared {
    Backup {
        directory: PathBuf,
        key: OwnedKey,
        iterations: Option<u32>,
        step_bytes: Option<usize>,
        reg: Option<Registration>,
    },
    Verify {
        source: PathBuf,
        key: OwnedKey,
        options: VerifyOptions,
        reg: Option<Registration>,
    },
    Restore {
        source: PathBuf,
        directory: PathBuf,
        key: OwnedKey,
        options: SecureRestoreOptions,
        exclude_from_backup: bool,
        reg: Option<Registration>,
    },
    Inspect {
        source: PathBuf,
    },
    Remove {
        path: PathBuf,
    },
    Status(String),
    Cancel(String),
}

/// The parsed arguments, whose strings are wiped when dropped: a key still in
/// the tree (an early error, before the keys were taken out) is not left in
/// freed memory. Depth is bounded by serde_json's parse limit (128).
struct WipeOnDrop(Json);

fn wipe_json(v: &mut Json) {
    match v {
        Json::String(s) => s.zeroize(),
        Json::Array(a) => a.iter_mut().for_each(wipe_json),
        Json::Object(o) => o.values_mut().for_each(wipe_json),
        _ => {}
    }
}

impl Drop for WipeOnDrop {
    fn drop(&mut self) {
        wipe_json(&mut self.0);
    }
}

/// Parse `args_json` (a JSON array) for tool operation `op`. The caller
/// passes its own copy of the arguments, which is wiped here once parsed:
/// keys in it must not outlive the call.
pub(crate) fn prepare(op: &str, mut args_json: String) -> Result<Prepared, String> {
    let checked = crate::check_call_size(&args_json);
    let parsed =
        checked.and_then(|()| serde_json::from_str::<Json>(&args_json).map_err(|e| e.to_string()));
    args_json.zeroize();
    let mut parsed = WipeOnDrop(parsed?);
    taladb_core::json_depth::check_json_depth(&parsed.0).map_err(engine_error)?;
    let args = parsed
        .0
        .as_array_mut()
        .ok_or("arguments must be an array")?;
    let first = args.first_mut().ok_or("missing argument 0")?;
    match op {
        "toolJobStatus" => return Ok(Prepared::Status(job_id_arg(first)?)),
        "toolJobCancel" => return Ok(Prepared::Cancel(job_id_arg(first)?)),
        _ => {}
    }
    let o = first
        .as_object_mut()
        .ok_or("argument 0 must be an options object")?;
    // Keys are taken out first, so an error below drops them zeroized.
    let prepared = match op {
        "backupToFile" => {
            let key = key_arg(o)?;
            let step_bytes = optional_u64(o, "stepBytes")?
                .map(|n| usize::try_from(n).map_err(|_| "stepBytes is too large".to_owned()))
                .transpose()?;
            Prepared::Backup {
                directory: path_arg(o, "directory")?,
                iterations: optional_u32(o, "iterations")?,
                step_bytes,
                key,
                reg: optional_job(o, "backup")?,
            }
        }
        "verifyBackup" => {
            let key = key_arg(o)?;
            Prepared::Verify {
                source: path_arg(o, "source")?,
                options: VerifyOptions {
                    kdf: kdf_limits(optional_u32(o, "maxIterations")?),
                    limits: tdbs_limits(optional_u64(o, "maxBytes")?),
                },
                key,
                reg: optional_job(o, "verify")?,
            }
        }
        "restoreBackup" => {
            let key = key_arg(o)?;
            let destination = match o.get_mut("destination") {
                None | Some(Json::Null) => None,
                Some(Json::Object(d)) => match take_secret(d, "passphrase")? {
                    Some(p) if p.is_empty() => {
                        return Err("destination.passphrase must be a nonempty string".into());
                    }
                    other => other,
                },
                Some(_) => return Err("destination must be an object".into()),
            };
            let allow_plaintext = match o.get("allowPlaintextDestination") {
                None | Some(Json::Null) => false,
                Some(Json::Bool(b)) => *b,
                Some(_) => return Err("allowPlaintextDestination must be a boolean".into()),
            };
            // RB-M4B-06: the restored database and salt are excluded from
            // device backup from the moment their staging files exist.
            let exclude_from_backup = match o.get("excludeFromBackup") {
                None | Some(Json::Null) => false,
                Some(Json::Bool(b)) => *b,
                Some(_) => return Err("excludeFromBackup must be a boolean".into()),
            };
            if exclude_from_backup && !backup_exclusion::SUPPORTED {
                return Err(
                    "excludeFromBackup is supported only on Apple platforms (iOS, macOS)".into(),
                );
            }
            let mut options = SecureRestoreOptions {
                kdf: kdf_limits(optional_u32(o, "maxIterations")?),
                allow_plaintext_destination: allow_plaintext,
                ..SecureRestoreOptions::default()
            };
            options.restore.limits = tdbs_limits(optional_u64(o, "maxBytes")?);
            options.restore.destination_passphrase = destination;
            if exclude_from_backup {
                options.restore.prepare_staging_file = Some(backup_exclusion::exclude);
            }
            Prepared::Restore {
                source: path_arg(o, "source")?,
                directory: path_arg(o, "directory")?,
                key,
                options,
                exclude_from_backup,
                reg: optional_job(o, "restore")?,
            }
        }
        "inspectBackup" => Prepared::Inspect {
            source: path_arg(o, "source")?,
        },
        "removeBackupArtifact" => Prepared::Remove {
            path: path_arg(o, "path")?,
        },
        _ => return Err(format!("unknown backup operation: {op}")),
    };
    Ok(prepared)
}

impl Prepared {
    /// Whether this operation needs an open database.
    pub(crate) fn needs_database(&self) -> bool {
        matches!(self, Self::Backup { .. })
    }

    /// Run the operation. `db` is required by [`needs_database`](Self::needs_database)
    /// operations and ignored by the others.
    pub(crate) fn run(self, db: Option<&TalaDbHandle>) -> Result<String, String> {
        let out = match self {
            Self::Backup {
                directory,
                key,
                iterations,
                step_bytes,
                reg,
            } => {
                let db = db.ok_or("database handle is null")?;
                run_backup(db, &directory, &key, iterations, step_bytes, reg.as_ref())?
            }
            Self::Verify {
                source,
                key,
                options,
                reg,
            } => run_verify(&source, &key, &options, reg.as_ref())?,
            Self::Restore {
                source,
                directory,
                key,
                options,
                exclude_from_backup,
                reg,
            } => run_restore(
                &source,
                &directory,
                &key,
                &options,
                exclude_from_backup,
                reg.as_ref(),
            )?,
            Self::Inspect { source } => run_inspect(&source)?,
            Self::Remove { path } => run_remove(&path)?,
            Self::Status(id) => lock(table())
                .get(&id)
                .map_or_else(|| json!({ "state": "unknown" }), |j| j.status()),
            Self::Cancel(id) => {
                let job = lock(table()).get(&id).cloned();
                match job {
                    Some(j) => {
                        j.cancel();
                        json!(true)
                    }
                    None => json!(false),
                }
            }
        };
        Ok(out.to_string())
    }
}

// ---------------------------------------------------------------------------
// JSON shapes (the same as the browser binding's)
// ---------------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    s
}

fn kdf_json(kdf: Kdf) -> Json {
    match kdf {
        Kdf::Pbkdf2Sha256 { iterations } => {
            json!({ "kind": "pbkdf2-sha256", "iterations": iterations })
        }
        Kdf::RawKey => json!({ "kind": "raw-key" }),
    }
}

fn manifest_json(m: &BackupManifest) -> Json {
    json!({
        "producer": m.producer,
        "storageSchema": m.storage_schema,
        "sourceEncrypted": m.source_encrypted,
        "createdAtMs": m.created_at_ms,
    })
}

fn path_json(p: &Path) -> Json {
    json!(p.to_string_lossy())
}

// ---------------------------------------------------------------------------
// File helpers
// ---------------------------------------------------------------------------

fn io_err(what: &str, e: &io::Error) -> String {
    format!("backup {what}: {e}")
}

/// Refuse at once, before key derivation, a snapshot or any file, where this
/// platform cannot publish without risking a replacement (Android below API
/// 30). Verify and inspect publish nothing and are not restricted.
fn require_publication(what: &str) -> Result<(), String> {
    no_replace::check_supported().map_err(|e| format!("{what} refused: {e}; nothing was created"))
}

fn require_directory(dir: &Path) -> Result<(), String> {
    match std::fs::metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err("backup directory is not a directory".into()),
        Err(e) => Err(io_err("directory", &e)),
    }
}

fn open_source(source: &Path) -> Result<(File, u64), String> {
    let file = File::open(source).map_err(|e| io_err("source", &e))?;
    let meta = file.metadata().map_err(|e| io_err("source", &e))?;
    if !meta.is_file() {
        return Err("backup source is not a regular file".into());
    }
    Ok((file, meta.len()))
}

fn read_some(input: &mut File, buf: &mut [u8]) -> Result<usize, String> {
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
        let _ = dir;
        Ok(())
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

fn create_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Counts the artifact bytes the job writes, and stores them for status.
struct CountingFile<'a> {
    file: &'a mut File,
    job: &'a ToolJob,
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

fn budget(step_bytes: Option<usize>) -> StepBudget {
    let mut b = StepBudget::default();
    if let Some(n) = step_bytes.filter(|&n| n > 0) {
        b.max_bytes = n;
    }
    b
}

fn store_progress(job: &ToolJob, p: BackupProgress) {
    job.tables_done.store(p.tables_done, Ordering::Relaxed);
    job.tables_total.store(p.tables_total, Ordering::Relaxed);
    job.entries_done.store(p.entries_done, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

fn run_backup(
    db: &TalaDbHandle,
    directory: &Path,
    key: &OwnedKey,
    iterations: Option<u32>,
    step_bytes: Option<usize>,
    reg: Option<&Registration>,
) -> Result<Json, String> {
    let job = job_of(reg);
    require_publication("backup")?;
    require_directory(directory)?;
    let mut options = BackupOptions::default();
    if let Some(i) = iterations {
        options.iterations = i;
    }
    // Key derivation (PBKDF2 for a passphrase) runs here, on this thread,
    // before the snapshot is taken.
    let mut backup =
        secure::begin_secure_backup(&db.db, key.as_key(), &options).map_err(engine_error)?;
    job.attach(backup.cancel_token())?;

    let id = hex(&backup.backup_id());
    let partial_path = directory.join(format!("{id}.tdbk.partial"));
    let final_path = directory.join(format!("{id}.tdbk"));
    let mut file = create_new(&partial_path).map_err(|e| io_err("output", &e))?;
    let partial = OwnedName {
        id: file_id(&file.metadata().map_err(|e| io_err("output", &e))?),
        path: partial_path,
        keep: false,
    };
    // Refuse a location that cannot publish without risking a replacement
    // now, before the snapshot is read, not after the whole backup.
    no_replace::probe(&partial.path).map_err(|e| {
        if no_replace::is_unsupported(&e) {
            format!(
                "backup refused: this directory cannot give the finished file its name \
                 without risking replacing another ({e}); nothing was written"
            )
        } else {
            io_err("output", &e)
        }
    })?;

    let budget = budget(step_bytes);
    let info = {
        let mut out = CountingFile {
            file: &mut file,
            job: &job,
            n: 0,
        };
        loop {
            if job.is_cancelled() {
                backup.cancel();
                return Err(cancelled_message().into());
            }
            match backup.step(&mut out, budget).map_err(engine_error)? {
                SecureBackupStep::Pending(p) => store_progress(&job, p),
                SecureBackupStep::Finished(info) => break info,
            }
        }
    };
    // RB-M2-04: published only after `Finished` and a successful sync.
    file.sync_all().map_err(|e| io_err("output", &e))?;
    drop(file);
    // A hard link (the partial name stays as a second name and is removed
    // below), or on Android a no-replace rename (the partial name is gone).
    match no_replace::publish(&partial.path, &final_path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "backup artifact {} already exists; nothing was replaced",
                final_path.display()
            ));
        }
        Err(e) => return Err(io_err("publication", &e)),
    }
    // From here the artifact is complete under its final name. The partial
    // name is a second name for the same file; its removal cannot affect it.
    drop(partial);
    // The artifact is complete and published; a failed directory sync only
    // means its name may not survive a power loss. Returned, not an error, so
    // the caller does not lose track of a valid artifact.
    let directory_synced = sync_dir(directory).is_ok();
    job.tables_done
        .store(u64::from(info.tables), Ordering::Relaxed);
    job.entries_done.store(info.entries, Ordering::Relaxed);
    Ok(json!({
        "path": path_json(&final_path),
        "name": format!("{id}.tdbk"),
        "directory": path_json(directory),
        "size": info.artifact_bytes,
        "backupId": id,
        "tables": info.tables,
        "entries": info.entries,
        "payloadBytes": info.tdbs_bytes,
        "directorySynced": directory_synced,
    }))
}

fn run_verify(
    source: &Path,
    key: &OwnedKey,
    options: &VerifyOptions,
    reg: Option<&Registration>,
) -> Result<Json, String> {
    let job = job_of(reg);
    let (mut input, total) = open_source(source)?;
    job.total_bytes.store(total, Ordering::Relaxed);
    let mut verifier = SecureVerifier::new(key.as_key(), options).map_err(engine_error)?;
    job.attach(verifier.cancel_token())?;
    let mut buf = Zeroizing::new(vec![0u8; READ_BLOCK]);
    let mut read = 0u64;
    loop {
        if job.is_cancelled() {
            return Err(cancelled_message().into());
        }
        let n = read_some(&mut input, &mut buf)?;
        if n == 0 {
            break;
        }
        verifier
            .push(buf.get(..n).unwrap_or_default())
            .map_err(engine_error)?;
        read = read.saturating_add(n as u64);
        job.bytes.store(read, Ordering::Relaxed);
    }
    let ok = verifier.finish().map_err(engine_error)?;
    Ok(json!({
        "backupId": hex(&ok.backup_id),
        "kdf": kdf_json(ok.kdf),
        "manifest": manifest_json(&ok.manifest),
        "tables": ok.trailer.tables,
        "entries": ok.trailer.entries,
        "payloadBytes": ok.trailer.tdbs_bytes,
        "artifactBytes": ok.artifact_bytes,
    }))
}

/// `restored-` and 26 lowercase Crockford base32 characters carrying 128
/// bits from the operating system's CSPRNG: the browser binding's format.
fn restored_name() -> Result<String, String> {
    const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("restore name: {e}"))?;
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

fn run_restore(
    source: &Path,
    directory: &Path,
    key: &OwnedKey,
    options: &SecureRestoreOptions,
    exclude_from_backup: bool,
    reg: Option<&Registration>,
) -> Result<Json, String> {
    let job = job_of(reg);
    require_publication("restore")?;
    require_directory(directory)?;
    let (mut input, total) = open_source(source)?;
    job.total_bytes.store(total, Ordering::Relaxed);
    let name = restored_name()?;
    let dest = directory.join(&name);
    // Refuses at once if the name or its salt exists; publication refuses
    // again, atomically, by hard link.
    let mut restore =
        SecureRestoreJob::to_path(&dest, key.as_key(), options).map_err(engine_error)?;
    job.attach(restore.cancel_token())?;
    let mut buf = Zeroizing::new(vec![0u8; READ_BLOCK]);
    let mut read = 0u64;
    loop {
        if job.is_cancelled() {
            restore.cancel();
            return Err(cancelled_message().into());
        }
        let n = read_some(&mut input, &mut buf)?;
        if n == 0 {
            break;
        }
        restore
            .push(buf.get(..n).unwrap_or_default())
            .map_err(engine_error)?;
        read = read.saturating_add(n as u64);
        job.bytes.store(read, Ordering::Relaxed);
    }
    let (manifest, restored) = restore.finish().map_err(engine_error)?;
    let leftovers: Vec<Json> = match restored {
        Restored::Published { leftovers } => leftovers.iter().map(|p| path_json(p)).collect(),
        Restored::Database(_) => Vec::new(),
    };
    let encrypted = options.restore.destination_passphrase.is_some();
    if exclude_from_backup {
        confirm_excluded(&dest, encrypted)?;
    }
    Ok(json!({
        "name": name,
        "path": path_json(&dest),
        "destinationEncrypted": encrypted,
        "excludedFromBackup": exclude_from_backup,
        "manifest": manifest_json(&manifest),
        "leftovers": leftovers,
    }))
}

/// The published database (and salt) were excluded as staging files and are
/// the same files, so they are excluded already; this reads that back from the
/// published names. Should a platform not carry the attribute across, it is
/// set again here. If that fails too, the restore fails with the path: the
/// database is complete and published, so it is not deleted (it is never
/// rolled back once published), and the caller can remove or open it.
fn confirm_excluded(dest: &Path, encrypted: bool) -> Result<(), String> {
    // The salt sidecar rule of `open_encrypted` (core `salt_path_for`).
    let salt = encrypted.then(|| {
        dest.with_extension(format!(
            "{}taladb-salt",
            dest.extension()
                .and_then(|v| v.to_str())
                .map(|v| format!("{v}."))
                .unwrap_or_default()
        ))
    });
    for path in std::iter::once(dest).chain(salt.as_deref()) {
        let held = backup_exclusion::is_excluded(path).unwrap_or(false);
        if !held && let Err(e) = backup_exclusion::exclude(path) {
            return Err(format!(
                "restore published {} but could not exclude it from device backup ({e}); \
                 the database is complete: remove it, or open it to apply the app's policy",
                path.display()
            ));
        }
    }
    Ok(())
}

fn run_inspect(source: &Path) -> Result<Json, String> {
    let (mut input, _) = open_source(source)?;
    let h = secure::inspect_backup(&mut input).map_err(engine_error)?;
    Ok(json!({
        "containerVersion": h.container_version,
        "payloadFormat": h.payload_format,
        "chunkSize": h.chunk_size,
        "kdf": kdf_json(h.kdf),
        "backupId": hex(&h.backup_id),
        "authenticated": false,
    }))
}

/// Delete one artifact file: a regular file named `*.tdbk` or `*.tdbk.partial`
/// whose content is a TDBK artifact or the beginning of one. It must start
/// with the `TDBK` signature, or be shorter than it and match as far as it
/// goes (an empty partial file or download). A file with the name but other
/// content is refused, so an unrelated file that happens to be named `.tdbk`,
/// a database or a salt cannot be removed through this. A symbolic link is
/// refused, not followed. The file is checked to be the one that was read
/// immediately before it is unlinked.
fn run_remove(path: &Path) -> Result<Json, String> {
    use taladb_core::backup::container::MAGIC;

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("artifact path has no file name")?;
    if !(name.ends_with(".tdbk") || name.ends_with(".tdbk.partial")) {
        return Err("only a backup artifact (*.tdbk or *.tdbk.partial) can be removed".into());
    }
    let named = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!(false)),
        Err(e) => return Err(io_err("remove", &e)),
        Ok(m) if !m.file_type().is_file() => {
            return Err("backup artifact is not a regular file".into());
        }
        Ok(m) => file_id(&m),
    };
    let mut file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!(false)),
        Err(e) => return Err(io_err("remove", &e)),
        Ok(f) => f,
    };
    let opened = file_id(&file.metadata().map_err(|e| io_err("remove", &e))?);
    if opened != named {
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
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!(false)),
        Err(e) => return Err(io_err("remove", &e)),
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(json!(true)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(json!(false)),
        Err(e) => Err(io_err("remove", &e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_is_exactly_the_tool_operations() {
        for op in HANDLE_LESS_OPS {
            assert!(is_handle_less(op));
            assert!(is_tool_op(op));
        }
        assert!(!is_handle_less("backupToFile"));
        assert!(is_tool_op("backupToFile"));
        for op in [
            "find",
            "insert",
            "compact",
            "flush",
            "close",
            "vectorCommand",
            "",
        ] {
            assert!(!is_handle_less(op));
            assert!(!is_tool_op(op));
        }
    }

    #[test]
    fn job_ids_are_bounded_and_plain() {
        assert!(valid_job_id("a"));
        assert!(valid_job_id("job_1-x"));
        assert!(valid_job_id(&"a".repeat(64)));
        assert!(!valid_job_id(""));
        assert!(!valid_job_id(&"a".repeat(65)));
        assert!(!valid_job_id("a/b"));
        assert!(!valid_job_id("a b"));
        assert!(!valid_job_id("é"));
    }

    #[test]
    fn raw_keys_are_64_hex_characters() {
        let k = raw_key_from_hex(&"0a".repeat(32)).map(|k| *k);
        assert_eq!(k, Ok([10u8; 32]));
        assert!(raw_key_from_hex(&"0a".repeat(31)).is_err());
        assert!(raw_key_from_hex(&"zz".repeat(32)).is_err());
        assert!(raw_key_from_hex(&"0a".repeat(33)).is_err());
    }

    #[test]
    fn restored_names_match_the_browser_format() {
        let a = restored_name().unwrap_or_default();
        let b = restored_name().unwrap_or_default();
        assert_ne!(a, b);
        let suffix = a.strip_prefix("restored-").unwrap_or_default();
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
        let job = ToolJob::new("verify");
        job.cancel();
        let key = [7u8; 32];
        let Ok(mut verifier) = SecureVerifier::new(BackupKey::Raw(&key), &VerifyOptions::default())
        else {
            panic!("verifier");
        };
        assert!(job.attach(verifier.cancel_token()).is_err());
        // The late token ran: the verifier is cancelled.
        assert!(verifier.push(b"TDBK").is_err());
    }
}

/// Through the exported C functions, as the bindings call them.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod ffi_tests {
    use std::ffi::{CStr, CString};
    use std::path::Path;
    use std::time::Duration;

    use serde_json::{Value as Json, json};

    use crate::tests::exclusive_jobs;
    use crate::*;

    const RAW: &str = "0101010101010101010101010101010101010101010101010101010101010101";

    fn c(s: &str) -> CString {
        CString::new(s).unwrap()
    }

    fn last_error() -> String {
        let p = taladb_last_error();
        if p.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
    }

    fn call(h: *mut TalaDbHandle, op: &str, args: &Json) -> Result<Json, String> {
        let (op, args) = (c(op), c(&args.to_string()));
        let out = unsafe { taladb_call(h, op.as_ptr(), args.as_ptr()) };
        if out.is_null() {
            return Err(last_error());
        }
        let s = unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned();
        unsafe { taladb_free_string(out) };
        Ok(serde_json::from_str(&s).unwrap())
    }

    fn start(h: *mut TalaDbHandle, op: &str, args: &Json) -> Result<*mut TalaDbJob, String> {
        let (op, args) = (c(op), c(&args.to_string()));
        let job = unsafe { taladb_call_start(h, op.as_ptr(), args.as_ptr()) };
        if job.is_null() {
            Err(last_error())
        } else {
            Ok(job)
        }
    }

    fn wait(job: *mut TalaDbJob) -> Result<Json, String> {
        while unsafe { taladb_job_poll(job) } == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let out = unsafe { taladb_job_take_result(job) };
        if out.is_null() {
            return Err(last_error());
        }
        let s = unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned();
        unsafe { taladb_free_string(out) };
        Ok(serde_json::from_str(&s).unwrap())
    }

    fn open(path: &Path, passphrase: Option<&str>) -> *mut TalaDbHandle {
        let p = c(path.to_str().unwrap());
        let h = match passphrase {
            None => unsafe { taladb_open(p.as_ptr()) },
            Some(pass) => {
                let cfg = c(&json!({ "passphrase": pass }).to_string());
                unsafe { taladb_open_with_config(p.as_ptr(), cfg.as_ptr()) }
            }
        };
        assert!(!h.is_null(), "open failed: {}", last_error());
        h
    }

    fn seed(h: *mut TalaDbHandle, n: usize) {
        let docs: Vec<Json> = (0..n)
            .map(|i| json!({ "n": i, "text": format!("note number {i}"), "v": [i as f64, 1.0, 0.5] }))
            .collect();
        call(h, "insertMany", &json!(["notes", docs])).unwrap();
        call(h, "createFtsIndex", &json!(["notes", "text"])).unwrap();
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn null_handle_reaches_only_the_whitelist() {
        let _slots = exclusive_jobs();
        for op in ["find", "insert", "compact", "backupToFile", "nonsense"] {
            let err = call(std::ptr::null_mut(), op, &json!(["notes", {}])).unwrap_err();
            assert_eq!(err, "database handle is null", "{op}");
            let err = start(std::ptr::null_mut(), op, &json!(["notes", {}])).unwrap_err();
            assert_eq!(err, "database handle is null", "{op}");
        }
        // A whitelisted op with a NULL handle runs (and reports its own error).
        // An absolute path on every platform ("/nonexistent" is not one on
        // Windows, which has drive letters).
        let missing = std::env::temp_dir()
            .join("taladb-nonexistent-dir")
            .join("x.tdbk");
        let err = call(
            std::ptr::null_mut(),
            "inspectBackup",
            &json!([{ "source": missing }]),
        )
        .unwrap_err();
        assert!(err.starts_with("backup source:"), "{err}");
        assert_eq!(
            call(std::ptr::null_mut(), "toolJobStatus", &json!(["nope"])).unwrap(),
            json!({ "state": "unknown" })
        );
        assert_eq!(
            call(std::ptr::null_mut(), "toolJobCancel", &json!(["nope"])).unwrap(),
            json!(false)
        );
        for bad in [
            json!([""]),
            json!(["a/b"]),
            json!([7]),
            json!(["x".repeat(65)]),
        ] {
            assert!(
                call(std::ptr::null_mut(), "toolJobStatus", &bad)
                    .unwrap_err()
                    .starts_with("jobId must be")
            );
        }
        assert!(
            call(
                std::ptr::null_mut(),
                "restoreBackup",
                &json!([{ "source": "rel.tdbk", "directory": "/tmp", "rawKeyHex": RAW }])
            )
            .unwrap_err()
            .contains("absolute path")
        );
        assert!(
            call(
                std::ptr::null_mut(),
                "verifyBackup",
                &json!([{ "source": "/a/../b.tdbk", "rawKeyHex": RAW }])
            )
            .unwrap_err()
            .contains("absolute path")
        );
    }

    #[test]
    fn backup_verify_inspect_restore_round_trip() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("backups");
        std::fs::create_dir(&out).unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 300);
        let before = call(src, "find", &json!(["notes", {}])).unwrap();

        let art = wait(
            start(
                src,
                "backupToFile",
                &json!([{ "directory": out, "rawKeyHex": RAW, "jobId": "b1", "stepBytes": 4096 }]),
            )
            .unwrap(),
        )
        .unwrap();
        let path = art["path"].as_str().unwrap().to_owned();
        assert_eq!(
            files(&out),
            vec![art["name"].as_str().unwrap().to_owned()],
            "no partial left"
        );
        assert_eq!(
            art["size"].as_u64().unwrap(),
            std::fs::metadata(&path).unwrap().len()
        );
        assert_eq!(
            call(std::ptr::null_mut(), "toolJobStatus", &json!(["b1"])).unwrap()["state"],
            "unknown",
            "entry removed at the end"
        );

        let head = call(
            std::ptr::null_mut(),
            "inspectBackup",
            &json!([{ "source": path }]),
        )
        .unwrap();
        assert_eq!(head["kdf"]["kind"], "raw-key");
        assert_eq!(head["backupId"], art["backupId"]);
        assert_eq!(head["authenticated"], false);

        let v = wait(
            start(
                std::ptr::null_mut(),
                "verifyBackup",
                &json!([{ "source": path, "rawKeyHex": RAW, "jobId": "v1" }]),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(v["entries"], art["entries"]);
        assert_eq!(v["manifest"]["sourceEncrypted"], false);

        let r = wait(start(std::ptr::null_mut(), "restoreBackup", &json!([{ "source": path, "directory": dir.path(), "rawKeyHex": RAW, "jobId": "r1" }])).unwrap()).unwrap();
        let name = r["name"].as_str().unwrap();
        assert!(name.starts_with("restored-"));
        assert_eq!(r["destinationEncrypted"], false);
        assert_eq!(r["leftovers"], json!([]));
        assert!(
            files(dir.path()).iter().all(|f| !f.contains(".restoring-")),
            "{:?}",
            files(dir.path())
        );

        let restored = open(Path::new(r["path"].as_str().unwrap()), None);
        assert_eq!(
            call(restored, "find", &json!(["notes", {}])).unwrap(),
            before
        );
        let hits = call(
            restored,
            "searchText",
            &json!(["notes", "text", "number 7", 3, null, null]),
        )
        .unwrap();
        assert!(!hits.as_array().unwrap().is_empty());
        unsafe { taladb_close(restored) };
        assert_eq!(
            call(src, "find", &json!(["notes", {}])).unwrap(),
            before,
            "source untouched"
        );
        unsafe { taladb_close(src) };

        // Removal: artifacts only.
        assert!(
            call(
                std::ptr::null_mut(),
                "removeBackupArtifact",
                &json!([{ "path": r["path"] }])
            )
            .unwrap_err()
            .contains("only a backup artifact")
        );
        assert_eq!(
            call(
                std::ptr::null_mut(),
                "removeBackupArtifact",
                &json!([{ "path": path }])
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            call(
                std::ptr::null_mut(),
                "removeBackupArtifact",
                &json!([{ "path": path }])
            )
            .unwrap(),
            json!(false)
        );
    }

    #[test]
    fn refusals_create_nothing() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let dest = dir.path().join("dest");
        std::fs::create_dir(&out).unwrap();
        std::fs::create_dir(&dest).unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 50);
        let art = call(
            src,
            "backupToFile",
            &json!([{ "directory": out, "rawKeyHex": RAW }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let path = art["path"].as_str().unwrap().to_owned();
        let bytes = std::fs::read(&path).unwrap();
        let wrong = "02".repeat(32);

        let restore = |source: &Path, key: &str| {
            call(
                std::ptr::null_mut(),
                "restoreBackup",
                &json!([{ "source": source, "directory": dest, "rawKeyHex": key }]),
            )
        };
        assert!(restore(Path::new(&path), &wrong).is_err(), "wrong key");
        assert!(
            call(
                std::ptr::null_mut(),
                "verifyBackup",
                &json!([{ "source": path, "rawKeyHex": wrong }])
            )
            .is_err()
        );
        assert!(
            call(
                std::ptr::null_mut(),
                "verifyBackup",
                &json!([{ "source": path, "passphrase": "x" }])
            )
            .is_err(),
            "wrong key type"
        );
        assert!(
            restore(Path::new(&path), &"01".repeat(31))
                .unwrap_err()
                .contains("32 bytes")
        );
        assert!(
            call(
                std::ptr::null_mut(),
                "verifyBackup",
                &json!([{ "source": path, "rawKeyHex": RAW, "passphrase": "x" }])
            )
            .unwrap_err()
            .contains("not both")
        );

        let variants: Vec<(&str, Vec<u8>)> = vec![
            ("header", {
                let mut b = bytes.clone();
                b[20] ^= 1;
                b
            }),
            ("chunk", {
                let mut b = bytes.clone();
                let i = b.len() / 2;
                b[i] ^= 1;
                b
            }),
            ("last byte", {
                let mut b = bytes.clone();
                let i = b.len() - 1;
                b[i] ^= 1;
                b
            }),
            ("truncated", bytes[..bytes.len() - 7].to_vec()),
            ("header only", bytes[..96].to_vec()),
            ("trailing", {
                let mut b = bytes.clone();
                b.push(0);
                b
            }),
            ("empty", Vec::new()),
        ];
        for (what, data) in variants {
            let p = out.join(format!("t-{}.tdbk", what.replace(' ', "-")));
            std::fs::write(&p, data).unwrap();
            assert!(restore(&p, RAW).is_err(), "{what} restore");
            assert!(
                call(
                    std::ptr::null_mut(),
                    "verifyBackup",
                    &json!([{ "source": p, "rawKeyHex": RAW }])
                )
                .is_err(),
                "{what} verify"
            );
        }
        assert!(
            files(&dest).is_empty(),
            "nothing created: {:?}",
            files(&dest)
        );
    }

    #[test]
    fn encrypted_source_needs_consent_for_a_plaintext_destination() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let src = open(&dir.path().join("enc.db"), Some("source pass"));
        seed(src, 10);
        let art = call(
            src,
            "backupToFile",
            &json!([{ "directory": dir.path(), "rawKeyHex": RAW }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let args = |extra: Json| {
            let mut a = json!({ "source": art["path"], "directory": dest, "rawKeyHex": RAW });
            a.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!([a])
        };
        let err = call(std::ptr::null_mut(), "restoreBackup", &args(json!({}))).unwrap_err();
        assert!(!err.is_empty());
        assert!(files(&dest).is_empty());
        let ok = call(
            std::ptr::null_mut(),
            "restoreBackup",
            &args(json!({ "destination": { "passphrase": "new pass" } })),
        )
        .unwrap();
        assert_eq!(ok["destinationEncrypted"], true);
        let names = files(&dest);
        assert_eq!(names.len(), 2, "database and salt: {names:?}");
        let restored = open(Path::new(ok["path"].as_str().unwrap()), Some("new pass"));
        assert_eq!(
            call(restored, "count", &json!(["notes", {}])).unwrap(),
            json!(10)
        );
        unsafe { taladb_close(restored) };
        let plain = call(
            std::ptr::null_mut(),
            "restoreBackup",
            &args(json!({ "allowPlaintextDestination": true })),
        )
        .unwrap();
        assert_eq!(plain["destinationEncrypted"], false);
    }

    #[test]
    fn jobs_report_progress_refuse_duplicate_ids_and_cancel() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 20);
        // A passphrase backup: key derivation keeps the job busy long enough.
        let art = call(
            src,
            "backupToFile",
            &json!([{ "directory": dir.path(), "passphrase": "pw" }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let args = json!([{ "source": art["path"], "directory": dest, "passphrase": "pw", "jobId": "slow" }]);

        let job = start(std::ptr::null_mut(), "restoreBackup", &args).unwrap();
        // The size is known once the worker has opened the source.
        let mut status = Json::Null;
        for _ in 0..400 {
            status = call(std::ptr::null_mut(), "toolJobStatus", &json!(["slow"])).unwrap();
            if !status["totalBytes"].is_null() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(status["state"], "running");
        assert_eq!(status["stage"], "restore");
        assert_eq!(status["totalBytes"], art["size"]);
        assert!(
            start(std::ptr::null_mut(), "restoreBackup", &args)
                .unwrap_err()
                .contains("already running")
        );
        assert_eq!(
            call(std::ptr::null_mut(), "toolJobCancel", &json!(["slow"])).unwrap(),
            json!(true)
        );
        let err = wait(job).unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        assert!(files(&dest).is_empty(), "{:?}", files(&dest));
        assert_eq!(
            call(std::ptr::null_mut(), "toolJobStatus", &json!(["slow"])).unwrap()["state"],
            "unknown"
        );
    }

    #[test]
    fn closing_the_database_ends_a_running_backup_without_an_artifact() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 3000);
        let job = start(
            src,
            "backupToFile",
            &json!([{ "directory": out, "passphrase": "pw", "jobId": "c1", "stepBytes": 1 }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        match wait(job) {
            // Closed before the snapshot was taken, or during the backup.
            Err(e) => {
                assert!(e.contains("closed"), "{e}");
                assert!(files(&out).is_empty(), "{:?}", files(&out));
            }
            Ok(a) => panic!("a closed database produced an artifact: {a}"),
        }
    }

    /// RB-M4B-12: a name ending in `.tdbk` is not enough. Only a TDBK
    /// artifact, or the beginning of one, is removed.
    #[test]
    fn removal_requires_artifact_content_not_just_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let remove = |p: &Path| {
            call(
                std::ptr::null_mut(),
                "removeBackupArtifact",
                &json!([{ "path": p }]),
            )
        };
        // Unrelated content under an artifact name: refused, untouched.
        for (name, body) in [
            ("notes.tdbk", &b"my notes"[..]),
            ("x.tdbk.partial", &b"TDBX...."[..]),
            ("short.tdbk", &b"TX"[..]),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            let err = remove(&p).unwrap_err();
            assert!(err.contains("not a backup artifact"), "{name}: {err}");
            assert_eq!(std::fs::read(&p).unwrap(), body, "{name} untouched");
        }
        // An artifact, or the beginning of one (empty, partial signature).
        for (name, body) in [
            ("empty.tdbk.partial", &b""[..]),
            ("two.tdbk.partial", &b"TD"[..]),
            ("dl.tdbk", &b"TDBK\x01rest-of-a-truncated-download"[..]),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            assert_eq!(remove(&p).unwrap(), json!(true), "{name}");
            assert!(!p.exists(), "{name} removed");
        }
        // A symbolic link named like an artifact is refused, not followed:
        // neither it nor its target is removed.
        #[cfg(unix)]
        {
            let target = dir.path().join("target.tdbk");
            std::fs::write(&target, b"TDBK").unwrap();
            let link = dir.path().join("link.tdbk");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(remove(&link).unwrap_err().contains("not a regular file"));
            assert!(target.exists() && link.symlink_metadata().is_ok());
        }
        // A directory named like one is refused.
        let d = dir.path().join("dir.tdbk");
        std::fs::create_dir(&d).unwrap();
        assert!(remove(&d).unwrap_err().contains("not a regular file"));
    }

    #[test]
    fn exclude_from_backup_must_be_a_boolean() {
        let err = call(
            std::ptr::null_mut(),
            "restoreBackup",
            &json!([{ "source": "/x.tdbk", "directory": "/tmp", "rawKeyHex": RAW, "excludeFromBackup": "yes" }]),
        )
        .unwrap_err();
        assert_eq!(err, "excludeFromBackup must be a boolean");
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn exclude_from_backup_is_refused_off_apple_platforms() {
        let err = call(
            std::ptr::null_mut(),
            "restoreBackup",
            &json!([{ "source": "/x.tdbk", "directory": "/tmp", "rawKeyHex": RAW, "excludeFromBackup": true }]),
        )
        .unwrap_err();
        assert!(err.contains("only on Apple platforms"), "{err}");
    }

    /// RB-M4B-06: with `excludeFromBackup`, the published database and salt
    /// are excluded from device backup when the restore returns, and were
    /// excluded as staging files before any data was written (the core's
    /// `prepare_staging_file` tests pin the order and the file identity).
    #[cfg(all(target_vendor = "apple", not(miri)))]
    #[test]
    fn restore_excludes_the_database_and_salt_from_device_backup() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("backups");
        std::fs::create_dir(&out).unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 50);
        let before = call(src, "find", &json!(["notes", {}])).unwrap();
        let art = wait(
            start(
                src,
                "backupToFile",
                &json!([{ "directory": out, "rawKeyHex": RAW }]),
            )
            .unwrap(),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let unrelated = dir.path().join("src.db");
        assert!(!crate::backup_exclusion::is_excluded(&unrelated).unwrap());

        for (dest_pass, salt_expected) in [(None, false), (Some("dest pass"), true)] {
            let mut args = json!({
                "source": art["path"], "directory": dir.path(), "rawKeyHex": RAW,
                "excludeFromBackup": true,
            });
            if let Some(p) = dest_pass {
                args["destination"] = json!({ "passphrase": p });
            }
            let r = wait(start(std::ptr::null_mut(), "restoreBackup", &json!([args])).unwrap())
                .unwrap();
            assert_eq!(r["excludedFromBackup"], true);
            let db = std::path::PathBuf::from(r["path"].as_str().unwrap());
            assert!(
                crate::backup_exclusion::is_excluded(&db).unwrap(),
                "database"
            );
            let mut salt = db.as_os_str().to_owned();
            salt.push(".taladb-salt");
            let salt = std::path::PathBuf::from(salt);
            assert_eq!(salt.exists(), salt_expected);
            if salt_expected {
                assert!(crate::backup_exclusion::is_excluded(&salt).unwrap(), "salt");
            }
            let h = open(&db, dest_pass);
            assert_eq!(call(h, "find", &json!(["notes", {}])).unwrap(), before);
            unsafe { taladb_close(h) };
            // Still excluded after an open and close.
            assert!(crate::backup_exclusion::is_excluded(&db).unwrap());
        }
        // Without the option nothing changes for a restore (the policy is the
        // caller's), and the unrelated source database was never touched.
        let r = wait(
            start(
                std::ptr::null_mut(),
                "restoreBackup",
                &json!([{ "source": art["path"], "directory": dir.path(), "rawKeyHex": RAW }]),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(r["excludedFromBackup"], false);
        assert!(
            !crate::backup_exclusion::is_excluded(Path::new(r["path"].as_str().unwrap())).unwrap()
        );
        assert!(!crate::backup_exclusion::is_excluded(&unrelated).unwrap());
        assert!(files(dir.path()).iter().all(|f| !f.contains(".restoring-")));
    }
}
