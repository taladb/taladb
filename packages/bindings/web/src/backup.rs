//! Browser backup, verification and restore (v0.14.0 M4-A).
//!
//! Thin, steppable wrappers over the core's authenticated jobs
//! (`taladb::backup::secure`). This file holds no second implementation of
//! the format: every byte is produced and checked by the core. The JS worker
//! drives each job one bounded step per queue turn, so other database
//! operations interleave with it.
//!
//! - Keys arrive once, are copied into zeroizing buffers and are never
//!   returned, logged or included in an error message. The core derives its
//!   keys at the start of each job, after which only derived key state is
//!   held (zeroized on drop).
//! - Backup output goes to an OPFS sync access handle that the worker
//!   created for this job alone, through the same count-checked write path
//!   as the database itself (`OpfsBackend`). Every write is checked, so a
//!   short or bogus count under quota (Chromium returns 4294967288) is an
//!   error, never a silent gap.
//! - A backup reports `finished` only after the core's final chunk and the
//!   handle's flush both succeeded (RB-M2-04). The worker publishes the
//!   artifact only then.
//! - Restore writes into a fresh, empty staging file in a private OPFS
//!   directory. The worker publishes it (see `taladb.worker.js`); nothing
//!   here names or moves a database.
//! - The IndexedDB fallback (M4-C), whose databases are in memory and
//!   persisted as one whole `TDBS` snapshot of at most 32 MiB: a backup
//!   writes into a bounded in-memory buffer that the worker drains after
//!   every step ([`BackupJob::take_output`]); a restore loads into a fresh
//!   in-memory database and hands back its snapshot
//!   ([`RestoreJob::finish_to_snapshot`]), which the worker stores under a
//!   new name with a no-overwrite IndexedDB `add`. The same core jobs run;
//!   only the sink and the destination differ.

use std::io::Write;

use serde_json::json;
use wasm_bindgen::prelude::*;
use web_sys::FileSystemSyncAccessHandle;
use zeroize::{Zeroize, Zeroizing};

use taladb_core::Database;
use taladb_core::backup::container::{BackupKey, Kdf, KdfLimits};
use taladb_core::backup::secure::{
    BackupManifest, BackupOptions, SecureBackupJob, SecureBackupStep, SecureRestoreJob,
    SecureRestoreOptions, SecureVerifier, VerifyOptions, inspect_backup,
};
use taladb_core::backup::{BackupProgress, Restored, StepBudget, TdbsLimits};
use taladb_core::engine::RedbBackend;

use crate::storage::opfs_backend::OpfsBackend;

/// The restore staging database's page cache: the core's, unchanged from
/// M1/M2 (32 MiB, request §3). Staging is written once, sequentially; a large
/// cache only raises peak memory.
use taladb_core::backup::DEFAULT_STAGING_CACHE_BYTES as STAGING_CACHE_BYTES;

/// Errors cross into JavaScript as plain strings: the core's own messages,
/// which never contain key material.
fn js_err(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn kdf_json(kdf: Kdf) -> serde_json::Value {
    match kdf {
        Kdf::Pbkdf2Sha256 { iterations } => {
            json!({ "kind": "pbkdf2-sha256", "iterations": iterations })
        }
        Kdf::RawKey => json!({ "kind": "raw-key" }),
    }
}

fn manifest_json(m: &BackupManifest) -> serde_json::Value {
    json!({
        "producer": m.producer,
        "storageSchema": m.storage_schema,
        "sourceEncrypted": m.source_encrypted,
        "createdAtMs": m.created_at_ms,
    })
}

fn progress_json(p: BackupProgress) -> serde_json::Value {
    json!({
        "tablesTotal": p.tables_total,
        "tablesDone": p.tables_done,
        "entriesDone": p.entries_done,
        "payloadBytes": p.bytes_written,
    })
}

/// The caller's key, owned and zeroized on drop. Exactly one of the two.
enum OwnedKey {
    Passphrase(Zeroizing<String>),
    Raw(Zeroizing<[u8; 32]>),
}

impl OwnedKey {
    fn new(passphrase: Option<String>, raw: Option<Vec<u8>>) -> Result<Self, JsValue> {
        match (passphrase, raw) {
            (Some(p), None) => Ok(Self::Passphrase(Zeroizing::new(p))),
            (None, Some(mut r)) => {
                let mut key = Zeroizing::new([0u8; 32]);
                let ok = r.len() == key.len();
                if ok {
                    key.copy_from_slice(&r);
                }
                r.zeroize();
                if ok {
                    Ok(Self::Raw(key))
                } else {
                    Err(JsValue::from_str(
                        "a raw backup key must be exactly 32 bytes",
                    ))
                }
            }
            (Some(mut p), Some(mut r)) => {
                p.zeroize();
                r.zeroize();
                Err(JsValue::from_str(
                    "pass either a passphrase or a raw key, not both",
                ))
            }
            (None, None) => Err(JsValue::from_str(
                "a backup passphrase or raw key is required",
            )),
        }
    }

    fn as_key(&self) -> BackupKey<'_> {
        match self {
            Self::Passphrase(p) => BackupKey::Passphrase(p.as_str()),
            Self::Raw(k) => BackupKey::Raw(&k[..]),
        }
    }
}

