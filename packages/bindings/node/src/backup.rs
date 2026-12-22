//! Encrypted backup and restore for Node.js (v0.14.0 M4-C). PROVISIONAL.
//!
//! A thin binding over the core's shared native file layer,
//! `taladb::backup::files`, which the C FFI (React Native) uses too: the same
//! artifact names, the same no-replace publication, the same restore staging.
//! Nothing here reads or writes the backup format.
//!
//! **Off the event loop.** Backup, verify and restore run on a thread of
//! their own, one per job, at most [`MAX_JOBS`] at once (the FFI's limit); a
//! caller that starts more gets an error, not a queue. They do not use the
//! libuv thread pool: a long backup would hold one of its four threads (file
//! system, DNS and crypto calls of the whole process) for its duration. Key
//! derivation, snapshot reads, encryption, file I/O, verification and
//! publication all happen on that thread. Only argument conversion, a key
//! copy and the thread start run on the JavaScript thread.
//!
//! **Results.** Each start returns `{ job, result }`: `result` is a promise
//! settled from the job thread through a thread-safe function, which also
//! keeps the event loop alive until the job ends (like a pending `fs` call).
//! Every path settles it, a panic included. `job.status()` reads progress
//! counters and `job.cancel()` requests cancellation; neither waits.
//!
//! **Worker threads and exit.** A worker that ends (or is terminated), or a
//! process that calls `process.exit()`, while its jobs run cancels them from
//! the environment's cleanup hook: they stop at their next step and remove
//! what they created, and their promises are never touched again (Node has
//! destroyed them; see [`Gate`]).
//!
//! **Paths.** A relative path is resolved against the process's current
//! working directory when the job starts (`process.cwd()`); a path with a
//! `..` component is refused.

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use napi::bindgen_prelude::AsyncTask;
use napi::{CleanupEnvHook, Env, JsBuffer, JsObject, JsUnknown, Task, ValueType};
use napi_derive::napi;
use serde_json::{Value as Json, json};
use taladb_core::Database;
use taladb_core::backup::container::{BackupKey, Kdf, KdfLimits};
use taladb_core::backup::files::{self, FileError, FileJob, Stage};
use taladb_core::backup::secure::{
    BackupManifest, BackupOptions, SecureRestoreOptions, VerifyOptions,
};
use taladb_core::backup::{StepBudget, TdbsLimits};
use zeroize::Zeroizing;

/// Backup, verify and restore jobs running at once in this process.
pub const MAX_JOBS: usize = 16;
/// Largest `stepBytes`: the payload per step (default 1 MiB).
const MAX_STEP_BYTES: u32 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// An engine error carries its code, as every other Node binding error does
/// (`Code: message`); a file-level message passes through unchanged.
fn file_error(e: FileError) -> napi::Error {
    match e {
        FileError::Engine(e) => napi::Error::from_reason(format!("{}: {}", e.code(), e)),
        other => napi::Error::from_reason(other.to_string()),
    }
}

fn reason(m: impl Into<String>) -> napi::Error {
    napi::Error::from_reason(m.into())
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

/// The caller's key, owned and zeroized on drop.
enum OwnedKey {
    Passphrase(Zeroizing<String>),
    Raw(Zeroizing<[u8; 32]>),
}

impl OwnedKey {
    /// Exactly one of the two, each checked by type here with a fixed
    /// message: napi's own conversion errors quote the value they refused,
    /// which for a key would put it in the error. The passphrase is copied
    /// into a zeroizing string; the raw key is copied out of the caller's
    /// buffer, which the TypeScript client then overwrites.
    fn new(passphrase: Option<JsUnknown>, raw_key: Option<JsUnknown>) -> napi::Result<Self> {
        let passphrase = secret_string(passphrase, "passphrase")?;
        let raw_key = secret_key(raw_key)?;
        match (passphrase, raw_key) {
            (Some(p), None) => {
                if p.is_empty() {
                    return Err(reason("passphrase must be a nonempty string"));
                }
                Ok(Self::Passphrase(p))
            }
            (None, Some(k)) => Ok(Self::Raw(k)),
            (Some(_), Some(_)) => Err(reason("pass either a passphrase or a raw key, not both")),
            (None, None) => Err(reason("a backup passphrase or raw key is required")),
        }
    }

    fn as_key(&self) -> BackupKey<'_> {
        match self {
            Self::Passphrase(p) => BackupKey::Passphrase(p.as_str()),
            Self::Raw(k) => BackupKey::Raw(&k[..]),
        }
    }
}

