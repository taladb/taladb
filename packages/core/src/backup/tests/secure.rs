//! Encrypted backups end to end (M2): backup, verify, inspect and restore of
//! real databases; tampering at the payload level; the destination
//! encryption matrix; cancellation at every stage; fidelity; and
//! authenticated but malformed payloads.

use std::io::{Cursor as IoCursor, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::Database;
use crate::Value;
use crate::engine::{RedbBackend, StorageBackend};
use crate::error::TalaDbError;
use crate::index::{META_VERSION_KEY, META_VERSION_TABLE};
use crate::migration::CURRENT_SCHEMA_VERSION;

use super::super::container::{
    BackupKey, CHUNK_SIZE, HEADER_LEN, Kdf, Refusal, SEALED_CHUNK_LEN, testing,
};
use super::super::restore::{FaultPoint, RestoreOptions, Restored};
use super::super::secure::{
    BackupManifest, BackupOptions, SecureBackupStep, SecureRestoreJob, SecureRestoreOptions,
    SecureVerifier, VerifyOptions, backup_to_writer, begin_secure_backup, inspect_backup,
    restore_backup_to_path, verify_backup,
};
use super::super::{CancelToken, StepBudget};
use super::container::{RAW, assert_refused, open};
use super::{Kv, dir_names, dump, small_db, with_hook};

const SMALL_STEPS: StepBudget = StepBudget {
    max_bytes: 4096,
    max_records: 16,
};

/// A database whose artifact spans several chunks.
fn multi_chunk_db() -> Database {
    let db = small_db();
    let c = db.collection("bulk").unwrap();
    for n in 0..400 {
        c.insert(vec![("s".into(), Value::Str(format!("{n:0>600}")))])
            .unwrap();
    }
    db
}

fn raw() -> BackupKey<'static> {
    BackupKey::Raw(&RAW)
}

fn backup_raw(db: &Database) -> Vec<u8> {
    let mut out = Vec::new();
    backup_to_writer(db, raw(), &BackupOptions::default(), &mut out, SMALL_STEPS).unwrap();
    out
}

fn verify_raw(bytes: &[u8]) -> Result<super::super::secure::VerifiedBackup, TalaDbError> {
    verify_backup(&mut IoCursor::new(bytes), raw(), &VerifyOptions::default())
}

/// Restore into a new in-memory database, in fragments of `frag`.
fn restore_mem(bytes: &[u8], frag: usize) -> Result<Database, TalaDbError> {
    restore_mem_with(bytes, frag, &SecureRestoreOptions::default())
}

fn restore_mem_with(
    bytes: &[u8],
    frag: usize,
    options: &SecureRestoreOptions,
) -> Result<Database, TalaDbError> {
    let mut job =
        SecureRestoreJob::into_backend(Box::new(RedbBackend::open_in_memory()?), raw(), options)?;
    for piece in bytes.chunks(frag.max(1)) {
        job.push(piece)?;
    }
    match job.finish()?.1 {
        Restored::Database(db) => Ok(db),
        Restored::Published { .. } => unreachable!(),
    }
}

fn restore_to(
    bytes: &[u8],
    dest: &std::path::Path,
    options: &SecureRestoreOptions,
) -> Result<BackupManifest, TalaDbError> {
    restore_backup_to_path(&mut IoCursor::new(bytes), raw(), dest, options)
}

fn encrypted_dest(pass: &str) -> SecureRestoreOptions {
    SecureRestoreOptions {
        restore: RestoreOptions {
            destination_passphrase: Some(zeroize::Zeroizing::new(pass.into())),
            ..RestoreOptions::default()
        },
        ..SecureRestoreOptions::default()
    }
}

// ---------------------------------------------------------------------------
// Payload construction (for tampering with an authenticated payload)
// ---------------------------------------------------------------------------

/// Encode `kv` as a `TDBS` v1 stream, in the order the reader requires.
pub(super) fn encode_tdbs(kv: &Kv) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"TDBS");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(kv.len() as u32).to_le_bytes());
    for (name, rows) in kv {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(rows.len() as u64).to_le_bytes());
        for (k, v) in rows {
            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
            out.extend_from_slice(k);
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v);
        }
    }
    out
}

pub(super) fn manifest(schema: u32, encrypted: bool) -> BackupManifest {
    BackupManifest {
        producer: "test".into(),
        storage_schema: schema,
        source_encrypted: encrypted,
        created_at_ms: 1,
        required_features: Vec::new(),
    }
}

fn trailer(tables: u32, entries: u64, bytes: u64) -> Vec<u8> {
    let mut t = 20u32.to_le_bytes().to_vec();
    t.extend_from_slice(&tables.to_le_bytes());
    t.extend_from_slice(&entries.to_le_bytes());
    t.extend_from_slice(&bytes.to_le_bytes());
    t
}

/// A payload with a correct trailer for `kv`.
pub(super) fn payload(m: &BackupManifest, kv: &Kv) -> Vec<u8> {
    let tdbs = encode_tdbs(kv);
    let entries: u64 = kv.values().map(|r| r.len() as u64).sum();
    let mut p = m.encode().unwrap();
    p.extend_from_slice(&tdbs);
    p.extend(trailer(kv.len() as u32, entries, tdbs.len() as u64));
    p
}

fn seal_payload(p: &[u8]) -> Vec<u8> {
    testing::seal_raw(&RAW, [3; 16], [4; 16], [5; 7], p).unwrap()
}

fn version_value(v: u32) -> Vec<u8> {
    postcard::to_allocvec(&v).unwrap()
}

// ---------------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------------

#[test]
fn raw_key_backup_round_trips_and_verifies() {
    let src = small_db();
    let bytes = backup_raw(&src);
    let v = verify_raw(&bytes).unwrap();
    assert_eq!(v.kdf, Kdf::RawKey);
    assert_eq!(v.manifest.storage_schema, CURRENT_SCHEMA_VERSION);
    assert!(!v.manifest.source_encrypted);
    assert_eq!(v.artifact_bytes, bytes.len() as u64);
    // The decrypted TDBS section is byte-identical to export_snapshot.
    let pt = open(&bytes).unwrap();
    let mlen = u32::from_le_bytes(pt[..4].try_into().unwrap()) as usize;
    let tdbs = &pt[4 + mlen..pt.len() - 24];
    assert_eq!(
        tdbs,
        src.export_snapshot().unwrap().as_slice(),
        "golden TDBS"
    );
    assert_eq!(v.trailer.tdbs_bytes, tdbs.len() as u64);
    for frag in [1, 3, 4096, SEALED_CHUNK_LEN, SEALED_CHUNK_LEN + 1, 1 << 20] {
        let restored = restore_mem(&bytes, frag).unwrap();
        assert_eq!(dump(&restored), dump(&src), "frag {frag}");
    }
}

