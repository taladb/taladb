//! Strict, incremental reader for the `TDBS` v1 key/value stream.
//!
//! The legacy reader ([`Database::restore_from_snapshot`](crate::Database::restore_from_snapshot))
//! takes the whole snapshot as one slice and bounds every count by the bytes
//! that remain. A stream has no "bytes that remain", so this reader bounds
//! everything by explicit limits instead ([`TdbsLimits`]), accepts its input in
//! fragments of any size, and is stricter about structure:
//!
//! | Rule | Legacy reader | This reader |
//! |---|---|---|
//! | Magic and version 1 | required | required |
//! | Empty table name | refused | refused |
//! | Key or value over 64 MiB | refused | refused |
//! | Table name length | bounded by the input | at most `max_table_name_bytes`, and all names together at most `max_total_table_name_bytes` |
//! | Table count, total entries, total bytes | bounded by the input | explicit limits |
//! | Table names in strictly increasing byte order | not checked | required |
//! | Keys in strictly increasing byte order within a table | not checked | required |
//! | Bytes after the last table | refused | refused |
//! | Ends early | refused | refused, at [`TdbsReader::finish`] |
//!
//! The ordering rules are what [`export_snapshot`](crate::Database::export_snapshot)
//! and the backup writer always produce: redb lists tables and scans keys in
//! byte order. They reject duplicate tables and duplicate keys without keeping
//! a set of everything seen.
//!
//! The future-schema rule is not here: this layer does not interpret values.
//! The loader ([`super::load`]) checks the schema version.

use zeroize::Zeroize;

use crate::error::TalaDbError;

use super::{MAX_ENTRY_BYTES, SNAPSHOT_MAGIC, SNAPSHOT_VERSION};

/// Resource ceilings for one stream. Every one of them is checked before the
/// work it bounds is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TdbsLimits {
    /// Total bytes accepted, header included.
    pub max_input_bytes: u64,
    /// Tables declared in the header.
    pub max_tables: u32,
    /// Entries across all tables.
    pub max_total_entries: u64,
    /// Bytes in one table name.
    pub max_table_name_bytes: usize,
    /// Bytes across all table names. The loader keeps every name (to check
    /// the loaded tables against the stream), so this bounds that memory.
    pub max_total_table_name_bytes: usize,
    /// Bytes in one key, and separately in one value. Never above the
    /// snapshot format's 64 MiB.
    pub max_entry_bytes: usize,
}

impl Default for TdbsLimits {
    /// Ceilings no real database reaches, so that only a caller that knows
    /// its budget (a browser quota, a disk) needs to lower them. They exist
    /// so that nothing is unbounded, not as a tuned budget.
    fn default() -> Self {
        Self {
            max_input_bytes: 1 << 40, // 1 TiB
            // A collection is a handful of tables (documents plus one per
            // index); 65,536 is far past any real database.
            max_tables: 1 << 16,
            max_total_entries: 1 << 36,
            max_table_name_bytes: 64 * 1024,
            max_total_table_name_bytes: 16 * 1024 * 1024,
            max_entry_bytes: MAX_ENTRY_BYTES,
        }
    }
}

/// Why a stream was refused. Every variant surfaces to callers as
/// [`TalaDbError::InvalidSnapshot`]; this is kept on the reader for tests
/// and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    BadMagic,
    UnsupportedVersion,
    TooManyTables,
    EmptyTableName,
    TableNameTooLong,
    TableNamesTooLarge,
    TableNameNotUtf8,
    TablesOutOfOrder,
    TooManyEntries,
    EntryTooLarge,
    KeysOutOfOrder,
    InputTooLarge,
    TrailingData,
    Truncated,
}

/// Receives a stream's records in order.
pub trait TdbsSink {
    /// A table starts. `entries` is the count the stream declares; the reader
    /// delivers exactly that many [`entry`](Self::entry) calls before
    /// [`end_table`](Self::end_table), or fails.
    fn begin_table(&mut self, name: &str, entries: u64) -> Result<(), TalaDbError>;
    fn entry(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError>;
    fn end_table(&mut self, name: &str) -> Result<(), TalaDbError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Magic, version, table count: 12 bytes.
    Header,
    TableNameLen,
    TableName(usize),
    EntryCount,
    KeyLen,
    Key(usize),
    ValueLen,
    Value(usize),
    Done,
    Failed,
}

/// Totals for a stream read to its end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TdbsSummary {
    pub tables: u32,
    pub entries: u64,
    pub bytes: u64,
}

