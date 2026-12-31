//! Encrypted, authenticated backups (v0.14.0 M2). **Internal**; public
//! signatures are provisional until M4.
//!
//! The container ([`super::container`]) carries one payload:
//!
//! ```text
//! payload  = manifest ‖ TDBS v1 stream ‖ trailer
//! manifest = u32 LE body_len (≤ 64 KiB) ‖ body (see `BackupManifest::encode`)
//! trailer  = u32 LE body_len (= 20) ‖ u32 tables ‖ u64 entries ‖ u64 tdbs_bytes
//! ```
//!
//! Four operations, which are not the same claim:
//!
//! | Operation | Reads | Establishes |
//! |---|---|---|
//! | [`inspect_backup`] | the 96-byte header only | nothing: what the header says, unauthenticated |
//! | [`verify_backup`] | everything | every chunk authenticated, the stream complete, the payload structurally valid (strict `TDBS` rules, trailer totals, schema version) |
//! | restore ([`SecureRestoreJob`]) | everything | the above, then the data loads, migrates and opens as a database |
//! | none of them | | that every document, vector or index entry is semantically valid. An authenticated artifact made with the right key by a buggy or hostile writer can still hold bad data; restore keeps the engine's existing per-value checks, which run when the data is read |
//!
//! **Ordering on restore.** Header (no I/O) → key-type and KDF-cost checks →
//! key derivation → constant-time key check → per-chunk authentication →
//! manifest checks (versions, features, schema, destination encryption
//! policy) → only then staging is created → the `TDBS` stream loads → the
//! final chunk authenticates and the trailer matches → only then validation,
//! migration and no-clobber publication run. A cancelled or failed job
//! publishes nothing and removes what it created.
//!
//! **Authenticated surface only (RB-M2-03).** With the production `backup`
//! feature, the jobs here are the only way into the engine from outside the
//! crate. The plaintext M1 jobs they wrap cannot be named; the checks below
//! run as doctests in a `backup` build without `backup-internals`.
#![cfg_attr(
    all(feature = "backup", not(feature = "backup-internals")),
    doc = "```compile_fail\nlet _ = taladb::backup::begin_backup;\n```",
    doc = "```compile_fail\nfn f(_: taladb::backup::BackupJob) {}\n```",
    doc = "```compile_fail\nfn f(_: taladb::backup::writer::BackupJob) {}\n```",
    doc = "```compile_fail\nfn f(_: taladb::backup::restore::RestoreJob) {}\n```",
    doc = "```compile_fail\nlet _ = taladb::backup::reader::TdbsReader::new;\n```",
    doc = "```\nlet _ = taladb::backup::secure::begin_secure_backup;\nlet _ = taladb::backup::secure::verify_backup;\nfn f(_: taladb::backup::secure::SecureRestoreJob) {}\n```"
)]

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::Database;
use crate::engine::StorageBackend;
use crate::error::TalaDbError;
use crate::index::{META_VERSION_KEY, META_VERSION_TABLE};
use crate::migration::CURRENT_SCHEMA_VERSION;

use super::container::{
    BackupKey, ChunkOpener, ChunkSealer, DEFAULT_ITERATIONS, HEADER_LEN, Header, HeaderReader, Kdf,
    KdfLimits, MAX_ITERATIONS, Refusal, SecretKey, open_keys, seal_keys,
};
use super::reader::{TdbsLimits, TdbsReader, TdbsSink};
use super::restore::{RestoreJob, RestoreOptions, Restored};
use super::writer::{BackupJob, BackupProgress, BackupStep, cancelled_error};
use super::{CancelToken, StepBudget, begin_plaintext_backup, lock};

// ---------------------------------------------------------------------------
// Payload: manifest and trailer
// ---------------------------------------------------------------------------

/// The manifest body version this build writes and reads.
pub const MANIFEST_VERSION: u16 = 1;
/// Largest manifest body accepted.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_PRODUCER_BYTES: usize = 64;
const MAX_FEATURES: usize = 64;
const MAX_FEATURE_BYTES: usize = 64;
const TRAILER_BODY_LEN: usize = 20;
/// `TDBS` magic, version and table count.
const TDBS_HEAD_LEN: usize = 12;

/// What a backup says about itself, inside the encryption. Trusted only once
/// the chunk holding it has authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupManifest {
    /// The TalaDB package version that wrote it.
    pub producer: String,
    /// The storage schema version of the backed-up database.
    pub storage_schema: u32,
    /// Whether the source database was encrypted at rest.
    pub source_encrypted: bool,
    /// Wall-clock milliseconds when the backup began.
    pub created_at_ms: u64,
    /// Format extensions a reader must understand. v1 knows none, so any
    /// entry is refused.
    pub required_features: Vec<String>,
}

