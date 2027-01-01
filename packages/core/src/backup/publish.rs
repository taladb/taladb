//! Native restore staging and no-clobber publication.
//!
//! A restore never replaces anything. It builds the database under a staging
//! name next to the destination and then gives it the destination's name with
//! `hard_link`, which the operating system refuses atomically when that name
//! already exists (POSIX `link(2)` → `EEXIST`, Windows `CreateHardLinkW` →
//! `ERROR_ALREADY_EXISTS`). An application that opens, and so creates, the
//! destination while a restore runs keeps its file; the restore fails.
//!
//! **Android** forbids apps to create hard links (its SELinux policy grants
//! app data files `rename` but not `link`). There the same no-replace step is
//! `renameat2(…, RENAME_NOREPLACE)`, which the kernel refuses with `EEXIST`
//! just as atomically; the staging name then disappears instead of staying
//! as a second name. See [`super::no_replace`].
//!
//! There is deliberately **no fallback**. Where a filesystem cannot create a
//! hard link (FAT, exFAT, some Android shared storage), a check followed by a
//! `rename` would replace a destination created between the two, so restore is
//! refused there instead.
//!
//! **Two files.** An encrypted destination is a database file plus its salt
//! sidecar. The database is linked first and the salt second. A crash between
//! the two leaves a database without its salt, which every open refuses
//! without writing (an encrypted open reports the missing salt; a plaintext
//! open cannot read the encrypted version record). The reverse order would
//! fail open: an encrypted open adopts an existing salt for a *fresh* file and
//! would hand the application an empty database. Nothing ever adopts a salt
//! by its name: if a salt appears at the destination during publication, the
//! restore rolls its database link back and fails, and leaves that salt alone.
//!
//! **Ownership.** The job removes only names it created: the staging names,
//! created with `create_new`, and the destination names, created by its own
//! successful `hard_link`. On Unix each removal first checks that the name
//! still refers to the file (device and inode) the job created, and leaves a
//! file a competing process put there alone. `std` exposes no stable
//! file identity on Windows; there the job holds each staging file open from
//! its exclusive creation until just before it removes the names, in a way
//! that lets no process delete, rename or replace that name
//! ([`super::no_replace::create_held`]). NTFS decides this per name, so a
//! destination database that may still be rolled back is opened the same way
//! under its own name, right after it is linked. Either way moments remain:
//! between the check (or closing the handle) and the removal, and on Windows
//! between linking the destination and opening it. Another file put under the
//! name in such a moment would be removed, or reported as the restored
//! database. Nothing checks the destination again once it is linked (on
//! Windows the open handle protects one with a salt until the job closes it),
//! so a file that replaces it before the restore returns is reported as well.
//! There is no scan for leftovers by name pattern or age.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::TalaDbError;

use super::no_replace;
use super::restore::{FaultPoint, fault_io};

/// The salt sidecar path for a database path: the rule `open_encrypted` uses.
pub(crate) fn salt_path_for(db: &Path) -> PathBuf {
    db.with_extension(format!(
        "{}taladb-salt",
        db.extension()
            .and_then(|v| v.to_str())
            .map(|v| format!("{v}."))
            .unwrap_or_default()
    ))
}

/// Identity of a file the job created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Whether `path` still names the file `id` identifies. Never follows a
/// symbolic link: a link someone put in place of a staging file is not ours.
fn still_ours(path: &Path, id: FileId) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_file() && file_id(&meta) == id,
        Err(_) => false,
    }
}

fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Refuse a destination whose database or salt name exists. A friendly early
/// answer only: publication is what guarantees that nothing is replaced.
pub(crate) fn refuse_existing(dest: &Path) -> Result<(), TalaDbError> {
    if exists(dest).map_err(|e| io_error("destination check", &e))?
        || exists(&salt_path_for(dest)).map_err(|e| io_error("destination check", &e))?
    {
        return Err(destination_exists());
    }
    Ok(())
}