/// Two passphrase backups (PBKDF2 each), one restore, one wrong passphrase.
#[test]
fn passphrase_backups_use_independent_salts_and_keys() {
    let src = small_db();
    let make = || {
        let mut out = Vec::new();
        backup_to_writer(
            &src,
            BackupKey::Passphrase("correct horse"),
            &BackupOptions::default(),
            &mut out,
            StepBudget::default(),
        )
        .unwrap();
        out
    };
    let (a, b) = (make(), make());
    let ia = inspect_backup(&mut IoCursor::new(&a)).unwrap();
    let ib = inspect_backup(&mut IoCursor::new(&b)).unwrap();
    assert_eq!(
        ia.kdf,
        Kdf::Pbkdf2Sha256 {
            iterations: 600_000
        }
    );
    assert_ne!(ia.backup_id, ib.backup_id);
    assert_ne!(a[40..56], b[40..56], "salt");
    assert_ne!(a[56..63], b[56..63], "nonce prefix");
    assert_ne!(a[64..96], b[64..96], "key check");
    assert_ne!(a[96..200], b[96..200], "ciphertext");

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("r.db");
    restore_backup_to_path(
        &mut IoCursor::new(&a),
        BackupKey::Passphrase("correct horse"),
        &dest,
        &SecureRestoreOptions::default(),
    )
    .unwrap();
    assert_eq!(dump(&Database::open(&dest).unwrap()), dump(&src));

    let dest2 = dir.path().join("wrong.db");
    assert_refused(
        restore_backup_to_path(
            &mut IoCursor::new(&b),
            BackupKey::Passphrase("correct horsf"),
            &dest2,
            &SecureRestoreOptions::default(),
        ),
        Refusal::KeyCheckFailed,
    );
    assert_eq!(dir_names(dir.path()), ["r.db"]);
}

#[test]
fn backup_options_and_keys_are_validated_before_work() {
    let src = small_db();
    for iterations in [0, 599_999, 2_000_001, u32::MAX] {
        assert_refused(
            begin_secure_backup(
                &src,
                BackupKey::Passphrase("p"),
                &BackupOptions { iterations },
            )
            .map(|_| ()),
            Refusal::KdfLimit,
        );
    }
    assert_refused(
        begin_secure_backup(&src, BackupKey::Passphrase(""), &BackupOptions::default()).map(|_| ()),
        Refusal::InvalidKey,
    );
    for len in [0, 31, 33] {
        assert_refused(
            begin_secure_backup(
                &src,
                BackupKey::Raw(&vec![1; len]),
                &BackupOptions::default(),
            )
            .map(|_| ()),
            Refusal::InvalidKey,
        );
    }
    // A raw key ignores the iteration option (no KDF).
    let job = begin_secure_backup(&src, raw(), &BackupOptions { iterations: 0 });
    assert!(job.is_ok());
}

#[test]
fn wrong_key_and_wrong_key_type_are_refused_without_creating_anything() {
    let bytes = backup_raw(&small_db());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("d.db");
    let o = SecureRestoreOptions::default();
    assert_refused(
        restore_backup_to_path(
            &mut IoCursor::new(&bytes),
            BackupKey::Raw(&[1; 32]),
            &dest,
            &o,
        ),
        Refusal::KeyCheckFailed,
    );
    assert_refused(
        restore_backup_to_path(
            &mut IoCursor::new(&bytes),
            BackupKey::Passphrase("x"),
            &dest,
            &o,
        ),
        Refusal::KeyTypeMismatch,
    );
    assert_refused(
        verify_backup(
            &mut IoCursor::new(&bytes),
            BackupKey::Raw(&[1; 32]),
            &VerifyOptions::default(),
        ),
        Refusal::KeyCheckFailed,
    );
    assert!(dir_names(dir.path()).is_empty());
}

#[test]
fn no_recognizable_plaintext_in_artifacts() {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("zebra_marker_collection").unwrap();
    c.create_index("tag").unwrap();
    c.create_vector_index("emb", 8, None, None).unwrap();
    let marker_vec: Vec<f32> = vec![1234.5678; 8];
    for i in 0..30 {
        c.insert(vec![
            ("tag".into(), Value::Str(format!("PLAINTEXT_MARKER_{i}"))),
            (
                "emb".into(),
                Value::Array(
                    marker_vec
                        .iter()
                        .map(|f| Value::Float(f64::from(*f)))
                        .collect(),
                ),
            ),
        ])
        .unwrap();
    }
    let needles: Vec<Vec<u8>> = vec![
        b"zebra_marker_collection".to_vec(),
        b"PLAINTEXT_MARKER_".to_vec(),
        b"TDBS".to_vec(),
        b"docs::".to_vec(),
        b"meta::".to_vec(),
        1234.5678f32.to_le_bytes().to_vec(),
        1234.5678f64.to_le_bytes().to_vec(),
    ];
    let snap = db.export_snapshot().unwrap();
    // Non-vacuous: the plaintext stream does contain the markers.
    for n in &needles[..5] {
        assert!(
            snap.windows(n.len()).any(|w| w == n.as_slice()),
            "{n:?} in TDBS"
        );
    }
    let art = backup_raw(&db);
    for n in &needles {
        assert!(
            !art.windows(n.len()).any(|w| w == n.as_slice()),
            "{n:?} in TDBK"
        );
    }
}

#[test]
fn inspect_reads_the_header_only_and_reveals_no_contents() {
    struct Counting<'a>(IoCursor<&'a [u8]>, usize);
    impl Read for Counting<'_> {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(b)?;
            self.1 += n;
            Ok(n)
        }
    }
    let bytes = backup_raw(&small_db());
    let mut r = Counting(IoCursor::new(&bytes), 0);
    let h = inspect_backup(&mut r).unwrap();
    assert_eq!(r.1, HEADER_LEN);
    assert_eq!(h.kdf, Kdf::RawKey);
    assert_eq!(h.container_version, 1);
    assert_eq!(h.chunk_size as usize, CHUNK_SIZE);
    let shown = format!("{h:?}");
    assert!(!shown.contains("items") && !shown.contains("item-"));
    // Not a backup / too short.
    assert!(inspect_backup(&mut IoCursor::new(&b"TDBS...."[..])).is_err());
    assert_refused(
        inspect_backup(&mut IoCursor::new(&bytes[..50])),
        Refusal::Truncated,
    );
    // Verify reads everything.
    let mut r = Counting(IoCursor::new(&bytes), 0);
    verify_backup(&mut r, raw(), &VerifyOptions::default()).unwrap();
    assert_eq!(r.1, bytes.len());
}

// ---------------------------------------------------------------------------
// Tampering seen through the full pipeline
// ---------------------------------------------------------------------------

#[test]
fn tampered_artifacts_never_publish() {
    let src = small_db();
    let bytes = backup_raw(&src);
    let dir = tempfile::tempdir().unwrap();
    let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
    for at in [
        0,
        5,
        13,
        30,
        70,
        95,
        96,
        200,
        bytes.len() / 2,
        bytes.len() - 1,
    ] {
        let mut t = bytes.clone();
        t[at] ^= 0x10;
        cases.push((format!("flip {at}"), t));
    }
    for cut in [0, 50, 96, 97, bytes.len() - 17, bytes.len() - 1] {
        cases.push((format!("cut {cut}"), bytes[..cut].to_vec()));
    }
    let mut t = bytes;
    t.push(0);
    cases.push(("extra byte".into(), t));
    for (i, (name, t)) in cases.iter().enumerate() {
        let dest = dir.path().join(format!("d{i}.db"));
        assert!(
            restore_to(t, &dest, &SecureRestoreOptions::default()).is_err(),
            "{name}"
        );
        assert!(verify_raw(t).is_err(), "{name}");
    }
    assert!(dir_names(dir.path()).is_empty(), "nothing created or left");
}

