//! Native restore to a new file: staging, validation, no-clobber publication,
//! two-file (encrypted) publication, faults, cleanup ownership.

use std::path::Path;

use super::*;
use crate::backup::publish::salt_path_for;
use crate::backup::restore::FaultPoint;

fn plain() -> RestoreOptions {
    RestoreOptions::default()
}

#[cfg(feature = "encryption")]
fn encrypted_dest(pass: &str) -> RestoreOptions {
    RestoreOptions {
        destination_passphrase: Some(zeroize::Zeroizing::new(pass.into())),
        ..RestoreOptions::default()
    }
}

fn read_all(path: &Path) -> Vec<u8> {
    std::fs::read(path).expect("read")
}

#[test]
fn plaintext_restore_publishes_a_new_database_and_nothing_else() {
    let src = small_db();
    let bytes = backup(&src);
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("restored.db");
    for frag in [1usize, 4096] {
        let _ = std::fs::remove_file(&dest);
        let leftovers = restore_path(&bytes, &dest, &plain(), frag).expect("restore");
        assert!(leftovers.is_empty());
        assert_eq!(
            dir_names(dir.path()),
            ["restored.db"],
            "only the database remains"
        );
        let db = Database::open(&dest).expect("open restored");
        assert_eq!(dump(&db), dump(&src));
        db.close().expect("close");
    }
    // The source was not touched by any of it.
    assert_eq!(backup(&src), bytes);
}

#[cfg(feature = "encryption")]
#[test]
fn encrypted_restore_publishes_database_and_salt() {
    let src = small_db();
    let bytes = backup(&src);
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("enc.db");
    restore_path(&bytes, &dest, &encrypted_dest("dest-pass"), 1000).expect("restore");
    assert_eq!(dir_names(dir.path()), ["enc.db", "enc.db.taladb-salt"]);
    let db = Database::open_encrypted(&dest, "dest-pass").expect("open with passphrase");
    assert_eq!(dump(&db), dump(&src));
    db.close().expect("close");
    // Ciphertext on disk: no document marker in the file.
    let raw = read_all(&dest);
    assert!(
        !raw.windows(5).any(|w| w == b"item-"),
        "values are encrypted at rest"
    );
    assert!(Database::open_encrypted(&dest, "wrong").is_err());
    assert!(
        Database::open(&dest).is_err(),
        "a plaintext open is refused"
    );
}

#[test]
fn an_existing_destination_or_salt_is_refused_before_any_work() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("taken.db");
    std::fs::write(&dest, b"someone else's").expect("write");
    let err = RestoreJob::to_path(&dest, &plain())
        .map(|_| ())
        .expect_err("refused");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(read_all(&dest), b"someone else's");

    let dest2 = dir.path().join("salted.db");
    std::fs::write(salt_path_for(&dest2), b"0123456789abcdef").expect("salt");
    let err = RestoreJob::to_path(&dest2, &plain())
        .map(|_| ())
        .expect_err("refused");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(dir_names(dir.path()), ["salted.db.taladb-salt", "taken.db"]);
    let _ = bytes;
}

/// The R-01 case: the destination is created while the restore runs (an
/// application opening it). Publication refuses atomically; the competitor's
/// file is untouched and the restore leaves nothing behind.
#[test]
fn a_destination_created_mid_restore_is_never_replaced() {
    let src = small_db();
    let bytes = backup(&src);
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("race.db");
    let dest_for_hook = dest.clone();
    let err = with_hook(
        move |point| {
            if point == FaultPoint::LinkDatabase {
                // A real database, opened (and so created) by "another
                // process" between the friendly check and publication.
                let other = Database::open(&dest_for_hook).expect("competitor");
                other
                    .collection("theirs")
                    .expect("c")
                    .insert(vec![("x".into(), crate::Value::Int(1))])
                    .expect("their write");
                other.close().expect("close");
            }
            Ok(())
        },
        || restore_path(&bytes, &dest, &plain(), 4096),
    )
    .map(|_| ())
    .expect_err("publication refused");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(dir_names(dir.path()), ["race.db"], "no staging left");
    let theirs = Database::open(&dest).expect("their database opens");
    assert_eq!(theirs.list_collection_names().expect("names"), ["theirs"]);
}