impl BackupManifest {
    /// `u32 LE body_len ‖ body`, body = `u16 manifest_version ‖ u32
    /// storage_schema ‖ u8 source_encrypted (0|1) ‖ u64 created_at_ms ‖ u16
    /// producer_len ‖ producer (UTF-8, 1..=64) ‖ u16 feature_count ‖
    /// (u16 len ‖ UTF-8, 1..=64)*`. All integers little-endian.
    pub fn encode(&self) -> Result<Vec<u8>, TalaDbError> {
        let bad = || TalaDbError::InvalidOperation("backup manifest field out of range".into());
        let mut body = Vec::with_capacity(64);
        body.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        body.extend_from_slice(&self.storage_schema.to_le_bytes());
        body.push(u8::from(self.source_encrypted));
        body.extend_from_slice(&self.created_at_ms.to_le_bytes());
        let text = |body: &mut Vec<u8>, s: &str, max: usize| -> Result<(), TalaDbError> {
            if s.is_empty() || s.len() > max {
                return Err(bad());
            }
            body.extend_from_slice(&u16::try_from(s.len()).map_err(|_| bad())?.to_le_bytes());
            body.extend_from_slice(s.as_bytes());
            Ok(())
        };
        text(&mut body, &self.producer, MAX_PRODUCER_BYTES)?;
        if self.required_features.len() > MAX_FEATURES {
            return Err(bad());
        }
        body.extend_from_slice(
            &u16::try_from(self.required_features.len())
                .map_err(|_| bad())?
                .to_le_bytes(),
        );
        for f in &self.required_features {
            text(&mut body, f, MAX_FEATURE_BYTES)?;
        }
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&u32::try_from(body.len()).map_err(|_| bad())?.to_le_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Parse a manifest body. Unknown versions and features are
    /// [`Refusal::Unsupported`]; anything else out of rule is
    /// [`Refusal::MalformedPayload`]. Every byte must be consumed.
    pub fn decode(body: &[u8]) -> Result<Self, Refusal> {
        let mut r = Cursor(body);
        if r.u16()? != MANIFEST_VERSION {
            return Err(Refusal::Unsupported);
        }
        let storage_schema = r.u32()?;
        let source_encrypted = match r.u8()? {
            0 => false,
            1 => true,
            _ => return Err(Refusal::MalformedPayload),
        };
        let created_at_ms = r.u64()?;
        let producer = r.text(MAX_PRODUCER_BYTES)?;
        let count = usize::from(r.u16()?);
        if count > MAX_FEATURES {
            return Err(Refusal::MalformedPayload);
        }
        let mut required_features = Vec::with_capacity(count);
        for _ in 0..count {
            required_features.push(r.text(MAX_FEATURE_BYTES)?);
        }
        if !r.0.is_empty() {
            return Err(Refusal::MalformedPayload);
        }
        // Structure first, then compatibility: v1 understands no feature.
        if !required_features.is_empty() {
            return Err(Refusal::Unsupported);
        }
        Ok(Self {
            producer,
            storage_schema,
            source_encrypted,
            created_at_ms,
            required_features,
        })
    }
}

/// Totals the writer records after the `TDBS` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupTrailer {
    pub tables: u32,
    pub entries: u64,
    pub tdbs_bytes: u64,
}

impl BackupTrailer {
    fn encode(&self) -> [u8; 4 + TRAILER_BODY_LEN] {
        let mut t = [0u8; 4 + TRAILER_BODY_LEN];
        t[0..4].copy_from_slice(&(TRAILER_BODY_LEN as u32).to_le_bytes());
        t[4..8].copy_from_slice(&self.tables.to_le_bytes());
        t[8..16].copy_from_slice(&self.entries.to_le_bytes());
        t[16..24].copy_from_slice(&self.tdbs_bytes.to_le_bytes());
        t
    }

    fn decode(body: &[u8]) -> Result<Self, Refusal> {
        let mut r = Cursor(body);
        let t = Self {
            tables: r.u32()?,
            entries: r.u64()?,
            tdbs_bytes: r.u64()?,
        };
        if !r.0.is_empty() {
            return Err(Refusal::MalformedPayload);
        }
        Ok(t)
    }
}

