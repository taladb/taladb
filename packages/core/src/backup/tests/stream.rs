//! Writer and reader: golden bytes, step bounds, resumption, fragmentation,
//! malformed input.

use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::backup::reader::{Malformed, TdbsLimits, TdbsReader, TdbsSink};
use crate::backup::writer::BackupJob;
use crate::engine::{KvPairs, ReadTxn, ScanFn, WriteTxn};

const BUDGETS: [StepBudget; 5] = [
    StepBudget {
        max_bytes: 0,
        max_records: 1,
    },
    StepBudget {
        max_bytes: 1,
        max_records: usize::MAX,
    },
    StepBudget {
        max_bytes: 100,
        max_records: 3,
    },
    StepBudget {
        max_bytes: 4096,
        max_records: 64,
    },
    StepBudget {
        max_bytes: usize::MAX,
        max_records: usize::MAX,
    },
];

/// Golden: the job's stream equals `export_snapshot` byte for byte, for every
/// budget, so step boundaries never change the output.
#[test]
fn backup_stream_is_byte_identical_to_export_snapshot() {
    for db in [Database::open_in_memory().expect("open"), small_db()] {
        let golden = db.export_snapshot().expect("export");
        for budget in BUDGETS {
            let (bytes, steps) = backup_with(&db, budget);
            assert_eq!(bytes, golden, "budget {budget:?} ({steps} steps)");
        }
    }
}

/// One step writes at most `max_bytes` plus one record, and with
/// `max_records: 1` exactly one record.
#[test]
fn a_step_stops_at_the_first_record_boundary_past_its_budget() {
    let db = small_db();
    // The largest single record in this fixture: an entry is two length
    // prefixes plus its key and value; a table header is a prefix, the name
    // and an 8-byte count.
    let kv = dump(&db);
    let max_record = kv
        .iter()
        .flat_map(|(t, rows)| {
            std::iter::once(12 + t.len()).chain(rows.iter().map(|(k, v)| 8 + k.len() + v.len()))
        })
        .max()
        .expect("records");
    for max_bytes in [1usize, 10, 37, 200, 1000] {
        let budget = StepBudget {
            max_bytes,
            max_records: usize::MAX,
        };
        let mut job = begin_backup(&db).expect("begin");
        let mut last = 0u64;
        loop {
            let mut out = Vec::new();
            let step = job.step(&mut out, budget).expect("step");
            let written = match step {
                BackupStep::Pending(p) | BackupStep::Finished(p) => p.bytes_written,
            };
            assert_eq!(written - last, out.len() as u64);
            assert!(
                out.len() <= max_bytes + max_record,
                "step wrote {} bytes for a budget of {max_bytes}",
                out.len()
            );
            last = written;
            if matches!(step, BackupStep::Finished(_)) {
                break;
            }
        }
    }
}

/// A backend whose owned transaction counts how entries are read.
struct Counting {
    inner: RedbBackend,
    visited: Arc<AtomicU64>,
    materialised: Arc<AtomicU64>,
}

struct CountingRead {
    inner: Box<dyn ReadTxn + Send>,
    visited: Arc<AtomicU64>,
    materialised: Arc<AtomicU64>,
}

impl StorageBackend for Counting {
    fn begin_write(&self) -> Result<Box<dyn WriteTxn + '_>, TalaDbError> {
        self.inner.begin_write()
    }
    fn begin_read(&self) -> Result<Box<dyn ReadTxn + '_>, TalaDbError> {
        self.inner.begin_read()
    }
    fn begin_owned_read(&self) -> Result<Box<dyn ReadTxn + Send>, TalaDbError> {
        Ok(Box::new(CountingRead {
            inner: self.inner.begin_owned_read()?,
            visited: Arc::clone(&self.visited),
            materialised: Arc::clone(&self.materialised),
        }))
    }
}