pub(crate) fn destination_exists() -> TalaDbError {
    TalaDbError::InvalidOperation(
        "restore destination already exists (the database or its salt file); \
         restore only creates new databases. Nothing was changed"
            .into(),
    )
}

fn io_error(what: &str, e: &io::Error) -> TalaDbError {
    TalaDbError::Storage(format!("restore {what}: {e}"))
}

/// Make `dir`'s entries durable (Unix). Filesystems that cannot sync a
/// directory say so with EINVAL/ENOTSUP/EACCES; there the entry is as durable
/// as the filesystem makes it, as for the salt sidecar today.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let unsupported = |e: &io::Error| {
            matches!(
                e.kind(),
                io::ErrorKind::InvalidInput
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::PermissionDenied
            )
        };
        match File::open(dir).and_then(|d| d.sync_all()) {
            Err(e) if unsupported(&e) => Ok(()),
            other => other,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// A random 128-bit name component.
fn random_suffix() -> Result<String, TalaDbError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| TalaDbError::Storage(format!("restore staging name: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// One name the job created, and the file it created there.
#[derive(Debug)]
struct Owned {
    path: PathBuf,
    id: FileId,
}

impl Owned {
    /// Remove the name if it still refers to the job's file.
    fn remove(&self) -> io::Result<()> {
        if !still_ours(&self.path, self.id) {
            return Ok(());
        }
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// Every name a restore created (staging files, and destination links not
/// yet published), each with the identity of the file it created there, and
/// whether it published. Shared with the caller of the restore, who checks it
/// once the restore has ended and every cancel release has finished: a name
/// still holding its file then stays (RB-M4CF-02). Only read; nothing here
/// removes anything.
#[derive(Debug, Default)]
pub(crate) struct CreatedNames {
    state: std::sync::Mutex<(Vec<Owned>, bool)>,
}

impl CreatedNames {
    fn lock(&self) -> std::sync::MutexGuard<'_, (Vec<Owned>, bool)> {
        // A Vec push and a flag: a panic elsewhere cannot leave it torn.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn add(&self, path: &Path, id: FileId) {
        self.lock().0.push(Owned {
            path: path.to_path_buf(),
            id,
        });
    }

    fn set_published(&self) {
        self.lock().1 = true;
    }

    /// Whether the destination was published: its names are then the
    /// caller's database, and the staging names second names for it.
    pub(crate) fn published(&self) -> bool {
        self.lock().1
    }

    /// The names that still hold the file the restore created there, or that
    /// cannot be checked (see [`remains`]).
    pub(crate) fn remaining(&self) -> Vec<Leftover> {
        let names: Vec<(PathBuf, FileId)> =
            self.lock().0.iter().map(|o| (o.path.clone(), o.id)).collect();
        names
            .into_iter()
            .filter_map(|(path, id)| remains(path, |m| file_id(m) == id))
            .collect()
    }
}

/// A name a job created that is still there, or whose status could not be
/// read, so that it may be (with that error).
pub(crate) type Leftover = (PathBuf, Option<io::Error>);

/// Whether `path` still holds the job's file, which `ours` recognises. A name
/// that now holds another file is not the job's and does not count.
pub(crate) fn remains(
    path: PathBuf,
    ours: impl FnOnce(&std::fs::Metadata) -> bool,
) -> Option<Leftover> {
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() && ours(&m) => Some((path, None)),
        Ok(_) => None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some((path, Some(e))),
    }
}

/// Where a staging set stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishState {
    Staged,
    /// The destination database name exists and is the job's file; its salt
    /// is not yet published.
    DatabaseLinked,
    Published,
}

/// Staging files for one restore, and their publication.
#[derive(Debug)]
pub(crate) struct Staging {
    dir: PathBuf,
    dest: PathBuf,
    dest_salt: PathBuf,
    db: Owned,
    salt: Option<Owned>,
    linked_db: Option<Owned>,
    linked_salt: Option<Owned>,
    state: PublishState,
    /// Where the names this set creates are recorded, if anyone asked.
    record: Option<std::sync::Arc<CreatedNames>>,
    /// Windows: the handles the staging files were created with, and one on
    /// the destination database while it can be rolled back. Each keeps the
    /// name it was opened by the job's own.
    #[cfg(windows)]
    held: Vec<File>,
    /// Tests only: behave like a killed process, removing nothing.
    #[cfg(test)]
    abandoned: bool,
}

impl Staging {
    /// Refuse an existing destination, then create the staging database file
    /// (empty) and, for an encrypted destination, a staging salt holding
    /// `salt`, written and synced. Returns the open staging database file for
    /// redb to take over.
    ///
    /// `prepare` runs on each staging file right after it is created, before
    /// anything is written to it ([`super::restore::RestoreOptions::prepare_staging_file`]).
    pub(crate) fn create(
        dest: &Path,
        salt: Option<&[u8]>,
        prepare: Option<super::restore::PrepareStagingFile>,
        record: Option<std::sync::Arc<CreatedNames>>,
    ) -> Result<(Self, File), TalaDbError> {
        refuse_existing(dest)?;
        // A platform that cannot publish at all (Android below API 30) is
        // refused before any file is created.
        no_replace::check_supported().map_err(|e| link_unsupported(&e))?;
        let file_name = dest
            .file_name()
            .ok_or_else(|| {
                TalaDbError::InvalidOperation("restore destination has no file name".into())
            })?
            .to_os_string();
        let dir = match dest.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let mut staged = file_name;
        staged.push(format!(".restoring-{}", random_suffix()?));
        let db_path = dir.join(staged);

        fault_io(FaultPoint::CreateStaging).map_err(|e| io_error("staging", &e))?;
        let file = no_replace::create_held(&db_path).map_err(|e| io_error("staging", &e))?;
        let db_id = file
            .metadata()
            .map(|m| file_id(&m))
            .map_err(|e| io_error("staging", &e));
        let db_id = match db_id {
            Ok(id) => {
                if let Some(r) = &record {
                    r.add(&db_path, id);
                }
                id
            }
            Err(e) => {
                // Created by us a moment ago and nothing else knows the name.
                drop(file);
                let _ = std::fs::remove_file(&db_path);
                return Err(e);
            }
        };
        // Refuse a filesystem without hard links now, before any work, rather
        // than at publication. It also keeps the ownership check meaningful:
        // FAT-family filesystems, which cannot link, also renumber a file
        // once data is written to it, so a staging file there could neither be
        // published nor recognised as ours afterwards. The probe link is a
        // second name for the empty file just created, removed at once.
        // On Android, which forbids app hard links, the probe is a
        // `renameat2(RENAME_NOREPLACE)` of a throwaway file (`no_replace`).
        let probed = fault_io(FaultPoint::LinkProbe).and_then(|()| no_replace::probe(&db_path));
        if let Err(e) = probed {
            drop(file);
            let _ = std::fs::remove_file(&db_path);
            return Err(if links_unsupported(&e) {
                link_unsupported(&e)
            } else {
                io_error("staging", &e)
            });
        }

        let mut staging = Self {
            dir,
            dest: dest.to_path_buf(),
            dest_salt: salt_path_for(dest),
            db: Owned {
                path: db_path,
                id: db_id,
            },
            salt: None,
            linked_db: None,
            linked_salt: None,
            state: PublishState::Staged,
            record,
            #[cfg(windows)]
            held: Vec::new(),
            #[cfg(test)]
            abandoned: false,
        };
        // Windows: keep the creating handle, and give redb one of its own.
        // While the first is open the path cannot name another file, so the
        // second is the same file; it shares delete access, so a removal does
        // not depend on redb having closed it.
        #[cfg(windows)]
        let file = {
            let own = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&staging.db.path);
            staging.held.push(file);
            own.map_err(|e| io_error("staging", &e))?
        };
        // Still empty: redb has not taken the file over yet.
        if let Some(prepare) = prepare
            && let Err(e) = prepare(&staging.db.path)
        {
            drop(file);
            staging.cleanup();
            return Err(io_error("staging", &e));
        }
        if let Some(salt) = salt {
            let salt_path = salt_path_for(&staging.db.path);
            let written = (|| -> io::Result<FileId> {
                let mut f = no_replace::create_held(&salt_path)?;
                let id = match f.metadata() {
                    Ok(m) => file_id(&m),
                    Err(e) => {
                        // As for the database above.
                        drop(f);
                        let _ = std::fs::remove_file(&salt_path);
                        return Err(e);
                    }
                };
                if let Some(r) = &staging.record {
                    r.add(&salt_path, id);
                }
                staging.salt = Some(Owned {
                    path: salt_path.clone(),
                    id,
                });
                if let Some(prepare) = prepare {
                    prepare(&salt_path)?;
                }
                fault_io(FaultPoint::WriteSalt)?;
                f.write_all(salt)?;
                f.sync_all()?;
                #[cfg(windows)]
                staging.held.push(f);
                Ok(id)
            })();
            if let Err(e) = written {
                staging.cleanup();
                return Err(io_error("staging salt", &e));
            }
        }
        Ok((staging, file))
    }

    pub(crate) fn staging_db_path(&self) -> &Path {
        &self.db.path
    }

    /// Publish the closed, synced staging files at the destination without
    /// replacing anything: database first, salt second, then the directory
    /// sync, then the staging names go.
    ///
    /// After a failure, dropping the staging rolls back everything this job
    /// linked and removes the staging files: the destination is left as the
    /// job found it. Exceptions: a link whose removal fails, which
    /// [`CreatedNames::remaining`] reports; on Windows a database link that
    /// could not be held, which stays and which this error names; and a failed
    /// directory sync after publication, which leaves the database in place.
    pub(crate) fn publish(&mut self) -> Result<(), TalaDbError> {
        if !still_ours(&self.db.path, self.db.id) {
            return Err(TalaDbError::Storage(
                "restore staging file was replaced or removed; nothing was published".into(),
            ));
        }
        if let Some(salt) = &self.salt
            && !still_ours(&salt.path, salt.id)
        {
            return Err(TalaDbError::Storage(
                "restore staging salt was replaced or removed; nothing was published".into(),
            ));
        }

        fault_io(FaultPoint::LinkDatabase).map_err(|e| io_error("publication", &e))?;
        link(&self.db.path, &self.dest)?;
        if let Some(r) = &self.record {
            r.add(&self.dest, self.db.id);
        }
        // Without a salt nothing below rolls the link back. With one, hold it
        // until then. If that fails, the name is not known to be this job's:
        // it is left alone, and no salt is published next to it.
        #[cfg(windows)]
        if self.salt.is_some() {
            match fault_io(FaultPoint::HoldDatabase)
                .and_then(|()| no_replace::open_held(&self.dest))
            {
                Ok(f) => self.held.push(f),
                Err(e) => {
                    return Err(TalaDbError::Storage(format!(
                        "restore publication: the new database could not be opened under its \
                         name ({e}). {} may be left there without its salt, and then cannot \
                         be opened. Delete it only if nothing else created that file",
                        self.dest.display()
                    )));
                }
            }
        }
        self.linked_db = Some(Owned {
            path: self.dest.clone(),
            id: self.db.id,
        });
        self.state = PublishState::DatabaseLinked;

        if let Some(salt) = &self.salt {
            // The database link must be durable before the salt link can be:
            // otherwise a crash could keep only the salt, and an encrypted
            // open would adopt it for a fresh file and hand out an empty
            // database (the fail-open order). A failure here rolls back: the
            // destination is still unusable without its salt, so nothing can
            // have opened it successfully.
            fault_io(FaultPoint::SyncDirAfterDatabase).map_err(|e| io_error("publication", &e))?;
            sync_dir(&self.dir).map_err(|e| io_error("publication", &e))?;
            fault_io(FaultPoint::LinkSalt).map_err(|e| io_error("publication", &e))?;
            link(&salt.path, &self.dest_salt)?;
            if let Some(r) = &self.record {
                r.add(&self.dest_salt, salt.id);
            }
            self.linked_salt = Some(Owned {
                path: self.dest_salt.clone(),
                id: salt.id,
            });
        }

        // The destination is complete and openable from here on, so it is
        // never rolled back: another process may already have opened it and
        // written to it. A failed directory sync is reported, with the
        // database in place.
        self.state = PublishState::Published;
        if let Some(r) = &self.record {
            r.set_published();
        }
        let synced = fault_io(FaultPoint::SyncDir).and_then(|()| sync_dir(&self.dir));

        // The staging names are now second names for the published files;
        // removing them cannot affect the destination. A failure here leaves a
        // harmless extra name, reported by `leftovers`.
        self.release();
        let _ = self.remove_staging_names();
        let _ = sync_dir(&self.dir);
        synced.map_err(|e| {
            TalaDbError::Storage(format!(
                "restore published the database, but syncing its directory failed ({e}); \
                 the database is in place and complete, but its directory entry may not \
                 survive a crash"
            ))
        })
    }

    /// Windows: close the handles that keep the job's names from being
    /// removed, by anyone. Called just before the job removes them.
    fn release(&mut self) {
        #[cfg(windows)]
        self.held.clear();
    }

    fn remove_staging_names(&self) -> io::Result<()> {
        fault_io(FaultPoint::RemoveStaging)?;
        let mut first_err = None;
        for owned in std::iter::once(&self.db).chain(self.salt.as_ref()) {
            if let Err(e) = owned.remove() {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Staging names still present (after a publication whose clean-up
    /// failed, or a crash).
    pub(crate) fn leftovers(&self) -> Vec<PathBuf> {
        std::iter::once(&self.db)
            .chain(self.salt.as_ref())
            .filter(|o| still_ours(&o.path, o.id))
            .map(|o| o.path.clone())
            .collect()
    }

    /// Undo everything not yet published: destination links this job made
    /// (salt first), then the staging files. Each only if it is still the
    /// job's file. Best effort: a removal that fails leaves a file that no
    /// open accepts as a restored database (see the module docs).
    pub(crate) fn cleanup(&mut self) {
        if self.state == PublishState::Published {
            return;
        }
        #[cfg(test)]
        if self.abandoned {
            return;
        }
        self.release();
        if let Some(linked) = self.linked_salt.take() {
            let _ = linked.remove();
        }
        if let Some(linked) = self.linked_db.take() {
            let _ = linked.remove();
        }
        let _ = fault_io(FaultPoint::Cleanup).and_then(|()| self.remove_staging_names());
        self.state = PublishState::Staged;
    }

    /// From now on, fail like a killed process: leave every name in place.
    /// Tests only.
    #[cfg(test)]
    pub(crate) fn abandon(&mut self) {
        self.abandoned = true;
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// `hard_link`, with the refusals told apart: the destination exists; the
/// filesystem cannot make links (and so cannot publish safely); or another
/// I/O failure (space, permissions).
fn link(from: &Path, to: &Path) -> Result<(), TalaDbError> {
    match no_replace::publish(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(destination_exists()),
        Err(e) if links_unsupported(&e) => Err(link_unsupported(&e)),
        Err(e) => Err(io_error("publication", &e)),
    }
}

/// `ENOTSUP`/`EOPNOTSUPP` (macOS exFAT/FAT), `EPERM` (Linux FAT-family and
/// some FUSE filesystems: "Operation not permitted" for link(2)), and
/// Windows' "invalid function" on volumes without hard links.
fn links_unsupported(e: &io::Error) -> bool {
    no_replace::is_unsupported(e)
}


fn link_unsupported(e: &io::Error) -> TalaDbError {
    TalaDbError::Storage(format!(
        "restore refused: this location cannot give a file a new name without \
         risking replacing an existing one ({e}); restore needs that to publish \
         a database (a hard link, or renameat2 with RENAME_NOREPLACE on Android \
         11 or later). Restore to app-internal storage on a supported system. \
         Nothing was published"
    ))
}