/// Little-endian reads that refuse rather than panic.
struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Refusal> {
        let (head, rest) = self
            .0
            .split_at_checked(N)
            .ok_or(Refusal::MalformedPayload)?;
        self.0 = rest;
        <[u8; N]>::try_from(head).map_err(|_| Refusal::MalformedPayload)
    }
    fn u8(&mut self) -> Result<u8, Refusal> {
        Ok(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, Refusal> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Result<u32, Refusal> {
        self.take().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Result<u64, Refusal> {
        self.take().map(u64::from_le_bytes)
    }
    fn text(&mut self, max: usize) -> Result<String, Refusal> {
        let n = usize::from(self.u16()?);
        if n == 0 || n > max {
            return Err(Refusal::MalformedPayload);
        }
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or(Refusal::MalformedPayload)?;
        self.0 = rest;
        std::str::from_utf8(head)
            .map(str::to_owned)
            .map_err(|_| Refusal::MalformedPayload)
    }
}

/// Where the `TDBS` stream inside the payload goes.
trait TdbsConsumer {
    /// The manifest has authenticated and passed the version checks.
    fn manifest(&mut self, manifest: &BackupManifest) -> Result<(), TalaDbError>;
    /// Consume `TDBS` bytes up to the stream's end; return how many.
    fn tdbs(&mut self, data: &[u8]) -> Result<usize, TalaDbError>;
    fn tdbs_done(&self) -> bool;
    /// Tables, entries and bytes of the stream.
    fn totals(&self) -> (u32, u64, u64);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    ManifestLen,
    Manifest(usize),
    /// The `TDBS` stream's 12-byte header.
    TdbsHead,
    Tdbs,
    TrailerLen,
    Trailer(usize),
    Done,
}

/// Splits authenticated plaintext into manifest, `TDBS` stream and trailer.
struct PayloadParser {
    part: Part,
    /// The manifest or trailer being assembled (at most 64 KiB); wiped on
    /// drop.
    buf: zeroize::Zeroizing<Vec<u8>>,
    manifest: Option<BackupManifest>,
    trailer: Option<BackupTrailer>,
}

impl PayloadParser {
    fn new() -> Self {
        Self {
            part: Part::ManifestLen,
            buf: zeroize::Zeroizing::new(Vec::new()),
            manifest: None,
            trailer: None,
        }
    }

    /// Move up to `want` bytes into `buf`; whether it now holds `want`.
    fn fill(buf: &mut Vec<u8>, data: &mut &[u8], want: usize) -> bool {
        let n = want.saturating_sub(buf.len()).min(data.len());
        let (head, rest) = data.split_at(n);
        buf.extend_from_slice(head);
        *data = rest;
        buf.len() == want
    }

    fn len_prefix(buf: &[u8]) -> Result<usize, Refusal> {
        let b = <[u8; 4]>::try_from(buf).map_err(|_| Refusal::MalformedPayload)?;
        usize::try_from(u32::from_le_bytes(b)).map_err(|_| Refusal::MalformedPayload)
    }

    fn push(&mut self, mut data: &[u8], c: &mut dyn TdbsConsumer) -> Result<(), TalaDbError> {
        loop {
            if data.is_empty() && !matches!(self.part, Part::Tdbs) {
                return Ok(());
            }
            match self.part {
                Part::ManifestLen => {
                    if !Self::fill(&mut self.buf, &mut data, 4) {
                        return Ok(());
                    }
                    let n = Self::len_prefix(&self.buf).map_err(Refusal::error)?;
                    self.buf.clear();
                    if n == 0 || n > MAX_MANIFEST_BYTES {
                        return Err(Refusal::MalformedPayload.error());
                    }
                    self.part = Part::Manifest(n);
                }
                Part::Manifest(n) => {
                    if !Self::fill(&mut self.buf, &mut data, n) {
                        return Ok(());
                    }
                    let m = BackupManifest::decode(&self.buf).map_err(Refusal::error)?;
                    zeroize::Zeroize::zeroize(&mut *self.buf);
                    if m.storage_schema > CURRENT_SCHEMA_VERSION {
                        return Err(Refusal::NewerSchema.error());
                    }
                    self.manifest = Some(m);
                    self.part = Part::TdbsHead;
                }
                Part::TdbsHead => {
                    // The stream's own magic and version are checked before
                    // the consumer may create anything (staging): every
                    // version must be accepted first.
                    if !Self::fill(&mut self.buf, &mut data, TDBS_HEAD_LEN) {
                        return Ok(());
                    }
                    let head = self.buf.get(..TDBS_HEAD_LEN).unwrap_or_default();
                    if head.get(..4) != Some(super::SNAPSHOT_MAGIC.as_slice()) {
                        return Err(Refusal::MalformedPayload.error());
                    }
                    if head.get(4..8) != Some(super::SNAPSHOT_VERSION.to_le_bytes().as_slice()) {
                        return Err(Refusal::Unsupported.error());
                    }
                    let m = self
                        .manifest
                        .as_ref()
                        .ok_or_else(|| Refusal::MalformedPayload.error())?;
                    c.manifest(m)?;
                    let used = c.tdbs(&self.buf)?;
                    if used != TDBS_HEAD_LEN {
                        return Err(Refusal::MalformedPayload.error());
                    }
                    zeroize::Zeroize::zeroize(&mut *self.buf);
                    self.part = Part::Tdbs;
                }
                Part::Tdbs => {
                    if !c.tdbs_done() {
                        if data.is_empty() {
                            return Ok(());
                        }
                        let used = c.tdbs(data)?;
                        data = data.get(used..).unwrap_or_default();
                        if !c.tdbs_done() {
                            if !data.is_empty() {
                                // A consumer that stops short of the end
                                // without finishing the stream is a bug.
                                return Err(Refusal::MalformedPayload.error());
                            }
                            return Ok(());
                        }
                    }
                    self.part = Part::TrailerLen;
                }
                Part::TrailerLen => {
                    if !Self::fill(&mut self.buf, &mut data, 4) {
                        return Ok(());
                    }
                    let n = Self::len_prefix(&self.buf).map_err(Refusal::error)?;
                    self.buf.clear();
                    if n != TRAILER_BODY_LEN {
                        return Err(Refusal::MalformedPayload.error());
                    }
                    self.part = Part::Trailer(n);
                }
                Part::Trailer(n) => {
                    if !Self::fill(&mut self.buf, &mut data, n) {
                        return Ok(());
                    }
                    let t = BackupTrailer::decode(&self.buf).map_err(Refusal::error)?;
                    self.buf.clear();
                    let (tables, entries, bytes) = c.totals();
                    if (t.tables, t.entries, t.tdbs_bytes) != (tables, entries, bytes) {
                        return Err(Refusal::TrailerMismatch.error());
                    }
                    self.trailer = Some(t);
                    self.part = Part::Done;
                }
                Part::Done => return Err(Refusal::MalformedPayload.error()),
            }
        }
    }

    fn finish(&self) -> Result<(BackupManifest, BackupTrailer), TalaDbError> {
        match (self.part, &self.manifest, self.trailer) {
            (Part::Done, Some(m), Some(t)) => Ok((m.clone(), t)),
            _ => Err(Refusal::MalformedPayload.error()),
        }
    }
}

// ---------------------------------------------------------------------------
// Decoding pipeline shared by verify and restore
// ---------------------------------------------------------------------------

/// Header → keys → chunks → payload, for any consumer.
struct Decoder<C> {
    /// Held only until the keys are derived, then zeroized.
    key: Option<SecretKey>,
    kdf: KdfLimits,
    header: HeaderReader,
    parsed: Option<Header>,
    opener: Option<ChunkOpener>,
    payload: PayloadParser,
    consumer: C,
    bytes_in: u64,
}

impl<C: TdbsConsumer> Decoder<C> {
    fn new(key: BackupKey<'_>, kdf: KdfLimits, consumer: C) -> Result<Self, TalaDbError> {
        Ok(Self {
            key: Some(SecretKey::from_key(key)?),
            kdf,
            header: HeaderReader::default(),
            parsed: None,
            opener: None,
            payload: PayloadParser::new(),
            consumer,
            bytes_in: 0,
        })
    }

    fn push(&mut self, mut data: &[u8], cancel: &AtomicBool) -> Result<(), TalaDbError> {
        self.bytes_in = self.bytes_in.saturating_add(data.len() as u64);
        if self.opener.is_none() {
            let Some(header) = self.header.feed(&mut data).map_err(Refusal::error)? else {
                return Ok(());
            };
            // Key type and KDF cost are refused inside `open_keys` before
            // PBKDF2 runs. The caller's key copy is dropped (zeroized) here,
            // whatever the outcome.
            let key = self.key.take().ok_or_else(|| Refusal::InvalidKey.error())?;
            let stream_key = open_keys(&key, &header, self.kdf)?;
            drop(key);
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled_error());
            }
            self.opener = Some(ChunkOpener::new(&stream_key, &header)?);
            self.parsed = Some(header);
        }
        let Self {
            opener,
            payload,
            consumer,
            ..
        } = self;
        let opener = opener.as_mut().ok_or_else(|| Refusal::Truncated.error())?;
        opener.push(data, &mut |pt| {
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled_error());
            }
            payload.push(pt, consumer)
        })
    }

    /// End of input: the final chunk must authenticate and the payload must
    /// be complete, with matching trailer totals.
    fn finish(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<(BackupManifest, BackupTrailer), TalaDbError> {
        let Self {
            opener,
            payload,
            consumer,
            header,
            ..
        } = self;
        let Some(opener) = opener.take() else {
            // Ended inside the header.
            return Err(if header.bytes() == 0 {
                Refusal::NotABackup.error()
            } else {
                Refusal::Truncated.error()
            });
        };
        opener.finish(&mut |pt| {
            if cancel.load(Ordering::SeqCst) {
                return Err(cancelled_error());
            }
            payload.push(pt, consumer)
        })?;
        payload.finish()
    }
}

