//! `TDBK` v1: the encrypted and authenticated backup container (v0.14.0 M2).
//! **Internal**; see the module docs of [`super`].
//!
//! This module is the container's lowest layer: the outer header, the key
//! schedule, and STREAM chunk framing. What the encrypted payload holds (a
//! manifest, the `TDBS` v1 stream, a trailer) is [`super::secure`]'s.
//!
//! ```text
//! artifact  = header (96 bytes, plaintext) ‖ sealed chunks
//! header    = see `HEADER_LEN` and `Header::encode`
//! chunk i   = AES-256-GCM(enc_key, nonce_prefix ‖ BE32(i) ‖ last_flag, aad = header, plaintext_i)
//! ```
//!
//! **Key schedule.** `ikm` is PBKDF2-HMAC-SHA256(passphrase, salt,
//! iterations), or the caller's 32-byte raw key. Neither is ever an AES key
//! itself: the stream key and the key-check value are separate HMAC-SHA256
//! outputs under `ikm`, each over its own label and the first 64 header bytes
//! (which include the random backup id and salt). Every backup therefore has
//! its own AES key, also when an application reuses one raw key or passes its
//! database key, and a modified header yields a different key.
//!
//! **Framing.** A sealed chunk is exactly `CHUNK_SIZE + TAG_LEN` bytes, except
//! the final one, which is `TAG_LEN..=CHUNK_SIZE + TAG_LEN` bytes and is
//! sealed with the STREAM "last" flag. A reader that holds a full sealed
//! chunk opens it as non-final only once it has seen at least one more byte,
//! and opens whatever it holds at the end of input as the final chunk. So a
//! truncation, a dropped, duplicated or reordered chunk, appended bytes, or a
//! chunk from another backup all fail authentication. An empty payload is one
//! 16-byte final chunk; a payload that is an exact multiple of `CHUNK_SIZE`
//! ends with a full final chunk.
//!
//! No plaintext is handed on before its chunk has authenticated, and no
//! plaintext mode exists.

use std::io::Write;

use aead_stream::{NewStream, StreamBE32, StreamPrimitive};
use aes_gcm::Aes256Gcm;
use aes_gcm::aead::KeyInit as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::crypto::MIN_PBKDF2_ITERATIONS;
use crate::error::TalaDbError;

// The STREAM cipher's AES-256 key schedule and GHASH key are wiped when it is
// dropped (`aes-gcm/zeroize`, enabled by `backup-internals`). This fails to
// compile if that feature is ever dropped from the build.
const _: () = {
    const fn wiped_on_drop<T: zeroize::ZeroizeOnDrop>() {}
    wiped_on_drop::<Aes256Gcm>();
};

/// `"TDBK"`.
pub const MAGIC: &[u8; 4] = b"TDBK";
/// The container version this build writes and reads.
pub const CONTAINER_VERSION: u16 = 1;
/// Length of a v1 header, all fields included.
pub const HEADER_LEN: usize = 96;
/// The part of the header that the key schedule and key check cover:
/// everything before the key-check value.
pub const HEADER_PREFIX_LEN: usize = 64;
/// Bytes read before a reader knows the container version and header length.
pub const FIXED_PREFIX_LEN: usize = 12;
/// The largest header any version may declare. A reader refuses more before
/// buffering it.
pub const MAX_HEADER_LEN: u32 = 4096;
/// Plaintext bytes per chunk. v1 refuses any other value.
pub const CHUNK_SIZE: usize = 64 * 1024;
/// AES-GCM tag length.
pub const TAG_LEN: usize = 16;
/// A full sealed chunk.
pub const SEALED_CHUNK_LEN: usize = CHUNK_SIZE + TAG_LEN;
/// Payload format 1: manifest, `TDBS` v1, trailer.
pub const PAYLOAD_FORMAT_V1: u16 = 1;
/// PBKDF2 iterations a writer uses unless told otherwise (D-03).
pub const DEFAULT_ITERATIONS: u32 = 600_000;
/// The most PBKDF2 iterations any v1 reader or writer accepts (D-09). A
/// caller can lower it ([`KdfLimits`]), never raise it.
pub const MAX_ITERATIONS: u32 = 2_000_000;

const AEAD_AES256GCM_STREAM_BE32: u8 = 1;
const KDF_PBKDF2_SHA256: u8 = 1;
const KDF_RAW_KEY: u8 = 2;