/// A salt that appears at the destination during publication is never
/// adopted: the restore rolls back its own database link and fails, and the
/// salt (not the restore's) is left where it is.
#[cfg(feature = "encryption")]
#[test]
fn a_salt_appearing_mid_publication_is_not_adopted_and_not_removed() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("salty.db");
    let salt = salt_path_for(&dest);
    let salt_for_hook = salt.clone();
    let err = with_hook(
        move |point| {
            if point == FaultPoint::LinkSalt {
                std::fs::write(&salt_for_hook, b"competing-salt!!")?;
            }
            Ok(())
        },
        || restore_path(&bytes, &dest, &encrypted_dest("p"), 4096),
    )
    .map(|_| ())
    .expect_err("refused");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(dir_names(dir.path()), ["salty.db.taladb-salt"]);
    assert_eq!(read_all(&salt), b"competing-salt!!");
}

/// Crash between the database link and the salt link: the destination
/// database exists without its salt. Every open refuses it, its content is
/// unchanged (checked by completing the publication by hand below),
/// no salt is invented or adopted, and the staging salt is not associated
/// with it automatically. An operator who completes the link by hand gets
/// the intact database.
#[cfg(feature = "encryption")]
#[test]
fn a_crash_between_database_and_salt_fails_closed() {
    let src = small_db();
    let bytes = backup(&src);
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("crash.db");
    let mut job = RestoreJob::to_path(&dest, &encrypted_dest("p")).expect("job");
    job.push(&bytes).expect("push");
    let staging = job.staging_path().expect("staging");
    // Simulate death at the salt link: the hook fails it, and the job then
    // forgets its files instead of rolling back, as a killed process would.
    let result = with_hook(
        |point| {
            if point == FaultPoint::LinkSalt {
                return Err(std::io::Error::other("killed"));
            }
            Ok(())
        },
        || {
            let mut job = job;
            job.abandon_on_failure();
            job.finish()
        },
    );
    assert!(result.is_err());
    let staged_salt = salt_path_for(&staging);
    assert!(dest.exists() && staged_salt.exists());
    assert!(!salt_path_for(&dest).exists());
    let before = read_all(&dest);

    for _ in 0..3 {
        let err = Database::open_encrypted(&dest, "p")
            .map(|_| ())
            .expect_err("encrypted open refused");
        assert!(err.to_string().contains("salt file"), "{err}");
        assert!(!salt_path_for(&dest).exists(), "no salt was created");
        let err = Database::open(&dest)
            .map(|_| ())
            .expect_err("plaintext open refused");
        assert_eq!(err.code(), "Encryption", "{err}");
    }
    // No open accepted it. redb may rewrite its own header on open, so the
    // bytes are not compared; the content is, after completion below.
    let _ = before;

    // Manual completion: the operator gives the staging salt its name, the
    // platform's way (a hard link; on Android, which forbids app and shell
    // hard links, a no-replace rename).
    crate::backup::no_replace::publish(&staged_salt, &salt_path_for(&dest))
        .expect("operator publication");
    let db = Database::open_encrypted(&dest, "p").expect("opens once completed");
    assert_eq!(dump(&db), dump(&src));
}