/// Incremental `TDBS` v1 parser. Feed it with [`push`](Self::push) in
/// fragments of any size, then call [`finish`](Self::finish).
///
/// Memory: one partial field at a time. A key is copied (it is also the
/// ordering reference for the next key); a value is handed to the sink
/// straight from the caller's fragment when the fragment holds all of it, and
/// buffered otherwise. Worst case, for a hostile or extreme stream, is one
/// key plus one value at `max_entry_bytes` each (128 MiB at the default), and
/// buffers grow only as bytes arrive, so a large declared length followed by
/// little data allocates little.
pub struct TdbsReader {
    limits: TdbsLimits,
    state: State,
    /// Bytes of the field being assembled across fragments.
    pending: Vec<u8>,
    table_count: u32,
    tables_done: u32,
    table_name: String,
    /// The previous table's name, for the ordering rule.
    prev_table: Option<String>,
    entries_left: u64,
    /// The current key, and after its value the ordering reference for the
    /// next key in the same table.
    key: Vec<u8>,
    have_prev_key: bool,
    entries_total: u64,
    bytes_total: u64,
    name_bytes_total: usize,
    malformed: Option<Malformed>,
}

/// Buffers above this are released after use rather than kept for the next
/// field, so one large value does not pin its allocation for the whole stream.
const RETAIN_BUFFER_BYTES: usize = 1024 * 1024;

impl TdbsReader {
    pub fn new(limits: TdbsLimits) -> Self {
        let limits = TdbsLimits {
            max_entry_bytes: limits.max_entry_bytes.min(MAX_ENTRY_BYTES),
            ..limits
        };
        Self {
            limits,
            state: State::Header,
            pending: Vec::new(),
            table_count: 0,
            tables_done: 0,
            table_name: String::new(),
            prev_table: None,
            entries_left: 0,
            key: Vec::new(),
            have_prev_key: false,
            entries_total: 0,
            bytes_total: 0,
            name_bytes_total: 0,
            malformed: None,
        }
    }

    #[cfg(any(test, feature = "backup-internals"))]
    /// Why the stream was refused, if it was refused for its structure.
    pub fn malformed(&self) -> Option<Malformed> {
        self.malformed
    }