/// Sequential writes to a fresh OPFS file through the database's own
/// count-checked path; `flush` is the handle's.
struct HandleWriter {
    opfs: OpfsBackend,
    offset: u64,
}

impl Write for HandleWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.opfs.write_at(self.offset, buf)?;
        self.offset = self
            .offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other("backup artifact offset overflow"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.opfs.flush_handle()
    }
}

/// A bounded in-memory sink for the IndexedDB fallback. The worker drains it
/// after every step, so it holds about one step of output at a time; the
/// whole artifact is capped at `max` bytes.
struct MemoryWriter {
    buf: Vec<u8>,
    total: u64,
    max: u64,
}

impl Write for MemoryWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let total = self
            .total
            .checked_add(buf.len() as u64)
            .filter(|&t| t <= self.max)
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "backup exceeds the IndexedDB fallback's limit of {} bytes; use a browser with OPFS for larger databases",
                    self.max
                ))
            })?;
        self.buf.extend_from_slice(buf);
        self.total = total;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Where a backup's artifact bytes go.
enum Sink {
    /// An OPFS file of its own.
    Handle(HandleWriter),
    /// Memory, drained by the worker after every step (IndexedDB fallback).
    Memory(MemoryWriter),
}

impl Sink {
    fn written(&self) -> u64 {
        match self {
            Self::Handle(h) => h.offset,
            Self::Memory(m) => m.total,
        }
    }
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Handle(h) => h.write(buf),
            Self::Memory(m) => m.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Handle(h) => h.flush(),
            Self::Memory(m) => m.flush(),
        }
    }
}

fn budget(max_bytes: u32) -> StepBudget {
    StepBudget {
        // At least one record per step; zero means the core default.
        max_bytes: if max_bytes == 0 {
            StepBudget::default().max_bytes
        } else {
            max_bytes as usize
        },
        max_records: StepBudget::default().max_records,
    }
}

// ---------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------

/// An encrypted backup in progress, writing into one OPFS file, or (the
/// IndexedDB fallback) into memory that the worker drains every step.
#[wasm_bindgen]
pub struct BackupJob {
    job: Option<SecureBackupJob>,
    out: Sink,
}

pub(crate) fn begin_backup(
    db: &Database,
    out: FileSystemSyncAccessHandle,
    passphrase: Option<String>,
    raw_key: Option<Vec<u8>>,
    iterations: Option<u32>,
) -> Result<BackupJob, JsValue> {
    let key = OwnedKey::new(passphrase, raw_key)?;
    let size = out
        .get_size()
        .map_err(|_| JsValue::from_str("backup output is not readable"))?;
    if size != 0.0 {
        return Err(JsValue::from_str(
            "backup output must be a new, empty file; nothing was written",
        ));
    }
    let options = BackupOptions {
        iterations: iterations.unwrap_or(BackupOptions::default().iterations),
    };
    // Key derivation (PBKDF2 for a passphrase) runs here, before the
    // snapshot is taken.
    let job = taladb_core::backup::secure::begin_secure_backup(db, key.as_key(), &options)
        .map_err(js_err)?;
    drop(key);
    Ok(BackupJob {
        job: Some(job),
        out: Sink::Handle(HandleWriter {
            opfs: OpfsBackend::from_handle(out),
            offset: 0,
        }),
    })
}

