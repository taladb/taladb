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
//! **Files.** The file layer itself lives in core, `taladb::backup::files`
//! (moved there unchanged in v0.14.0 M4-C so that the Node.js binding shares
//! it). This module parses arguments, keeps the job table, encodes results
//! and applies the Apple device-backup exclusion. What the file layer does:
//! - A backup writes `<directory>/<backup id>.tdbk.partial`, created
//!   exclusively and owner-only, and only after the engine reports the final
//!   chunk written and the file is synced does it give it the finished name
//!   `<backup id>.tdbk` (a hard link, or a no-replace rename on Android;
//!   refused, never replaced, if that name exists). A
//!   failed or cancelled backup removes its own partial file. A backup or
//!   restore that cannot remove its own temporary files fails with an error
//!   naming them (`files::CLEANUP_FAILED_MARKER`), never a plain cancellation.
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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use serde_json::{Value as Json, json};
use taladb_core::backup::container::{BackupKey, Kdf, KdfLimits};
use taladb_core::backup::files::{self, FileError, FileJob, Stage};
use taladb_core::backup::secure::{
    BackupManifest, BackupOptions, SecureRestoreOptions, VerifyOptions,
};
use taladb_core::backup::{StepBudget, TdbsLimits};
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
const MAX_JOB_ID_LEN: usize = 64;

// ---------------------------------------------------------------------------
// Job table
// ---------------------------------------------------------------------------

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded map's every update is a single insert or remove: a panic
    // elsewhere cannot leave it half-written, so a poisoned lock still holds
    // a usable value.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `toolJobStatus`'s JSON for a running job.
fn status_json(job: &FileJob) -> Json {
    let p = job.progress();
    let mut v = json!({
        "state": "running",
        "stage": p.stage.as_str(),
        "bytes": p.bytes,
        "totalBytes": p.total_bytes,
        "cancelRequested": p.cancel_requested,
    });
    if p.stage == Stage::Backup
        && let Some(o) = v.as_object_mut()
    {
        o.insert("tablesDone".into(), json!(p.tables_done));
        o.insert("tablesTotal".into(), json!(p.tables_total));
        o.insert("entriesDone".into(), json!(p.entries_done));
    }
    v
}

fn table() -> &'static Mutex<HashMap<String, Arc<FileJob>>> {
    static TABLE: OnceLock<Mutex<HashMap<String, Arc<FileJob>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// An entry in the job table, removed when dropped: when the operation ends
/// by any path, including an unwind on its thread.
pub(crate) struct Registration {
    id: String,
    job: Arc<FileJob>,
}

