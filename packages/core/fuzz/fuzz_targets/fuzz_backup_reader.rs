#![no_main]
//! v0.14.0 M1: the strict streaming `TDBS` reader and the restore loader.
//!
//! Input: byte 0 picks a fragment size, byte 1 picks tight or default limits,
//! the rest is the stream. Checked beyond "no panic":
//!
//! - an accepted stream delivered exactly its declared entries per table, in
//!   strictly increasing table and key order, within every limit;
//! - the outcome and the records are the same for one-byte fragments, the
//!   chosen size and the whole input (fragmentation never changes meaning);
//! - an accepted stream also restores through the full loader into an empty
//!   in-memory backend, or is refused there with an error, never a panic.
use libfuzzer_sys::fuzz_target;
use taladb_core::backup::{RestoreJob, RestoreOptions, TdbsLimits, TdbsReader, TdbsSink};
use taladb_core::{RedbBackend, TalaDbError};

#[derive(Default, PartialEq, Debug)]
struct Record {
    tables: Vec<(String, u64, Vec<(Vec<u8>, usize)>)>,
}

struct Check<'a> {
    rec: &'a mut Record,
    limits: TdbsLimits,
}

impl TdbsSink for Check<'_> {
    fn begin_table(&mut self, name: &str, entries: u64) -> Result<(), TalaDbError> {
        assert!(!name.is_empty() && name.len() <= self.limits.max_table_name_bytes);
        if let Some((prev, _, _)) = self.rec.tables.last() {
            assert!(prev.as_bytes() < name.as_bytes(), "tables out of order");
        }
        self.rec.tables.push((name.to_owned(), entries, Vec::new()));
        Ok(())
    }
    fn entry(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), TalaDbError> {
        assert!(key.len() <= self.limits.max_entry_bytes);
        assert!(value.len() <= self.limits.max_entry_bytes);
        let (name, declared, rows) = self.rec.tables.last_mut().expect("entry before a table");
        assert_eq!(name, table);
        assert!(
            (rows.len() as u64) < *declared,
            "more entries than declared"
        );
        if let Some((prev, _)) = rows.last() {
            assert!(prev.as_slice() < key, "keys out of order");
        }
        rows.push((key.to_vec(), value.len()));
        Ok(())
    }
    fn end_table(&mut self, name: &str) -> Result<(), TalaDbError> {
        let (last, declared, rows) = self.rec.tables.last().expect("end before a table");
        assert_eq!(last, name);
        assert_eq!(rows.len() as u64, *declared, "table ended early");
        Ok(())
    }
}

fn parse(stream: &[u8], frag: usize, limits: TdbsLimits) -> (bool, Record) {
    let mut rec = Record::default();
    let mut reader = TdbsReader::new(limits);
    let mut ok = true;
    for chunk in stream.chunks(frag.max(1)) {
        if reader
            .push(
                chunk,
                &mut Check {
                    rec: &mut rec,
                    limits,
                },
            )
            .is_err()
        {
            ok = false;
            break;
        }
    }
    if ok && reader.finish().is_err() {
        ok = false;
    }
    if ok {
        let total: u64 = rec.tables.iter().map(|t| t.1).sum();
        assert!(total <= limits.max_total_entries);
        let names: usize = rec.tables.iter().map(|t| t.0.len()).sum();
        assert!(names <= limits.max_total_table_name_bytes);
        assert!(rec.tables.len() as u64 <= u64::from(limits.max_tables));
        assert!(stream.len() as u64 <= limits.max_input_bytes);
    }
    (ok, rec)
}

fuzz_target!(|data: &[u8]| {
    let (Some(&f), Some(&l)) = (data.first(), data.get(1)) else {
        return;
    };
    let stream = &data[2..];
    let frag = usize::from(f % 64) + 1;
    let limits = if l & 1 == 1 {
        TdbsLimits {
            max_input_bytes: 4096,
            max_tables: 8,
            max_total_entries: 64,
            max_table_name_bytes: 32,
            max_total_table_name_bytes: 128,
            max_entry_bytes: 256,
        }
    } else {
        TdbsLimits::default()
    };
    let whole = parse(stream, usize::MAX, limits);
    let chosen = parse(stream, frag, limits);
    // Records delivered before a failure may differ by fragment; the verdict
    // and, when accepted, the records may not.
    assert_eq!(whole.0, chosen.0, "verdict depends on fragmentation");
    if whole.0 {
        assert_eq!(whole.1, chosen.1);
        assert_eq!(whole, parse(stream, 1, limits));
        let options = RestoreOptions {
            limits,
            ..RestoreOptions::default()
        };
        if let Ok(mut job) = RestoreJob::into_backend(
            Box::new(RedbBackend::open_in_memory().expect("in-memory backend")),
            &options,
        ) {
            if stream.chunks(frag).all(|c| job.push(c).is_ok()) {
                let _ = job.finish();
            }
        }
    }
});