/// Every injected failure leaves no destination and no staging file.
#[test]
fn every_fault_point_leaves_nothing_behind() {
    let bytes = backup(&small_db());
    let points = [
        FaultPoint::CreateStaging,
        FaultPoint::LinkProbe,
        FaultPoint::BeginWrite,
        FaultPoint::Commit,
        FaultPoint::Migrate,
        FaultPoint::Flush,
        FaultPoint::Close,
        FaultPoint::LinkDatabase,
    ];
    #[cfg(feature = "encryption")]
    let points = [
        &points[..],
        &[
            FaultPoint::WriteSalt,
            FaultPoint::SyncDirAfterDatabase,
            FaultPoint::LinkSalt,
        ],
    ]
    .concat();
    for point in points {
        for encrypted in [false, true] {
            if encrypted && !cfg!(feature = "encryption") {
                continue;
            }
            let options = if encrypted {
                RestoreOptions {
                    destination_passphrase: Some(zeroize::Zeroizing::new("p".into())),
                    ..RestoreOptions::default()
                }
            } else {
                plain()
            };
            if !encrypted
                && matches!(
                    point,
                    FaultPoint::WriteSalt | FaultPoint::SyncDirAfterDatabase | FaultPoint::LinkSalt
                )
            {
                continue;
            }
            let dir = tempfile::tempdir().expect("dir");
            let dest = dir.path().join("f.db");
            let result = with_hook(
                move |p| {
                    if p == point {
                        return Err(std::io::Error::other(format!("injected {p:?}")));
                    }
                    Ok(())
                },
                || restore_path(&bytes, &dest, &options, 333),
            );
            assert!(
                result.is_err(),
                "{point:?} encrypted={encrypted}: reported success"
            );
            assert_eq!(
                dir_names(dir.path()),
                Vec::<String>::new(),
                "{point:?} encrypted={encrypted}: files left behind"
            );
        }
    }
}

/// Once the last link exists the database is complete and may already be
/// open elsewhere, so a failed final directory sync is reported but never
/// rolled back: the published files stay.
#[test]
fn a_failed_final_sync_reports_but_keeps_the_published_database() {
    let src = small_db();
    let bytes = backup(&src);
    for encrypted in [false, cfg!(feature = "encryption")] {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("fs.db");
        let options = RestoreOptions {
            destination_passphrase: encrypted.then(|| zeroize::Zeroizing::new("p".to_string())),
            ..RestoreOptions::default()
        };
        let err = with_hook(
            |p| {
                if p == FaultPoint::SyncDir {
                    return Err(std::io::Error::other("injected EIO"));
                }
                Ok(())
            },
            || restore_path(&bytes, &dest, &options, 4096),
        )
        .map(|_| ())
        .expect_err("reported");
        assert!(err.to_string().contains("published the database"), "{err}");
        let db = if encrypted {
            Database::open_encrypted(&dest, "p")
        } else {
            Database::open(&dest)
        }
        .expect("the published database is kept and opens");
        assert_eq!(dump(&db), dump(&src));
    }
}

/// A clean-up that itself fails after a failed publication leaves the staging
/// file (never opened as a database) and still publishes nothing.
#[test]
fn a_failed_cleanup_publishes_nothing() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("cf.db");
    let result = with_hook(
        |p| match p {
            FaultPoint::LinkDatabase | FaultPoint::Cleanup => {
                Err(std::io::Error::other(format!("injected {p:?}")))
            }
            _ => Ok(()),
        },
        || restore_path(&bytes, &dest, &plain(), 4096),
    );
    assert!(result.is_err());
    assert!(!dest.exists());
    let names = dir_names(dir.path());
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with("cf.db.restoring-"), "{names:?}");
}

/// A failure to remove the staging names after publication is not a failed
/// restore: the database is published, and the extra names are reported.
#[test]
fn staging_cleanup_failure_after_publication_is_reported_not_fatal() {
    let src = small_db();
    let bytes = backup(&src);
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("p.db");
    let leftovers = with_hook(
        |p| {
            if p == FaultPoint::RemoveStaging {
                return Err(std::io::Error::other("busy"));
            }
            Ok(())
        },
        || restore_path(&bytes, &dest, &plain(), 4096),
    )
    .expect("published");
    // With hard links the staging name is a second name for the published
    // file and is reported. A rename (Android) leaves no staging name at all.
    let expected = match crate::backup::no_replace::METHOD {
        crate::backup::no_replace::Method::HardLink => 1,
        crate::backup::no_replace::Method::Rename => 0,
    };
    assert_eq!(leftovers.len(), expected, "{leftovers:?}");
    assert!(
        leftovers
            .iter()
            .all(|l| l.to_string_lossy().contains(".restoring-"))
    );
    assert_eq!(dump(&Database::open(&dest).expect("open")), dump(&src));
}

