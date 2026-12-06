#![no_main]
//! v0.14.0 M2: the authenticated backup container (`TDBK` v1).
//!
//! Byte 0 picks the mode, byte 1 the fragment size; the rest is the input.
//!
//! - **Mode 0, unauthenticated input.** The bytes are an artifact as found on
//!   disk: header and framing are attacker-controlled. Verify, inspect and an
//!   in-memory restore run under a fixed test raw key. A passphrase header is
//!   refused for its key type before any key derivation, so no input makes
//!   the fuzzer pay for production PBKDF2 (the KDF limits have unit tests).
//! - **Mode 1, authenticated payload.** The bytes are sealed under the test
//!   key first, so they reach the manifest, `TDBS` and trailer parsers and
//!   the loader as an authenticated (but hostile) payload.
//!
//! Checked beyond "no panic":
//! - inspect never reads past the 96-byte header;
//! - verification's verdict does not depend on fragmentation;
//! - a restore that succeeds was also verified;
//! - an accepted payload's trailer equals the totals an independent `TDBS`
//!   parse of the same bytes reports, and the payload ends at the trailer;
//! - flipping any byte of an accepted artifact makes it fail.
use std::io::{Cursor, Read};

use libfuzzer_sys::fuzz_target;
use taladb_core::backup::container::{testing, BackupKey};
use taladb_core::backup::secure::{
    inspect_backup, SecureRestoreJob, SecureRestoreOptions, SecureVerifier, VerifiedBackup,
    VerifyOptions,
};
use taladb_core::backup::{TdbsLimits, TdbsReader, TdbsSink};
use taladb_core::RedbBackend;

const KEY: [u8; 32] = [0x5a; 32];

fn verify(art: &[u8], frag: usize) -> Option<VerifiedBackup> {
    let mut v = SecureVerifier::new(BackupKey::Raw(&KEY), &VerifyOptions::default()).ok()?;
    for c in art.chunks(frag.max(1)) {
        v.push(c).ok()?;
    }
    v.finish().ok()
}

fn restore(art: &[u8], frag: usize) -> bool {
    let Ok(backend) = RedbBackend::open_in_memory() else {
        return false;
    };
    let Ok(mut job) = SecureRestoreJob::into_backend(
        Box::new(backend),
        BackupKey::Raw(&KEY),
        &SecureRestoreOptions::default(),
    ) else {
        return false;
    };
    art.chunks(frag.max(1)).all(|c| job.push(c).is_ok()) && job.finish().is_ok()
}

struct Counting<'a>(Cursor<&'a [u8]>, usize);
impl Read for Counting<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(b)?;
        self.1 += n;
        Ok(n)
    }
}

struct Nothing;
impl TdbsSink for Nothing {
    fn begin_table(&mut self, _: &str, _: u64) -> Result<(), taladb_core::TalaDbError> {
        Ok(())
    }
    fn entry(&mut self, _: &str, _: &[u8], _: &[u8]) -> Result<(), taladb_core::TalaDbError> {
        Ok(())
    }
    fn end_table(&mut self, _: &str) -> Result<(), taladb_core::TalaDbError> {
        Ok(())
    }
}

fn check(art: &[u8], frag: usize, payload: Option<&[u8]>) {
    let mut r = Counting(Cursor::new(art), 0);
    let _ = inspect_backup(&mut r);
    assert!(r.1 <= 96, "inspect read past the header");

    let whole = verify(art, usize::MAX);
    let chosen = verify(art, frag);
    assert_eq!(
        whole.is_some(),
        chosen.is_some(),
        "verdict depends on fragmentation"
    );
    if restore(art, frag) {
        assert!(whole.is_some(), "restored without verifying");
    }
    let Some(v) = whole else {
        return;
    };
    if let Some(p) = payload {
        // Independent parse: manifest length prefix, TDBS, 24-byte trailer.
        let mlen = u32::from_le_bytes(p[..4].try_into().unwrap()) as usize;
        let tdbs = &p[4 + mlen..p.len() - 24];
        let mut reader = TdbsReader::new(TdbsLimits::default());
        reader
            .push(tdbs, &mut Nothing)
            .expect("trailer accepted a bad stream");
        let s = reader
            .finish()
            .expect("trailer accepted an incomplete stream");
        assert_eq!(
            (s.tables, s.entries, s.bytes),
            (v.trailer.tables, v.trailer.entries, v.trailer.tdbs_bytes),
            "trailer totals differ from the stream"
        );
        assert_eq!(&p[p.len() - 24..p.len() - 20], &20u32.to_le_bytes());
    }
    // Any single flipped byte breaks it.
    let at = (frag * 7919) % art.len();
    let mut t = art.to_vec();
    t[at] ^= 0x01;
    assert!(
        verify(&t, usize::MAX).is_none(),
        "tampered byte {at} accepted"
    );
}

fuzz_target!(|data: &[u8]| {
    let (Some(&mode), Some(&f)) = (data.first(), data.get(1)) else {
        return;
    };
    let rest = &data[2..];
    let frag = usize::from(f) * 97 + 1;
    if mode & 1 == 0 {
        check(rest, frag, None);
    } else {
        let art = testing::seal_raw(&KEY, [1; 16], [2; 16], [3; 7], rest)
            .expect("sealing never fails for a raw key");
        check(&art, frag, Some(rest));
    }
});