/// HMAC labels. Distinct and NUL-terminated, so neither is a prefix of the
/// other's input.
const LABEL_STREAM_KEY: &[u8] = b"taladb.backup.v1 stream key\0";
const LABEL_KEY_CHECK: &[u8] = b"taladb.backup.v1 key check\0";

/// Why a container was refused. Each maps to an existing [`TalaDbError`]
/// variant ([`Refusal::error`]); this finer kind is kept for tests and
/// diagnostics, and for M4 to give bindings stable codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// Not a `TDBK` artifact.
    NotABackup,
    /// A container version, flag, algorithm, KDF, payload format, manifest
    /// version or required feature this build does not know.
    Unsupported,
    /// The header breaks a v1 rule.
    MalformedHeader,
    /// The header asks for more PBKDF2 iterations than the caller allows.
    KdfLimit,
    /// A passphrase for a raw-key backup, or the reverse.
    KeyTypeMismatch,
    /// An empty passphrase, or a raw key that is not 32 bytes.
    InvalidKey,
    /// The key-check value does not match. A wrong key or passphrase, or a
    /// modified or damaged header: the check cannot tell which.
    KeyCheckFailed,
    /// A chunk failed authentication: modified, damaged, truncated,
    /// reordered, or from another backup.
    AuthenticationFailed,
    /// The input ended inside the header or before a final chunk could be
    /// complete.
    Truncated,
    /// The 32-bit STREAM counter would wrap.
    CounterExhausted,
    /// The authenticated payload is not a valid v1 payload.
    MalformedPayload,
    /// The authenticated trailer's totals differ from the stream's.
    TrailerMismatch,
    /// The backup's storage schema is newer than this build's.
    NewerSchema,
    /// An encrypted source into a plaintext destination, not authorised.
    PlaintextDestination,
}

impl Refusal {
    /// The caller-facing error, in the crate's existing conventions:
    /// authentication and key failures are `Encryption`, version
    /// incompatibility is `Migration`, caller mistakes are `Config`,
    /// structure is `InvalidSnapshot`.
    pub fn error(self) -> TalaDbError {
        match self {
            Self::NotABackup => TalaDbError::InvalidSnapshot,
            Self::Unsupported => TalaDbError::Migration(
                "the backup uses a container version, algorithm or feature this TalaDB \
                 does not support; restore it with a newer TalaDB"
                    .into(),
            ),
            Self::MalformedHeader | Self::MalformedPayload | Self::TrailerMismatch => {
                TalaDbError::InvalidSnapshot
            }
            Self::KdfLimit => TalaDbError::Config(format!(
                "the backup's key derivation cost exceeds the allowed limit (at most \
                 {MAX_ITERATIONS} PBKDF2 iterations, or the caller's lower limit)"
            )),
            Self::KeyTypeMismatch => TalaDbError::Config(
                "the backup was made with a different kind of key (passphrase or raw key)".into(),
            ),
            Self::InvalidKey => TalaDbError::Config(
                "a backup passphrase must not be empty and a raw backup key must be 32 bytes"
                    .into(),
            ),
            Self::KeyCheckFailed => TalaDbError::Encryption(
                "backup key check failed: the passphrase or key is wrong, or the backup \
                 header was modified or damaged"
                    .into(),
            ),
            Self::AuthenticationFailed => TalaDbError::Encryption(
                "backup authentication failed: the backup was modified, damaged, \
                 truncated, or assembled from different backups"
                    .into(),
            ),
            Self::Truncated => TalaDbError::Encryption(
                "backup authentication failed: the backup ended early".into(),
            ),
            Self::CounterExhausted => TalaDbError::Encryption(
                "backup too large: the encryption stream counter is exhausted".into(),
            ),
            Self::NewerSchema => TalaDbError::Migration(
                "the backup's storage schema is newer than this TalaDB supports; restore \
                 it with a newer TalaDB"
                    .into(),
            ),
            Self::PlaintextDestination => TalaDbError::InvalidOperation(
                "refusing to restore an encrypted database into an unencrypted one without \
                 explicit authorisation"
                    .into(),
            ),
        }
    }
}