impl Registration {
    fn new(id: String, stage: Stage) -> Result<Self, String> {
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
        let job = Arc::new(FileJob::new(stage));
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
fn job_of(reg: Option<&Registration>, stage: Stage) -> Arc<FileJob> {
    reg.map_or_else(|| Arc::new(FileJob::new(stage)), |r| Arc::clone(&r.job))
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

/// An absolute path with no `..` component ([`files::check_path`]).
fn path_arg(o: &serde_json::Map<String, Json>, name: &str) -> Result<PathBuf, String> {
    let s = o
        .get(name)
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{name} must be a nonempty path"))?;
    let p = PathBuf::from(s);
    files::check_path(&p, name).map_err(|e| e.to_string())?;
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
    stage: Stage,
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
                reg: optional_job(o, Stage::Backup)?,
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
                reg: optional_job(o, Stage::Verify)?,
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
                reg: optional_job(o, Stage::Restore)?,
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
                .map_or_else(|| json!({ "state": "unknown" }), |j| status_json(j)),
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

/// An engine error keeps its code (`taladb_last_error_code`); a file-level
/// message passes through unchanged.
fn file_error(e: FileError) -> String {
    match e {
        FileError::Engine(e) => engine_error(e),
        other => other.to_string(),
    }
}

fn budget(step_bytes: Option<usize>) -> StepBudget {
    let mut b = StepBudget::default();
    if let Some(n) = step_bytes.filter(|&n| n > 0) {
        b.max_bytes = n;
    }
    b
}

// ---------------------------------------------------------------------------
// Operations: the shared file layer (`taladb::backup::files`)
// ---------------------------------------------------------------------------

fn run_backup(
    db: &TalaDbHandle,
    directory: &Path,
    key: &OwnedKey,
    iterations: Option<u32>,
    step_bytes: Option<usize>,
    reg: Option<&Registration>,
) -> Result<Json, String> {
    let job = job_of(reg, Stage::Backup);
    let mut options = BackupOptions::default();
    if let Some(i) = iterations {
        options.iterations = i;
    }
    let out = files::backup_to_directory(
        &db.db,
        directory,
        key.as_key(),
        &options,
        budget(step_bytes),
        &job,
    )
    .map_err(file_error)?;
    Ok(json!({
        "path": path_json(&out.path),
        "name": out.name,
        "directory": path_json(&out.directory),
        "size": out.size,
        "backupId": files::hex(&out.backup_id),
        "tables": out.tables,
        "entries": out.entries,
        "payloadBytes": out.payload_bytes,
        "directorySynced": out.directory_synced,
    }))
}

fn run_verify(
    source: &Path,
    key: &OwnedKey,
    options: &VerifyOptions,
    reg: Option<&Registration>,
) -> Result<Json, String> {
    let job = job_of(reg, Stage::Verify);
    let ok = files::verify_file(source, key.as_key(), options, &job).map_err(file_error)?;
    Ok(json!({
        "backupId": files::hex(&ok.backup_id),
        "kdf": kdf_json(ok.kdf),
        "manifest": manifest_json(&ok.manifest),
        "tables": ok.trailer.tables,
        "entries": ok.trailer.entries,
        "payloadBytes": ok.trailer.tdbs_bytes,
        "artifactBytes": ok.artifact_bytes,
    }))
}

fn run_restore(
    source: &Path,
    directory: &Path,
    key: &OwnedKey,
    options: &SecureRestoreOptions,
    exclude_from_backup: bool,
    reg: Option<&Registration>,
) -> Result<Json, String> {
    let job = job_of(reg, Stage::Restore);
    let restored =
        files::restore_file(source, directory, key.as_key(), options, &job).map_err(file_error)?;
    let encrypted = options.restore.destination_passphrase.is_some();
    if exclude_from_backup {
        confirm_excluded(&restored.path, encrypted)?;
    }
    let leftovers: Vec<Json> = restored.leftovers.iter().map(|p| path_json(p)).collect();
    Ok(json!({
        "name": restored.name,
        "path": path_json(&restored.path),
        "destinationEncrypted": encrypted,
        "excludedFromBackup": exclude_from_backup,
        "manifest": manifest_json(&restored.manifest),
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
    let h = files::inspect_file(source).map_err(file_error)?;
    Ok(json!({
        "containerVersion": h.container_version,
        "payloadFormat": h.payload_format,
        "chunkSize": h.chunk_size,
        "kdf": kdf_json(h.kdf),
        "backupId": files::hex(&h.backup_id),
        "authenticated": false,
    }))
}

/// Delete one artifact file ([`files::remove_artifact`]).
fn run_remove(path: &Path) -> Result<Json, String> {
    files::remove_artifact(path)
        .map(|removed| json!(removed))
        .map_err(file_error)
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

    // Name format, hex and cancel-before-attach are tested with the shared
    // file layer in core (`backup::files`).

    #[test]
    fn raw_keys_are_64_hex_characters() {
        let k = raw_key_from_hex(&"0a".repeat(32)).map(|k| *k);
        assert_eq!(k, Ok([10u8; 32]));
        assert!(raw_key_from_hex(&"0a".repeat(31)).is_err());
        assert!(raw_key_from_hex(&"zz".repeat(32)).is_err());
        assert!(raw_key_from_hex(&"0a".repeat(33)).is_err());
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

    /// M4C-D2 at the binding boundary: a restore cancelled while it reads
    /// reports its result only once its staging is gone, so the directory
    /// listed right after holds nothing (or, if it finished first, only the
    /// published database). The cancel lands at a different point each
    /// round: the race it guards against is timing-dependent (without the fix, three release runs
    /// failed at rounds 27, 57 and 144), and the core test
    /// `an_operation_returns_only_after_a_cancel_release_ends` pins it down
    /// deterministically.
    #[test]
    fn a_cancelled_restore_reports_only_after_its_staging_is_gone() {
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 2000);
        let art = call(
            src,
            "backupToFile",
            &json!([{ "directory": dir.path(), "rawKeyHex": RAW }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let size = art["size"].as_u64().unwrap();
        let (mut cancelled, mut finished) = (0, 0);
        // Each round is a durable restore: fewer in unoptimised builds.
        let rounds: u64 = if cfg!(debug_assertions) { 40 } else { 150 };
        for round in 0..rounds {
            let id = format!("r{round}");
            let args = json!([{ "source": art["path"], "directory": dest, "rawKeyHex": RAW,
                                "allowPlaintextDestination": true, "jobId": id }]);
            let job = start(std::ptr::null_mut(), "restoreBackup", &args).unwrap();
            // Cancel once a different share of the input has been read.
            let at = size * (round % 10) / 10;
            loop {
                let s = call(std::ptr::null_mut(), "toolJobStatus", &json!([id])).unwrap();
                if s["state"] != "running" || s["bytes"].as_u64().unwrap_or(0) >= at {
                    break;
                }
                std::thread::yield_now();
            }
            call(std::ptr::null_mut(), "toolJobCancel", &json!([id])).unwrap();
            let listed = match wait(job) {
                Err(e) => {
                    // The two texts the React Native client turns into an
                    // `AbortError`, and no other.
                    let plain = taladb_core::backup::files::CANCELLED_MESSAGE;
                    assert!(
                        e == plain || e == format!("invalid operation: {plain}"),
                        "round {round}: {e}"
                    );
                    cancelled += 1;
                    let left = files(&dest);
                    assert!(
                        left.is_empty(),
                        "round {round}: {left:?} after the cancel was reported"
                    );
                    left
                }
                Ok(r) => {
                    finished += 1;
                    let left = files(&dest);
                    assert_eq!(
                        left,
                        vec![r["name"].as_str().unwrap().to_owned()],
                        "round {round}"
                    );
                    left
                }
            };
            for f in listed {
                std::fs::remove_file(dest.join(f)).unwrap();
            }
        }
        assert!(
            cancelled > 0,
            "no round was cancelled ({finished} finished)"
        );
    }

    /// RB-M4CF-02 through the C ABI: a cancelled restore to an encrypted
    /// destination whose staging cannot be removed (its directory turns
    /// read-only mid-restore) fails with an error that names the staging
    /// files, never a plain cancellation; the job's slot is freed and the
    /// next job runs. POSIX only; root ignores directory permissions.
    #[cfg(unix)]
    #[test]
    fn a_cancelled_restore_whose_staging_stays_reports_it_and_frees_its_slot() {
        use std::os::unix::fs::PermissionsExt;
        let set = |d: &Path, m: u32| {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(m)).unwrap();
        };
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let probe = dir.path().join("probe");
        std::fs::create_dir(&probe).unwrap();
        set(&probe, 0o500);
        let root = std::fs::File::create(probe.join("x")).is_ok();
        set(&probe, 0o700);
        if root {
            eprintln!("skipped: read-only directories do not hold for this user");
            return;
        }
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 3000);
        let art = call(
            src,
            "backupToFile",
            &json!([{ "directory": dir.path(), "rawKeyHex": RAW }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let args = json!([{ "source": art["path"], "directory": dest, "rawKeyHex": RAW,
                            "destination": { "passphrase": "new pass" }, "jobId": "left1" }]);
        let job = start(std::ptr::null_mut(), "restoreBackup", &args).unwrap();
        // The staging database and its salt both exist.
        let t0 = std::time::Instant::now();
        loop {
            let s = call(std::ptr::null_mut(), "toolJobStatus", &json!(["left1"])).unwrap();
            assert_eq!(
                s["state"], "running",
                "the restore ended before it was cancelled"
            );
            // Not just two names: the probe link is a second, short-lived one.
            let names = files(&dest);
            if names.len() == 2 && names.iter().any(|n| n.ends_with(".taladb-salt")) {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "staging never appeared"
            );
            std::thread::yield_now();
        }
        set(&dest, 0o500);
        for _ in 0..3 {
            call(std::ptr::null_mut(), "toolJobCancel", &json!(["left1"])).unwrap();
        }
        let e = wait(job).unwrap_err();
        set(&dest, 0o700);
        let left = files(&dest);
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(
            e.contains("backup job was cancelled, but it could not remove its temporary files"),
            "{e}"
        );
        for f in &left {
            assert!(f.contains(".restoring-"), "{left:?}");
            assert!(e.contains(&dest.join(f).display().to_string()), "{e}");
        }
        assert!(!e.contains("new pass"), "{e}");
        // The slot is free: the same id runs again, and finishes.
        let s = call(std::ptr::null_mut(), "toolJobStatus", &json!(["left1"])).unwrap();
        assert_ne!(s["state"], "running");
        for f in left {
            std::fs::remove_file(dest.join(f)).unwrap();
        }
        let again = start(std::ptr::null_mut(), "restoreBackup", &args).unwrap();
        let r = wait(again).unwrap();
        assert_eq!(
            files(&dest).len(),
            2,
            "database and salt: {:?}",
            files(&dest)
        );
        assert!(r["name"].as_str().unwrap().starts_with("restored-"));
    }

    /// As above on Windows, where the staging file stays because another
    /// program holds it open without sharing delete (a scanner, say).
    #[cfg(windows)]
    #[test]
    fn windows_a_cancelled_restore_whose_staging_stays_frees_its_slot() {
        use std::os::windows::fs::OpenOptionsExt;
        let _slots = exclusive_jobs();
        let dir = tempfile::tempdir().unwrap();
        let src = open(&dir.path().join("src.db"), None);
        seed(src, 3000);
        let art = call(
            src,
            "backupToFile",
            &json!([{ "directory": dir.path(), "rawKeyHex": RAW }]),
        )
        .unwrap();
        unsafe { taladb_close(src) };
        let dest = dir.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        let args = json!([{ "source": art["path"], "directory": dest, "rawKeyHex": RAW,
                            "destination": { "passphrase": "new pass" }, "jobId": "left2" }]);
        let job = start(std::ptr::null_mut(), "restoreBackup", &args).unwrap();
        let t0 = std::time::Instant::now();
        // The staging database and its salt both exist.
        let (name, held) = loop {
            let s = call(std::ptr::null_mut(), "toolJobStatus", &json!(["left2"])).unwrap();
            assert_eq!(
                s["state"], "running",
                "the restore ended before it was cancelled"
            );
            // Not the probe's own short-lived files.
            let mut names = files(&dest);
            names.retain(|n| n.contains(".restoring-") && !n.contains(".probe"));
            if let [name, salt] = names.as_slice()
                && *salt == format!("{name}.taladb-salt")
            {
                let mut read = std::fs::OpenOptions::new();
                // FILE_SHARE_READ | FILE_SHARE_WRITE, without delete.
                read.read(true).share_mode(0x1 | 0x2);
                break (name.clone(), read.open(dest.join(name)).unwrap());
            }
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "staging never appeared"
            );
            std::thread::yield_now();
        };
        call(std::ptr::null_mut(), "toolJobCancel", &json!(["left2"])).unwrap();
        let e = wait(job).unwrap_err();
        assert!(
            e.contains("backup job was cancelled, but it could not remove its temporary files")
                && e.contains(&name),
            "{e}"
        );
        assert!(!e.contains("new pass"), "{e}");
        assert_eq!(files(&dest), [name.as_str()], "nothing was published");
        // The slot is free: the same id runs again, and finishes.
        drop(held);
        std::fs::remove_file(dest.join(&name)).unwrap();
        let again = start(std::ptr::null_mut(), "restoreBackup", &args).unwrap();
        let r = wait(again).unwrap();
        let made = r["name"].as_str().unwrap();
        assert_eq!(files(&dest), [made, &format!("{made}.taladb-salt")]);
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
