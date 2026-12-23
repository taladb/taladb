//! Steppable backup job: the `TDBS` v1 stream of one read transaction,
//! produced a bounded amount at a time.
//!
//! The bytes are exactly what [`Database::export_snapshot`](crate::Database::export_snapshot)
//! returns for the same transaction (golden tests assert it): same header,
//! same table order (redb's `list_tables`), same entry order (redb's key
//! order), same length prefixes. What differs is when they are produced:
//! `export_snapshot` builds one `Vec` of the whole database; the job writes to
//! a caller's [`Write`] in steps, keeping only its position between them.
//!
//! **Resuming.** A step that stops inside a table remembers the last key it
//! wrote. The next step restarts the scan at `Excluded(last_key)`: one B-tree
//! seek, not a rescan from the table's start, and no iterator kept alive
//! between steps (which would borrow the transaction the job owns).
//!
//! **What one step does.** It writes whole records until it has written at
//! least `max_bytes` or `max_records` records (a table header or an entry each
//! count as one), then stops at the next record boundary. So one step writes
//! at most `max_bytes` plus one record, and one record is at most
//! 2 × 64 MiB + 8 bytes (the writer refuses anything larger, below). Time per
//! step follows from that plus the sink's I/O; it is not constant: a large
//! record, a slow sink, or decryption of an encrypted source all add to it.

use std::io::Write;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::engine::{ReadTxn, ScanFlow, StorageBackend};
use crate::error::TalaDbError;

use super::{
    CancelToken, MAX_ENTRY_BYTES, SNAPSHOT_MAGIC, SNAPSHOT_VERSION, Slot, StepBudget, lock,
};

/// The read transaction a backup holds, shared with its cancel token and its
/// database ([`super::begin_backup`]).
pub(crate) type TxnSlot = Slot<Box<dyn ReadTxn + Send>>;
/// What a [`TxnSlot`] points to, for weak references.
pub(crate) type TxnSlotInner = std::sync::Mutex<Option<Box<dyn ReadTxn + Send>>>;

/// Counts only: never a name, key or value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupProgress {
    pub tables_total: u64,
    pub tables_done: u64,
    pub entries_done: u64,
    pub bytes_written: u64,
}

/// What a step left the job in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupStep {
    /// More to write; call `step` again.
    Pending(BackupProgress),
    /// The stream is complete and the read transaction has been released.
    Finished(BackupProgress),
}

/// Where the job is in the stream.
enum Cursor {
    /// Nothing written yet.
    Start,
    /// About to write table `index`'s header.
    TableHeader(usize),
    /// Inside table `index`, after `written` of its `declared` entries, the
    /// last of which had key `last_key` (`None` before the first).
    Entries {
        index: usize,
        declared: u64,
        written: u64,
        last_key: Option<Vec<u8>>,
    },
    Done,
}

/// A backup in progress. Owns one read transaction from
/// [`begin`](Self::begin) until it finishes, fails, is cancelled (directly or
/// through a [`CancelToken`]), its database closes, or it is dropped,
/// whichever comes first. Cancellation and close release the transaction
/// immediately, without waiting for the job's next step.
pub struct BackupJob {
    txn: TxnSlot,
    tables: Vec<String>,
    cursor: Cursor,
    progress: BackupProgress,
    /// Set by `Database::close`.
    db_closed: Arc<AtomicBool>,
    /// Set by [`CancelToken::cancel`], from any thread.
    cancel: Arc<AtomicBool>,
    /// Terminal: `Some` once the job has failed, finished or been cancelled.
    ended: Option<Ended>,
    /// What restore accepts by default (RB-M2-06): the job refuses to write a
    /// stream past these, so every artifact it finishes restores without
    /// raising a limit. Lowered only by tests.
    limits: super::reader::TdbsLimits,
    /// Entries declared by the table headers written so far.
    entries_declared: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Finished,
    Failed,
    Cancelled,
    Closed,
}

pub(crate) fn cancelled_error() -> TalaDbError {
    TalaDbError::InvalidOperation("backup job was cancelled".into())
}

fn closed_during_backup() -> TalaDbError {
    TalaDbError::InvalidOperation("the database was closed during the backup".into())
}