#[test]
fn a_stream_cut_after_the_trailer_but_before_the_final_tag_does_not_publish() {
    // Everything but the final chunk's tag: the whole payload, trailer
    // included, has been seen, but the final chunk never authenticates.
    let bytes = backup_raw(&multi_chunk_db());
    assert!(bytes.len() > HEADER_LEN + 2 * SEALED_CHUNK_LEN);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("d.db");
    let mut job =
        SecureRestoreJob::to_path(&dest, raw(), &SecureRestoreOptions::default()).unwrap();
    job.push(&bytes[..bytes.len() - 1]).unwrap();
    assert!(
        job.holds_resources(),
        "staging exists while the stream loads"
    );
    assert_refused(job.finish().map(|_| ()), Refusal::AuthenticationFailed);
    assert!(dir_names(dir.path()).is_empty());
}

#[test]
fn payload_versions_and_manifest_rules() {
    let src = small_db();
    let kv = dump(&src);
    let ok = seal_payload(&payload(&manifest(CURRENT_SCHEMA_VERSION, false), &kv));
    restore_mem(&ok, 999).expect("the hand-built payload is valid (non-vacuous)");
    verify_raw(&ok).unwrap();

    let mut m = manifest(CURRENT_SCHEMA_VERSION, false);
    m.required_features = vec!["zstd".into()];
    let mut enc = m.encode().unwrap();
    let t = seal_payload(&[enc.clone(), encode_tdbs(&kv)].concat());
    assert_refused(restore_mem(&t, 999).map(|_| ()), Refusal::Unsupported);

    // Manifest version 2.
    enc = manifest(CURRENT_SCHEMA_VERSION, false).encode().unwrap();
    enc[4..6].copy_from_slice(&2u16.to_le_bytes());
    let t = seal_payload(&[enc, encode_tdbs(&kv)].concat());
    assert_refused(restore_mem(&t, 999).map(|_| ()), Refusal::Unsupported);
    assert_refused(verify_raw(&t).map(|_| ()), Refusal::Unsupported);

    // Newer storage schema in the manifest: refused before staging.
    let newer = seal_payload(&payload(&manifest(CURRENT_SCHEMA_VERSION + 1, false), &kv));
    assert_refused(restore_mem(&newer, 999).map(|_| ()), Refusal::NewerSchema);
    let dir = tempfile::tempdir().unwrap();
    assert_refused(
        restore_to(
            &newer,
            &dir.path().join("n.db"),
            &SecureRestoreOptions::default(),
        )
        .map(|_| ()),
        Refusal::NewerSchema,
    );
    assert!(dir_names(dir.path()).is_empty());

    // A newer version record in the stream, manifest claiming current.
    let mut kv2 = kv.clone();
    kv2.get_mut(META_VERSION_TABLE).unwrap().insert(
        META_VERSION_KEY.to_vec(),
        version_value(CURRENT_SCHEMA_VERSION + 1),
    );
    let t = seal_payload(&payload(&manifest(CURRENT_SCHEMA_VERSION, false), &kv2));
    assert!(restore_mem(&t, 999).is_err());
    assert!(verify_raw(&t).is_err());

    // Schema/manifest mismatch: manifest says 1, the record says current.
    let t = seal_payload(&payload(&manifest(1, false), &kv));
    assert_refused(restore_mem(&t, 999).map(|_| ()), Refusal::MalformedPayload);
    assert!(verify_raw(&t).is_err());

    // Malformed manifests.
    let base = manifest(CURRENT_SCHEMA_VERSION, false).encode().unwrap();
    let mut bad: Vec<Vec<u8>> = Vec::new();
    bad.push([0u32.to_le_bytes().to_vec(), encode_tdbs(&kv)].concat()); // empty
    bad.push(((64 * 1024 + 1) as u32).to_le_bytes().to_vec()); // too long
    let mut b = base.clone();
    b[10] = 2; // source_encrypted not 0/1
    bad.push(b);
    let mut b = base.clone();
    let plen_at = 4 + 2 + 4 + 1 + 8;
    b[plen_at + 2] = 0xff; // producer not UTF-8
    bad.push(b);
    let mut b = base;
    let n = u32::from_le_bytes(b[..4].try_into().unwrap()) + 1;
    b[..4].copy_from_slice(&n.to_le_bytes());
    b.push(0); // trailing byte inside the body
    bad.push(b);
    for (i, p) in bad.iter().enumerate() {
        let full = [p.clone(), encode_tdbs(&kv), trailer(0, 0, 0)].concat();
        let t = seal_payload(&full);
        assert!(restore_mem(&t, 999).is_err(), "manifest case {i}");
        assert!(verify_raw(&t).is_err(), "manifest case {i}");
    }
}

#[test]
fn trailer_and_end_of_payload_rules() {
    let kv = dump(&small_db());
    let m = manifest(CURRENT_SCHEMA_VERSION, false).encode().unwrap();
    let tdbs = encode_tdbs(&kv);
    let (t, e, b) = (
        kv.len() as u32,
        kv.values().map(|r| r.len() as u64).sum::<u64>(),
        tdbs.len() as u64,
    );
    let dir = tempfile::tempdir().unwrap();
    let cases: Vec<(&str, Vec<u8>, Refusal)> = vec![
        ("tables+1", trailer(t + 1, e, b), Refusal::TrailerMismatch),
        ("entries+1", trailer(t, e + 1, b), Refusal::TrailerMismatch),
        ("bytes-1", trailer(t, e, b - 1), Refusal::TrailerMismatch),
        (
            "short trailer",
            trailer(t, e, b)[..20].to_vec(),
            Refusal::MalformedPayload,
        ),
        (
            "trailer len 21",
            [
                21u32.to_le_bytes().to_vec(),
                trailer(t, e, b)[4..].to_vec(),
                vec![0],
            ]
            .concat(),
            Refusal::MalformedPayload,
        ),
        ("no trailer", Vec::new(), Refusal::MalformedPayload),
        (
            "data after trailer",
            [trailer(t, e, b), vec![0]].concat(),
            Refusal::MalformedPayload,
        ),
    ];
    for (i, (name, tr, why)) in cases.into_iter().enumerate() {
        let art = seal_payload(&[m.clone(), tdbs.clone(), tr].concat());
        assert_refused(verify_raw(&art).map(|_| ()), why);
        let dest = dir.path().join(format!("t{i}.db"));
        let r = restore_to(&art, &dest, &SecureRestoreOptions::default());
        assert_refused(r.map(|_| ()), why);
        assert!(dir_names(dir.path()).is_empty(), "{name}");
    }
}

// ---------------------------------------------------------------------------
// Destination encryption matrix and no-clobber
// ---------------------------------------------------------------------------

