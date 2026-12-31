//! Write a `TDBS` stream into an empty, unmigrated backend, in bounded
//! transactions, and validate the result.
//!
//! The destination must be empty and must not have been migrated: migrating
//! first would write a version record that the stream then overwrites, so no
//! built-in migration would run on restored data (the bug
//! `restore_from_snapshot` once had). Migrations run once, after the stream
//! has been fully loaded and structurally validated.
//!
//! **Transactions.** A job owns its destination across steps but cannot keep
//! a write transaction between them (the transaction borrows the backend the
//! job owns). Each step therefore opens one write transaction and commits it
//! before returning, and commits early inside a step when a batch reaches
//! [`BatchLimits`]. Commits use eventual durability (no fsync); every
//! `durable_every_bytes` and at the end the loader forces a durable commit,
//! which is also what lets redb reuse pages freed by the earlier ones. The
//! destination is invisible until published, so intermediate commits need
//! not be atomic with each other.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::engine::{StorageBackend, WriteTxn};
use crate::error::TalaDbError;
use crate::index::{META_VERSION_KEY, META_VERSION_TABLE};
use crate::migration::{BUILTIN_MIGRATIONS, CURRENT_SCHEMA_VERSION, read_version, run_migrations};

use super::reader::TdbsSink;
use super::writer::cancelled_error;

/// When the loader commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchLimits {
    /// Key plus value bytes in one write transaction.
    pub max_bytes: usize,
    /// Entries in one write transaction.
    pub max_entries: usize,
    /// Loaded bytes between durable commits.
    pub durable_every_bytes: u64,
}

impl Default for BatchLimits {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_entries: 65_536,
            durable_every_bytes: 64 * 1024 * 1024,
        }
    }
}

/// What the loader has done so far, kept by the job between steps.
#[derive(Debug, Default)]
pub(crate) struct LoadState {
    /// Every table the stream declared, with its entry count, in order.
    pub(crate) tables: Vec<(String, u64)>,
    pub(crate) entries: u64,
    pub(crate) bytes: u64,
    since_durable: u64,
    /// The storage schema the authenticated container's manifest declares
    /// (M2). When set, the loaded version record must say the same before
    /// any migration runs.
    pub(crate) expected_version: Option<u32>,
}

fn newer_schema(version: u32) -> TalaDbError {
    TalaDbError::Migration(format!(
        "the backup's storage schema is version {version}, newer than this build \
         supports ({CURRENT_SCHEMA_VERSION}); restore it with a newer TalaDB. \
         Nothing was published"
    ))
}

/// Refuse a backup whose schema version record says it is newer than this
/// build. Called as the record streams past, so such a backup stops early;
/// [`validate`] checks again from the loaded data.
fn check_version_record(value: &[u8]) -> Result<(), TalaDbError> {
    match postcard::take_from_bytes::<u32>(value) {
        Ok((version, [])) if version > CURRENT_SCHEMA_VERSION => Err(newer_schema(version)),
        // Anything else is judged after loading, by the same reader every
        // open uses.
        _ => Ok(()),
    }
}

/// The sink for one step: borrows the destination for the step's duration.
pub(crate) struct StepSink<'b> {
    backend: &'b dyn StorageBackend,
    txn: Option<Box<dyn WriteTxn + 'b>>,
    state: &'b mut LoadState,
    limits: BatchLimits,
    cancel: &'b AtomicBool,
    pending_bytes: usize,
    pending_entries: usize,
}

impl<'b> StepSink<'b> {
    pub(crate) fn new(
        backend: &'b dyn StorageBackend,
        state: &'b mut LoadState,
        limits: BatchLimits,
        cancel: &'b AtomicBool,
    ) -> Self {
        Self {
            backend,
            txn: None,
            state,
            limits,
            cancel,
            pending_bytes: 0,
            pending_entries: 0,
        }
    }