fn ended_error(ended: Ended) -> TalaDbError {
    match ended {
        Ended::Cancelled => cancelled_error(),
        Ended::Closed => closed_during_backup(),
        Ended::Finished | Ended::Failed => {
            TalaDbError::InvalidOperation("backup job has already ended".into())
        }
    }
}

impl BackupJob {
    /// Begin a backup of everything committed to `backend` before this call.
    ///
    /// `db_closed` is the database's close flag: a step after the database
    /// closes fails and releases the transaction.
    pub(crate) fn begin(
        backend: &dyn StorageBackend,
        db_closed: Arc<AtomicBool>,
    ) -> Result<Self, TalaDbError> {
        if db_closed.load(Ordering::SeqCst) {
            return Err(crate::engine::closed_error());
        }
        let txn = backend.begin_owned_read()?;
        let tables = txn.list_tables()?;
        refuse_unrestorable_tables(&tables)?;
        let progress = BackupProgress {
            tables_total: tables.len() as u64,
            ..BackupProgress::default()
        };
        Ok(Self {
            txn: Arc::new(std::sync::Mutex::new(Some(txn))),
            tables,
            cursor: Cursor::Start,
            progress,
            db_closed,
            cancel: Arc::new(AtomicBool::new(false)),
            ended: None,
            limits: super::reader::TdbsLimits::default(),
            entries_declared: 0,
        })
    }

    /// Test hook: produce under lower limits, to reach the boundaries.
    #[cfg(test)]
    pub(crate) fn with_limits(mut self, limits: super::reader::TdbsLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn cancel_token(&self) -> CancelToken {
        CancelToken::new(&self.cancel, &self.txn)
    }

    pub(crate) fn slot(&self) -> &TxnSlot {
        &self.txn
    }

    pub fn progress(&self) -> BackupProgress {
        self.progress
    }

    /// Whether the job was cancelled or its database closed.
    pub(crate) fn interrupted(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || self.db_closed.load(Ordering::SeqCst)
    }

    /// The error of a job that was [`interrupted`](Self::interrupted). A
    /// closed database is not reported as a cancel nobody asked for.
    pub(crate) fn interrupted_error(&self) -> TalaDbError {
        if self.db_closed.load(Ordering::SeqCst) && !self.cancel.load(Ordering::SeqCst) {
            closed_during_backup()
        } else {
            cancelled_error()
        }
    }

    /// The storage schema version recorded in the job's snapshot (0 when
    /// the database has no version record).
    pub(crate) fn schema_version(&self) -> Result<u32, TalaDbError> {
        let guard = lock(&self.txn);
        let txn = guard.as_deref().ok_or_else(|| self.interrupted_error())?;
        crate::migration::read_version(txn)
    }

    /// Whether the job still holds its read transaction.
    pub fn holds_transaction(&self) -> bool {
        lock(&self.txn).is_some()
    }

    /// Cancel now: release the read transaction. Later steps fail.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.end(Ended::Cancelled);
    }

    fn end(&mut self, how: Ended) {
        let released = lock(&self.txn).take();
        drop(released);
        if self.ended.is_none() {
            self.ended = Some(how);
        }
    }