/// A backup of an IndexedDB-fallback (in-memory) database into memory. The
/// artifact is capped at `max_artifact_bytes`; past it the step fails and the
/// job ends.
pub(crate) fn begin_backup_to_memory(
    db: &Database,
    passphrase: Option<String>,
    raw_key: Option<Vec<u8>>,
    iterations: Option<u32>,
    max_artifact_bytes: f64,
) -> Result<BackupJob, JsValue> {
    if !(max_artifact_bytes.is_finite() && max_artifact_bytes >= 1.0) {
        return Err(JsValue::from_str(
            "maxArtifactBytes must be a positive number",
        ));
    }
    let key = OwnedKey::new(passphrase, raw_key)?;
    let options = BackupOptions {
        iterations: iterations.unwrap_or(BackupOptions::default().iterations),
    };
    let job = taladb_core::backup::secure::begin_secure_backup(db, key.as_key(), &options)
        .map_err(js_err)?;
    drop(key);
    Ok(BackupJob {
        job: Some(job),
        out: Sink::Memory(MemoryWriter {
            buf: Vec::new(),
            // Finite and at least 1 by the check above; saturates at u64::MAX.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            max: max_artifact_bytes as u64,
            total: 0,
        }),
    })
}

#[wasm_bindgen]
impl BackupJob {
    /// The 16-byte backup id, hex. Also authenticated inside the artifact.
    #[wasm_bindgen(js_name = backupId)]
    pub fn backup_id(&self) -> Option<String> {
        self.job.as_ref().map(|j| hex(&j.backup_id()))
    }

    /// Write the next part of the artifact: about `max_bytes` of payload (0
    /// for the default, 1 MiB), at least one record. Returns JSON:
    /// `{"state":"pending","progress":{…},"artifactBytes":n}` or
    /// `{"state":"finished",…}`. `finished` means the final chunk is written
    /// and the file flushed; any error ends the job and what was written is
    /// not a valid artifact.
    pub fn step(&mut self, max_bytes: u32) -> Result<String, JsValue> {
        let job = self
            .job
            .as_mut()
            .ok_or_else(|| JsValue::from_str("backup job has already ended"))?;
        let result = job.step(&mut self.out, budget(max_bytes));
        match result {
            Ok(SecureBackupStep::Pending(p)) => Ok(json!({
                "state": "pending",
                "progress": progress_json(p),
                "artifactBytes": self.out.written(),
                "holdsTransaction": job.holds_transaction(),
            })
            .to_string()),
            Ok(SecureBackupStep::Finished(info)) => {
                self.job = None;
                Ok(json!({
                    "state": "finished",
                    "backupId": hex(&info.backup_id),
                    "artifactBytes": info.artifact_bytes,
                    "tables": info.tables,
                    "entries": info.entries,
                    "payloadBytes": info.tdbs_bytes,
                })
                .to_string())
            }
            Err(e) => {
                self.job = None;
                Err(js_err(e))
            }
        }
    }

    /// The artifact bytes written since the last call, for an in-memory
    /// backup (IndexedDB fallback); empty for an OPFS one. Call after every
    /// step, the finishing one included, and keep the pieces in order.
    #[wasm_bindgen(js_name = takeOutput)]
    pub fn take_output(&mut self) -> Vec<u8> {
        match &mut self.out {
            Sink::Memory(m) => std::mem::take(&mut m.buf),
            Sink::Handle(_) => Vec::new(),
        }
    }

    /// Whether the job still holds its read transaction.
    #[wasm_bindgen(js_name = holdsTransaction)]
    pub fn holds_transaction(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(SecureBackupJob::holds_transaction)
    }

    /// Cancel: release the read transaction and the key state now. Nothing
    /// more is written. Idempotent.
    pub fn cancel(&mut self) {
        if let Some(mut job) = self.job.take() {
            job.cancel();
        }
    }
}

// ---------------------------------------------------------------------------
// Verify and inspect
// ---------------------------------------------------------------------------

fn kdf_limits(max_iterations: Option<u32>) -> KdfLimits {
    let mut limits = KdfLimits::default();
    if let Some(m) = max_iterations {
        limits.max_iterations = limits.max_iterations.min(m);
    }
    limits
}

fn tdbs_limits(max_payload_bytes: Option<f64>) -> Result<TdbsLimits, JsValue> {
    let mut limits = TdbsLimits::default();
    if let Some(n) = max_payload_bytes {
        if !(n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0) {
            return Err(JsValue::from_str(
                "maxBytes must be a nonnegative safe integer",
            ));
        }
        // Only lowers the default ceiling.
        limits.max_input_bytes = limits.max_input_bytes.min(n as u64);
    }
    Ok(limits)
}

/// A verification in progress: authenticates and checks an artifact,
/// writing nothing anywhere.
#[wasm_bindgen]
pub struct VerifyJob {
    verifier: Option<SecureVerifier>,
}