// ---------------------------------------------------------------------------
// Inspect
// ---------------------------------------------------------------------------

/// What an artifact's outer header says. **Unverified**: nothing here is
/// authenticated, and a modified header is caught only by the key check and
/// chunk authentication of [`verify_backup`] or a restore. It holds no
/// secret and nothing about the database's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedHeader {
    pub container_version: u16,
    pub payload_format: u16,
    pub chunk_size: u32,
    pub kdf: Kdf,
    pub backup_id: [u8; 16],
}

/// Read the outer header, and nothing after it.
pub fn inspect_backup(input: &mut dyn Read) -> Result<UnverifiedHeader, TalaDbError> {
    let mut reader = HeaderReader::default();
    let mut buf = [0u8; HEADER_LEN];
    // Never ask for more than the header still needs, so no payload byte is
    // read from the source.
    loop {
        let need = HEADER_LEN.saturating_sub(reader.bytes());
        let n = read_some(input, buf.get_mut(..need).unwrap_or_default())?;
        if n == 0 {
            return Err(if reader.bytes() == 0 {
                Refusal::NotABackup.error()
            } else {
                Refusal::Truncated.error()
            });
        }
        let mut slice = buf.get(..n).unwrap_or_default();
        if let Some(h) = reader.feed(&mut slice).map_err(Refusal::error)? {
            return Ok(UnverifiedHeader {
                container_version: super::container::CONTAINER_VERSION,
                payload_format: super::container::PAYLOAD_FORMAT_V1,
                chunk_size: super::container::CHUNK_SIZE as u32,
                kdf: h.kdf,
                backup_id: h.backup_id,
            });
        }
    }
}

fn read_some(input: &mut dyn Read, buf: &mut [u8]) -> Result<usize, TalaDbError> {
    loop {
        match input.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(TalaDbError::Storage(format!("backup input: {e}"))),
        }
    }
}

// ---------------------------------------------------------------------------
// Verify
// ---------------------------------------------------------------------------

/// Captures the schema version record as it streams past.
#[derive(Default)]
struct VersionSink {
    version: Option<Result<u32, ()>>,
}

impl TdbsSink for VersionSink {
    fn begin_table(&mut self, _name: &str, _entries: u64) -> Result<(), TalaDbError> {
        Ok(())
    }
    fn entry(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError> {
        if table == META_VERSION_TABLE && key == META_VERSION_KEY {
            self.version = Some(crate::migration::decode_version(value).map_err(|_| ()));
        }
        Ok(())
    }
    fn end_table(&mut self, _name: &str) -> Result<(), TalaDbError> {
        Ok(())
    }
}

struct VerifyConsumer {
    reader: TdbsReader,
    sink: VersionSink,
}

impl TdbsConsumer for VerifyConsumer {
    fn manifest(&mut self, _manifest: &BackupManifest) -> Result<(), TalaDbError> {
        Ok(())
    }
    fn tdbs(&mut self, data: &[u8]) -> Result<usize, TalaDbError> {
        self.reader.push_partial(data, &mut self.sink)
    }
    fn tdbs_done(&self) -> bool {
        self.reader.is_done()
    }
    fn totals(&self) -> (u32, u64, u64) {
        self.reader.totals()
    }
}

/// Options for [`verify_backup`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VerifyOptions {
    pub kdf: KdfLimits,
    pub limits: TdbsLimits,
}

/// A backup that [`verify_backup`] accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBackup {
    pub backup_id: [u8; 16],
    pub kdf: Kdf,
    pub manifest: BackupManifest,
    pub trailer: BackupTrailer,
    pub artifact_bytes: u64,
}

/// A steppable verification: feed the artifact with [`push`](Self::push),
/// then [`finish`](Self::finish). Writes nothing anywhere.
pub struct SecureVerifier {
    decoder: Decoder<VerifyConsumer>,
    cancel: Arc<AtomicBool>,
    failed: bool,
}

impl SecureVerifier {
    pub fn new(key: BackupKey<'_>, options: &VerifyOptions) -> Result<Self, TalaDbError> {
        Ok(Self {
            decoder: Decoder::new(
                key,
                options.kdf,
                VerifyConsumer {
                    reader: TdbsReader::new(options.limits),
                    sink: VersionSink::default(),
                },
            )?,
            cancel: Arc::new(AtomicBool::new(false)),
            failed: false,
        })
    }