#[test]
fn restore_matrix_plaintext_and_encrypted() {
    let dir = tempfile::tempdir().unwrap();
    let plain = Database::open(&dir.path().join("plain.db")).unwrap();
    small_fill(&plain);
    let enc = Database::open_encrypted(&dir.path().join("enc.db"), "src-pass").unwrap();
    small_fill(&enc);
    let (pb, eb) = (backup_raw(&plain), backup_raw(&enc));
    assert!(!verify_raw(&pb).unwrap().manifest.source_encrypted);
    assert!(verify_raw(&eb).unwrap().manifest.source_encrypted);

    // Plaintext → plaintext.
    let d = dir.path().join("pp.db");
    restore_to(&pb, &d, &SecureRestoreOptions::default()).unwrap();
    assert_eq!(dump(&Database::open(&d).unwrap()), dump(&plain));
    // Plaintext → encrypted.
    let d = dir.path().join("pe.db");
    restore_to(&pb, &d, &encrypted_dest("dest-1")).unwrap();
    assert_eq!(
        dump(&Database::open_encrypted(&d, "dest-1").unwrap()),
        dump(&plain)
    );
    // Encrypted → encrypted, independent passphrase, fresh salt.
    let d = dir.path().join("ee.db");
    restore_to(&eb, &d, &encrypted_dest("dest-2")).unwrap();
    assert_eq!(
        dump(&Database::open_encrypted(&d, "dest-2").unwrap()),
        dump(&enc)
    );
    assert_ne!(
        std::fs::read(dir.path().join("enc.db.taladb-salt")).unwrap(),
        std::fs::read(dir.path().join("ee.db.taladb-salt")).unwrap()
    );
    // Encrypted → plaintext: refused, nothing created …
    let d = dir.path().join("ep.db");
    let before = dir_names(dir.path());
    assert_refused(
        restore_to(&eb, &d, &SecureRestoreOptions::default()).map(|_| ()),
        Refusal::PlaintextDestination,
    );
    assert_eq!(dir_names(dir.path()), before);
    // … unless explicitly authorised.
    let allow = SecureRestoreOptions {
        allow_plaintext_destination: true,
        ..SecureRestoreOptions::default()
    };
    restore_to(&eb, &d, &allow).unwrap();
    assert_eq!(dump(&Database::open(&d).unwrap()), dump(&enc));
    // The same policy for a caller's backend.
    assert_refused(
        restore_mem(&eb, 4096).map(|_| ()),
        Refusal::PlaintextDestination,
    );
    let enc_backend: Box<dyn StorageBackend> = Box::new(crate::crypto::EncryptedBackend::new(
        std::sync::Arc::new(RedbBackend::open_in_memory().unwrap()),
        zeroize::Zeroizing::new([7u8; 32]),
    ));
    let mut job =
        SecureRestoreJob::into_backend(enc_backend, raw(), &SecureRestoreOptions::default())
            .unwrap();
    job.push(&eb).unwrap();
    assert!(matches!(job.finish().unwrap().1, Restored::Database(_)));
}

fn small_fill(db: &Database) {
    let c = db.collection("items").unwrap();
    c.create_index("n").unwrap();
    for n in 0..20 {
        c.insert(vec![("n".into(), Value::Int(n))]).unwrap();
    }
    db.collection("empty").unwrap().create_index("x").unwrap();
}

#[test]
fn encrypted_empty_database_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let src = Database::open_encrypted(&dir.path().join("e.db"), "pw").unwrap();
    let bytes = backup_raw(&src);
    let d = dir.path().join("r.db");
    restore_to(&bytes, &d, &encrypted_dest("pw2")).unwrap();
    let r = Database::open_encrypted(&d, "pw2").unwrap();
    assert_eq!(dump(&r), dump(&src));
    assert!(r.list_collection_names().unwrap().is_empty());
}

#[test]
fn existing_destination_or_salt_is_refused_before_reading() {
    let bytes = backup_raw(&small_db());
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("x.db");
    std::fs::write(&d, b"precious").unwrap();
    assert!(SecureRestoreJob::to_path(&d, raw(), &SecureRestoreOptions::default()).is_err());
    assert_eq!(std::fs::read(&d).unwrap(), b"precious");
    let d2 = dir.path().join("y.db");
    std::fs::write(dir.path().join("y.db.taladb-salt"), b"salt").unwrap();
    assert!(restore_to(&bytes, &d2, &encrypted_dest("p")).is_err());
    assert!(!d2.exists());
    assert_eq!(
        std::fs::read(dir.path().join("y.db.taladb-salt")).unwrap(),
        b"salt"
    );
    // Empty destination passphrase.
    assert!(
        SecureRestoreJob::to_path(&dir.path().join("z.db"), raw(), &encrypted_dest("")).is_err()
    );
}

#[test]
fn a_destination_created_mid_restore_is_never_replaced() {
    let bytes = backup_raw(&small_db());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("race.db");
    let competing = dest.clone();
    let r = with_hook(
        move |p| {
            if p == FaultPoint::LinkDatabase {
                std::fs::write(&competing, b"theirs").unwrap();
            }
            Ok(())
        },
        || restore_to(&bytes, &dest, &SecureRestoreOptions::default()),
    );
    assert!(r.is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"theirs");
    assert_eq!(dir_names(dir.path()), ["race.db"]);
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

#[test]
fn restore_cancellation_at_every_stage() {
    let bytes = backup_raw(&multi_chunk_db());
    assert!(
        bytes.len() > HEADER_LEN + SEALED_CHUNK_LEN,
        "needs two chunks"
    );
    let dir = tempfile::tempdir().unwrap();
    let opts = SecureRestoreOptions::default();
    // (stage name, bytes pushed before the cancel)
    let stages = [
        ("before any input", 0),
        ("inside the header", 40),
        ("after the header and key check", HEADER_LEN),
        ("inside the first chunk", HEADER_LEN + 100),
        (
            "after the manifest (staging exists)",
            HEADER_LEN + SEALED_CHUNK_LEN + 1,
        ),
        ("before finish", bytes.len()),
    ];
    for (i, (stage, n)) in stages.into_iter().enumerate() {
        let dest = dir.path().join(format!("c{i}.db"));
        let mut job = SecureRestoreJob::to_path(&dest, raw(), &opts).unwrap();
        if n > 0 {
            job.push(&bytes[..n]).unwrap();
        }
        let staging = job.staging_path();
        let token: CancelToken = job.cancel_token();
        token.cancel();
        // Released at once, not at the next step.
        assert!(!job.holds_resources(), "{stage}");
        if let Some(s) = staging {
            assert!(!s.exists(), "{stage}: staging removed at cancel");
        }
        assert!(job.push(&bytes[n..]).is_err(), "{stage}");
        assert!(dir_names(dir.path()).is_empty(), "{stage}");
        drop(job);
    }
    // During finish (validation/migration): honoured before publication.
    let dest = dir.path().join("fin.db");
    let mut job = SecureRestoreJob::to_path(&dest, raw(), &opts).unwrap();
    job.push(&bytes).unwrap();
    let token = job.cancel_token();
    let r = with_hook(
        move |p| {
            if p == FaultPoint::Migrate {
                token.cancel();
            }
            Ok(())
        },
        || job.finish(),
    );
    assert!(r.is_err());
    assert!(dir_names(dir.path()).is_empty());
    // Dropping a job mid-stream removes staging too.
    let dest = dir.path().join("drop.db");
    let mut job = SecureRestoreJob::to_path(&dest, raw(), &opts).unwrap();
    job.push(&bytes[..HEADER_LEN + SEALED_CHUNK_LEN + 1])
        .unwrap();
    assert!(job.staging_path().unwrap().exists());
    drop(job);
    assert!(dir_names(dir.path()).is_empty());
}

#[test]
fn backup_cancellation_at_every_stage_leaves_no_valid_artifact() {
    let src = small_db();
    // Before the first step.
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    job.cancel_token().cancel();
    assert!(!job.holds_transaction());
    let mut out = Vec::new();
    assert!(job.step(&mut out, SMALL_STEPS).is_err());
    assert!(out.is_empty(), "nothing written after a cancel");

    // Mid-stream.
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    let mut out = Vec::new();
    assert!(matches!(
        job.step(&mut out, SMALL_STEPS).unwrap(),
        SecureBackupStep::Pending(_)
    ));
    job.cancel();
    assert!(!job.holds_transaction());
    assert!(job.step(&mut out, SMALL_STEPS).is_err());
    assert!(verify_raw(&out).is_err());

    // From inside the sink, in the step that would finish: the inner job
    // completes, but no final chunk is written.
    struct CancelOnWrite {
        out: Vec<u8>,
        token: Option<CancelToken>,
    }
    impl Write for CancelOnWrite {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if let Some(t) = &self.token {
                t.cancel();
            }
            self.out.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    let mut sink = CancelOnWrite {
        out: Vec::new(),
        token: None,
    };
    let big = StepBudget {
        max_bytes: usize::MAX,
        max_records: usize::MAX,
    };
    sink.token = Some(job.cancel_token());
    assert!(job.step(&mut sink, big).is_err());
    assert!(verify_raw(&sink.out).is_err());

    // A cancel that lands after the snapshot is fully read but before the
    // commit point: the inner job has finished, no final chunk is written.
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    let token = job.cancel_token();
    super::super::secure::BEFORE_COMMIT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || token.cancel()));
    });
    let mut out = Vec::new();
    let r = job.step(&mut out, big);
    super::super::secure::BEFORE_COMMIT.with(|h| *h.borrow_mut() = None);
    assert!(r.is_err(), "cancel before the commit point must win");
    assert!(!out.is_empty(), "header and full chunks were written");
    assert!(verify_raw(&out).is_err());
    // Without the cancel the same step finishes and verifies (non-vacuous).
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    let mut out = Vec::new();
    assert!(matches!(
        job.step(&mut out, big).unwrap(),
        SecureBackupStep::Finished(_)
    ));
    verify_raw(&out).unwrap();

    // The database closes mid-backup.
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("s.db")).unwrap();
    small_fill(&db);
    let mut job = begin_secure_backup(&db, raw(), &BackupOptions::default()).unwrap();
    let mut out = Vec::new();
    let _ = job.step(&mut out, SMALL_STEPS).unwrap();
    db.close().unwrap();
    assert!(!job.holds_transaction());
    assert!(job.step(&mut out, SMALL_STEPS).is_err());
    assert!(verify_raw(&out).is_err());

    // A failing sink ends the job and releases the snapshot.
    struct Failing;
    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    assert!(job.step(&mut Failing, SMALL_STEPS).is_err());
    assert!(!job.holds_transaction());
}