    /// Write the next part of the stream to `out` (see the module docs for
    /// how much). Any error ends the job and releases its transaction; what
    /// was already written to `out` is then an incomplete stream, which the
    /// caller discards.
    pub fn step(
        &mut self,
        out: &mut dyn Write,
        budget: StepBudget,
    ) -> Result<BackupStep, TalaDbError> {
        if let Some(ended) = self.ended {
            return Err(ended_error(ended));
        }
        if self.interrupted() {
            let e = self.interrupted_error();
            return Err(self.fail(e));
        }
        match self.run(out, budget) {
            // Cancelled or closed during the step after its last check: the
            // token could not release a held slot, so release here.
            Ok(_) if self.interrupted() => {
                let e = self.interrupted_error();
                Err(self.fail(e))
            }
            Ok(step) => {
                if matches!(step, BackupStep::Finished(_)) {
                    self.end(Ended::Finished);
                }
                Ok(step)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    /// End the job with `e`. If it was cancelled by now, the cancellation is
    /// the outcome instead, whatever failed. That is decided before the
    /// transaction is released: after a close, the release frees the
    /// database's cache, and a cancel during it came too late to be why the
    /// job ended. Once decided, a later call changes nothing.
    pub(crate) fn fail(&mut self, e: TalaDbError) -> TalaDbError {
        let how = match self.ended {
            Some(how) if how != Ended::Finished => how,
            _ if self.cancel.load(Ordering::SeqCst) => Ended::Cancelled,
            _ if self.db_closed.load(Ordering::SeqCst) => Ended::Closed,
            _ => Ended::Failed,
        };
        self.end(how);
        if how == Ended::Cancelled {
            cancelled_error()
        } else {
            e
        }
    }

    fn run(&mut self, out: &mut dyn Write, budget: StepBudget) -> Result<BackupStep, TalaDbError> {
        // Held for the whole step: a cancel token or `Database::close` that
        // releases the transaction meanwhile waits for the current record.
        let slot = Arc::clone(&self.txn);
        let guard = lock(&slot);
        let Some(txn) = guard.as_deref() else {
            // Released by a token or by close between steps.
            return Err(self.interrupted_error());
        };
        let mut used = Used::default();
        loop {
            // At least one record per step, whatever the budget, so a step
            // always makes progress.
            if used.records > 0 && used.exhausted(budget) {
                return Ok(BackupStep::Pending(self.progress));
            }
            if self.cancel.load(Ordering::SeqCst) {
                return Err(cancelled_error());
            }
            if self.db_closed.load(Ordering::SeqCst) {
                return Err(closed_during_backup());
            }
            match &mut self.cursor {
                Cursor::Done => return Ok(BackupStep::Finished(self.progress)),
                Cursor::Start => {
                    let count = u32::try_from(self.tables.len())
                        .map_err(|_| TalaDbError::InvalidSnapshot)?;
                    let mut header = [0u8; 12];
                    header[..4].copy_from_slice(SNAPSHOT_MAGIC);
                    header[4..8].copy_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
                    header[8..].copy_from_slice(&count.to_le_bytes());
                    let cap = self.limits.max_input_bytes;
                    emit(out, &header, &mut used, &mut self.progress, cap)?;
                    used.records += 1;
                    self.cursor = next_table(0, self.tables.len());
                }
                Cursor::TableHeader(index) => {
                    let index = *index;
                    let name = self.tables.get(index).ok_or(TalaDbError::InvalidSnapshot)?;
                    let declared = txn.count_entries(name)?;
                    self.entries_declared = self.entries_declared.saturating_add(declared);
                    if self.entries_declared > self.limits.max_total_entries {
                        return Err(TalaDbError::Storage(format!(
                            "backup refused: the database has more than {} entries, beyond \
                             what restore accepts by default",
                            self.limits.max_total_entries
                        )));
                    }
                    let cap = self.limits.max_input_bytes;
                    emit(out, &len_prefix(name.len())?, &mut used, &mut self.progress, cap)?;
                    emit(out, name.as_bytes(), &mut used, &mut self.progress, cap)?;
                    emit(out, &declared.to_le_bytes(), &mut used, &mut self.progress, cap)?;
                    used.records += 1;
                    self.cursor = Cursor::Entries {
                        index,
                        declared,
                        written: 0,
                        last_key: None,
                    };
                }
                Cursor::Entries {
                    index,
                    declared,
                    written,
                    last_key,
                } => {
                    let name = self
                        .tables
                        .get(*index)
                        .ok_or(TalaDbError::InvalidSnapshot)?;
                    if *written < *declared {
                        let start = match last_key.as_deref() {
                            Some(k) => Bound::Excluded(k),
                            None => Bound::Unbounded,
                        };
                        let mut resume: Option<Vec<u8>> = None;
                        let progress = &mut self.progress;
                        let cancel = &self.cancel;
                        let db_closed = &self.db_closed;
                        let written_ref = &mut *written;
                        let declared = *declared;
                        let cap = self.limits.max_input_bytes;
                        txn.scan(name, start, Bound::Unbounded, &mut |k, v| {
                            if cancel.load(Ordering::SeqCst) {
                                return Err(cancelled_error());
                            }
                            if db_closed.load(Ordering::SeqCst) {
                                return Err(closed_during_backup());
                            }
                            if *written_ref >= declared {
                                // More entries than counted: the transaction
                                // is one snapshot, so this cannot happen
                                // unless the backend is broken.
                                return Err(TalaDbError::Storage(
                                    "backup: table has more entries than its count".into(),
                                ));
                            }
                            if k.len() > MAX_ENTRY_BYTES || v.len() > MAX_ENTRY_BYTES {
                                return Err(TalaDbError::Storage(format!(
                                    "backup refused: an entry exceeds the {} MiB per-key and \
                                     per-value limit that restore enforces",
                                    MAX_ENTRY_BYTES / (1024 * 1024)
                                )));
                            }
                            emit(out, &len_prefix(k.len())?, &mut used, progress, cap)?;
                            emit(out, k, &mut used, progress, cap)?;
                            emit(out, &len_prefix(v.len())?, &mut used, progress, cap)?;
                            emit(out, v, &mut used, progress, cap)?;
                            used.records += 1;
                            *written_ref += 1;
                            progress.entries_done += 1;
                            if used.exhausted(budget) {
                                resume = Some(k.to_vec());
                                return Ok(ScanFlow::Stop);
                            }
                            Ok(ScanFlow::Continue)
                        })?;
                        if let Some(k) = resume {
                            if *written < declared {
                                *last_key = Some(k);
                                continue;
                            }
                        } else if *written < declared {
                            return Err(TalaDbError::Storage(
                                "backup: table has fewer entries than its count".into(),
                            ));
                        }
                    }
                    self.progress.tables_done += 1;
                    self.cursor = next_table(*index + 1, self.tables.len());
                }
            }
        }
    }
}

impl Drop for BackupJob {
    fn drop(&mut self) {
        // The slot may outlive the job in a token or the database's registry;
        // the transaction must not.
        let released = lock(&self.txn).take();
        drop(released);
    }
}

/// A backup that the strict reader would refuse under its default limits
/// fails here instead, like the 64 MiB entry cap: no artifact is produced
/// that cannot be restored without raising a limit.
fn refuse_unrestorable_tables(tables: &[String]) -> Result<(), TalaDbError> {
    let limits = super::reader::TdbsLimits::default();
    let names: usize = tables.iter().map(String::len).sum();
    if u32::try_from(tables.len()).map_or(true, |n| n > limits.max_tables)
        || tables.iter().any(|t| t.len() > limits.max_table_name_bytes)
        || names > limits.max_total_table_name_bytes
    {
        return Err(TalaDbError::Storage(format!(
            "backup refused: the database has {} tables with {names} bytes of table \
             names, beyond what restore accepts by default ({} tables, {} bytes per \
             name, {} bytes in all)",
            tables.len(),
            limits.max_tables,
            limits.max_table_name_bytes,
            limits.max_total_table_name_bytes
        )));
    }
    Ok(())
}

fn next_table(index: usize, total: usize) -> Cursor {
    if index < total {
        Cursor::TableHeader(index)
    } else {
        Cursor::Done
    }
}

#[derive(Default)]
struct Used {
    bytes: usize,
    records: usize,
}

impl Used {
    fn exhausted(&self, budget: StepBudget) -> bool {
        self.bytes >= budget.max_bytes || self.records >= budget.max_records
    }
}

/// Write `bytes`, unless that would take the stream past `cap` bytes (the
/// reader's default `max_input_bytes`, header included): then nothing is
/// written and the backup is refused.
fn emit(
    out: &mut dyn Write,
    bytes: &[u8],
    used: &mut Used,
    progress: &mut BackupProgress,
    cap: u64,
) -> Result<(), TalaDbError> {
    if progress.bytes_written.saturating_add(bytes.len() as u64) > cap {
        return Err(TalaDbError::Storage(format!(
            "backup refused: the backup stream would exceed {cap} bytes, beyond what \
             restore accepts by default"
        )));
    }
    out.write_all(bytes)
        .map_err(|e| TalaDbError::Storage(format!("backup output: {e}")))?;
    used.bytes = used.bytes.saturating_add(bytes.len());
    progress.bytes_written = progress.bytes_written.saturating_add(bytes.len() as u64);
    Ok(())
}

fn len_prefix(len: usize) -> Result<[u8; 4], TalaDbError> {
    u32::try_from(len)
        .map(u32::to_le_bytes)
        .map_err(|_| TalaDbError::InvalidSnapshot)
}