    /// Bytes accepted so far.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_total
    }

    #[cfg(test)]
    pub(crate) fn pending_capacity(&self) -> usize {
        self.pending.capacity()
    }

    /// Tables completed, entries declared so far, and bytes accepted. At the
    /// end of a valid stream these are its totals.
    pub(crate) fn totals(&self) -> (u32, u64, u64) {
        (self.tables_done, self.entries_total, self.bytes_total)
    }

    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    fn fail(&mut self, why: Malformed) -> TalaDbError {
        self.state = State::Failed;
        self.malformed = Some(why);
        TalaDbError::InvalidSnapshot
    }

    /// Consume all of `input`, delivering every complete record to `sink`.
    ///
    /// Any error, from the stream or from the sink, is terminal: later calls
    /// fail too.
    pub fn push(&mut self, input: &[u8], sink: &mut dyn TdbsSink) -> Result<(), TalaDbError> {
        if self.state == State::Failed {
            return Err(TalaDbError::InvalidSnapshot);
        }
        let len = u64::try_from(input.len()).map_err(|_| self.fail(Malformed::InputTooLarge))?;
        let total = self
            .bytes_total
            .checked_add(len)
            .filter(|t| *t <= self.limits.max_input_bytes)
            .ok_or_else(|| self.fail(Malformed::InputTooLarge))?;
        self.bytes_total = total;
        let result = self.consume(input, sink, false).map(|_| ());
        if result.is_err() {
            self.state = State::Failed;
        }
        result
    }

    /// Like [`push`](Self::push), but stops at the end of the stream instead
    /// of refusing what follows it, and returns how many bytes of `input` it
    /// consumed. The authenticated container (`TDBK`) uses this: its payload
    /// carries a trailer after the `TDBS` stream.
    pub(crate) fn push_partial(
        &mut self,
        input: &[u8],
        sink: &mut dyn TdbsSink,
    ) -> Result<usize, TalaDbError> {
        if self.state == State::Failed {
            return Err(TalaDbError::InvalidSnapshot);
        }
        // Accept at most what the input limit leaves; if the stream needs
        // more than that, it is too large.
        let room = self.limits.max_input_bytes.saturating_sub(self.bytes_total);
        let allowed = usize::try_from(room).map_or(input.len(), |r| r.min(input.len()));
        let (head, _) = input.split_at(allowed);
        let result = self.consume(head, sink, true);
        match result {
            Ok(rest) => {
                let used = head.len().saturating_sub(rest);
                self.bytes_total = self.bytes_total.saturating_add(used as u64);
                if self.state != State::Done && allowed < input.len() {
                    return Err(self.fail(Malformed::InputTooLarge));
                }
                Ok(used)
            }
            Err(e) => {
                self.state = State::Failed;
                Err(e)
            }
        }
    }

    /// Check that the stream ended exactly at the end of its last table.
    pub fn finish(&mut self) -> Result<TdbsSummary, TalaDbError> {
        match self.state {
            State::Done => Ok(TdbsSummary {
                tables: self.tables_done,
                entries: self.entries_total,
                bytes: self.bytes_total,
            }),
            State::Failed => Err(TalaDbError::InvalidSnapshot),
            _ => Err(self.fail(Malformed::Truncated)),
        }
    }

    /// Wipe the field just consumed: in a backup it is decrypted database
    /// content. A large buffer is then released rather than kept.
    ///
    /// Only the bytes in use are wiped, not the spare capacity: every byte
    /// ever written was wiped before its `clear`, so the spare capacity holds
    /// no plaintext. (Wiping the whole capacity, up to 1 MiB, on every field
    /// made verify 12 times slower.) An allocation left behind when the
    /// buffer grows is not wiped: best effort, as documented.
    fn release_pending(&mut self) {
        self.pending.as_mut_slice().zeroize();
        self.pending.clear();
        if self.pending.capacity() > RETAIN_BUFFER_BYTES {
            self.pending = Vec::new();
        }
    }

    /// Returns how many bytes of `input` were left unconsumed: always 0
    /// unless `stop_at_end`, when it is what follows the end of the stream.
    fn consume(
        &mut self,
        mut input: &[u8],
        sink: &mut dyn TdbsSink,
        stop_at_end: bool,
    ) -> Result<usize, TalaDbError> {
        // `field!(n)` takes the next `n` bytes of the current field, or returns
        // from `consume` when the input runs out first (they stay buffered).
        macro_rules! field {
            ($n:expr) => {
                match take(&mut self.pending, &mut input, $n) {
                    None => return Ok(0),
                    Some(Field::Input(b)) => b,
                    Some(Field::Pending) => self.pending.as_slice(),
                }
            };
        }
        loop {
            // A zero-length key or value needs no input, so it is delivered
            // even when the fragment ended exactly before it.
            if input.is_empty() && !matches!(self.state, State::Key(0) | State::Value(0)) {
                return Ok(0);
            }
            match self.state {
                State::Done if stop_at_end => return Ok(input.len()),
                State::Done => return Err(self.fail(Malformed::TrailingData)),
                State::Failed => return Err(TalaDbError::InvalidSnapshot),
                State::Header => {
                    let h = field!(12);
                    let magic_ok = h.get(..4) == Some(SNAPSHOT_MAGIC.as_slice());
                    let version = le_u32(h, 4);
                    let count = le_u32(h, 8);
                    self.release_pending();
                    if !magic_ok {
                        return Err(self.fail(Malformed::BadMagic));
                    }
                    if version != SNAPSHOT_VERSION {
                        return Err(self.fail(Malformed::UnsupportedVersion));
                    }
                    if count > self.limits.max_tables {
                        return Err(self.fail(Malformed::TooManyTables));
                    }
                    self.table_count = count;
                    self.state = self.after_table();
                }
                State::TableNameLen => {
                    let n = le_u32(field!(4), 0);
                    self.release_pending();
                    let n =
                        usize::try_from(n).map_err(|_| self.fail(Malformed::TableNameTooLong))?;
                    if n == 0 {
                        return Err(self.fail(Malformed::EmptyTableName));
                    }
                    if n > self.limits.max_table_name_bytes {
                        return Err(self.fail(Malformed::TableNameTooLong));
                    }
                    match self.name_bytes_total.checked_add(n) {
                        Some(t) if t <= self.limits.max_total_table_name_bytes => {
                            self.name_bytes_total = t;
                        }
                        _ => return Err(self.fail(Malformed::TableNamesTooLarge)),
                    }
                    self.state = State::TableName(n);
                }
                State::TableName(n) => {
                    let name = std::str::from_utf8(field!(n)).map(str::to_owned);
                    self.release_pending();
                    let name = name.map_err(|_| self.fail(Malformed::TableNameNotUtf8))?;
                    if self
                        .prev_table
                        .as_deref()
                        .is_some_and(|prev| prev.as_bytes() >= name.as_bytes())
                    {
                        return Err(self.fail(Malformed::TablesOutOfOrder));
                    }
                    self.table_name = name;
                    self.state = State::EntryCount;
                }
                State::EntryCount => {
                    let count = le_u64(field!(8));
                    self.release_pending();
                    // The whole declared count is charged against the limit
                    // now, so a stream cannot declare more than the limit and
                    // be caught only after writing most of it.
                    let total = self
                        .entries_total
                        .checked_add(count)
                        .filter(|t| *t <= self.limits.max_total_entries)
                        .ok_or_else(|| self.fail(Malformed::TooManyEntries))?;
                    self.entries_total = total;
                    self.entries_left = count;
                    self.have_prev_key = false;
                    sink.begin_table(&self.table_name, count)?;
                    self.state = self.after_entry(sink)?;
                }
                State::KeyLen => {
                    let n = le_u32(field!(4), 0);
                    self.release_pending();
                    let n = self.entry_len(n)?;
                    self.state = State::Key(n);
                }
                State::Key(n) => {
                    let key = field!(n);
                    let in_order = !self.have_prev_key || self.key.as_slice() < key;
                    if in_order {
                        // The previous key's bytes only (see `release_pending`).
                        self.key.as_mut_slice().zeroize();
                        self.key.clear();
                        self.key.extend_from_slice(key);
                    }
                    self.release_pending();
                    if !in_order {
                        return Err(self.fail(Malformed::KeysOutOfOrder));
                    }
                    self.have_prev_key = true;
                    self.state = State::ValueLen;
                }
                State::ValueLen => {
                    let n = le_u32(field!(4), 0);
                    self.release_pending();
                    let n = self.entry_len(n)?;
                    self.state = State::Value(n);
                }
                State::Value(n) => {
                    // A value the fragment holds whole goes to the sink
                    // without a copy.
                    let value = field!(n);
                    sink.entry(&self.table_name, &self.key, value)?;
                    self.release_pending();
                    self.entries_left = self.entries_left.saturating_sub(1);
                    self.state = self.after_entry(sink)?;
                }
            }
        }
    }

    fn entry_len(&mut self, n: u32) -> Result<usize, TalaDbError> {
        match usize::try_from(n) {
            Ok(n) if n <= self.limits.max_entry_bytes => Ok(n),
            _ => Err(self.fail(Malformed::EntryTooLarge)),
        }
    }

    fn after_table(&self) -> State {
        if self.tables_done == self.table_count {
            State::Done
        } else {
            State::TableNameLen
        }
    }

    /// The state after an entry (or after a table's count, for its first
    /// entry): the next key, or the table's end.
    fn after_entry(&mut self, sink: &mut dyn TdbsSink) -> Result<State, TalaDbError> {
        if self.entries_left > 0 {
            return Ok(State::KeyLen);
        }
        sink.end_table(&self.table_name)?;
        self.tables_done += 1;
        let name = std::mem::take(&mut self.table_name);
        self.prev_table = Some(name);
        if self.key.capacity() > RETAIN_BUFFER_BYTES {
            self.key.zeroize();
            self.key = Vec::new();
        }
        Ok(self.after_table())
    }
}