/// Malformed input at any point: nothing published, nothing left.
#[test]
fn malformed_input_leaves_nothing_behind() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("m.db");
    for cut in [0usize, 5, 12, 40, bytes.len() / 2, bytes.len() - 1] {
        let err = restore_path(&bytes[..cut], &dest, &plain(), 64).err();
        assert!(err.is_some(), "a {cut}-byte prefix was published");
        assert!(dir_names(dir.path()).is_empty(), "cut {cut}");
    }
    let mut flipped = bytes;
    flipped[9] ^= 0x40; // table count
    assert!(restore_path(&flipped, &dest, &plain(), 64).is_err());
    assert!(dir_names(dir.path()).is_empty());
}

/// Cancelling, or dropping, a restore mid-stream removes its staging file.
#[test]
fn cancel_and_drop_remove_staging() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("c.db");
    let mut job = RestoreJob::to_path(&dest, &plain()).expect("job");
    job.push(&bytes[..bytes.len() / 2]).expect("push");
    assert_eq!(dir_names(dir.path()).len(), 1, "staging exists mid-restore");
    let token = job.cancel_token();
    std::thread::spawn(move || token.cancel())
        .join()
        .expect("thread");
    // Released by the token itself, with the job idle and still alive.
    assert!(!job.holds_resources());
    assert!(
        dir_names(dir.path()).is_empty(),
        "staging removed at cancel"
    );
    assert!(job.push(&bytes[bytes.len() / 2..]).is_err());
    assert!(job.finish().is_err());
    assert!(dir_names(dir.path()).is_empty());

    let mut job = RestoreJob::to_path(&dest, &plain()).expect("job");
    job.push(&bytes[..10]).expect("push");
    drop(job);
    assert!(dir_names(dir.path()).is_empty());
}