/// How the backup's key material is supplied. Borrowed; the container keeps
/// only zeroizing copies, and only until the keys are derived.
#[derive(Clone, Copy)]
pub enum BackupKey<'a> {
    /// Stretched with PBKDF2-HMAC-SHA256 and a fresh salt per backup.
    Passphrase(&'a str),
    /// 32 bytes of key material from the application (for example a key held
    /// in a platform keystore). Never used as the AES key directly.
    Raw(&'a [u8]),
}

impl std::fmt::Debug for BackupKey<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Passphrase(_) => f.write_str("Passphrase(<redacted>)"),
            Self::Raw(_) => f.write_str("Raw(<redacted>)"),
        }
    }
}

/// An owned, zeroizing copy of a [`BackupKey`], validated.
pub(crate) enum SecretKey {
    Passphrase(Zeroizing<String>),
    Raw(Zeroizing<[u8; 32]>),
}

impl SecretKey {
    pub(crate) fn from_key(key: BackupKey<'_>) -> Result<Self, TalaDbError> {
        match key {
            BackupKey::Passphrase("") => Err(Refusal::InvalidKey.error()),
            BackupKey::Passphrase(p) => Ok(Self::Passphrase(Zeroizing::new(p.to_owned()))),
            BackupKey::Raw(k) => {
                let mut raw = Zeroizing::new([0u8; 32]);
                if k.len() != raw.len() {
                    return Err(Refusal::InvalidKey.error());
                }
                raw.copy_from_slice(k);
                Ok(Self::Raw(raw))
            }
        }
    }
}

/// Reader-side bound on key-derivation work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdfLimits {
    /// Most PBKDF2 iterations accepted; anything above [`MAX_ITERATIONS`] is
    /// treated as [`MAX_ITERATIONS`].
    pub max_iterations: u32,
}

impl Default for KdfLimits {
    fn default() -> Self {
        Self {
            max_iterations: MAX_ITERATIONS,
        }
    }
}

/// The key-derivation function a header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kdf {
    Pbkdf2Sha256 { iterations: u32 },
    RawKey,
}

/// A parsed v1 header. Only structure has been checked: nothing in it is
/// authenticated until the key check and the chunks are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub kdf: Kdf,
    pub backup_id: [u8; 16],
    pub salt: [u8; 16],
    pub nonce_prefix: [u8; 7],
    pub key_check: [u8; 32],
}

impl Header {
    /// A header with fresh random backup id, salt and nonce prefix, and no
    /// key check yet.
    pub(crate) fn random(kdf: Kdf) -> Result<Self, TalaDbError> {
        let mut backup_id = [0u8; 16];
        let mut salt = [0u8; 16];
        let mut nonce_prefix = [0u8; 7];
        for buf in [&mut backup_id[..], &mut salt[..], &mut nonce_prefix[..]] {
            getrandom::fill(buf).map_err(|e| {
                TalaDbError::Encryption(format!("system entropy source failed for a backup: {e}"))
            })?;
        }
        Ok(Self {
            kdf,
            backup_id,
            salt,
            nonce_prefix,
            key_check: [0u8; 32],
        })
    }