#[test]
fn backup_releases_the_snapshot_when_it_finishes() {
    let src = small_db();
    let mut job = begin_secure_backup(&src, raw(), &BackupOptions::default()).unwrap();
    let mut out = Vec::new();
    loop {
        if let SecureBackupStep::Finished(info) = job.step(&mut out, SMALL_STEPS).unwrap() {
            assert_eq!(info.artifact_bytes, out.len() as u64);
            break;
        }
        assert!(job.holds_transaction());
    }
    assert!(!job.holds_transaction());
    verify_raw(&out).unwrap();
}

#[test]
fn verifier_cancellation() {
    let bytes = backup_raw(&small_db());
    let mut v = SecureVerifier::new(raw(), &VerifyOptions::default()).unwrap();
    v.push(&bytes[..1000]).unwrap();
    v.cancel_token().cancel();
    assert!(v.push(&bytes[1000..]).is_err());
}

// ---------------------------------------------------------------------------
// Fidelity
// ---------------------------------------------------------------------------

#[test]
fn fidelity_plaintext_source_through_the_container() {
    use super::fidelity::{assert_equivalent, audit, build};
    let dir = tempfile::tempdir().unwrap();
    let src = Database::open(&dir.path().join("src.db")).unwrap();
    let fx = build(&src, 80);
    audit(&src);
    let art = backup_raw(&src);
    let snap = src.export_snapshot().unwrap();
    let dest = dir.path().join("dest.db");
    restore_to(&art, &dest, &SecureRestoreOptions::default()).unwrap();
    assert_equivalent(&src, &Database::open(&dest).unwrap(), &fx, &snap);
}

#[test]
fn fidelity_encrypted_source_through_the_container() {
    use super::fidelity::{assert_equivalent, audit, build};
    let dir = tempfile::tempdir().unwrap();
    let src = Database::open_encrypted(&dir.path().join("src.db"), "s").unwrap();
    let fx = build(&src, 40);
    audit(&src);
    let art = backup_raw(&src);
    let snap = src.export_snapshot().unwrap();
    let dest = dir.path().join("dest.db");
    restore_to(&art, &dest, &encrypted_dest("d")).unwrap();
    assert_equivalent(
        &src,
        &Database::open_encrypted(&dest, "d").unwrap(),
        &fx,
        &snap,
    );
}

// ---------------------------------------------------------------------------
// Authenticated but malformed payloads
// ---------------------------------------------------------------------------

/// A database with documents, a B-tree index, a vector index and FTS.
fn rich_db() -> Database {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("items").unwrap();
    c.create_index("n").unwrap();
    c.create_fts_index("body").unwrap();
    c.create_vector_index("v", 4, None, None).unwrap();
    for n in 0..12 {
        c.insert(vec![
            ("n".into(), Value::Int(n)),
            ("body".into(), Value::Str(format!("word{n} common"))),
            (
                "v".into(),
                Value::Array((0..4).map(|i| Value::Float((n * 4 + i) as f64)).collect()),
            ),
        ])
        .unwrap();
    }
    db
}

/// Exercise a restored database the way an application would. Errors are
/// acceptable; a panic is not.
fn exercise(db: &Database) {
    let r = catch_unwind(AssertUnwindSafe(|| {
        let _ = db.list_collection_names();
        if let Ok(c) = db.collection("items") {
            let _ = c.find(crate::Filter::All);
            let _ = c.find(crate::Filter::Eq("n".into(), Value::Int(3)));
            let _ = c.find_nearest("v", &[1.0, 2.0, 3.0, 4.0], 3, None);
            let _ = c.search_text("body", "common", 5);
            let _ = c.insert(vec![("n".into(), Value::Int(99))]);
        }
    }));
    assert!(
        r.is_ok(),
        "a malformed authenticated payload caused a panic"
    );
}

fn restore_and_exercise(kv: &Kv) -> Result<(), TalaDbError> {
    let art = seal_payload(&payload(&manifest(CURRENT_SCHEMA_VERSION, false), kv));
    let db = restore_mem(&art, 7777)?;
    exercise(&db);
    Ok(())
}

fn first_key_of(kv: &Kv, table_prefix: &str) -> (String, Vec<u8>) {
    let (t, rows) = kv
        .iter()
        .find(|(t, rows)| t.starts_with(table_prefix) && !rows.is_empty())
        .unwrap_or_else(|| panic!("no table {table_prefix}"));
    (t.clone(), rows.keys().next().unwrap().clone())
}