/// Two restores racing to one destination: exactly one publishes, the other
/// fails, and neither leaves staging behind.
#[test]
fn competing_restores_publish_exactly_once() {
    let src = small_db();
    let bytes = std::sync::Arc::new(backup(&src));
    for _ in 0..10 {
        let dir = tempfile::tempdir().expect("dir");
        let dest = std::sync::Arc::new(dir.path().join("one.db"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (bytes, dest, barrier) = (bytes.clone(), dest.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let mut job = RestoreJob::to_path(&dest, &RestoreOptions::default())?;
                    job.push(&bytes)?;
                    barrier.wait();
                    job.finish().map(|_| ())
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread"))
            .collect();
        assert_eq!(
            results.iter().filter(|r| r.is_ok()).count(),
            1,
            "{results:?}"
        );
        assert_eq!(dir_names(dir.path()), ["one.db"]);
        assert_eq!(dump(&Database::open(&dest).expect("open")), dump(&src));
    }
}

/// A crash leaves staging files, which are never opened as a database and
/// never swept up by a later restore: there is no scan by name or age.
#[test]
fn crash_leftovers_are_left_alone() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("l.db");
    let mut job = RestoreJob::to_path(&dest, &plain()).expect("job");
    job.push(&bytes[..bytes.len() / 3]).expect("push");
    let staging = job.staging_path().expect("staging");
    job.abandon_on_failure();
    std::mem::forget(job); // the process "died": no destructor ran
    assert!(staging.exists());

    restore_path(&bytes, &dest, &plain(), 4096).expect("a later restore succeeds");
    assert!(staging.exists(), "another job's leftover was not removed");
    assert_eq!(dir_names(dir.path()).len(), 2);
}

/// A staging file replaced by someone else before publication is not
/// published, and not removed (Unix, where file identity is checked).
#[cfg(unix)]
#[test]
fn a_replaced_staging_file_is_neither_published_nor_removed() {
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("s.db");
    let mut job = RestoreJob::to_path(&dest, &plain()).expect("job");
    job.push(&bytes).expect("push");
    let staging = job.staging_path().expect("staging");
    let staging_for_hook = staging.clone();
    let err = with_hook(
        move |p| {
            if p == FaultPoint::Close {
                std::fs::remove_file(&staging_for_hook)?;
                std::fs::write(&staging_for_hook, b"not yours")?;
            }
            Ok(())
        },
        || job.finish(),
    )
    .map(|_| ())
    .expect_err("refused");
    let _ = err;
    assert!(!dest.exists());
    assert_eq!(read_all(&staging), b"not yours");
}

/// Gate B probe (v0.14.0 M1): every publication scenario in the directory
/// `TALADB_PUBLISH_PROBE_DIR` names, so the same code runs on each
/// filesystem under test (APFS, ext4, NTFS, and one without hard links).
/// Prints one JSON line per scenario. Run with `--ignored --nocapture`.
///
/// On a filesystem that cannot hard-link, every restore must be refused and
/// leave nothing behind; there is no fallback to check it against.
#[test]
#[ignore = "Gate B probe: needs TALADB_PUBLISH_PROBE_DIR"]
fn publication_probe() {
    let Some(base) = std::env::var_os("TALADB_PUBLISH_PROBE_DIR") else {
        panic!("set TALADB_PUBLISH_PROBE_DIR");
    };
    let base = std::path::PathBuf::from(base);
    std::fs::create_dir_all(&base).expect("probe dir");
    let dir = tempfile::tempdir_in(&base).expect("dir");
    let d = dir.path();
    let links = {
        let a = d.join("link-a");
        std::fs::write(&a, b"x").expect("write");
        let r = std::fs::hard_link(&a, d.join("link-b"));
        let again = std::fs::hard_link(&a, d.join("link-b"));
        let _ = std::fs::remove_file(d.join("link-b"));
        std::fs::remove_file(&a).expect("rm");
        (r.map_err(|e| e.to_string()), again.map_err(|e| e.kind()))
    };
    println!(
        "{{\"probe\":\"hard_link\",\"dir\":{:?},\"os\":\"{}\",\"link\":{:?},\"relink_existing\":{:?}}}",
        base.display().to_string(),
        std::env::consts::OS,
        links.0,
        links.1
    );
    let supported = links.0.is_ok();
    let src = small_db();
    let bytes = backup(&src);
    let report = |name: &str, ok: bool, detail: String| {
        println!(
            "{{\"probe\":\"publication\",\"scenario\":\"{name}\",\"pass\":{ok},\"detail\":{detail:?}}}"
        );
        assert!(ok, "{name}: {detail}");
    };

    // 1. Successful publication (or, without hard links, refusal).
    let dest = d.join("ok.db");
    let r = restore_path(&bytes, &dest, &plain(), 4096);
    if supported {
        let ok = r.is_ok() && dump(&Database::open(&dest).expect("open")) == dump(&src);
        report(
            "success",
            ok && dir_names(d) == ["ok.db"],
            format!("{:?}", dir_names(d)),
        );
        std::fs::remove_file(&dest).expect("rm");
    } else {
        let msg = r.map(|_| ()).expect_err("must be refused").to_string();
        report(
            "refused_without_hard_links",
            msg.contains("hard link") && dir_names(d).is_empty(),
            msg,
        );
        return;
    }

    // 2. Existing destination.
    std::fs::write(&dest, b"theirs").expect("w");
    let r = restore_path(&bytes, &dest, &plain(), 4096);
    report(
        "existing_destination_refused",
        r.is_err() && read_all(&dest) == b"theirs" && dir_names(d) == ["ok.db"],
        format!("{:?}", dir_names(d)),
    );
    std::fs::remove_file(&dest).expect("rm");

    // 3. Destination created concurrently, at the last moment.
    let hook_dest = dest.clone();
    let r = with_hook(
        move |p| {
            if p == FaultPoint::LinkDatabase {
                std::fs::write(&hook_dest, b"raced")?;
            }
            Ok(())
        },
        || restore_path(&bytes, &dest, &plain(), 4096),
    );
    report(
        "concurrent_destination_not_replaced",
        r.is_err() && read_all(&dest) == b"raced" && dir_names(d) == ["ok.db"],
        format!("{:?}", dir_names(d)),
    );
    std::fs::remove_file(&dest).expect("rm");

    // 4. Existing salt sidecar.
    std::fs::write(salt_path_for(&dest), b"0123456789abcdef").expect("w");
    let r = restore_path(&bytes, &dest, &plain(), 4096);
    report(
        "existing_salt_refused",
        r.is_err() && !dest.exists(),
        format!("{:?}", dir_names(d)),
    );
    std::fs::remove_file(salt_path_for(&dest)).expect("rm");

    #[cfg(feature = "encryption")]
    {
        // 5. Encrypted: both files published.
        let enc = encrypted_dest("probe-pass");
        let r = restore_path(&bytes, &dest, &enc, 4096);
        let ok = r.is_ok()
            && Database::open_encrypted(&dest, "probe-pass").is_ok()
            && dir_names(d) == ["ok.db", "ok.db.taladb-salt"];
        report("encrypted_success", ok, format!("{:?}", dir_names(d)));
        std::fs::remove_file(&dest).expect("rm");
        std::fs::remove_file(salt_path_for(&dest)).expect("rm");

        // 6. Salt appears between the two links: rolled back, salt kept.
        let hook_salt = salt_path_for(&dest);
        let r = with_hook(
            move |p| {
                if p == FaultPoint::LinkSalt {
                    std::fs::write(&hook_salt, b"competing-salt!!")?;
                }
                Ok(())
            },
            || restore_path(&bytes, &dest, &enc, 4096),
        );
        report(
            "salt_race_rolled_back",
            r.is_err() && !dest.exists() && read_all(&salt_path_for(&dest)) == b"competing-salt!!",
            format!("{:?}", dir_names(d)),
        );
        std::fs::remove_file(salt_path_for(&dest)).expect("rm");

        // 7. Interrupted between database and salt (process death).
        let mut job = RestoreJob::to_path(&dest, &enc).expect("job");
        job.push(&bytes).expect("push");
        let r = with_hook(
            |p| {
                if p == FaultPoint::LinkSalt {
                    return Err(std::io::Error::other("killed"));
                }
                Ok(())
            },
            || {
                let mut job = job;
                job.abandon_on_failure();
                job.finish().map(|_| ())
            },
        );
        let enc_open = Database::open_encrypted(&dest, "probe-pass").map(|_| ());
        let plain_open = Database::open(&dest).map(|_| ());
        report(
            "interrupted_between_db_and_salt_fails_closed",
            r.is_err()
                && dest.exists()
                && enc_open.is_err()
                && plain_open.is_err()
                && !salt_path_for(&dest).exists(),
            format!(
                "enc_open={:?} plain_open={:?} files={:?}",
                enc_open.err().map(|e| e.code()),
                plain_open.err().map(|e| e.code()),
                dir_names(d)
            ),
        );
        for name in dir_names(d) {
            std::fs::remove_file(d.join(name)).expect("rm");
        }
    }

    // 8. Cleanup after failure at every publication step.
    for point in [FaultPoint::LinkDatabase, FaultPoint::Close] {
        let r = with_hook(
            move |p| {
                if p == point {
                    return Err(std::io::Error::other("injected"));
                }
                Ok(())
            },
            || restore_path(&bytes, &dest, &plain(), 4096),
        );
        report(
            &format!("cleanup_after_{point:?}"),
            r.is_err() && dir_names(d).is_empty(),
            format!("{:?}", dir_names(d)),
        );
    }
}

// ---------------------------------------------------------------------------
// `prepare_staging_file` (v0.14.0 M4-B-F, RB-M4B-06): attributes that must
// hold before any data exists, carried over to the published names.
// ---------------------------------------------------------------------------

#[cfg(all(unix, feature = "encryption"))]
#[test]
fn prepare_runs_on_each_empty_staging_file_and_the_published_files_are_those_files() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::Mutex;

    // (path, length at the call, (dev, ino)). A fn pointer captures nothing,
    // so the calls are recorded in a static only this test uses.
    type Call = (std::path::PathBuf, u64, (u64, u64));
    static CALLS: Mutex<Vec<Call>> = Mutex::new(Vec::new());
    fn record(p: &Path) -> std::io::Result<()> {
        let m = std::fs::metadata(p)?;
        CALLS
            .lock()
            .expect("calls")
            .push((p.to_path_buf(), m.len(), (m.dev(), m.ino())));
        Ok(())
    }

    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("prepared.db");
    let options = RestoreOptions {
        prepare_staging_file: Some(record),
        ..encrypted_dest("dest-pass")
    };
    restore_path(&bytes, &dest, &options, 4096).expect("restore");

    let calls = CALLS.lock().expect("calls").clone();
    assert_eq!(calls.len(), 2, "database and salt: {calls:?}");
    for (path, len, _) in &calls {
        assert_eq!(*len, 0, "{} was written to before prepare", path.display());
        assert!(
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("prepared.db.restoring-")),
            "only staging files are prepared: {}",
            path.display()
        );
    }
    let id = |p: &Path| {
        let m = std::fs::metadata(p).expect("published");
        (m.dev(), m.ino())
    };
    assert_eq!(
        calls[0].2,
        id(&dest),
        "the published database is the prepared file"
    );
    assert_eq!(
        calls[1].2,
        id(&salt_path_for(&dest)),
        "the published salt is the prepared file"
    );
    let db = Database::open_encrypted(&dest, "dest-pass").expect("open");
    db.close().expect("close");
}