    /// The first [`HEADER_PREFIX_LEN`] bytes.
    pub fn encode_prefix(&self) -> [u8; HEADER_PREFIX_LEN] {
        let mut h = [0u8; HEADER_PREFIX_LEN];
        let (kdf, iterations) = match self.kdf {
            Kdf::Pbkdf2Sha256 { iterations } => (KDF_PBKDF2_SHA256, iterations),
            Kdf::RawKey => (KDF_RAW_KEY, 0),
        };
        h[0..4].copy_from_slice(MAGIC);
        h[4..6].copy_from_slice(&CONTAINER_VERSION.to_le_bytes());
        h[6..8].copy_from_slice(&0u16.to_le_bytes());
        h[8..12].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes());
        h[12] = AEAD_AES256GCM_STREAM_BE32;
        h[13] = kdf;
        h[14..16].copy_from_slice(&PAYLOAD_FORMAT_V1.to_le_bytes());
        h[16..20].copy_from_slice(&(CHUNK_SIZE as u32).to_le_bytes());
        h[20..24].copy_from_slice(&iterations.to_le_bytes());
        h[24..40].copy_from_slice(&self.backup_id);
        h[40..56].copy_from_slice(&self.salt);
        h[56..63].copy_from_slice(&self.nonce_prefix);
        h[63] = 0;
        h
    }

    /// All [`HEADER_LEN`] bytes, key check included.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        h[..HEADER_PREFIX_LEN].copy_from_slice(&self.encode_prefix());
        h[HEADER_PREFIX_LEN..].copy_from_slice(&self.key_check);
        h
    }

    /// Parse a complete v1 header (whose first 12 bytes [`check_fixed_prefix`]
    /// has accepted). Refuses unknown algorithms and any value v1 does not
    /// allow; no field is left uninterpreted.
    pub fn parse(h: &[u8; HEADER_LEN]) -> Result<Self, Refusal> {
        check_fixed_prefix(&h[..FIXED_PREFIX_LEN])?;
        if h[12] != AEAD_AES256GCM_STREAM_BE32 {
            return Err(Refusal::Unsupported);
        }
        let payload_format = u16::from_le_bytes([h[14], h[15]]);
        if payload_format != PAYLOAD_FORMAT_V1 {
            return Err(Refusal::Unsupported);
        }
        let chunk_size = u32::from_le_bytes([h[16], h[17], h[18], h[19]]);
        if usize::try_from(chunk_size).ok() != Some(CHUNK_SIZE) || h[63] != 0 {
            return Err(Refusal::MalformedHeader);
        }
        let iterations = u32::from_le_bytes([h[20], h[21], h[22], h[23]]);
        let kdf = match h[13] {
            KDF_PBKDF2_SHA256 if iterations < MIN_PBKDF2_ITERATIONS => {
                return Err(Refusal::MalformedHeader);
            }
            KDF_PBKDF2_SHA256 if iterations > MAX_ITERATIONS => return Err(Refusal::KdfLimit),
            KDF_PBKDF2_SHA256 => Kdf::Pbkdf2Sha256 { iterations },
            KDF_RAW_KEY if iterations != 0 => return Err(Refusal::MalformedHeader),
            KDF_RAW_KEY => Kdf::RawKey,
            _ => return Err(Refusal::Unsupported),
        };
        let mut backup_id = [0u8; 16];
        let mut salt = [0u8; 16];
        let mut nonce_prefix = [0u8; 7];
        let mut key_check = [0u8; 32];
        backup_id.copy_from_slice(&h[24..40]);
        salt.copy_from_slice(&h[40..56]);
        nonce_prefix.copy_from_slice(&h[56..63]);
        key_check.copy_from_slice(&h[HEADER_PREFIX_LEN..]);
        Ok(Self {
            kdf,
            backup_id,
            salt,
            nonce_prefix,
            key_check,
        })
    }
}

/// Check magic, container version, flags and declared header length: the
/// first [`FIXED_PREFIX_LEN`] bytes, which every container version shares.
/// A higher version is refused here, before anything else is read.
pub fn check_fixed_prefix(p: &[u8]) -> Result<(), Refusal> {
    let Some(p) = p.get(..FIXED_PREFIX_LEN) else {
        return Err(Refusal::Truncated);
    };
    if &p[0..4] != MAGIC {
        return Err(Refusal::NotABackup);
    }
    let version = u16::from_le_bytes([p[4], p[5]]);
    let flags = u16::from_le_bytes([p[6], p[7]]);
    let header_len = u32::from_le_bytes([p[8], p[9], p[10], p[11]]);
    if version != CONTAINER_VERSION || flags != 0 {
        return Err(Refusal::Unsupported);
    }
    if usize::try_from(header_len).ok() != Some(HEADER_LEN) || header_len > MAX_HEADER_LEN {
        return Err(Refusal::MalformedHeader);
    }
    Ok(())
}

/// Accumulates the header from input fragments of any size.
#[derive(Default)]
pub(crate) struct HeaderReader {
    buf: Vec<u8>,
}

impl HeaderReader {
    /// Take header bytes from the front of `input`. `Some` once the header is
    /// complete and structurally valid; `input` then starts at the first
    /// chunk byte.
    pub(crate) fn feed(&mut self, input: &mut &[u8]) -> Result<Option<Header>, Refusal> {
        while self.buf.len() < HEADER_LEN && !input.is_empty() {
            // Up to the fixed prefix first, so a foreign or newer file is
            // refused before the rest is buffered.
            let want = if self.buf.len() < FIXED_PREFIX_LEN {
                FIXED_PREFIX_LEN
            } else {
                HEADER_LEN
            };
            let n = (want - self.buf.len()).min(input.len());
            let (head, rest) = input.split_at(n);
            self.buf.extend_from_slice(head);
            *input = rest;
            if self.buf.len() == FIXED_PREFIX_LEN {
                check_fixed_prefix(&self.buf)?;
            }
        }
        let Ok(complete) = <&[u8; HEADER_LEN]>::try_from(self.buf.as_slice()) else {
            return Ok(None);
        };
        Header::parse(complete).map(Some)
    }