#[test]
fn authenticated_malformed_values_fail_safely() {
    let kv = dump(&rich_db());
    restore_and_exercise(&kv).expect("baseline");
    let mut tables: Vec<&str> = kv.keys().map(String::as_str).collect();
    tables.sort_unstable();
    // Every value of every table replaced with garbage of a few shapes, one
    // table at a time: documents, index entries, vector records, FTS
    // postings, index and vector metadata, HNSW state, revisions.
    let garbage: [&[u8]; 4] = [
        b"",
        b"\xff",
        b"\xff\xff\xff\xff\xff\xff\xff\xff\xff",
        &[0u8; 64],
    ];
    for t in &tables {
        for g in garbage {
            let mut m = kv.clone();
            for v in m.get_mut(*t).unwrap().values_mut() {
                *v = g.to_vec();
            }
            // Restore may refuse (the version record) or publish; either
            // way nothing panics.
            let _ = restore_and_exercise(&m);
        }
    }
    // A vector of the wrong dimension.
    let mut m = kv.clone();
    let (t, k) = first_key_of(&m, "vec::");
    m.get_mut(&t).unwrap().insert(k, vec![0u8; 3]);
    let _ = restore_and_exercise(&m);
}

#[test]
fn authenticated_malformed_structure_is_refused() {
    let kv = dump(&rich_db());
    let m = manifest(CURRENT_SCHEMA_VERSION, false).encode().unwrap();
    let good = encode_tdbs(&kv);
    let entries: u64 = kv.values().map(|r| r.len() as u64).sum();
    let mut streams: Vec<(&str, Vec<u8>)> = Vec::new();

    // Duplicate record: the first entry of the first table, twice.
    let mut dup = Vec::new();
    dup.extend_from_slice(b"TDBS");
    dup.extend_from_slice(&1u32.to_le_bytes());
    dup.extend_from_slice(&1u32.to_le_bytes());
    let name = b"docs::items";
    dup.extend_from_slice(&(name.len() as u32).to_le_bytes());
    dup.extend_from_slice(name);
    dup.extend_from_slice(&2u64.to_le_bytes());
    for _ in 0..2 {
        dup.extend_from_slice(&1u32.to_le_bytes());
        dup.push(b'k');
        dup.extend_from_slice(&1u32.to_le_bytes());
        dup.push(b'v');
    }
    streams.push(("duplicate key", dup));
    // Table count larger than the tables present.
    let mut more = good.clone();
    more[8..12].copy_from_slice(&((kv.len() + 1) as u32).to_le_bytes());
    streams.push(("table count +1", more));
    // Table count smaller: the rest is trailing data the trailer cannot match.
    let mut fewer = good.clone();
    fewer[8..12].copy_from_slice(&((kv.len() - 1) as u32).to_le_bytes());
    streams.push(("table count -1", fewer));
    // Truncated record: the stream cut mid-value.
    streams.push(("truncated record", good[..good.len() - 3].to_vec()));
    // Oversized record: a declared 64 MiB + 1 value.
    let mut big = good[..12].to_vec();
    big[8..12].copy_from_slice(&1u32.to_le_bytes());
    big.extend_from_slice(&(name.len() as u32).to_le_bytes());
    big.extend_from_slice(name);
    big.extend_from_slice(&1u64.to_le_bytes());
    big.extend_from_slice(&1u32.to_le_bytes());
    big.push(b'k');
    big.extend_from_slice(&((64 << 20) + 1u32).to_le_bytes());
    big.extend_from_slice(&[0u8; 32]);
    streams.push(("oversized value", big));
    // Empty table name.
    let mut empty = good[..12].to_vec();
    empty[8..12].copy_from_slice(&1u32.to_le_bytes());
    empty.extend_from_slice(&0u32.to_le_bytes());
    streams.push(("empty table name", empty));

    let dir = tempfile::tempdir().unwrap();
    for (i, (name, s)) in streams.into_iter().enumerate() {
        let p = [
            m.clone(),
            s.clone(),
            trailer(kv.len() as u32, entries, s.len() as u64),
        ]
        .concat();
        let art = seal_payload(&p);
        assert!(verify_raw(&art).is_err(), "{name}");
        assert!(restore_mem(&art, 5000).is_err(), "{name}");
        let d = dir.path().join(format!("m{i}.db"));
        assert!(
            restore_to(&art, &d, &SecureRestoreOptions::default()).is_err(),
            "{name}"
        );
        assert!(dir_names(dir.path()).is_empty(), "{name}");
    }
}

#[test]
fn unexpected_table_names_are_carried_not_interpreted() {
    // The KV format carries every table. An unknown table loads and the
    // database still opens and works; nothing interprets it.
    let mut kv = dump(&rich_db());
    kv.entry("zz::unknown::table".into())
        .or_default()
        .insert(b"k".to_vec(), b"v".to_vec());
    restore_and_exercise(&kv).unwrap();
}

#[test]
fn staged_hnsw_metadata_garbage_fails_safely() {
    let db = Database::open_in_memory().unwrap();
    let c = db.collection("g").unwrap();
    c.create_vector_index("v", 8, None, None).unwrap();
    for n in 0..40 {
        c.insert(vec![(
            "v".into(),
            Value::Array((0..8).map(|i| Value::Float(f64::from(n * 8 + i))).collect()),
        )])
        .unwrap();
    }
    let _ = c.upgrade_vector_index("v");
    let kv = dump(&db);
    for (t, rows) in &kv {
        if !(t.starts_with("hnsw") || t.contains("hnsw")) {
            continue;
        }
        for k in rows.keys() {
            let mut m = kv.clone();
            m.get_mut(t).unwrap().insert(k.clone(), vec![0xff; 5]);
            let _ = restore_and_exercise(&m);
        }
    }
}

// ---------------------------------------------------------------------------
// RB-M2-07 (v0.14.0 M4-A): semantically invalid, well-formed metadata
// ---------------------------------------------------------------------------

/// Every kind of index, so every kind of metadata record exists.
fn every_index_db() -> Database {
    let db = rich_db();
    let c = db.collection("items").unwrap();
    c.create_compound_index(&["n", "body"]).unwrap();
    let h = db.collection("graph").unwrap();
    h.create_vector_index(
        "v",
        4,
        None,
        Some(crate::HnswOptions {
            m: 4,
            ef_construction: 8,
        }),
    )
    .unwrap();
    for n in 0..30 {
        h.insert(vec![(
            "v".into(),
            Value::Array((0..4).map(|i| Value::Float(f64::from(n * 4 + i))).collect()),
        )])
        .unwrap();
    }
    let _ = h.upgrade_vector_index("v");
    db
}

