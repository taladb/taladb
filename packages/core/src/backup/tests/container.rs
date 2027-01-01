//! `TDBK` v1 container layer (M2): known-answer vectors from an independent
//! implementation, framing, tampering, key handling, counter exhaustion.
//! Raw-key mode wherever the KDF is not the subject, so PBKDF2 runs only in
//! the few tests about it.

use std::time::Instant;

use crate::error::TalaDbError;

use super::super::container::{
    BackupKey, CHUNK_SIZE, ChunkOpener, ChunkSealer, HEADER_LEN, Header, HeaderReader, Kdf,
    KdfLimits, Refusal, SEALED_CHUNK_LEN, SecretKey, TAG_LEN, open_keys, seal_keys, testing,
};

pub(super) const RAW: [u8; 32] = [0x5a; 32];

pub(super) fn hexd(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn arr<const N: usize>(s: &str) -> [u8; N] {
    hexd(s).try_into().expect("length")
}

pub(super) fn pattern(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
        .collect()
}

pub(super) fn assert_refused<T: std::fmt::Debug>(r: Result<T, TalaDbError>, why: Refusal) {
    let e = r.expect_err("expected a refusal");
    assert_eq!(e.to_string(), why.error().to_string(), "{e:?}");
}

pub(super) fn seal(payload: &[u8], id: u8) -> Vec<u8> {
    testing::seal_raw(&RAW, [id; 16], [id ^ 0xff; 16], [id; 7], payload).expect("seal")
}

/// Open a whole artifact at the container layer, feeding it in fragments of
/// `frag` bytes. Returns the plaintext payload.
pub(super) fn open_with(
    bytes: &[u8],
    key: BackupKey<'_>,
    limits: KdfLimits,
    frag: usize,
) -> Result<Vec<u8>, TalaDbError> {
    let key = SecretKey::from_key(key)?;
    let mut reader = HeaderReader::default();
    let mut opener: Option<ChunkOpener> = None;
    let mut out = Vec::new();
    for piece in bytes.chunks(frag.max(1)) {
        let mut piece = piece;
        if opener.is_none()
            && let Some(h) = reader.feed(&mut piece).map_err(Refusal::error)?
        {
            let k = open_keys(&key, &h, limits)?;
            opener = Some(ChunkOpener::new(&k, &h)?);
        }
        if let Some(o) = opener.as_mut() {
            o.push(piece, &mut |pt| {
                out.extend_from_slice(pt);
                Ok(())
            })?;
        }
    }
    let Some(o) = opener else {
        return Err(Refusal::Truncated.error());
    };
    o.finish(&mut |pt| {
        out.extend_from_slice(pt);
        Ok(())
    })?;
    Ok(out)
}

pub(super) fn open(bytes: &[u8]) -> Result<Vec<u8>, TalaDbError> {
    open_with(bytes, BackupKey::Raw(&RAW), KdfLimits::default(), 1 << 20)
}

// ---------------------------------------------------------------------------
// Known answers (independent implementation: Node crypto / OpenSSL)
// ---------------------------------------------------------------------------

fn vectors() -> serde_json::Value {
    serde_json::from_str(include_str!("kat/tdbk_v1_vectors.json")).expect("vectors")
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

#[test]
fn raw_key_artifacts_match_the_independent_vectors() {
    let v = vectors();
    let mut checked = 0;
    for case in v["vectors"].as_array().unwrap() {
        if case["kdf"] != "raw" {
            continue;
        }
        let name = case["name"].as_str().unwrap();
        let key: [u8; 32] = arr(case["raw_key"].as_str().unwrap());
        let payload = pattern(case["payload_len"].as_u64().unwrap() as usize);
        let art = testing::seal_raw(
            &key,
            arr(case["backup_id"].as_str().unwrap()),
            arr(case["salt"].as_str().unwrap()),
            arr(case["nonce_prefix"].as_str().unwrap()),
            &payload,
        )
        .unwrap();
        assert_eq!(
            art.len() as u64,
            case["artifact_len"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(
            hexd(case["header"].as_str().unwrap()),
            art[..HEADER_LEN],
            "{name} header"
        );
        assert_eq!(
            sha256_hex(&art),
            case["artifact_sha256"].as_str().unwrap(),
            "{name}"
        );
        if let Some(full) = case["artifact"].as_str() {
            assert_eq!(hexd(full), art, "{name}");
        }
        // And the vector's own bytes open to the payload, in any fragments.
        let theirs = if let Some(full) = case["artifact"].as_str() {
            hexd(full)
        } else {
            art.clone()
        };
        for frag in [1, 7, 4096, SEALED_CHUNK_LEN, 1 << 20] {
            if frag == 1 && theirs.len() > 70_000 {
                continue; // covered by the fragmentation test below
            }
            assert_eq!(
                open_with(&theirs, BackupKey::Raw(&key), KdfLimits::default(), frag).unwrap(),
                payload,
                "{name} frag {frag}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, 6);
}

/// The one PBKDF2 vector: 600,000 iterations, so two derivations.
#[test]
fn passphrase_artifact_matches_the_independent_vector() {
    let v = vectors();
    let case = v["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kdf"] == "pbkdf2-sha256")
        .unwrap();
    let pass = case["passphrase"].as_str().unwrap();
    let iterations = case["iterations"].as_u64().unwrap() as u32;
    let payload = pattern(case["payload_len"].as_u64().unwrap() as usize);
    let art = testing::seal(
        BackupKey::Passphrase(pass),
        Kdf::Pbkdf2Sha256 { iterations },
        arr(case["backup_id"].as_str().unwrap()),
        arr(case["salt"].as_str().unwrap()),
        arr(case["nonce_prefix"].as_str().unwrap()),
        &payload,
    )
    .unwrap();
    assert_eq!(hexd(case["artifact"].as_str().unwrap()), art);
    assert_eq!(
        open_with(&art, BackupKey::Passphrase(pass), KdfLimits::default(), 5).unwrap(),
        payload
    );
}

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

#[test]
fn framing_at_every_chunk_boundary() {
    for n in [
        0,
        1,
        CHUNK_SIZE - 1,
        CHUNK_SIZE,
        CHUNK_SIZE + 1,
        2 * CHUNK_SIZE - 1,
        2 * CHUNK_SIZE,
        2 * CHUNK_SIZE + 1,
    ] {
        let payload = pattern(n);
        let art = seal(&payload, 1);
        let chunks = n.div_ceil(CHUNK_SIZE).max(1);
        assert_eq!(art.len(), HEADER_LEN + n + chunks * TAG_LEN, "{n}");
        assert_eq!(open(&art).unwrap(), payload, "{n}");
        // An exact multiple ends with a full final chunk; nothing empty
        // follows it.
        if n > 0 && n % CHUNK_SIZE == 0 {
            assert_eq!((art.len() - HEADER_LEN) % SEALED_CHUNK_LEN, 0);
        }
    }
}

#[test]
fn empty_stream_is_one_tag_only_final_chunk() {
    let art = seal(&[], 2);
    assert_eq!(art.len(), HEADER_LEN + TAG_LEN);
    assert_eq!(open(&art).unwrap(), Vec::<u8>::new());
    // Without that chunk there is no valid empty stream.
    assert_refused(open(&art[..HEADER_LEN]), Refusal::Truncated);
}

#[test]
fn one_byte_fragments_in_and_out() {
    let payload = pattern(2 * CHUNK_SIZE + 3);
    let whole = seal(&payload, 3);
    // Writing one byte at a time seals the same bytes.
    let header = Header::parse(whole[..HEADER_LEN].try_into().unwrap()).unwrap();
    let (k, _) = seal_keys(&SecretKey::Raw(zeroize::Zeroizing::new(RAW)), &header).unwrap();
    let mut out = header.encode().to_vec();
    let mut s = ChunkSealer::new(&k, &header).unwrap();
    for b in &payload {
        s.write(std::slice::from_ref(b), &mut out).unwrap();
    }
    s.finish(&mut out).unwrap();
    assert_eq!(out, whole);
    // Reading one byte at a time opens it.
    assert_eq!(
        open_with(&whole, BackupKey::Raw(&RAW), KdfLimits::default(), 1).unwrap(),
        payload
    );
}

fn chunks(art: &[u8]) -> Vec<Vec<u8>> {
    art[HEADER_LEN..]
        .chunks(SEALED_CHUNK_LEN)
        .map(<[u8]>::to_vec)
        .collect()
}

fn assemble(header: &[u8], parts: &[Vec<u8>]) -> Vec<u8> {
    let mut v = header.to_vec();
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

#[test]
fn tampering_with_chunks_is_detected() {
    let payload = pattern(3 * CHUNK_SIZE + 100);
    let art = seal(&payload, 4);
    let h = &art[..HEADER_LEN];
    let c = chunks(&art);
    assert_eq!(c.len(), 4);
    let auth = Refusal::AuthenticationFailed;

    // A flipped ciphertext bit, and a flipped tag bit, in every chunk.
    for i in 0..c.len() {
        for at in [0, c[i].len() - 1] {
            let mut t = c.clone();
            t[i][at] ^= 1;
            assert_refused(open(&assemble(h, &t)), auth);
        }
    }
    // Dropped chunk (first, middle, final).
    for i in 0..c.len() {
        let mut t = c.clone();
        t.remove(i);
        let r = open(&assemble(h, &t));
        assert!(r.is_err(), "dropped {i}");
    }
    // Reordered.
    let mut t = c.clone();
    t.swap(1, 2);
    assert_refused(open(&assemble(h, &t)), auth);
    // Duplicated.
    let mut t = c.clone();
    t.insert(2, c[1].clone());
    assert_refused(open(&assemble(h, &t)), auth);
    // Missing final chunk: the stream ends on a non-final chunk.
    assert_refused(open(&assemble(h, &c[..3])), auth);
    // Truncated final chunk, at every length that leaves at least a tag and
    // below it.
    let last = c.last().unwrap();
    for keep in [0, 1, TAG_LEN - 1, TAG_LEN, last.len() - 1] {
        let mut t = c.clone();
        t.last_mut().unwrap().truncate(keep);
        let r = open(&assemble(h, &t));
        assert!(r.is_err(), "final chunk truncated to {keep}");
    }
    // Extra data after the final chunk: one byte, a tag's worth, a chunk.
    for extra in [1, TAG_LEN, SEALED_CHUNK_LEN] {
        let mut t = art.clone();
        t.extend(std::iter::repeat_n(0u8, extra));
        assert_refused(open(&t), auth);
    }
    // The untouched artifact still opens: the tests above are not vacuous.
    assert_eq!(open(&art).unwrap(), payload);
}

#[test]
fn truncation_anywhere_is_refused() {
    let payload = pattern(CHUNK_SIZE + 40);
    let art = seal(&payload, 5);
    let mut cuts: Vec<usize> = (0..=HEADER_LEN + 40).collect();
    cuts.extend([
        HEADER_LEN + SEALED_CHUNK_LEN - 1,
        HEADER_LEN + SEALED_CHUNK_LEN,
        HEADER_LEN + SEALED_CHUNK_LEN + 1,
        art.len() - TAG_LEN,
        art.len() - 1,
    ]);
    for cut in cuts {
        assert!(open(&art[..cut]).is_err(), "cut at {cut}");
    }
}

#[test]
fn chunks_from_another_backup_under_the_same_key_do_not_splice() {
    let payload = pattern(2 * CHUNK_SIZE + 9);
    let a = seal(&payload, 6);
    let b = seal(&payload, 7);
    let (ca, cb) = (chunks(&a), chunks(&b));
    // Same key, same payload, different backup: different ciphertext.
    assert_ne!(ca[0], cb[0]);
    // A's header with one of B's chunks at the same position.
    for i in 0..ca.len() {
        let mut t = ca.clone();
        t[i] = cb[i].clone();
        assert_refused(
            open(&assemble(&a[..HEADER_LEN], &t)),
            Refusal::AuthenticationFailed,
        );
    }
    // B's chunks under A's header (key check is B's: refused at the check).
    let mut h = a[..HEADER_LEN].to_vec();
    h[64..].copy_from_slice(&b[64..HEADER_LEN]);
    assert_refused(open(&assemble(&h, &cb)), Refusal::KeyCheckFailed);
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

#[test]
fn every_header_byte_is_covered() {
    let art = seal(&pattern(500), 8);
    for at in 0..HEADER_LEN {
        let mut t = art.clone();
        t[at] ^= 0x01;
        let e = open(&t).expect_err("a modified header byte must be refused");
        let s = e.to_string();
        let expected = [
            Refusal::NotABackup,
            Refusal::Unsupported,
            Refusal::MalformedHeader,
            Refusal::KdfLimit,
            Refusal::KeyTypeMismatch,
            Refusal::KeyCheckFailed,
        ]
        .map(|r| r.error().to_string());
        assert!(expected.contains(&s), "byte {at}: {s}");
    }
}

fn patch(art: &[u8], at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut t = art.to_vec();
    t[at..at + bytes.len()].copy_from_slice(bytes);
    t
}

#[test]
fn header_versions_and_algorithms_are_refused_by_kind() {
    let art = seal(&pattern(10), 9);
    assert_refused(open(&patch(&art, 0, b"TDBX")), Refusal::NotABackup);
    assert_refused(
        open(&patch(&art, 4, &2u16.to_le_bytes())),
        Refusal::Unsupported,
    );
    assert_refused(
        open(&patch(&art, 6, &1u16.to_le_bytes())),
        Refusal::Unsupported,
    );
    assert_refused(
        open(&patch(&art, 8, &97u32.to_le_bytes())),
        Refusal::MalformedHeader,
    );
    assert_refused(
        open(&patch(&art, 8, &4097u32.to_le_bytes())),
        Refusal::MalformedHeader,
    );
    assert_refused(open(&patch(&art, 12, &[2])), Refusal::Unsupported);
    assert_refused(open(&patch(&art, 13, &[3])), Refusal::Unsupported);
    assert_refused(
        open(&patch(&art, 14, &2u16.to_le_bytes())),
        Refusal::Unsupported,
    );
    assert_refused(
        open(&patch(&art, 16, &32_768u32.to_le_bytes())),
        Refusal::MalformedHeader,
    );
    assert_refused(open(&patch(&art, 63, &[1])), Refusal::MalformedHeader);
    // Raw-key header with a non-zero iteration count.
    assert_refused(
        open(&patch(&art, 20, &1u32.to_le_bytes())),
        Refusal::MalformedHeader,
    );
}

/// A newer container version is refused from its first 12 bytes, before the
/// rest of the header is even read.
#[test]
fn newer_container_version_is_refused_from_the_fixed_prefix() {
    let mut t = seal(&[], 10)[..12].to_vec();
    t[4..6].copy_from_slice(&2u16.to_le_bytes());
    let mut r = HeaderReader::default();
    let mut s = t.as_slice();
    assert_eq!(r.feed(&mut s).err(), Some(Refusal::Unsupported));
}

#[test]
fn kdf_cost_is_bounded_before_any_derivation() {
    let art = seal(&pattern(10), 11);
    // Passphrase KDF with 2,000,001 iterations: above the v1 hard maximum.
    let mut t = patch(&art, 13, &[1]);
    t = patch(&t, 20, &2_000_001u32.to_le_bytes());
    let started = Instant::now();
    assert_refused(
        open_with(
            &t,
            BackupKey::Passphrase("x"),
            KdfLimits::default(),
            1 << 20,
        ),
        Refusal::KdfLimit,
    );
    // Below the 600,000 floor: not something a writer produces.
    let t2 = patch(&patch(&art, 13, &[1]), 20, &599_999u32.to_le_bytes());
    assert_refused(
        open_with(
            &t2,
            BackupKey::Passphrase("x"),
            KdfLimits::default(),
            1 << 20,
        ),
        Refusal::MalformedHeader,
    );
    // 600,000 iterations against a caller limit of 500,000.
    let t3 = patch(&patch(&art, 13, &[1]), 20, &600_000u32.to_le_bytes());
    assert_refused(
        open_with(
            &t3,
            BackupKey::Passphrase("x"),
            KdfLimits {
                max_iterations: 500_000,
            },
            1 << 20,
        ),
        Refusal::KdfLimit,
    );
    // A caller cannot raise the limit past the hard maximum.
    assert_refused(
        open_with(
            &t,
            BackupKey::Passphrase("x"),
            KdfLimits {
                max_iterations: u32::MAX,
            },
            1 << 20,
        ),
        Refusal::KdfLimit,
    );
    // None of these ran PBKDF2 (one 600k derivation takes seconds in a
    // debug build; all four together take milliseconds).
    assert!(started.elapsed().as_secs() < 3, "{:?}", started.elapsed());
}

#[test]
fn keys_are_checked_before_use() {
    let art = seal(&pattern(10), 12);
    assert_refused(
        open_with(&art, BackupKey::Raw(&[0x5b; 32]), KdfLimits::default(), 64),
        Refusal::KeyCheckFailed,
    );
    assert_refused(
        open_with(&art, BackupKey::Passphrase("pw"), KdfLimits::default(), 64),
        Refusal::KeyTypeMismatch,
    );
    for len in [0, 16, 31, 33, 64] {
        assert_refused(
            open_with(
                &art,
                BackupKey::Raw(&vec![0x5a; len]),
                KdfLimits::default(),
                64,
            ),
            Refusal::InvalidKey,
        );
    }
    assert_refused(
        open_with(&art, BackupKey::Passphrase(""), KdfLimits::default(), 64),
        Refusal::InvalidKey,
    );
    // A modified key-check byte, with the right key.
    let mut t = art;
    t[HEADER_LEN - 1] ^= 0x80;
    assert_refused(open(&t), Refusal::KeyCheckFailed);
}

#[test]
fn a_raw_key_never_becomes_the_aes_key() {
    // Same raw key, two backups: the derived stream keys differ, and neither
    // is the raw key, so chunk 0 of the same plaintext differs.
    let key = SecretKey::Raw(zeroize::Zeroizing::new(RAW));
    let h1 = Header::random(Kdf::RawKey).unwrap();
    let h2 = Header::random(Kdf::RawKey).unwrap();
    assert_ne!(h1.salt, h2.salt);
    assert_ne!(h1.backup_id, h2.backup_id);
    assert_ne!(h1.nonce_prefix, h2.nonce_prefix);
    let (k1, c1) = seal_keys(&key, &h1).unwrap();
    let (k2, c2) = seal_keys(&key, &h2).unwrap();
    assert_ne!(c1, c2);
    let seal_one = |k, h: &Header| {
        let mut out = Vec::new();
        let mut s = ChunkSealer::new(k, h).unwrap();
        s.write(b"same plaintext", &mut out).unwrap();
        s.finish(&mut out).unwrap();
        out
    };
    assert_ne!(seal_one(&k1, &h1), seal_one(&k2, &h2));
    // Sealing with the raw key itself as the AES key gives another
    // ciphertext again: the derived key is not the input key.
    let direct = super::super::container::StreamKey::for_test(RAW);
    assert_ne!(seal_one(&direct, &h1), seal_one(&k1, &h1));
}

// ---------------------------------------------------------------------------
// Counter
// ---------------------------------------------------------------------------

#[test]
fn counter_exhaustion_is_an_error_not_a_wrap() {
    let h = Header::random(Kdf::RawKey).unwrap();
    let key = SecretKey::Raw(zeroize::Zeroizing::new(RAW));
    let (k, check) = seal_keys(&key, &h).unwrap();
    let h = Header {
        key_check: check,
        ..h
    };
    // At u32::MAX - 1, one non-final chunk is allowed, then only a final one.
    let mut out = Vec::new();
    let mut s = ChunkSealer::new(&k, &h).unwrap().at_position(u32::MAX - 1);
    s.write(&vec![1u8; CHUNK_SIZE + 1], &mut out).unwrap();
    let e = s
        .write(&vec![1u8; CHUNK_SIZE], &mut out)
        .expect_err("a non-final chunk at the maximum counter");
    assert_eq!(e.to_string(), Refusal::CounterExhausted.error().to_string());

    // A final chunk at the maximum counter is fine, and opens there.
    let mut out = Vec::new();
    let mut s = ChunkSealer::new(&k, &h).unwrap().at_position(u32::MAX);
    s.write(&[9u8; 10], &mut out).unwrap();
    s.finish(&mut out).unwrap();
    let mut o = ChunkOpener::new(&k, &h).unwrap().at_position(u32::MAX);
    o.push(&out, &mut |_| Ok(())).unwrap();
    let mut got = Vec::new();
    o.finish(&mut |pt| {
        got.extend_from_slice(pt);
        Ok(())
    })
    .unwrap();
    assert_eq!(got, [9u8; 10]);

    // The opener refuses a non-final chunk at the maximum counter too.
    let mut o = ChunkOpener::new(&k, &h).unwrap().at_position(u32::MAX);
    let e = o
        .push(&vec![0u8; SEALED_CHUNK_LEN + 1], &mut |_| Ok(()))
        .expect_err("non-final at max");
    assert_eq!(e.to_string(), Refusal::CounterExhausted.error().to_string());
}

#[test]
fn plaintext_is_released_only_after_authentication() {
    // A chunk whose last tag byte is wrong: the callback never runs.
    let art = seal(&pattern(100), 13);
    let mut t = art;
    *t.last_mut().unwrap() ^= 1;
    let h = Header::parse(t[..HEADER_LEN].try_into().unwrap()).unwrap();
    let k = open_keys(
        &SecretKey::Raw(zeroize::Zeroizing::new(RAW)),
        &h,
        KdfLimits::default(),
    )
    .unwrap();
    let mut o = ChunkOpener::new(&k, &h).unwrap();
    let mut called = false;
    o.push(&t[HEADER_LEN..], &mut |_| {
        called = true;
        Ok(())
    })
    .unwrap();
    assert!(
        o.finish(&mut |_| {
            called = true;
            Ok(())
        })
        .is_err()
    );
    assert!(!called);
}