    pub(crate) fn bytes(&self) -> usize {
        self.buf.len()
    }
}

/// The AES-256 key of one backup's STREAM.
pub(crate) struct StreamKey(Zeroizing<[u8; 32]>);

impl StreamKey {
    /// An arbitrary key, for tests that compare against the derived one.
    #[cfg(test)]
    pub(crate) fn for_test(key: [u8; 32]) -> Self {
        Self(Zeroizing::new(key))
    }
}

fn mac(ikm: &[u8], label: &[u8], prefix: &[u8]) -> Result<Hmac<Sha256>, TalaDbError> {
    let mut mac = <Hmac<Sha256>>::new_from_slice(ikm)
        .map_err(|_| TalaDbError::Encryption("internal: HMAC key".into()))?;
    mac.update(label);
    mac.update(prefix);
    Ok(mac)
}

/// Input key material for `header`, refusing before any expensive work a
/// key of the wrong kind or a KDF cost above `limits`.
fn input_key(
    key: &SecretKey,
    header: &Header,
    limits: KdfLimits,
) -> Result<Zeroizing<[u8; 32]>, TalaDbError> {
    match (key, header.kdf) {
        (SecretKey::Passphrase(p), Kdf::Pbkdf2Sha256 { iterations }) => {
            if iterations > limits.max_iterations.min(MAX_ITERATIONS) {
                return Err(Refusal::KdfLimit.error());
            }
            crate::crypto::derive_key(p, &header.salt, iterations)
        }
        (SecretKey::Raw(k), Kdf::RawKey) => Ok(Zeroizing::new(**k)),
        _ => Err(Refusal::KeyTypeMismatch.error()),
    }
}

fn stream_key(ikm: &[u8], prefix: &[u8]) -> Result<StreamKey, TalaDbError> {
    let mut tag = mac(ikm, LABEL_STREAM_KEY, prefix)?.finalize().into_bytes();
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&tag);
    tag.as_mut_slice().zeroize();
    Ok(StreamKey(key))
}

/// Writer: the stream key, and the key-check value to store in the header.
pub(crate) fn seal_keys(
    key: &SecretKey,
    header: &Header,
) -> Result<(StreamKey, [u8; 32]), TalaDbError> {
    let ikm = input_key(key, header, KdfLimits::default())?;
    let prefix = header.encode_prefix();
    let mut check = [0u8; 32];
    check.copy_from_slice(
        &mac(ikm.as_ref(), LABEL_KEY_CHECK, &prefix)?
            .finalize()
            .into_bytes(),
    );
    Ok((stream_key(ikm.as_ref(), &prefix)?, check))
}

/// Reader: verify the header's key-check value in constant time
/// (`Mac::verify_slice`, which compares with `subtle`), then derive the
/// stream key. A mismatch is [`Refusal::KeyCheckFailed`].
pub(crate) fn open_keys(
    key: &SecretKey,
    header: &Header,
    limits: KdfLimits,
) -> Result<StreamKey, TalaDbError> {
    let ikm = input_key(key, header, limits)?;
    let prefix = header.encode_prefix();
    mac(ikm.as_ref(), LABEL_KEY_CHECK, &prefix)?
        .verify_slice(&header.key_check)
        .map_err(|_| Refusal::KeyCheckFailed.error())?;
    stream_key(ikm.as_ref(), &prefix)
}

fn stream(key: &StreamKey, header: &Header) -> Result<StreamBE32<Aes256Gcm>, TalaDbError> {
    let aead = Aes256Gcm::new_from_slice(key.0.as_ref())
        .map_err(|_| TalaDbError::Encryption("internal: AES key length".into()))?;
    let nonce = aead_stream::Nonce::<Aes256Gcm, StreamBE32<Aes256Gcm>>::from(header.nonce_prefix);
    Ok(StreamBE32::from_aead(aead, &nonce))
}