#[wasm_bindgen]
impl VerifyJob {
    /// Start verifying with the backup's passphrase or raw key.
    /// `max_iterations` lowers the accepted PBKDF2 cost (≤ 2,000,000);
    /// `max_bytes` lowers the accepted payload size.
    #[wasm_bindgen(constructor)]
    pub fn new(
        passphrase: Option<String>,
        raw_key: Option<Vec<u8>>,
        max_iterations: Option<u32>,
        max_bytes: Option<f64>,
    ) -> Result<Self, JsValue> {
        let key = OwnedKey::new(passphrase, raw_key)?;
        let options = VerifyOptions {
            kdf: kdf_limits(max_iterations),
            limits: tdbs_limits(max_bytes)?,
        };
        let verifier = SecureVerifier::new(key.as_key(), &options).map_err(js_err)?;
        Ok(Self {
            verifier: Some(verifier),
        })
    }

    /// Feed the next bytes of the artifact (any split).
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        let v = self
            .verifier
            .as_mut()
            .ok_or_else(|| JsValue::from_str("verification has already ended"))?;
        let r = v.push(bytes);
        if r.is_err() {
            self.verifier = None;
        }
        r.map_err(js_err)
    }

    /// End of the artifact: authenticates the final chunk and the trailer.
    pub fn finish(&mut self) -> Result<String, JsValue> {
        let v = self
            .verifier
            .take()
            .ok_or_else(|| JsValue::from_str("verification has already ended"))?;
        let ok = v.finish().map_err(js_err)?;
        Ok(json!({
            "backupId": hex(&ok.backup_id),
            "kdf": kdf_json(ok.kdf),
            "manifest": manifest_json(&ok.manifest),
            "tables": ok.trailer.tables,
            "entries": ok.trailer.entries,
            "payloadBytes": ok.trailer.tdbs_bytes,
            "artifactBytes": ok.artifact_bytes,
        })
        .to_string())
    }

    pub fn cancel(&mut self) {
        self.verifier = None;
    }
}