    pub fn cancel_token(&self) -> CancelToken {
        CancelToken::with_release(&self.cancel, Arc::new(|| {}))
    }

    pub fn push(&mut self, fragment: &[u8]) -> Result<(), TalaDbError> {
        if self.failed || self.cancel.load(Ordering::SeqCst) {
            self.failed = true;
            return Err(cancelled_or_ended(&self.cancel));
        }
        let r = self.decoder.push(fragment, &self.cancel);
        if r.is_err() {
            self.failed = true;
        }
        r
    }

    pub fn finish(mut self) -> Result<VerifiedBackup, TalaDbError> {
        if self.failed || self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_or_ended(&self.cancel));
        }
        let (manifest, trailer) = self.decoder.finish(&self.cancel)?;
        // The schema version record must agree with the manifest (absent:
        // version 0), and decode.
        let recorded = match self.decoder.consumer.sink.version {
            None => 0,
            Some(Ok(v)) => v,
            Some(Err(())) => return Err(Refusal::MalformedPayload.error()),
        };
        if recorded > CURRENT_SCHEMA_VERSION {
            return Err(Refusal::NewerSchema.error());
        }
        if recorded != manifest.storage_schema {
            return Err(Refusal::MalformedPayload.error());
        }
        let header = self
            .decoder
            .parsed
            .take()
            .ok_or_else(|| Refusal::Truncated.error())?;
        Ok(VerifiedBackup {
            backup_id: header.backup_id,
            kdf: header.kdf,
            manifest,
            trailer,
            artifact_bytes: self.decoder.bytes_in,
        })
    }
}

fn cancelled_or_ended(cancel: &AtomicBool) -> TalaDbError {
    if cancel.load(Ordering::SeqCst) {
        cancelled_error()
    } else {
        TalaDbError::InvalidOperation("backup job has already ended".into())
    }
}

/// Bytes read from a source per step by the reading helpers.
const READ_BLOCK: usize = 64 * 1024;

/// Authenticate and structurally verify a whole artifact. Consumes `input`
/// to its end.
pub fn verify_backup(
    input: &mut dyn Read,
    key: BackupKey<'_>,
    options: &VerifyOptions,
) -> Result<VerifiedBackup, TalaDbError> {
    let mut v = SecureVerifier::new(key, options)?;
    let mut buf = vec![0u8; READ_BLOCK];
    loop {
        let n = read_some(input, &mut buf)?;
        if n == 0 {
            return v.finish();
        }
        v.push(buf.get(..n).unwrap_or_default())?;
    }
}

// ---------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------

/// Options for a backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupOptions {
    /// PBKDF2 iterations for a passphrase. Between 600,000 and 2,000,000.
    pub iterations: u32,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            iterations: DEFAULT_ITERATIONS,
        }
    }
}

/// A finished backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecureBackupInfo {
    pub backup_id: [u8; 16],
    /// Bytes written to the sink: header and every sealed chunk.
    pub artifact_bytes: u64,
    pub tables: u32,
    pub entries: u64,
    pub tdbs_bytes: u64,
}

/// What a step left the job in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecureBackupStep {
    Pending(BackupProgress),
    /// The final chunk is written and the read transaction released.
    Finished(SecureBackupInfo),
}

/// A backup in progress: the M1 [`BackupJob`] writing its `TDBS` stream into
/// a [`ChunkSealer`]. Nothing is plaintext on its way to the sink. A job
/// that fails, is cancelled or dropped never writes a final chunk, so what
/// it wrote cannot authenticate; the caller discards it.
///
/// **Commit point.** In the step that finishes, once the snapshot has been
/// read completely (and the read transaction released), the job checks for
/// cancellation and close one last time, then writes the trailer and the
/// final chunk. A cancel after that check does not undo the artifact. The
/// step can still fail after the final chunk's bytes were handed to the sink
/// (a failed flush): the sink may then hold a complete, valid artifact while
/// the job reports an error. Callers therefore write to a temporary name and
/// publish only on [`SecureBackupStep::Finished`] (the M4 bindings' rule).
pub struct SecureBackupJob {
    inner: BackupJob,
    sealer: Option<ChunkSealer>,
    header: [u8; HEADER_LEN],
    manifest: Vec<u8>,
    backup_id: [u8; 16],
    started: bool,
    artifact_bytes: u64,
    ended: bool,
}

/// Begin an encrypted backup of `db`. Key derivation (PBKDF2 for a
/// passphrase) runs first; the snapshot is taken after it, so no read
/// transaction is held during it.
pub fn begin_secure_backup(
    db: &Database,
    key: BackupKey<'_>,
    options: &BackupOptions,
) -> Result<SecureBackupJob, TalaDbError> {
    let secret = SecretKey::from_key(key)?;
    let kdf = match &secret {
        SecretKey::Passphrase(_) => {
            if !(crate::crypto::MIN_PBKDF2_ITERATIONS..=MAX_ITERATIONS)
                .contains(&options.iterations)
            {
                return Err(Refusal::KdfLimit.error());
            }
            Kdf::Pbkdf2Sha256 {
                iterations: options.iterations,
            }
        }
        SecretKey::Raw(_) => Kdf::RawKey,
    };
    let mut header = Header::random(kdf)?;
    let (stream_key, check) = seal_keys(&secret, &header)?;
    drop(secret);
    header.key_check = check;
    let sealer = ChunkSealer::new(&stream_key, &header)?;
    drop(stream_key);

    let inner = begin_plaintext_backup(db)?;
    let manifest = BackupManifest {
        producer: env!("CARGO_PKG_VERSION").to_owned(),
        storage_schema: inner.schema_version()?,
        // Unknown counts as encrypted: the restore policy then asks for
        // explicit authorisation before an unencrypted destination.
        source_encrypted: db.backend().encrypts_at_rest() != Some(false),
        created_at_ms: crate::time::now_ms(),
        required_features: Vec::new(),
    }
    .encode()?;
    Ok(SecureBackupJob {
        inner,
        sealer: Some(sealer),
        header: header.encode(),
        manifest,
        backup_id: header.backup_id,
        started: false,
        artifact_bytes: 0,
        ended: false,
    })
}