/// A secret string option: absent, or a string. Anything else is refused
/// without quoting it.
fn secret_string(v: Option<JsUnknown>, name: &str) -> napi::Result<Option<Zeroizing<String>>> {
    let Some(v) = v else { return Ok(None) };
    match v.get_type()? {
        ValueType::Undefined | ValueType::Null => Ok(None),
        ValueType::String => Ok(Some(Zeroizing::new(
            v.coerce_to_string()?.into_utf8()?.into_owned()?,
        ))),
        _ => Err(reason(format!("{name} must be a string"))),
    }
}

/// A raw key option: absent, or a `Buffer` of exactly 32 bytes, copied.
fn secret_key(v: Option<JsUnknown>) -> napi::Result<Option<Zeroizing<[u8; 32]>>> {
    let Some(v) = v else { return Ok(None) };
    match v.get_type()? {
        ValueType::Undefined | ValueType::Null => return Ok(None),
        ValueType::Object if v.is_buffer()? => {}
        _ => return Err(reason("rawKey must be a Buffer of 32 bytes")),
    }
    let buf = JsBuffer::try_from(v)?.into_value()?;
    let bytes: &[u8] = &buf;
    let mut key = Zeroizing::new([0u8; 32]);
    if bytes.len() != key.len() {
        return Err(reason("a raw backup key must be exactly 32 bytes"));
    }
    key.copy_from_slice(bytes);
    Ok(Some(key))
}

/// Resolve `path` against the current working directory if it is relative,
/// then refuse an empty path or one with a `..` component.
fn path_arg(path: &str, name: &str) -> napi::Result<PathBuf> {
    if path.is_empty() {
        return Err(reason(format!("{name} must be a nonempty path")));
    }
    let p = Path::new(path);
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| reason(format!("{name}: cannot resolve a relative path: {e}")))?
            .join(p)
    };
    // `.` components are dropped (`Path::components` normalises them away,
    // except a leading one, which an absolute path cannot have); `..` is
    // kept, and refused below.
    let p: PathBuf = p.components().collect();
    files::check_path(&p, name).map_err(file_error)?;
    Ok(p)
}

fn kdf_limits(max_iterations: Option<u32>) -> KdfLimits {
    let mut limits = KdfLimits::default();
    if let Some(m) = max_iterations {
        limits.max_iterations = limits.max_iterations.min(m);
    }
    limits
}

/// `maxBytes` arrives as a JavaScript number: a positive safe integer.
fn tdbs_limits(max_bytes: Option<f64>) -> napi::Result<TdbsLimits> {
    let mut limits = TdbsLimits::default();
    if let Some(n) = max_bytes {
        if !(n.is_finite() && n >= 1.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0) {
            return Err(reason("maxBytes must be a positive safe integer"));
        }
        // In range by the check above. Only lowers the default ceiling.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = n as u64;
        limits.max_input_bytes = limits.max_input_bytes.min(n);
    }
    Ok(limits)
}

/// `db.startBackup(options)`.
#[napi(object)]
pub struct BackupToFileOptions {
    /// Directory the artifact is written to. Must exist.
    pub directory: String,
    #[napi(ts_type = "string")]
    pub passphrase: Option<JsUnknown>,
    /// 32 bytes of key material.
    #[napi(ts_type = "Buffer")]
    pub raw_key: Option<JsUnknown>,
    /// PBKDF2 iterations for a passphrase (600,000 to 2,000,000).
    pub iterations: Option<u32>,
    /// Payload bytes per step (default 1 MiB).
    pub step_bytes: Option<u32>,
}

/// `startVerifyBackup(options)`.
#[napi(object)]
pub struct VerifyFileOptions {
    pub source: String,
    #[napi(ts_type = "string")]
    pub passphrase: Option<JsUnknown>,
    #[napi(ts_type = "Buffer")]
    pub raw_key: Option<JsUnknown>,
    pub max_iterations: Option<u32>,
    pub max_bytes: Option<f64>,
}