/// Every read and write an application can make, on every collection. Errors
/// are acceptable; a panic is not.
fn exercise_widely(db: &Database) {
    use crate::aggregate::{Accumulator, GroupKey, Stage};
    use crate::{Filter, Update, VectorQueryOptions, VectorSearchMode};
    let r = catch_unwind(AssertUnwindSafe(|| {
        let _ = db.list_collection_names();
        for name in ["items", "graph"] {
            let Ok(c) = db.collection(name) else { continue };
            let _ = c.list_indexes();
            let _ = c.find(Filter::All);
            let _ = c.count(Filter::All);
            let _ = c.find(Filter::Eq("n".into(), Value::Int(3)));
            let _ = c.find(Filter::Gte("n".into(), Value::Int(5)));
            let _ = c.find(Filter::And(vec![
                Filter::Eq("n".into(), Value::Int(3)),
                Filter::Eq("body".into(), Value::Str("word3 common".into())),
            ]));
            let _ = c.aggregate(vec![
                Stage::Match(Filter::All),
                Stage::Group {
                    key: GroupKey::Null,
                    accumulators: vec![("c".into(), Accumulator::Count)],
                },
            ]);
            for mode in [
                VectorSearchMode::Exact,
                VectorSearchMode::Ann,
                VectorSearchMode::Auto,
            ] {
                let o = VectorQueryOptions {
                    mode,
                    ..Default::default()
                };
                let _ = c.search_vectors("v", &[1.0, 2.0, 3.0, 4.0], 5, None, &o);
            }
            let _ = c.search_text("body", "common word3", 5);
            let _ = c.hybrid_search(crate::fts::HybridQuery::new(
                "body",
                "common",
                "v",
                &[1.0, 2.0, 3.0, 4.0],
                5,
            ));
            let _ = c.insert(vec![
                ("n".into(), Value::Int(99)),
                ("body".into(), Value::Str("new common".into())),
                (
                    "v".into(),
                    Value::Array((0..4).map(|i| Value::Float(f64::from(i))).collect()),
                ),
            ]);
            let _ = c.update_many(
                Filter::Gte("n".into(), Value::Int(0)),
                Update::Set(vec![("body".into(), Value::Str("rewritten common".into()))]),
            );
            let _ = c.delete_one(Filter::Eq("n".into(), Value::Int(1)));
            let _ = c.upgrade_vector_index("v");
            let _ = c.find_nearest("v", &[1.0, 2.0, 3.0, 4.0], 3, None);
        }
        let _ = db.compact();
    }));
    assert!(r.is_ok(), "malformed authenticated metadata caused a panic");
}

/// Replace one metadata record of `table` (matched by prefix) with `value`.
fn with_record(kv: &Kv, table_prefix: &str, value: Vec<u8>) -> Vec<Kv> {
    let mut out = Vec::new();
    for (t, rows) in kv {
        if !t.starts_with(table_prefix) {
            continue;
        }
        for k in rows.keys() {
            let mut m = kv.clone();
            m.get_mut(t).unwrap().insert(k.clone(), value.clone());
            out.push(m);
        }
    }
    assert!(!out.is_empty(), "no record under {table_prefix}");
    out
}

/// RB-M2-07: a writer holding the key can produce metadata that decodes
/// cleanly but is wrong. Restore validates structure, not semantics (see the
/// module docs), so each such database is restored and then used: it may
/// refuse queries, it must not panic, and it is always a new database, so no
/// existing one can be corrupted by it.
#[test]
fn well_formed_but_invalid_metadata_never_panics() {
    use crate::bm25::FtsStats;
    use crate::index::{CompoundIndexDef, IndexDef};
    use crate::vector::{HnswOptions, VectorDef, VectorMetric};
    let kv = dump(&every_index_db());
    {
        // The battery is not vacuous: on the unmodified restore, every path
        // it drives returns data.
        use crate::{Filter, VectorQueryOptions, VectorSearchMode};
        let art = seal_payload(&payload(&manifest(CURRENT_SCHEMA_VERSION, false), &kv));
        let db = restore_mem(&art, 7777).expect("baseline restore");
        let items = db.collection("items").unwrap();
        assert_eq!(
            items
                .find(Filter::Eq("n".into(), Value::Int(3)))
                .unwrap()
                .len(),
            1
        );
        assert!(!items.search_text("body", "common", 5).unwrap().is_empty());
        assert!(
            !items
                .find_nearest("v", &[1.0, 2.0, 3.0, 4.0], 3, None)
                .unwrap()
                .is_empty()
        );
        let ann = VectorQueryOptions {
            mode: VectorSearchMode::Ann,
            ..Default::default()
        };
        let r = db
            .collection("graph")
            .unwrap()
            .search_vectors("v", &[1.0, 2.0, 3.0, 4.0], 3, None, &ann)
            .unwrap();
        assert_eq!(
            r.execution.path, "hnsw",
            "the HNSW graph is restored and used"
        );
        assert_eq!(r.hits.len(), 3);
    }
    restore_and_exercise_widely(&kv).expect("baseline");
    let pc = |v: &dyn erased::Encode| v.encode();
    let mut cases: Vec<(String, Vec<Kv>)> = Vec::new();
    for dims in [0usize, 1, 3, 1 << 32, 1 << 40] {
        for coll in ["items", "graph"] {
            let def = VectorDef {
                collection: coll.into(),
                field: "v".into(),
                dimensions: dims,
                metric: VectorMetric::Cosine,
            };
            cases.push((
                format!("vector dims {dims} ({coll})"),
                with_record(&kv, crate::vector::META_VECTOR_TABLE, pc(&def)),
            ));
        }
    }
    for (doc_count, total_len) in [
        (0, 0),
        (0, 100),
        (1, 0),
        (u64::MAX, u64::MAX),
        (u64::MAX, 0),
    ] {
        cases.push((
            format!("fts stats {doc_count}/{total_len}"),
            with_record(
                &kv,
                "fts_stats::",
                pc(&FtsStats {
                    doc_count,
                    total_len,
                }),
            ),
        ));
    }
    for (m, ef) in [(0u32, 0u32), (1, 1), (u32::MAX, u32::MAX), (4, 0)] {
        cases.push((
            format!("hnsw options m={m} ef={ef}"),
            with_record(
                &kv,
                crate::vector::META_HNSW_TABLE,
                pc(&HnswOptions {
                    m,
                    ef_construction: ef,
                }),
            ),
        ));
    }
    for field in ["", "missing", "body"] {
        cases.push((
            format!("btree def field {field:?}"),
            with_record(
                &kv,
                crate::index::META_INDEXES_TABLE,
                pc(&IndexDef {
                    collection: "items".into(),
                    field: field.into(),
                }),
            ),
        ));
    }
    for fields in [
        vec![],
        vec!["n".to_string(), "n".to_string()],
        (0..64).map(|i| format!("f{i}")).collect(),
    ] {
        cases.push((
            format!("compound def {} fields", fields.len()),
            with_record(
                &kv,
                crate::index::META_COMPOUND_TABLE,
                pc(&CompoundIndexDef {
                    collection: "items".into(),
                    fields,
                }),
            ),
        ));
    }
    cases.push((
        "array counts saturated".into(),
        with_record(
            &kv,
            crate::index::META_INDEX_ARRAYS_TABLE,
            u64::MAX.to_le_bytes().to_vec(),
        )
        .into_iter()
        .collect(),
    ));
    let mut restored = 0;
    for (name, variants) in &cases {
        for m in variants {
            match restore_and_exercise_widely(m) {
                Ok(()) => restored += 1,
                Err(e) => eprintln!("{name}: refused at restore: {e}"),
            }
        }
    }
    // Not vacuous: most cases get past restore and are queried.
    assert!(restored > cases.len() / 2, "only {restored} cases restored");
}

fn restore_and_exercise_widely(kv: &Kv) -> Result<(), TalaDbError> {
    let art = seal_payload(&payload(&manifest(CURRENT_SCHEMA_VERSION, false), kv));
    let db = restore_mem(&art, 7777)?;
    exercise_widely(&db);
    Ok(())
}