fn output(e: &std::io::Error) -> TalaDbError {
    TalaDbError::Storage(format!("backup output: {e}"))
}

/// Encrypts a payload into sealed chunks, as it is written.
pub(crate) struct ChunkSealer {
    stream: StreamBE32<Aes256Gcm>,
    aad: [u8; HEADER_LEN],
    /// Next STREAM counter value.
    position: u32,
    /// Plaintext waiting for its chunk to fill; sealed in place.
    buf: Zeroizing<Vec<u8>>,
    /// Set by any error: the sealer refuses all further use, so a failed
    /// write can never be followed by a malformed or out-of-order chunk.
    failed: bool,
}

/// Every later call on a sealer or opener that has failed.
fn poisoned() -> TalaDbError {
    TalaDbError::InvalidOperation("backup stream already failed".into())
}

impl ChunkSealer {
    pub(crate) fn new(key: &StreamKey, header: &Header) -> Result<Self, TalaDbError> {
        Ok(Self {
            stream: stream(key, header)?,
            aad: header.encode(),
            position: 0,
            buf: Zeroizing::new(Vec::with_capacity(SEALED_CHUNK_LEN)),
            failed: false,
        })
    }

    /// Start at counter `position` (counter-exhaustion tests).
    #[cfg(test)]
    #[allow(dead_code)] // used by the counter-exhaustion tests
    pub(crate) fn at_position(mut self, position: u32) -> Self {
        self.position = position;
        self
    }

    /// Buffer `data`, writing every chunk that is full and known not to be
    /// the last (more data follows it) to `out`.
    pub(crate) fn write(
        &mut self,
        mut data: &[u8],
        out: &mut dyn Write,
    ) -> Result<(), TalaDbError> {
        if self.failed {
            return Err(poisoned());
        }
        while !data.is_empty() {
            if self.buf.len() >= CHUNK_SIZE {
                self.seal(false, out)?;
            }
            let n = CHUNK_SIZE.saturating_sub(self.buf.len()).min(data.len());
            let (head, rest) = data.split_at(n);
            self.buf.extend_from_slice(head);
            data = rest;
        }
        Ok(())
    }

    /// Seal what remains (0..=`CHUNK_SIZE` bytes) as the final chunk.
    pub(crate) fn finish(mut self, out: &mut dyn Write) -> Result<(), TalaDbError> {
        if self.failed {
            return Err(poisoned());
        }
        self.seal(true, out)
    }

    fn seal(&mut self, last: bool, out: &mut dyn Write) -> Result<(), TalaDbError> {
        let result = self.seal_inner(last, out);
        if result.is_err() {
            self.failed = true;
            self.buf.zeroize();
        }
        result
    }

    fn seal_inner(&mut self, last: bool, out: &mut dyn Write) -> Result<(), TalaDbError> {
        // The rule `aead_stream::Encryptor` applies: the maximum counter is
        // reserved for a final chunk, so a non-final chunk there is refused.
        if !last && self.position == u32::MAX {
            return Err(Refusal::CounterExhausted.error());
        }
        self.stream
            .encrypt_in_place(self.position, last, &self.aad, &mut *self.buf)
            .map_err(|_| TalaDbError::Encryption("backup chunk encryption failed".into()))?;
        out.write_all(&self.buf).map_err(|e| output(&e))?;
        // Sealed in place: the buffer now holds ciphertext only.
        self.buf.clear();
        if !last {
            self.position = self
                .position
                .checked_add(1)
                .ok_or_else(|| Refusal::CounterExhausted.error())?;
        }
        Ok(())
    }
}

/// Authenticates and decrypts sealed chunks, handing each chunk's plaintext
/// on only after it has authenticated.
pub(crate) struct ChunkOpener {
    stream: StreamBE32<Aes256Gcm>,
    aad: [u8; HEADER_LEN],
    position: u32,
    /// Sealed bytes of the chunk being assembled; after opening, its
    /// plaintext (zeroized once handed on).
    buf: Zeroizing<Vec<u8>>,
    failed: bool,
}

/// Receives authenticated plaintext.
pub(crate) type PlaintextFn<'a> = dyn FnMut(&[u8]) -> Result<(), TalaDbError> + 'a;