impl Drop for TdbsReader {
    /// Best effort: the last key, a partial field and the retained table
    /// names are database content.
    fn drop(&mut self) {
        self.pending.zeroize();
        self.key.zeroize();
        self.table_name.zeroize();
        if let Some(t) = self.prev_table.as_mut() {
            t.zeroize();
        }
    }
}

/// Where a complete field is.
enum Field<'i> {
    /// Entirely in the caller's fragment: no copy was made.
    Input(&'i [u8]),
    /// Assembled across fragments in the reader's `pending` buffer.
    Pending,
}

/// Take `want` bytes of the current field from `input`. `None` when `input`
/// ran out first; its bytes are then in `pending`.
fn take<'i>(pending: &mut Vec<u8>, input: &mut &'i [u8], want: usize) -> Option<Field<'i>> {
    let have = pending.len();
    if have == 0 && input.len() >= want {
        let (field, rest) = input.split_at(want);
        *input = rest;
        return Some(Field::Input(field));
    }
    // `have < want`: a complete field is consumed before the next is taken.
    let need = want.saturating_sub(have);
    let n = need.min(input.len());
    let (part, rest) = input.split_at(n);
    *input = rest;
    // Grow toward `want` geometrically and never past it, and only as bytes
    // arrive: a declared length is not trusted with an allocation.
    let needed = have + n;
    if needed > pending.capacity() {
        let target = needed.max(pending.capacity().saturating_mul(2)).min(want);
        pending.reserve_exact(target - have);
    }
    pending.extend_from_slice(part);
    (pending.len() == want).then_some(Field::Pending)
}

fn le_u32(b: &[u8], at: usize) -> u32 {
    let mut a = [0u8; 4];
    if let Some(s) = b.get(at..at + 4) {
        a.copy_from_slice(s);
    }
    u32::from_le_bytes(a)
}

fn le_u64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    if let Some(s) = b.get(..8) {
        a.copy_from_slice(s);
    }
    u64::from_le_bytes(a)
}