    fn txn(&mut self) -> Result<&mut Box<dyn WriteTxn + 'b>, TalaDbError> {
        if self.txn.is_none() {
            super::restore::fault(super::restore::FaultPoint::BeginWrite)?;
            self.txn = Some(self.backend.begin_write()?);
        }
        self.txn
            .as_mut()
            .ok_or_else(|| TalaDbError::Storage("restore: write transaction unavailable".into()))
    }

    /// Commit what this step wrote, durably if enough has accumulated.
    pub(crate) fn commit(&mut self) -> Result<(), TalaDbError> {
        if let Some(txn) = self.txn.take() {
            super::restore::fault(super::restore::FaultPoint::Commit)?;
            txn.commit()?;
        }
        self.pending_bytes = 0;
        self.pending_entries = 0;
        if self.state.since_durable >= self.limits.durable_every_bytes {
            self.backend.flush()?;
            self.state.since_durable = 0;
        }
        Ok(())
    }
}

impl TdbsSink for StepSink<'_> {
    fn begin_table(&mut self, name: &str, entries: u64) -> Result<(), TalaDbError> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        // Created before any entry, so a table with none survives (G-01).
        self.txn()?.create_table(name)?;
        self.state.tables.push((name.to_owned(), entries));
        Ok(())
    }

    fn entry(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        if table == META_VERSION_TABLE && key == META_VERSION_KEY {
            check_version_record(value)?;
        }
        self.txn()?.put(table, key, value)?;
        let size = key.len().saturating_add(value.len());
        self.pending_bytes = self.pending_bytes.saturating_add(size);
        self.pending_entries += 1;
        self.state.entries += 1;
        self.state.bytes = self.state.bytes.saturating_add(size as u64);
        self.state.since_durable = self.state.since_durable.saturating_add(size as u64);
        if self.pending_bytes >= self.limits.max_bytes
            || self.pending_entries >= self.limits.max_entries
        {
            self.commit()?;
        }
        Ok(())
    }

    fn end_table(&mut self, _name: &str) -> Result<(), TalaDbError> {
        Ok(())
    }
}

/// Refuse a destination that already holds anything.
pub(crate) fn require_empty(backend: &dyn StorageBackend) -> Result<(), TalaDbError> {
    let txn = backend.begin_read()?;
    if !txn.list_tables()?.is_empty() {
        return Err(TalaDbError::InvalidOperation(
            "restore destination is not empty; restore only creates new databases".into(),
        ));
    }
    Ok(())
}

/// Structural and schema validation of a fully loaded destination, then the
/// built-in migrations, then a durable flush.
///
/// Order matters: the structure is checked against the stream before any
/// migration changes the table set, and the schema version is checked before
/// a migration could act on it.
pub(crate) fn validate_and_migrate(
    backend: &Arc<dyn StorageBackend>,
    state: &LoadState,
) -> Result<(), TalaDbError> {
    {
        let txn = backend.begin_read()?;
        let mut stored = txn.list_tables()?;
        stored.sort_unstable();
        let mut declared: Vec<&str> = state.tables.iter().map(|(n, _)| n.as_str()).collect();
        declared.sort_unstable();
        if stored != declared {
            return Err(TalaDbError::Storage(
                "restore validation: the loaded tables differ from the backup's".into(),
            ));
        }
        for (name, count) in &state.tables {
            if txn.count_entries(name)? != *count {
                return Err(TalaDbError::Storage(
                    "restore validation: a table's entry count differs from the backup's".into(),
                ));
            }
        }
        let version = read_version(txn.as_ref())?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(newer_schema(version));
        }
        if state.expected_version.is_some_and(|v| v != version) {
            return Err(TalaDbError::InvalidSnapshot);
        }
    }
    super::restore::fault(super::restore::FaultPoint::Migrate)?;
    run_migrations(backend.as_ref(), BUILTIN_MIGRATIONS)?;
    {
        let txn = backend.begin_read()?;
        let version = read_version(txn.as_ref())?;
        if version != CURRENT_SCHEMA_VERSION {
            return Err(TalaDbError::Migration(format!(
                "restore validation: schema version {version} after migration, \
                 expected {CURRENT_SCHEMA_VERSION}"
            )));
        }
    }
    super::restore::fault(super::restore::FaultPoint::Flush)?;
    backend.flush()?;
    Ok(())
}

/// Shared cancel flag for a job.
pub(crate) fn new_cancel() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}