impl ChunkOpener {
    pub(crate) fn new(key: &StreamKey, header: &Header) -> Result<Self, TalaDbError> {
        Ok(Self {
            stream: stream(key, header)?,
            aad: header.encode(),
            position: 0,
            buf: Zeroizing::new(Vec::with_capacity(SEALED_CHUNK_LEN)),
            failed: false,
        })
    }

    #[cfg(test)]
    #[allow(dead_code)] // used by the counter-exhaustion tests
    pub(crate) fn at_position(mut self, position: u32) -> Self {
        self.position = position;
        self
    }

    /// Consume `data`. A full sealed chunk is opened as non-final once a
    /// byte after it has arrived.
    pub(crate) fn push(
        &mut self,
        mut data: &[u8],
        f: &mut PlaintextFn<'_>,
    ) -> Result<(), TalaDbError> {
        if self.failed {
            return Err(poisoned());
        }
        while !data.is_empty() {
            if self.buf.len() >= SEALED_CHUNK_LEN {
                self.open(false, f)?;
            }
            let n = SEALED_CHUNK_LEN
                .saturating_sub(self.buf.len())
                .min(data.len());
            let (head, rest) = data.split_at(n);
            self.buf.extend_from_slice(head);
            data = rest;
        }
        Ok(())
    }

    /// The input has ended: what is buffered must authenticate as the final
    /// chunk.
    pub(crate) fn finish(mut self, f: &mut PlaintextFn<'_>) -> Result<(), TalaDbError> {
        if self.failed {
            return Err(poisoned());
        }
        if self.buf.len() < TAG_LEN {
            return Err(Refusal::Truncated.error());
        }
        self.open(true, f)
    }

    fn open(&mut self, last: bool, f: &mut PlaintextFn<'_>) -> Result<(), TalaDbError> {
        let result = self.open_inner(last, f);
        if result.is_err() {
            self.failed = true;
            self.buf.zeroize();
        }
        result
    }

    fn open_inner(&mut self, last: bool, f: &mut PlaintextFn<'_>) -> Result<(), TalaDbError> {
        if !last && self.position == u32::MAX {
            return Err(Refusal::CounterExhausted.error());
        }
        self.stream
            .decrypt_in_place(self.position, last, &self.aad, &mut *self.buf)
            .map_err(|_| Refusal::AuthenticationFailed.error())?;
        let result = f(&self.buf);
        self.buf.zeroize();
        result?;
        if !last {
            self.position = self
                .position
                .checked_add(1)
                .ok_or_else(|| Refusal::CounterExhausted.error())?;
        }
        Ok(())
    }
}

/// Deterministic sealing, for known-answer tests and fuzzing only: a caller
/// chooses the backup id, salt and nonce prefix, which a real backup never
/// does. Sealing two payloads with the same choices under one key reuses
/// AES-GCM nonces, so this is compiled only for tests and `cargo fuzz`
/// (`--cfg fuzzing`), never into a library build.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod testing {
    use super::{BackupKey, ChunkSealer, Header, Kdf, SecretKey, seal_keys};
    use crate::error::TalaDbError;

    /// Seal `payload` (any bytes: it is not checked) into a v1 artifact under
    /// a raw key.
    pub fn seal_raw(
        raw_key: &[u8; 32],
        backup_id: [u8; 16],
        salt: [u8; 16],
        nonce_prefix: [u8; 7],
        payload: &[u8],
    ) -> Result<Vec<u8>, TalaDbError> {
        seal(
            BackupKey::Raw(raw_key),
            Kdf::RawKey,
            backup_id,
            salt,
            nonce_prefix,
            payload,
        )
    }

    /// Seal `payload` under any key and KDF (a passphrase costs real PBKDF2).
    pub fn seal(
        key: BackupKey<'_>,
        kdf: Kdf,
        backup_id: [u8; 16],
        salt: [u8; 16],
        nonce_prefix: [u8; 7],
        payload: &[u8],
    ) -> Result<Vec<u8>, TalaDbError> {
        let mut header = Header {
            kdf,
            backup_id,
            salt,
            nonce_prefix,
            key_check: [0u8; 32],
        };
        let key = SecretKey::from_key(key)?;
        let (stream_key, check) = seal_keys(&key, &header)?;
        header.key_check = check;
        let mut out = header.encode().to_vec();
        let mut sealer = ChunkSealer::new(&stream_key, &header)?;
        sealer.write(payload, &mut out)?;
        sealer.finish(&mut out)?;
        Ok(out)
    }
}