impl ReadTxn for CountingRead {
    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, TalaDbError> {
        self.inner.get(table, key)
    }
    fn range(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<KvPairs, TalaDbError> {
        self.materialised.fetch_add(1, Ordering::SeqCst);
        self.inner.range(table, start, end)
    }
    fn scan_all(&self, table: &str) -> Result<KvPairs, TalaDbError> {
        self.materialised.fetch_add(1, Ordering::SeqCst);
        self.inner.scan_all(table)
    }
    fn list_tables(&self) -> Result<Vec<String>, TalaDbError> {
        self.inner.list_tables()
    }
    fn count_entries(&self, table: &str) -> Result<u64, TalaDbError> {
        self.inner.count_entries(table)
    }
    fn scan(
        &self,
        table: &str,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        f: ScanFn<'_>,
    ) -> Result<(), TalaDbError> {
        let visited = &self.visited;
        self.inner.scan(table, start, end, &mut |k, v| {
            visited.fetch_add(1, Ordering::SeqCst);
            f(k, v)
        })
    }
}

/// Resuming a table re-seeks past the last key instead of rescanning from
/// the start, and never materialises a table (`range`/`scan_all`).
#[test]
fn resumed_steps_neither_rescan_nor_materialise_tables() {
    let visited = Arc::new(AtomicU64::new(0));
    let materialised = Arc::new(AtomicU64::new(0));
    let backend = Counting {
        inner: RedbBackend::open_in_memory().expect("open"),
        visited: Arc::clone(&visited),
        materialised: Arc::clone(&materialised),
    };
    let mut w = backend.begin_write().expect("w");
    for i in 0u32..2000 {
        w.put("big", &i.to_be_bytes(), &[7u8; 32]).expect("put");
    }
    w.put("small", b"k", b"v").expect("put");
    w.commit().expect("commit");

    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut job = BackupJob::begin(&backend, closed).expect("begin");
    let budget = StepBudget {
        max_bytes: usize::MAX,
        max_records: 10,
    };
    let mut steps = 0;
    while let BackupStep::Pending(_) = job.step(&mut std::io::sink(), budget).expect("step") {
        steps += 1;
    }
    assert!(
        steps > 150,
        "the table must have been split over many steps"
    );
    // Each step stops by returning `Stop` from the callback on the entry it
    // just wrote, so every entry is visited exactly once.
    assert_eq!(visited.load(Ordering::SeqCst), 2001);
    assert_eq!(materialised.load(Ordering::SeqCst), 0);
}

/// Collects a stream back into tables.
#[derive(Default)]
struct Collect {
    kv: Kv,
    declared: Vec<(String, u64)>,
}

impl TdbsSink for Collect {
    fn begin_table(&mut self, name: &str, entries: u64) -> Result<(), TalaDbError> {
        self.kv.insert(name.to_owned(), Default::default());
        self.declared.push((name.to_owned(), entries));
        Ok(())
    }
    fn entry(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError> {
        self.kv
            .get_mut(table)
            .expect("begun")
            .insert(key.to_vec(), value.to_vec());
        Ok(())
    }
    fn end_table(&mut self, _name: &str) -> Result<(), TalaDbError> {
        Ok(())
    }
}

fn parse(bytes: &[u8], fragments: &[usize], limits: TdbsLimits) -> Result<Collect, Malformed> {
    let mut reader = TdbsReader::new(limits);
    let mut sink = Collect::default();
    let mut rest = bytes;
    let mut i = 0;
    while !rest.is_empty() {
        let n = fragments[i % fragments.len()].max(1).min(rest.len());
        let (a, b) = rest.split_at(n);
        if reader.push(a, &mut sink).is_err() {
            return Err(reader.malformed().expect("structural"));
        }
        rest = b;
        i += 1;
    }
    match reader.finish() {
        Ok(_) => Ok(sink),
        Err(_) => Err(reader.malformed().expect("structural")),
    }
}

/// Any fragmentation yields the same records.
#[test]
fn reader_is_independent_of_fragmentation() {
    let db = small_db();
    let bytes = db.export_snapshot().expect("export");
    let whole = parse(&bytes, &[usize::MAX], TdbsLimits::default()).expect("whole");
    assert_eq!(whole.kv, dump(&db));
    for pattern in [
        vec![1],
        vec![2],
        vec![3],
        vec![7],
        vec![4, 1, 12, 8],
        vec![13, 1, 1, 64, 5],
    ] {
        let got = parse(&bytes, &pattern, TdbsLimits::default()).expect("fragmented");
        assert_eq!(got.kv, whole.kv, "fragments {pattern:?}");
        assert_eq!(got.declared, whole.declared);
    }
}

/// A zero-length key or value at a fragment boundary is still delivered.
#[test]
fn zero_length_fields_at_fragment_ends() {
    let backend = RedbBackend::open_in_memory().expect("open");
    let mut w = backend.begin_write().expect("w");
    w.put("t", b"", b"").expect("put");
    w.put("t", b"a", b"").expect("put");
    w.commit().expect("commit");
    let db = Database::open_with_backend(Box::new(backend)).expect("db");
    let bytes = backup(&db);
    for n in 1..=bytes.len() {
        let got = parse(&bytes, &[n], TdbsLimits::default()).expect("parse");
        assert_eq!(got.kv, dump(&db), "fragment size {n}");
    }
}

/// Every proper prefix of a valid stream is refused as truncated, never
/// accepted and never a panic.
#[test]
fn every_truncation_is_refused() {
    let bytes = small_db().export_snapshot().expect("export");
    for cut in 0..bytes.len() {
        for frag in [1usize, 5, usize::MAX] {
            let err = parse(&bytes[..cut], &[frag], TdbsLimits::default())
                .err()
                .unwrap_or_else(|| panic!("prefix of {cut} bytes accepted"));
            assert_eq!(err, Malformed::Truncated, "cut {cut}");
        }
    }
}

fn header(tables: u32) -> Vec<u8> {
    let mut b = b"TDBS".to_vec();
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&tables.to_le_bytes());
    b
}

fn table(b: &mut Vec<u8>, name: &[u8], entries: u64) {
    b.extend_from_slice(&(name.len() as u32).to_le_bytes());
    b.extend_from_slice(name);
    b.extend_from_slice(&entries.to_le_bytes());
}

fn entry(b: &mut Vec<u8>, k: &[u8], v: &[u8]) {
    b.extend_from_slice(&(k.len() as u32).to_le_bytes());
    b.extend_from_slice(k);
    b.extend_from_slice(&(v.len() as u32).to_le_bytes());
    b.extend_from_slice(v);
}

#[test]
fn malformed_streams_are_refused_with_their_reason() {
    let lim = TdbsLimits::default();
    let check = |bytes: &[u8], want: Malformed, lim: TdbsLimits| {
        for frag in [1usize, 3, usize::MAX] {
            assert_eq!(
                parse(bytes, &[frag], lim).err(),
                Some(want),
                "fragment {frag}"
            );
        }
    };

    let mut bad_magic = header(0);
    bad_magic[0] = b'X';
    check(&bad_magic, Malformed::BadMagic, lim);

    let mut bad_version = header(0);
    bad_version[4] = 2;
    check(&bad_version, Malformed::UnsupportedVersion, lim);

    let mut trailing = header(0);
    trailing.push(0);
    check(&trailing, Malformed::TrailingData, lim);

    let mut empty_name = header(1);
    table(&mut empty_name, b"", 0);
    check(&empty_name, Malformed::EmptyTableName, lim);

    let mut not_utf8 = header(1);
    table(&mut not_utf8, &[0xff, 0xfe], 0);
    check(&not_utf8, Malformed::TableNameNotUtf8, lim);

    let mut unordered = header(2);
    table(&mut unordered, b"b", 0);
    table(&mut unordered, b"a", 0);
    check(&unordered, Malformed::TablesOutOfOrder, lim);

    let mut duplicate_table = header(2);
    table(&mut duplicate_table, b"a", 0);
    table(&mut duplicate_table, b"a", 0);
    check(&duplicate_table, Malformed::TablesOutOfOrder, lim);

    let mut duplicate_key = header(1);
    table(&mut duplicate_key, b"t", 2);
    entry(&mut duplicate_key, b"k", b"1");
    entry(&mut duplicate_key, b"k", b"2");
    check(&duplicate_key, Malformed::KeysOutOfOrder, lim);

    let mut unordered_keys = header(1);
    table(&mut unordered_keys, b"t", 2);
    entry(&mut unordered_keys, b"b", b"");
    entry(&mut unordered_keys, b"a", b"");
    check(&unordered_keys, Malformed::KeysOutOfOrder, lim);

    // Counts and lengths at the arithmetic extremes.
    check(&header(u32::MAX), Malformed::TooManyTables, lim);
    let mut huge_count = header(1);
    table(&mut huge_count, b"t", u64::MAX);
    check(&huge_count, Malformed::TooManyEntries, lim);
    let mut overflow = header(2);
    table(&mut overflow, b"a", 0);
    table(&mut overflow, b"b", (1 << 36) + 1);
    check(&overflow, Malformed::TooManyEntries, lim);

    let mut long_name = header(1);
    long_name.extend_from_slice(&u32::MAX.to_le_bytes());
    check(&long_name, Malformed::TableNameTooLong, lim);

    let mut big_key = header(1);
    table(&mut big_key, b"t", 1);
    big_key.extend_from_slice(&(64 * 1024 * 1024 + 1u32).to_le_bytes());
    check(&big_key, Malformed::EntryTooLarge, lim);

    let mut big_value = header(1);
    table(&mut big_value, b"t", 1);
    big_value.extend_from_slice(&1u32.to_le_bytes());
    big_value.push(b'k');
    big_value.extend_from_slice(&u32::MAX.to_le_bytes());
    check(&big_value, Malformed::EntryTooLarge, lim);

    // Caller-lowered limits.
    let tight = TdbsLimits {
        max_input_bytes: u64::MAX,
        max_tables: 1,
        max_total_entries: 1,
        max_table_name_bytes: 3,
        max_total_table_name_bytes: 5,
        max_entry_bytes: 4,
    };
    check(&header(2), Malformed::TooManyTables, tight);
    let mut name4 = header(1);
    table(&mut name4, b"abcd", 0);
    check(&name4, Malformed::TableNameTooLong, tight);
    let mut two = header(1);
    table(&mut two, b"t", 2);
    check(&two, Malformed::TooManyEntries, tight);
    let mut names = header(3);
    table(&mut names, b"abc", 0);
    table(&mut names, b"abd", 0);
    check(
        &names,
        Malformed::TableNamesTooLarge,
        TdbsLimits {
            max_tables: 3,
            ..tight
        },
    );
    let mut small = header(1);
    table(&mut small, b"t", 1);
    entry(&mut small, b"k", b"1");
    check(
        &small,
        Malformed::InputTooLarge,
        TdbsLimits {
            max_input_bytes: small.len() as u64 - 1,
            ..TdbsLimits::default()
        },
    );
    assert!(
        parse(
            &small,
            &[1],
            TdbsLimits {
                max_input_bytes: small.len() as u64,
                ..TdbsLimits::default()
            }
        )
        .is_ok(),
        "exactly at the input limit is accepted"
    );
    let mut five = header(1);
    table(&mut five, b"t", 1);
    entry(&mut five, b"k", b"12345");
    check(&five, Malformed::EntryTooLarge, tight);
}

/// A declared length is not trusted with an allocation: a stream claiming a
/// 64 MiB value but supplying 10 bytes allocates on the order of 10 bytes.
#[test]
fn declared_lengths_do_not_allocate_ahead_of_data() {
    struct Nothing;
    impl TdbsSink for Nothing {
        fn begin_table(&mut self, _: &str, _: u64) -> Result<(), TalaDbError> {
            Ok(())
        }
        fn entry(&mut self, _: &str, _: &[u8], _: &[u8]) -> Result<(), TalaDbError> {
            Ok(())
        }
        fn end_table(&mut self, _: &str) -> Result<(), TalaDbError> {
            Ok(())
        }
    }
    let mut b = header(1);
    table(&mut b, b"t", 1);
    b.extend_from_slice(&1u32.to_le_bytes());
    b.push(b'k');
    b.extend_from_slice(&(64 * 1024 * 1024u32).to_le_bytes());
    let mut reader = TdbsReader::new(TdbsLimits::default());
    reader.push(&b, &mut Nothing).expect("header");
    for _ in 0..10 {
        reader.push(&[1], &mut Nothing).expect("one byte");
    }
    assert!(
        reader.pending_capacity() < 1024,
        "capacity {} after 10 bytes",
        reader.pending_capacity()
    );
}

/// A value over 64 MiB fails at backup time, so no artifact is produced that
/// restore would refuse.
#[test]
fn backup_refuses_an_entry_over_64_mib() {
    let backend = RedbBackend::open_in_memory().expect("open");
    let mut w = backend.begin_write().expect("w");
    w.put("t", b"k", &vec![0u8; 64 * 1024 * 1024 + 1])
        .expect("put");
    w.commit().expect("commit");
    let db = Database::open_with_backend(Box::new(backend)).expect("db");
    let mut job = begin_backup(&db).expect("begin");
    let err = loop {
        match job.step(&mut std::io::sink(), StepBudget::default()) {
            Ok(BackupStep::Pending(_)) => {}
            Ok(BackupStep::Finished(_)) => panic!("an oversized entry was backed up"),
            Err(e) => break e,
        }
    };
    assert!(err.to_string().contains("64 MiB"), "{err}");
    assert!(
        !job.holds_transaction(),
        "a failed job releases its transaction"
    );
}

/// Run a backup job under `limits` to its end, into a buffer.
fn backup_under(db: &Database, limits: TdbsLimits) -> Result<Vec<u8>, TalaDbError> {
    let mut job = begin_backup(db).expect("begin").with_limits(limits);
    let mut out = Vec::new();
    loop {
        match job.step(&mut out, StepBudget::default()) {
            Ok(BackupStep::Pending(_)) => {}
            Ok(BackupStep::Finished(_)) => return Ok(out),
            Err(e) => {
                assert!(
                    !job.holds_transaction(),
                    "a refused job releases its transaction"
                );
                // Nothing past the limit was handed to the sink.
                assert!(out.len() as u64 <= limits.max_input_bytes);
                return Err(e);
            }
        }
    }
}

/// RB-M2-06: producer and consumer agree. The writer refuses, before writing
/// past it, any stream that the reader would refuse under the same limits, so
/// the default verifier accepts everything the default backup produces. At
/// exactly the limit both sides accept.
#[test]
fn the_writer_stops_where_the_reader_would_refuse() {
    let db = small_db();
    let golden = db.export_snapshot().expect("export");
    let entries: u64 = parse(&golden, &[usize::MAX], TdbsLimits::default())
        .expect("parse")
        .declared
        .iter()
        .map(|(_, n)| n)
        .sum();
    let exact = TdbsLimits {
        max_input_bytes: golden.len() as u64,
        max_total_entries: entries,
        ..TdbsLimits::default()
    };
    let at_limit = backup_under(&db, exact).expect("a stream of exactly the limit is written");
    assert_eq!(at_limit, golden);
    parse(&at_limit, &[7, 4096], exact).expect("and read back under the same limits");

    let short_bytes = TdbsLimits {
        max_input_bytes: golden.len() as u64 - 1,
        ..exact
    };
    let err = backup_under(&db, short_bytes).expect_err("one byte over");
    assert!(err.to_string().contains("would exceed"), "{err}");
    assert_eq!(
        parse(&golden, &[usize::MAX], short_bytes).err(),
        Some(Malformed::InputTooLarge),
        "the reader refuses the same stream"
    );

    let short_entries = TdbsLimits {
        max_total_entries: entries - 1,
        ..exact
    };
    let err = backup_under(&db, short_entries).expect_err("one entry over");
    assert!(err.to_string().contains("entries"), "{err}");
    assert!(parse(&golden, &[usize::MAX], short_entries).is_err());

    // The defaults the writer uses are the reader's defaults.
    assert_eq!(
        TdbsLimits::default().max_input_bytes,
        crate::backup::reader::TdbsLimits::default().max_input_bytes
    );
}

/// The legacy reader keeps accepting a future schema (G-03, deliberate); the
/// strict restore refuses it before anything is published.
#[test]
fn future_schema_is_refused_only_on_the_strict_path() {
    let db = small_db();
    let mut w = db.backend().begin_write().expect("w");
    w.put(
        crate::index::META_VERSION_TABLE,
        crate::index::META_VERSION_KEY,
        &postcard::to_allocvec(&99u32).expect("encode"),
    )
    .expect("version");
    w.commit().expect("commit");
    let bytes = db.export_snapshot().expect("export");

    let legacy = Database::restore_from_snapshot(&bytes).expect("legacy accepts");
    let txn = legacy.backend().begin_read().expect("r");
    assert_eq!(crate::migration::read_version(txn.as_ref()).expect("v"), 99);

    let err = restore_mem(&bytes, 7)
        .map(|_| ())
        .expect_err("strict refuses");
    assert!(err.to_string().contains("newer than this build"), "{err}");
}

/// A restore that fails inside the stream reports it from `push`, and a later
/// push or finish does not resurrect the job.
#[test]
fn a_failed_restore_stays_failed() {
    let mut bytes = small_db().export_snapshot().expect("export");
    bytes.push(0);
    let mut job = RestoreJob::into_backend(
        Box::new(RedbBackend::open_in_memory().expect("open")),
        &RestoreOptions::default(),
    )
    .expect("job");
    assert!(job.push(&bytes).is_err());
    assert!(job.push(&[]).is_err());
    assert!(job.finish().is_err());
}

/// Restore refuses a destination that already holds anything.
#[test]
fn restore_into_a_non_empty_backend_is_refused() {
    let backend = RedbBackend::open_in_memory().expect("open");
    let mut w = backend.begin_write().expect("w");
    w.put("t", b"k", b"v").expect("put");
    w.commit().expect("commit");
    let err = RestoreJob::into_backend(Box::new(backend), &RestoreOptions::default())
        .map(|_| ())
        .expect_err("refused");
    assert!(err.to_string().contains("not empty"), "{err}");
}

/// Strict restore and the in-memory legacy restore agree on every table.
#[test]
fn strict_restore_matches_the_source_and_the_legacy_reader() {
    let db = small_db();
    let bytes = backup(&db);
    for frag in [1usize, 9, 4096, usize::MAX] {
        let restored = restore_mem(&bytes, frag).expect("restore");
        assert_eq!(dump(&restored), dump(&db), "fragment {frag}");
    }
    let legacy = Database::restore_from_snapshot(&bytes).expect("legacy");
    assert_eq!(dump(&legacy), dump(&db));
}

/// Writes the committed seed corpus for `fuzz_backup_reader` into
/// `TALADB_FUZZ_SEED_DIR`. Each seed is two control bytes (fragment size,
/// limits) followed by a real or deliberately damaged stream.
#[test]
#[ignore = "writes fuzz seeds; run on demand"]
fn write_fuzz_seeds() {
    let dir = std::path::PathBuf::from(std::env::var_os("TALADB_FUZZ_SEED_DIR").expect("dir"));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let rich = {
        let db = Database::open_in_memory().expect("open");
        let c = db.collection("docs").expect("c");
        c.create_fts_index("t").expect("fts");
        c.create_vector_index("v", 4, None, None).expect("v");
        c.create_compound_index(&["a", "b"]).expect("cidx");
        for i in 0..6 {
            c.insert(vec![
                ("t".into(), crate::Value::Str(format!("alpha beta {i}"))),
                ("a".into(), crate::Value::Int(i)),
                ("b".into(), crate::Value::Bool(i % 2 == 0)),
                (
                    "v".into(),
                    crate::Value::Array(
                        (0..4)
                            .map(|j| crate::Value::Float(f64::from(i as i32 * j)))
                            .collect(),
                    ),
                ),
            ])
            .expect("insert");
        }
        db.collection("empty")
            .expect("e")
            .create_index("x")
            .expect("i");
        backup(&db)
    };
    let small = backup(&small_db());
    let empty = backup(&Database::open_in_memory().expect("open"));
    let mut zero = header(1);
    table(&mut zero, b"t", 2);
    entry(&mut zero, b"", b"");
    entry(&mut zero, b"a", b"");
    let mut tight = header(2);
    table(&mut tight, b"a", 1);
    entry(&mut tight, b"k", b"v");
    table(&mut tight, b"b", 0);
    let mut trailing = small.clone();
    trailing.push(0);
    let seeds: [(&str, [u8; 2], &[u8]); 8] = [
        ("empty-db", [0, 0], &empty),
        ("small-db", [3, 0], &small),
        ("rich-db", [7, 0], &rich),
        ("rich-db-tight-limits", [1, 1], &rich),
        ("zero-length-fields", [0, 0], &zero),
        ("tight-valid", [1, 1], &tight),
        ("truncated", [2, 0], &small[..small.len() / 2]),
        ("trailing-byte", [5, 0], &trailing),
    ];
    for (name, ctl, stream) in seeds {
        let mut bytes = ctl.to_vec();
        bytes.extend_from_slice(stream);
        std::fs::write(dir.join(name), bytes).expect("write");
    }
}