#[test]
fn a_failing_prepare_aborts_the_restore_and_leaves_nothing() {
    fn refuse(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::other("attribute refused"))
    }
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    std::fs::write(dir.path().join("other.db"), b"unrelated").expect("write");
    let dest = dir.path().join("refused.db");
    let options = RestoreOptions {
        prepare_staging_file: Some(refuse),
        ..RestoreOptions::default()
    };
    let err = RestoreJob::to_path(&dest, &options)
        .err()
        .expect("a failing prepare refuses the restore");
    assert!(err.to_string().contains("attribute refused"), "{err}");
    assert_eq!(
        dir_names(dir.path()),
        ["other.db"],
        "nothing created, nothing removed"
    );
    assert_eq!(read_all(&dir.path().join("other.db")), b"unrelated");
    // Without the hook the same destination restores normally.
    restore_path(&bytes, &dest, &plain(), 4096).expect("restore");
}

#[cfg(feature = "encryption")]
#[test]
fn a_failing_prepare_on_the_salt_leaves_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    // Accept the database, refuse the salt.
    fn second_fails(_: &Path) -> std::io::Result<()> {
        if N.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            Err(std::io::Error::other("salt attribute refused"))
        }
    }
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("refused.db");
    let options = RestoreOptions {
        prepare_staging_file: Some(second_fails),
        ..encrypted_dest("dest-pass")
    };
    let err = RestoreJob::to_path(&dest, &options).err().expect("refused");
    assert!(err.to_string().contains("salt attribute refused"), "{err}");
    assert!(
        dir_names(dir.path()).is_empty(),
        "{:?}",
        dir_names(dir.path())
    );
}