/// What an artifact's 96-byte header says. **Unauthenticated**: anyone can
/// write any header. Use `VerifyJob` to establish anything.
#[wasm_bindgen(js_name = inspectBackupHeader)]
pub fn inspect_backup_header(header: &[u8]) -> Result<String, JsValue> {
    let h = inspect_backup(&mut &header[..]).map_err(js_err)?;
    Ok(json!({
        "containerVersion": h.container_version,
        "payloadFormat": h.payload_format,
        "chunkSize": h.chunk_size,
        "kdf": kdf_json(h.kdf),
        "backupId": hex(&h.backup_id),
        "authenticated": false,
    })
    .to_string())
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

/// A restore in progress, into a fresh staging file that the worker created
/// for it alone. The worker publishes the file after `finish` succeeds.
#[wasm_bindgen]
pub struct RestoreJob {
    job: Option<SecureRestoreJob>,
    /// An in-memory restore's manifest, once finished.
    manifest: Option<String>,
}

#[wasm_bindgen]
impl RestoreJob {
    /// `staging` is the sync handle of an empty file in the worker's private
    /// staging directory. `destination_passphrase` encrypts the restored
    /// database under `salt` (16 fresh random bytes the worker generated and
    /// stored beside the staging file); with no passphrase, `salt` must be
    /// absent. An encrypted source restores into a plaintext destination only
    /// with `allow_plaintext_destination`.
    #[wasm_bindgen(constructor)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        staging: FileSystemSyncAccessHandle,
        salt: Option<Vec<u8>>,
        destination_passphrase: Option<String>,
        passphrase: Option<String>,
        raw_key: Option<Vec<u8>>,
        allow_plaintext_destination: bool,
        max_iterations: Option<u32>,
        max_bytes: Option<f64>,
    ) -> Result<Self, JsValue> {
        let key = OwnedKey::new(passphrase, raw_key)?;
        let size = staging
            .get_size()
            .map_err(|_| JsValue::from_str("restore staging is not readable"))?;
        if size != 0.0 {
            return Err(JsValue::from_str(
                "restore staging must be a new, empty file",
            ));
        }
        let salt = match salt {
            None => None,
            Some(s) => Some(
                <[u8; 16]>::try_from(s.as_slice())
                    .map_err(|_| JsValue::from_str("a destination salt is 16 bytes"))?,
            ),
        };
        let mut options = SecureRestoreOptions {
            kdf: kdf_limits(max_iterations),
            allow_plaintext_destination,
            ..SecureRestoreOptions::default()
        };
        options.restore.limits = tdbs_limits(max_bytes)?;
        options.restore.destination_passphrase = destination_passphrase.map(Zeroizing::new);
        let raw = RedbBackend::open_with_redb_backend_and_cache(
            OpfsBackend::from_handle(staging),
            Some(STAGING_CACHE_BYTES),
        )
        .map_err(js_err)?;
        let job = SecureRestoreJob::into_fresh_backend(Box::new(raw), salt, key.as_key(), &options)
            .map_err(js_err)?;
        Ok(Self {
            job: Some(job),
            manifest: None,
        })
    }

    /// A restore into a fresh in-memory database, for the IndexedDB fallback.
    /// There is no encrypted destination: the fallback cannot encrypt at
    /// rest, so an encrypted source restores only with
    /// `allow_plaintext_destination`. `max_bytes` lowers the payload ceiling;
    /// the worker passes the fallback's 32 MiB snapshot limit.
    #[wasm_bindgen(js_name = inMemory)]
    pub fn in_memory(
        passphrase: Option<String>,
        raw_key: Option<Vec<u8>>,
        allow_plaintext_destination: bool,
        max_iterations: Option<u32>,
        max_bytes: Option<f64>,
    ) -> Result<Self, JsValue> {
        let key = OwnedKey::new(passphrase, raw_key)?;
        let mut options = SecureRestoreOptions {
            kdf: kdf_limits(max_iterations),
            allow_plaintext_destination,
            ..SecureRestoreOptions::default()
        };
        options.restore.limits = tdbs_limits(max_bytes)?;
        let raw = RedbBackend::open_in_memory().map_err(js_err)?;
        let job = SecureRestoreJob::into_fresh_backend(Box::new(raw), None, key.as_key(), &options)
            .map_err(js_err)?;
        Ok(Self {
            job: Some(job),
            manifest: None,
        })
    }

    /// End of the artifact for an in-memory restore: authenticate the final
    /// chunk and the trailer, validate and migrate (as [`finish`](Self::finish)
    /// does), then return the restored database as one `TDBS` snapshot of at
    /// most `max_bytes`, the IndexedDB fallback's persisted form. The manifest
    /// is then available from [`manifest`](Self::manifest).
    #[wasm_bindgen(js_name = finishToSnapshot)]
    pub fn finish_to_snapshot(&mut self, max_bytes: u32) -> Result<Vec<u8>, JsValue> {
        let job = self
            .job
            .take()
            .ok_or_else(|| JsValue::from_str("restore job has already ended"))?;
        let (manifest, restored) = job.finish().map_err(js_err)?;
        let Restored::Database(db) = restored;
        let snapshot = db
            .export_snapshot_with_limit(max_bytes as usize)
            .map_err(js_err)?;
        drop(db);
        self.manifest = Some(json!({ "manifest": manifest_json(&manifest) }).to_string());
        Ok(snapshot)
    }

    /// The finished in-memory restore's manifest JSON (as `finish` returns).
    pub fn manifest(&self) -> Option<String> {
        self.manifest.clone()
    }

    /// Feed the next bytes of the artifact (any split). Returns the artifact
    /// bytes accepted so far. An error ends the job; staging is released.
    pub fn push(&mut self, bytes: &[u8]) -> Result<f64, JsValue> {
        let job = self
            .job
            .as_mut()
            .ok_or_else(|| JsValue::from_str("restore job has already ended"))?;
        match job.push(bytes) {
            Ok(()) => Ok(job.bytes_read() as f64),
            Err(e) => {
                self.job = None;
                Err(js_err(e))
            }
        }
    }

    /// End of the artifact: authenticate the final chunk and the trailer,
    /// validate, migrate, flush and close the staging database. Returns the
    /// manifest as JSON. The staging handle may be closed afterwards.
    pub fn finish(&mut self) -> Result<String, JsValue> {
        let job = self
            .job
            .take()
            .ok_or_else(|| JsValue::from_str("restore job has already ended"))?;
        let (manifest, restored) = job.finish().map_err(js_err)?;
        // On wasm32 a restore into a backend is the only kind there is.
        let Restored::Database(db) = restored;
        db.flush().map_err(js_err)?;
        db.close().map_err(js_err)?;
        Ok(json!({ "manifest": manifest_json(&manifest) }).to_string())
    }

    /// Cancel and release staging now. Idempotent.
    pub fn cancel(&mut self) {
        if let Some(mut job) = self.job.take() {
            job.cancel();
        }
    }
}