/// `startRestoreBackup(options)`.
#[napi(object)]
pub struct RestoreFileOptions {
    pub source: String,
    /// Directory the new database is created in. Must exist.
    pub directory: String,
    #[napi(ts_type = "string")]
    pub passphrase: Option<JsUnknown>,
    #[napi(ts_type = "Buffer")]
    pub raw_key: Option<JsUnknown>,
    /// Encrypt the restored database under this passphrase, with a fresh salt.
    #[napi(ts_type = "string")]
    pub destination_passphrase: Option<JsUnknown>,
    pub allow_plaintext_destination: Option<bool>,
    pub max_iterations: Option<u32>,
    pub max_bytes: Option<f64>,
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// A running backup, verification or restore: progress and cancellation.
/// Dropping it (garbage collection) does not cancel the job.
#[napi]
pub struct BackupJob {
    job: Arc<FileJob>,
}

#[napi]
impl BackupJob {
    /// Progress counters, read without waiting.
    #[napi(
        ts_return_type = "{ stage: 'backup' | 'verify' | 'restore'; bytes: number; \
                             totalBytes: number | null; tablesDone: number; tablesTotal: number; \
                             entriesDone: number; cancelRequested: boolean }"
    )]
    pub fn status(&self) -> Json {
        let p = self.job.progress();
        json!({
            "stage": p.stage.as_str(),
            "bytes": p.bytes,
            "totalBytes": p.total_bytes,
            "tablesDone": p.tables_done,
            "tablesTotal": p.tables_total,
            "entriesDone": p.entries_done,
            "cancelRequested": p.cancel_requested,
        })
    }

    /// Request cancellation. The job stops at its next step (key derivation
    /// cannot be interrupted; a cancel during it applies when it ends) and
    /// removes what it created; its result then rejects (naming any file it
    /// could not remove). Idempotent; does nothing once the job has ended.
    #[napi]
    pub fn cancel(&self) {
        self.job.cancel();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded values are a flag and a map whose every update is a single
    // assignment, insert or remove: a panic elsewhere cannot leave them
    // half-written.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a job's promise may still be settled. Node destroys a promise's
/// thread-safe function when its environment (the main thread at exit, or a
/// worker) is torn down; a job thread that settled it after that would touch
/// freed memory and abort the process. The environment's cleanup hook for
/// the job closes the gate (and cancels the job) under the same lock the job
/// thread holds while settling, so a settle either completes before teardown
/// or never happens.
struct Gate {
    open: Mutex<bool>,
}

type HookData = (Arc<Gate>, Weak<FileJob>);

thread_local! {
    /// Cleanup hooks of this JavaScript thread's running jobs, by gate
    /// address. An environment lives on one thread, so this needs no lock.
    /// A hook is removed when its job's promise settles, or runs (and is
    /// dropped by Node) when the environment is torn down.
    static HOOKS: RefCell<HashMap<usize, CleanupEnvHook<HookData>>> = RefCell::new(HashMap::new());
}

/// Register the job's cleanup hook. Called after the job's promise (and so
/// its thread-safe function) exists: hooks run in reverse order of
/// registration, so this one runs before Node destroys that function.
fn guard(env: &mut Env, job: &Arc<FileJob>) -> napi::Result<(Arc<Gate>, usize)> {
    let gate = Arc::new(Gate {
        open: Mutex::new(true),
    });
    let key = Arc::as_ptr(&gate) as usize;
    let hook = env.add_env_cleanup_hook(
        (Arc::clone(&gate), Arc::downgrade(job)),
        |(gate, job): HookData| {
            *lock(&gate.open) = false;
            if let Some(job) = job.upgrade() {
                job.cancel();
            }
        },
    )?;
    HOOKS.with(|h| h.borrow_mut().insert(key, hook));
    Ok((gate, key))
}

/// On the JavaScript thread, as the promise settles: the hook is no longer
/// needed.
fn unguard(env: &mut Env, key: usize) {
    if let Some(hook) = HOOKS.with(|h| h.borrow_mut().remove(&key)) {
        // Fails only for an environment already being torn down, whose
        // hooks Node releases itself.
        let _ = env.remove_env_cleanup_hook(hook);
    }
}

static LIVE: AtomicUsize = AtomicUsize::new(0);

/// One of the [`MAX_JOBS`] slots, given back when the job thread ends.
struct Slot;

impl Slot {
    fn take() -> napi::Result<Self> {
        LIVE.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n < MAX_JOBS).then_some(n + 1)
        })
        .map(|_| Self)
        .map_err(|_| {
            reason(format!(
                "too many backup jobs in flight (limit {MAX_JOBS}); wait for one to end"
            ))
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

type Resolver = Box<dyn FnOnce(Env) -> napi::Result<Json> + Send>;
type Deferred = napi::JsDeferred<Json, Resolver>;

/// Start `work` on a thread of its own and return `{ job, result }`. The
/// thread waits for the promise, which is created, guarded and wrapped only
/// once the thread exists: a thread that cannot be started leaves no
/// promise, and a failure after the promise exists rejects it, cancels the
/// job and drops its hook, so nothing runs or settles unseen. The thread
/// settles the promise on every path, a panic included, unless its
/// environment was torn down first (see [`Gate`]).
fn start(
    env: &mut Env,
    stage: Stage,
    work: impl FnOnce(&FileJob) -> Result<Json, napi::Error> + Send + 'static,
) -> napi::Result<JsObject> {
    let slot = Slot::take()?;
    let job = Arc::new(FileJob::new(stage));
    let (tx, rx) = mpsc::sync_channel::<(Deferred, Arc<Gate>, usize)>(1);
    let thread_job = Arc::clone(&job);
    std::thread::Builder::new()
        .name(format!("taladb-{}", stage.as_str()))
        .spawn(move || {
            let _slot = slot;
            // No promise (it could not be set up): nothing to run or report.
            let Ok((deferred, gate, key)) = rx.recv() else {
                return;
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| work(&thread_job)))
                .unwrap_or_else(|_| Err(reason("internal error in a TalaDB backup job")));
            let open = lock(&gate.open);
            if *open {
                // Settled through the resolver even on failure, so that the
                // JavaScript thread always drops the job's cleanup hook.
                deferred.resolve(Box::new(move |mut env: Env| {
                    unguard(&mut env, key);
                    outcome
                }));
            }
            // Otherwise the environment is gone, and with it the promise and
            // its thread-safe function: nothing may be called.
            drop(open);
        })
        .map_err(|e| reason(format!("cannot start a backup job thread: {e}")))?;
    // From here an error drops `tx`, and the waiting thread ends unused.
    let (deferred, promise) = env.create_deferred::<Json, Resolver>()?;
    let wrapped = guard(env, &job).and_then(|(gate, key)| {
        let out = (|| {
            let mut out = env.create_object()?;
            out.set_named_property(
                "job",
                BackupJob {
                    job: Arc::clone(&job),
                }
                .into_instance(*env)?,
            )?;
            out.set_named_property("result", promise)?;
            Ok(out)
        })();
        match out {
            Ok(out) => Ok((out, gate, key)),
            Err(e) => {
                unguard(env, key);
                Err(e)
            }
        }
    });
    let (out, gate, key) = match wrapped {
        Ok(v) => v,
        Err(e) => {
            deferred.reject(reason("backup job could not be started"));
            return Err(e);
        }
    };
    // The thread is waiting; a send fails only if it is gone, and gives the
    // promise back to be rejected here.
    if let Err(mpsc::SendError((deferred, _, _))) = tx.send((deferred, gate, key)) {
        job.cancel();
        unguard(env, key);
        deferred.reject(reason("backup job thread ended before it started"));
        return Err(reason("backup job thread ended before it started"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Result shapes (the FFI's and the browser binding's)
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

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// `db.startBackup(options)`, for `TalaDbNode` in `lib.rs`.
pub(crate) fn start_backup(
    env: &mut Env,
    db: Database,
    options: BackupToFileOptions,
) -> napi::Result<JsObject> {
    let BackupToFileOptions {
        directory,
        passphrase,
        raw_key,
        iterations,
        step_bytes,
    } = options;
    let key = OwnedKey::new(passphrase, raw_key)?;
    let directory = path_arg(&directory, "directory")?;
    let mut backup = BackupOptions::default();
    if let Some(i) = iterations {
        backup.iterations = i;
    }
    let mut budget = StepBudget::default();
    match step_bytes {
        Some(n) if n == 0 || n > MAX_STEP_BYTES => {
            return Err(reason(format!(
                "stepBytes must be an integer from 1 to {MAX_STEP_BYTES}"
            )));
        }
        Some(n) => {
            budget.max_bytes = usize::try_from(n).map_err(|_| reason("stepBytes is too large"))?;
        }
        None => {}
    }
    start(env, Stage::Backup, move |job| {
        let out = files::backup_to_directory(&db, &directory, key.as_key(), &backup, budget, job)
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
    })
}

/// Authenticate a `.tdbk` file completely and check its structure, writing
/// nothing. Returns `{ job, result }`.
#[napi(
    js_name = "startVerifyBackup",
    ts_return_type = "{ job: BackupJob; result: Promise<any> }"
)]
pub fn start_verify_backup(mut env: Env, options: VerifyFileOptions) -> napi::Result<JsObject> {
    let VerifyFileOptions {
        source,
        passphrase,
        raw_key,
        max_iterations,
        max_bytes,
    } = options;
    let key = OwnedKey::new(passphrase, raw_key)?;
    let source = path_arg(&source, "source")?;
    let verify = VerifyOptions {
        kdf: kdf_limits(max_iterations),
        limits: tdbs_limits(max_bytes)?,
    };
    start(&mut env, Stage::Verify, move |job| {
        let ok = files::verify_file(&source, key.as_key(), &verify, job).map_err(file_error)?;
        Ok(json!({
            "backupId": files::hex(&ok.backup_id),
            "kdf": kdf_json(ok.kdf),
            "manifest": manifest_json(&ok.manifest),
            "tables": ok.trailer.tables,
            "entries": ok.trailer.entries,
            "payloadBytes": ok.trailer.tdbs_bytes,
            "artifactBytes": ok.artifact_bytes,
        }))
    })
}

/// Restore a `.tdbk` file into a new database `restored-…` in `directory`.
/// Never replaces an existing database or salt. Returns `{ job, result }`.
#[napi(
    js_name = "startRestoreBackup",
    ts_return_type = "{ job: BackupJob; result: Promise<any> }"
)]
pub fn start_restore_backup(mut env: Env, options: RestoreFileOptions) -> napi::Result<JsObject> {
    let RestoreFileOptions {
        source,
        directory,
        passphrase,
        raw_key,
        destination_passphrase,
        allow_plaintext_destination,
        max_iterations,
        max_bytes,
    } = options;
    let destination = secret_string(destination_passphrase, "destination.passphrase")?;
    let key = OwnedKey::new(passphrase, raw_key)?;
    if destination.as_ref().is_some_and(|p| p.is_empty()) {
        return Err(reason("destination.passphrase must be a nonempty string"));
    }
    let source = path_arg(&source, "source")?;
    let directory = path_arg(&directory, "directory")?;
    let mut restore = SecureRestoreOptions {
        kdf: kdf_limits(max_iterations),
        allow_plaintext_destination: allow_plaintext_destination.unwrap_or(false),
        ..SecureRestoreOptions::default()
    };
    restore.restore.limits = tdbs_limits(max_bytes)?;
    restore.restore.destination_passphrase = destination;
    start(&mut env, Stage::Restore, move |job| {
        let r = files::restore_file(&source, &directory, key.as_key(), &restore, job)
            .map_err(file_error)?;
        let leftovers: Vec<Json> = r.leftovers.iter().map(|p| path_json(p)).collect();
        Ok(json!({
            "name": r.name,
            "path": path_json(&r.path),
            "destinationEncrypted": restore.restore.destination_passphrase.is_some(),
            "manifest": manifest_json(&r.manifest),
            "leftovers": leftovers,
        }))
    })
}

pub struct InspectTask {
    source: PathBuf,
}

impl Task for InspectTask {
    type Output = Json;
    type JsValue = napi::JsUnknown;

    fn compute(&mut self) -> napi::Result<Json> {
        let h = files::inspect_file(&self.source).map_err(file_error)?;
        Ok(json!({
            "containerVersion": h.container_version,
            "payloadFormat": h.payload_format,
            "chunkSize": h.chunk_size,
            "kdf": kdf_json(h.kdf),
            "backupId": files::hex(&h.backup_id),
            "authenticated": false,
        }))
    }

    fn resolve(&mut self, env: Env, output: Json) -> napi::Result<napi::JsUnknown> {
        env.to_js_value(&output)
    }
}

/// Read a `.tdbk` file's outer header only. **Not authenticated.**
#[napi(js_name = "inspectBackupFile", ts_return_type = "Promise<any>")]
pub fn inspect_backup_file(source: String) -> napi::Result<AsyncTask<InspectTask>> {
    Ok(AsyncTask::new(InspectTask {
        source: path_arg(&source, "source")?,
    }))
}

pub struct RemoveTask {
    path: PathBuf,
}

impl Task for RemoveTask {
    type Output = bool;
    type JsValue = bool;

    fn compute(&mut self) -> napi::Result<bool> {
        files::remove_artifact(&self.path).map_err(file_error)
    }

    fn resolve(&mut self, _env: Env, output: bool) -> napi::Result<bool> {
        Ok(output)
    }
}

/// Delete a backup artifact: a regular `*.tdbk` or `*.tdbk.partial` file
/// whose content is a TDBK artifact or the beginning of one; anything else
/// is refused. Resolves `false` if it was already gone.
#[napi(js_name = "removeBackupFile", ts_return_type = "Promise<boolean>")]
pub fn remove_backup_file(path: String) -> napi::Result<AsyncTask<RemoveTask>> {
    Ok(AsyncTask::new(RemoveTask {
        path: path_arg(&path, "path")?,
    }))
}

/// Backup jobs running now in this process (diagnostics and tests).
#[napi(js_name = "backupJobsInFlight")]
pub fn backup_jobs_in_flight() -> u32 {
    u32::try_from(LIVE.load(Ordering::SeqCst)).unwrap_or(u32::MAX)
}