// ---------------------------------------------------------------------------
// RB-08: on Windows a job's names stay its own (`no_replace::create_held`).
// ---------------------------------------------------------------------------

/// What another process could try on a name the job made: delete it, rename
/// it away, put another file over it. Each must be refused.
#[cfg(windows)]
fn assert_cannot_be_taken(path: &Path) {
    let aside = path.with_extension("aside");
    let other = path.with_extension("other");
    std::fs::write(&other, b"not yours").expect("other");
    assert!(std::fs::remove_file(path).is_err(), "deleted {path:?}");
    assert!(std::fs::rename(path, &aside).is_err(), "renamed {path:?}");
    assert!(std::fs::rename(&other, path).is_err(), "replaced {path:?}");
    std::fs::remove_file(&other).expect("remove other");
    assert!(path.exists() && !aside.exists());
}

/// Staging files cannot be deleted, renamed or replaced from their creation to
/// their publication, also once redb has closed its file, nor can the
/// destination names while the restore could still roll them back.
#[cfg(all(windows, feature = "encryption"))]
#[test]
fn windows_nobody_can_take_a_name_from_a_running_restore() {
    let src = small_db();
    let bytes = backup(&src);
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("w.db");
    let mut job = RestoreJob::to_path(&dest, &encrypted_dest("p")).expect("job");
    let staging = job.staging_path().expect("staging");
    let staging_salt = salt_path_for(&staging);
    assert_cannot_be_taken(&staging);
    assert_cannot_be_taken(&staging_salt);
    job.push(&bytes).expect("push");
    let linked = dest.clone();
    let checked = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = std::rc::Rc::clone(&checked);
    with_hook(
        move |p| {
            // LinkDatabase: redb has closed the staging file.
            if matches!(p, FaultPoint::LinkDatabase | FaultPoint::LinkSalt) {
                assert_cannot_be_taken(&staging);
                assert_cannot_be_taken(&staging_salt);
                count.set(count.get() + 1);
            }
            if p == FaultPoint::LinkSalt {
                assert_cannot_be_taken(&linked);
            }
            Ok(())
        },
        || job.finish(),
    )
    .expect("restore");
    assert_eq!(checked.get(), 2);
    assert_eq!(dir_names(dir.path()), ["w.db", "w.db.taladb-salt"]);
    let db = Database::open_encrypted(&dest, "p").expect("open");
    assert_eq!(dump(&db), dump(&src));
    db.close().expect("close");
    // Published: the names are the application's again.
    std::fs::rename(&dest, dir.path().join("mine.db")).expect("rename the published file");
}