/// Counts what reaches the sink.
struct Counting<'a> {
    out: &'a mut dyn Write,
    n: &'a mut u64,
}

impl Write for Counting<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(buf)?;
        *self.n = self.n.saturating_add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// The `Write` the inner job writes `TDBS` bytes to. A sealer error is kept
/// whole (the job would otherwise flatten it into an I/O message).
struct SealingWriter<'a> {
    sealer: &'a mut ChunkSealer,
    out: &'a mut dyn Write,
    error: Option<TalaDbError>,
}

impl Write for SealingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.sealer.write(buf, self.out) {
            Ok(()) => Ok(buf.len()),
            Err(e) => {
                let io = std::io::Error::other("backup sealing failed");
                self.error = Some(e);
                Err(io)
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SecureBackupJob {
    pub fn backup_id(&self) -> [u8; 16] {
        self.backup_id
    }

    pub fn progress(&self) -> BackupProgress {
        self.inner.progress()
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.inner.cancel_token()
    }

    /// Whether the job still holds its read transaction.
    pub fn holds_transaction(&self) -> bool {
        self.inner.holds_transaction()
    }

    /// Cancel now: release the read transaction and drop the sealer (its
    /// plaintext buffer is zeroized). Nothing more is written.
    pub fn cancel(&mut self) {
        self.inner.cancel();
        self.end();
    }

    fn end(&mut self) {
        self.ended = true;
        self.sealer = None;
    }

    /// Write the next part of the artifact to `out`. The first step writes
    /// the header. The step that finishes writes the trailer and the final
    /// chunk, after the read transaction has been released. Any error ends
    /// the job; what was written is then not a valid artifact.
    pub fn step(
        &mut self,
        out: &mut dyn Write,
        budget: StepBudget,
    ) -> Result<SecureBackupStep, TalaDbError> {
        if self.ended {
            return Err(cancelled_or_ended_backup(&self.inner));
        }
        // Releases the read transaction if the error came before or after the
        // inner job's own step (which releases on error).
        let result = self.run(out, budget).map_err(|e| self.inner.fail(e));
        if !matches!(result, Ok(SecureBackupStep::Pending(_))) {
            self.end();
        }
        result
    }

    fn run(
        &mut self,
        out: &mut dyn Write,
        budget: StepBudget,
    ) -> Result<SecureBackupStep, TalaDbError> {
        if self.inner.interrupted() {
            return Err(cancelled_or_ended_backup(&self.inner));
        }
        let mut out = Counting {
            out,
            n: &mut self.artifact_bytes,
        };
        let sealer = self
            .sealer
            .as_mut()
            .ok_or_else(|| cancelled_or_ended_backup(&self.inner))?;
        if !self.started {
            out.write_all(&self.header)
                .map_err(|e| TalaDbError::Storage(format!("backup output: {e}")))?;
            sealer.write(&self.manifest, &mut out)?;
            self.started = true;
        }
        let mut w = SealingWriter {
            sealer,
            out: &mut out,
            error: None,
        };
        let step = self.inner.step(&mut w, budget);
        let step = match (step, w.error.take()) {
            (Err(_), Some(sealing)) => return Err(sealing),
            (step, _) => step?,
        };
        let progress = match step {
            BackupStep::Pending(p) => return Ok(SecureBackupStep::Pending(p)),
            BackupStep::Finished(p) => p,
        };
        // The read transaction is released. A cancel or close that arrived
        // meanwhile still wins: no final chunk. This check is the commit
        // point (see the type's docs).
        #[cfg(test)]
        BEFORE_COMMIT.with(|h| {
            if let Some(hook) = h.borrow_mut().as_mut() {
                hook();
            }
        });
        if self.inner.interrupted() {
            return Err(cancelled_or_ended_backup(&self.inner));
        }
        let trailer = BackupTrailer {
            tables: u32::try_from(progress.tables_done)
                .map_err(|_| TalaDbError::InvalidSnapshot)?,
            entries: progress.entries_done,
            tdbs_bytes: progress.bytes_written,
        };
        let mut sealer = self
            .sealer
            .take()
            .ok_or_else(|| cancelled_or_ended_backup(&self.inner))?;
        sealer.write(&trailer.encode(), &mut out)?;
        sealer.finish(&mut out)?;
        out.flush()
            .map_err(|e| TalaDbError::Storage(format!("backup output: {e}")))?;
        Ok(SecureBackupStep::Finished(SecureBackupInfo {
            backup_id: self.backup_id,
            artifact_bytes: self.artifact_bytes,
            tables: trailer.tables,
            entries: trailer.entries,
            tdbs_bytes: trailer.tdbs_bytes,
        }))
    }
}

fn cancelled_or_ended_backup(inner: &BackupJob) -> TalaDbError {
    if inner.interrupted() {
        inner.interrupted_error()
    } else {
        TalaDbError::InvalidOperation("backup job has already ended".into())
    }
}

#[cfg(test)]
thread_local! {
    /// Runs at the commit point of a finishing step (tests only).
    pub(crate) static BEFORE_COMMIT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run a whole backup into `out` (tests, benchmarks; bindings will step).
pub fn backup_to_writer(
    db: &Database,
    key: BackupKey<'_>,
    options: &BackupOptions,
    out: &mut dyn Write,
    budget: StepBudget,
) -> Result<SecureBackupInfo, TalaDbError> {
    let mut job = begin_secure_backup(db, key, options)?;
    loop {
        if let SecureBackupStep::Finished(info) = job.step(out, budget)? {
            return Ok(info);
        }
    }
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

/// Options for a restore from an artifact.
#[derive(Debug, Clone, Default)]
pub struct SecureRestoreOptions {
    pub restore: RestoreOptions,
    pub kdf: KdfLimits,
    /// Allow an encrypted source to become an unencrypted database. Off by
    /// default: such a restore is refused before anything is created.
    pub allow_plaintext_destination: bool,
}

enum Destination {
    #[cfg(not(target_arch = "wasm32"))]
    Path(std::path::PathBuf),
    Backend(Box<dyn StorageBackend>),
}

struct RestoreConsumer {
    dest: Option<Destination>,
    options: RestoreOptions,
    allow_plaintext: bool,
    job: Option<RestoreJob>,
    /// The inner job's token, for this job's own token to reach.
    inner_token: Arc<Mutex<Option<CancelToken>>>,
    cancel: Arc<AtomicBool>,
    /// Every name a restore to a path creates (RB-M4CF-02).
    #[cfg(not(target_arch = "wasm32"))]
    created: Arc<super::publish::CreatedNames>,
}

impl TdbsConsumer for RestoreConsumer {
    fn manifest(&mut self, m: &BackupManifest) -> Result<(), TalaDbError> {
        let dest = self.dest.take().ok_or_else(cancelled_error)?;
        let dest_encrypted = match &dest {
            #[cfg(not(target_arch = "wasm32"))]
            Destination::Path(_) => self.options.destination_passphrase.is_some(),
            // Unknown counts as plaintext.
            Destination::Backend(b) => b.encrypts_at_rest() == Some(true),
        };
        if m.source_encrypted && !dest_encrypted && !self.allow_plaintext {
            return Err(Refusal::PlaintextDestination.error());
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        // Staging is created only now: header, keys, key check and the
        // manifest's chunk have all authenticated, and versions are known.
        let mut job = match dest {
            #[cfg(not(target_arch = "wasm32"))]
            Destination::Path(p) => {
                RestoreJob::to_path_recorded(&p, &self.options, Some(Arc::clone(&self.created)))?
            }
            Destination::Backend(b) => RestoreJob::into_backend(b, &self.options)?,
        };
        job.expect_schema(m.storage_schema);
        *lock(&self.inner_token) = Some(job.cancel_token());
        if self.cancel.load(Ordering::SeqCst) {
            job.cancel();
            return Err(cancelled_error());
        }
        self.job = Some(job);
        Ok(())
    }

    fn tdbs(&mut self, data: &[u8]) -> Result<usize, TalaDbError> {
        self.job
            .as_mut()
            .ok_or_else(cancelled_error)?
            .push_partial(data)
    }

    fn tdbs_done(&self) -> bool {
        self.job.as_ref().is_some_and(RestoreJob::stream_done)
    }

    fn totals(&self) -> (u32, u64, u64) {
        self.job
            .as_ref()
            .map_or((0, 0, 0), RestoreJob::stream_totals)
    }
}

/// A restore from an artifact in progress. Feed it with
/// [`push`](Self::push), then [`finish`](Self::finish). Dropping it, an
/// error, or a cancel publishes nothing and removes what it created.
pub struct SecureRestoreJob {
    decoder: Decoder<RestoreConsumer>,
    cancel: Arc<AtomicBool>,
    inner_token: Arc<Mutex<Option<CancelToken>>>,
    #[cfg(not(target_arch = "wasm32"))]
    created: Arc<super::publish::CreatedNames>,
    failed: bool,
}

impl SecureRestoreJob {
    fn new(
        dest: Destination,
        key: BackupKey<'_>,
        options: &SecureRestoreOptions,
    ) -> Result<Self, TalaDbError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let inner_token = Arc::new(Mutex::new(None));
        #[cfg(not(target_arch = "wasm32"))]
        let created = Arc::new(super::publish::CreatedNames::default());
        let consumer = RestoreConsumer {
            dest: Some(dest),
            options: options.restore.clone(),
            allow_plaintext: options.allow_plaintext_destination,
            job: None,
            inner_token: Arc::clone(&inner_token),
            cancel: Arc::clone(&cancel),
            #[cfg(not(target_arch = "wasm32"))]
            created: Arc::clone(&created),
        };
        Ok(Self {
            decoder: Decoder::new(key, options.kdf, consumer)?,
            cancel,
            inner_token,
            #[cfg(not(target_arch = "wasm32"))]
            created,
            failed: false,
        })
    }

    /// The names this restore to a path creates, for checking once it has
    /// ended (see [`super::publish::CreatedNames`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn created_names(&self) -> Arc<super::publish::CreatedNames> {
        Arc::clone(&self.created)
    }

    /// Restore into a new database file at `dest`. Refuses at once if `dest`
    /// or its salt exists, or the destination passphrase is empty.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn to_path(
        dest: &std::path::Path,
        key: BackupKey<'_>,
        options: &SecureRestoreOptions,
    ) -> Result<Self, TalaDbError> {
        if options
            .restore
            .destination_passphrase
            .as_ref()
            .is_some_and(|p| p.is_empty())
        {
            return Err(TalaDbError::Config(
                "encryption passphrase must not be empty".into(),
            ));
        }
        super::publish::refuse_existing(dest)?;
        Self::new(Destination::Path(dest.to_path_buf()), key, options)
    }

    /// Restore into `backend`, which must be empty and unmigrated. Whether it
    /// is encrypted is taken from the backend itself.
    pub fn into_backend(
        backend: Box<dyn StorageBackend>,
        key: BackupKey<'_>,
        options: &SecureRestoreOptions,
    ) -> Result<Self, TalaDbError> {
        super::load::require_empty(backend.as_ref())?;
        Self::new(Destination::Backend(backend), key, options)
    }

    /// Restore into `raw`, a fresh and empty backend that the caller created
    /// for this restore alone (the browser's private OPFS staging file).
    ///
    /// With [`RestoreOptions::destination_passphrase`] set, the database is
    /// encrypted under it with `salt`. The caller generates that salt freshly
    /// and stores it beside the staging file, and never takes it from the
    /// source or an existing database. Without a passphrase, `salt` must be
    /// `None`. Anything else is refused before work starts. The source's
    /// encryption policy then applies as for [`into_backend`](Self::into_backend).
    pub fn into_fresh_backend(
        raw: Box<dyn StorageBackend>,
        salt: Option<[u8; 16]>,
        key: BackupKey<'_>,
        options: &SecureRestoreOptions,
    ) -> Result<Self, TalaDbError> {
        super::load::require_empty(raw.as_ref())?;
        let backend: Box<dyn StorageBackend> = match (&options.restore.destination_passphrase, salt)
        {
            (Some(p), _) if p.is_empty() => {
                return Err(TalaDbError::Config(
                    "encryption passphrase must not be empty".into(),
                ));
            }
            (Some(p), Some(salt)) => {
                let key =
                    crate::crypto::derive_key(p, &salt, crate::crypto::MIN_PBKDF2_ITERATIONS)?;
                Box::new(crate::crypto::EncryptedBackend::new(Arc::from(raw), key))
            }
            (None, None) => raw,
            (Some(_), None) | (None, Some(_)) => {
                return Err(TalaDbError::Config(
                    "an encrypted restore destination needs a fresh salt, and a \
                         plaintext one must have none"
                        .into(),
                ));
            }
        };
        Self::into_backend(backend, key, options)
    }

    /// Cancels from any thread. Before staging exists the next step fails;
    /// after, staging is released at once (see [`CancelToken`]).
    pub fn cancel_token(&self) -> CancelToken {
        let inner = Arc::clone(&self.inner_token);
        CancelToken::with_release(
            &self.cancel,
            Arc::new(move || {
                let token = lock(&inner).clone();
                if let Some(t) = token {
                    t.cancel();
                }
            }),
        )
    }

    pub fn cancel(&mut self) {
        self.cancel_token().cancel();
        self.abort();
    }

    /// Whether staging (or the caller's backend) is held.
    pub fn holds_resources(&self) -> bool {
        self.decoder
            .consumer
            .job
            .as_ref()
            .is_some_and(RestoreJob::holds_resources)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn staging_path(&self) -> Option<std::path::PathBuf> {
        self.decoder
            .consumer
            .job
            .as_ref()
            .and_then(RestoreJob::staging_path)
    }

    /// Bytes of the artifact accepted so far.
    pub fn bytes_read(&self) -> u64 {
        self.decoder.bytes_in
    }

    fn abort(&mut self) {
        self.failed = true;
        // Dropping the inner job removes staging (or closes the caller's
        // backend); dropping a never-used destination does nothing.
        self.decoder.consumer.job = None;
        self.decoder.consumer.dest = None;
        *lock(&self.inner_token) = None;
    }

    /// End the job with `e`. If it was cancelled by now and published nothing,
    /// the cancellation is the outcome instead, whatever failed. That is
    /// decided before the release: closing the staging database can take
    /// hundreds of milliseconds, and a cancel during it came too late to be
    /// why the job ended.
    fn fail(&mut self, e: TalaDbError) -> TalaDbError {
        #[cfg(not(target_arch = "wasm32"))]
        let published = self.created.published();
        #[cfg(target_arch = "wasm32")]
        let published = false;
        let cancelled = self.cancel.load(Ordering::SeqCst) && !published;
        self.abort();
        if cancelled { cancelled_error() } else { e }
    }

    pub fn push(&mut self, fragment: &[u8]) -> Result<(), TalaDbError> {
        if self.failed || self.cancel.load(Ordering::SeqCst) {
            self.abort();
            return Err(cancelled_or_ended(&self.cancel));
        }
        match self.decoder.push(fragment, &self.cancel) {
            Ok(()) if self.cancel.load(Ordering::SeqCst) => Err(self.fail(cancelled_error())),
            Ok(()) => Ok(()),
            Err(e) => Err(self.fail(e)),
        }
    }

    /// End of input. Authenticates the final chunk and checks the trailer;
    /// only then does the inner job validate, migrate and publish.
    pub fn finish(mut self) -> Result<(BackupManifest, Restored), TalaDbError> {
        if self.failed || self.cancel.load(Ordering::SeqCst) {
            self.abort();
            return Err(cancelled_or_ended(&self.cancel));
        }
        self.finish_inner().map_err(|e| self.fail(e))
    }

    fn finish_inner(&mut self) -> Result<(BackupManifest, Restored), TalaDbError> {
        let (manifest, _trailer) = self.decoder.finish(&self.cancel)?;
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        let job = self
            .decoder
            .consumer
            .job
            .as_mut()
            .ok_or_else(|| Refusal::MalformedPayload.error())?;
        // The inner token stays registered: a cancel during validation or
        // migration must still reach the inner job, which honours it before
        // publication.
        let restored = job.complete()?;
        Ok((manifest, restored))
    }
}

impl Drop for SecureRestoreJob {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Run a whole restore from `input` to a new file at `dest` (tests,
/// benchmarks; bindings will step).
#[cfg(not(target_arch = "wasm32"))]
pub fn restore_backup_to_path(
    input: &mut dyn Read,
    key: BackupKey<'_>,
    dest: &std::path::Path,
    options: &SecureRestoreOptions,
) -> Result<BackupManifest, TalaDbError> {
    let mut job = SecureRestoreJob::to_path(dest, key, options)?;
    let mut buf = vec![0u8; READ_BLOCK];
    loop {
        let n = read_some(input, &mut buf)?;
        if n == 0 {
            return job.finish().map(|(m, _)| m);
        }
        job.push(buf.get(..n).unwrap_or_default())?;
    }
}