mod erased {
    pub trait Encode {
        fn encode(&self) -> Vec<u8>;
    }
    impl<T: serde::Serialize> Encode for T {
        fn encode(&self) -> Vec<u8> {
            postcard::to_allocvec(self).unwrap()
        }
    }
}

// ---------------------------------------------------------------------------
// Review fixes (M2 independent review)
// ---------------------------------------------------------------------------

/// A backend wrapper written outside TalaDB: it forwards storage but says
/// nothing about encryption.
struct Opaque(std::sync::Arc<RedbBackend>);

impl StorageBackend for Opaque {
    fn begin_write(&self) -> Result<Box<dyn crate::engine::WriteTxn + '_>, TalaDbError> {
        self.0.begin_write()
    }
    fn begin_read(&self) -> Result<Box<dyn crate::engine::ReadTxn + '_>, TalaDbError> {
        self.0.begin_read()
    }
    fn begin_owned_read(&self) -> Result<Box<dyn crate::engine::ReadTxn + Send>, TalaDbError> {
        self.0.begin_owned_read()
    }
}

/// RB-M2-05: the browser's own open paths classify their sources. OPFS is a
/// custom redb backend under `RedbBackend::open_with_redb_backend*` (plaintext);
/// an encrypted OPFS database goes through `open_encrypted_backend`; the
/// IndexedDB fallback is `restore_from_snapshot*` in memory (plaintext). The
/// manifest records each correctly; only an unknown wrapper falls back to the
/// fail-closed answer (next test).
#[test]
fn the_browser_open_paths_classify_their_source_encryption() {
    use redb::backends::InMemoryBackend;
    let opfs_like = Database::open_with_backend(Box::new(
        RedbBackend::open_with_redb_backend_and_cache(InMemoryBackend::new(), Some(1 << 20))
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(opfs_like.backend().encrypts_at_rest(), Some(false));
    small_fill(&opfs_like);
    assert!(
        !verify_raw(&backup_raw(&opfs_like))
            .unwrap()
            .manifest
            .source_encrypted
    );

    let salt = [7u8; 16];
    let enc_opfs_like = Database::open_encrypted_backend(
        Box::new(RedbBackend::open_with_redb_backend(InMemoryBackend::new()).unwrap()),
        "browser-pass",
        Some(&salt),
    )
    .unwrap();
    assert_eq!(enc_opfs_like.backend().encrypts_at_rest(), Some(true));
    small_fill(&enc_opfs_like);
    assert!(
        verify_raw(&backup_raw(&enc_opfs_like))
            .unwrap()
            .manifest
            .source_encrypted
    );

    let idb_fallback = Database::restore_from_snapshot_with_storage_cache(
        &opfs_like.export_snapshot().unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(idb_fallback.backend().encrypts_at_rest(), Some(false));
    assert!(
        !verify_raw(&backup_raw(&idb_fallback))
            .unwrap()
            .manifest
            .source_encrypted
    );
}

/// Review finding 5: an unknown backend fails closed on both sides.
#[test]
fn an_unknown_backend_counts_as_encrypted_source_and_plaintext_destination() {
    let src = Database::open_with_backend(Box::new(Opaque(std::sync::Arc::new(
        RedbBackend::open_in_memory().unwrap(),
    ))))
    .unwrap();
    small_fill(&src);
    let art = backup_raw(&src);
    assert!(verify_raw(&art).unwrap().manifest.source_encrypted);
    // So a plaintext destination needs explicit authorisation …
    assert_refused(
        restore_mem(&art, 4096).map(|_| ()),
        Refusal::PlaintextDestination,
    );
    let allow = SecureRestoreOptions {
        allow_plaintext_destination: true,
        ..SecureRestoreOptions::default()
    };
    assert_eq!(
        dump(&restore_mem_with(&art, 4096, &allow).unwrap()),
        dump(&src)
    );
    // … and an unknown destination is treated as plaintext.
    let enc = backup_raw(&{
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_encrypted(&dir.path().join("e.db"), "p").unwrap();
        small_fill(&db);
        db
    });
    let dest: Box<dyn StorageBackend> = Box::new(Opaque(std::sync::Arc::new(
        RedbBackend::open_in_memory().unwrap(),
    )));
    let mut job =
        SecureRestoreJob::into_backend(dest, raw(), &SecureRestoreOptions::default()).unwrap();
    // A one-chunk artifact is opened at `finish` (its chunk is the final one).
    let r = job.push(&enc).and_then(|()| job.finish().map(|_| ()));
    assert_refused(r, Refusal::PlaintextDestination);
}

/// Review finding 7: a bad `TDBS` magic or version is refused before any
/// staging file is created.
#[test]
fn the_tdbs_header_is_checked_before_staging_exists() {
    let kv = dump(&small_db());
    let m = manifest(CURRENT_SCHEMA_VERSION, false).encode().unwrap();
    let good = encode_tdbs(&kv);
    let dir = tempfile::tempdir().unwrap();
    for (i, (at, bytes, why)) in [
        (0, *b"TDBX", Refusal::MalformedPayload),
        (4, 2u32.to_le_bytes(), Refusal::Unsupported),
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = good.clone();
        s[at..at + 4].copy_from_slice(&bytes);
        let art = seal_payload(&[m.clone(), s].concat());
        let dest = dir.path().join(format!("h{i}.db"));
        let staged = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = std::rc::Rc::clone(&staged);
        let r = with_hook(
            move |p| {
                if p == FaultPoint::CreateStaging {
                    seen.set(true);
                }
                Ok(())
            },
            || restore_to(&art, &dest, &SecureRestoreOptions::default()),
        );
        assert_refused(r.map(|_| ()), why);
        assert!(
            !staged.get(),
            "staging was created before the TDBS version check"
        );
        assert!(dir_names(dir.path()).is_empty());
        assert_refused(verify_raw(&art).map(|_| ()), why);
    }
}

/// Review finding 4: a sealer or opener that failed refuses all further use.
#[test]
fn a_failed_sealer_or_opener_stays_failed() {
    use super::super::container::{ChunkOpener, ChunkSealer, Header, SecretKey, seal_keys};
    struct FailOnce(bool);
    impl Write for FailOnce {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if std::mem::replace(&mut self.0, false) {
                return Err(std::io::Error::other("full"));
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let h = Header::random(Kdf::RawKey).unwrap();
    let (k, check) = seal_keys(&SecretKey::Raw(zeroize::Zeroizing::new(RAW)), &h).unwrap();
    let h = Header {
        key_check: check,
        ..h
    };
    let mut s = ChunkSealer::new(&k, &h).unwrap();
    let mut out = FailOnce(true);
    assert!(s.write(&vec![1u8; CHUNK_SIZE + 1], &mut out).is_err());
    // The sink would accept now; the sealer still refuses (no panic, no
    // out-of-order chunk).
    assert!(s.write(&[1u8; 10], &mut out).is_err());
    assert!(s.finish(&mut out).is_err());

    let mut o = ChunkOpener::new(&k, &h).unwrap();
    assert!(
        o.push(&vec![0u8; SEALED_CHUNK_LEN + 1], &mut |_| Ok(()))
            .is_err()
    );
    assert!(o.push(&[0u8; 10], &mut |_| Ok(())).is_err());
    assert!(o.finish(&mut |_| Ok(())).is_err());
}