/// Someone else holds the staging file open without sharing delete (a scanner
/// or backup agent): it cannot be removed, and nothing is published. That such
/// a file is named to the caller is tested in `files.rs`.
#[cfg(windows)]
#[test]
fn windows_a_staging_file_held_by_another_process_stays() {
    use std::os::windows::fs::OpenOptionsExt;
    let bytes = backup(&small_db());
    let dir = tempfile::tempdir().expect("dir");
    let dest = dir.path().join("h.db");
    let mut job = RestoreJob::to_path(&dest, &plain()).expect("job");
    job.push(&bytes[..bytes.len() / 2]).expect("push");
    let staging = job.staging_path().expect("staging");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1 | 0x2)
        .open(&staging)
        .expect("a reader that does not share delete");
    job.cancel();
    drop(job);
    assert!(staging.exists() && !dest.exists());
    drop(held);
    std::fs::remove_file(&staging).expect("removable once released");
}

/// The new database cannot be opened under its name right after it is linked.
/// Its name is then not known to be the job's: whatever is there stays, the
/// error names it, and no salt is published next to it.
#[cfg(all(windows, feature = "encryption"))]
#[test]
fn windows_a_linked_database_that_cannot_be_held_is_left_alone() {
    let bytes = backup(&small_db());
    for replaced in [false, true] {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("w.db");
        let mut job = RestoreJob::to_path(&dest, &encrypted_dest("p")).expect("job");
        job.push(&bytes).expect("push");
        let linked = dest.clone();
        let e = with_hook(
            move |p| {
                if p != FaultPoint::HoldDatabase {
                    return Ok(());
                }
                if replaced {
                    // Another program takes the name before the job holds it.
                    std::fs::remove_file(&linked)?;
                    std::fs::write(&linked, b"not yours")?;
                }
                Err(std::io::Error::other("injected"))
            },
            || job.finish(),
        )
        .err()
        .expect("not held");
        assert!(
            e.to_string().contains("could not be opened under its name"),
            "{e}"
        );
        assert!(e.to_string().contains(&dest.display().to_string()), "{e}");
        assert_eq!(dir_names(dir.path()), ["w.db"], "no salt, no staging files");
        if replaced {
            assert_eq!(read_all(&dest), b"not yours");
        } else {
            assert!(Database::open_encrypted(&dest, "p").is_err());
            assert!(Database::open(&dest).is_err());
            assert_eq!(
                dir_names(dir.path()),
                ["w.db"],
                "refusing it writes nothing"
            );
        }
    }
}
