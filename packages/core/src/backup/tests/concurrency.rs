//! Backups during sustained mixed writes: every completed backup is one
//! consistent transaction state, and writers keep committing.
//!
//! Each artifact is restored and checked for the cross-table invariants a
//! torn read would break: every document has exactly one entry in each of
//! its B-tree, full-text and vector tables, and an index exists in `meta`
//! exactly when its table holds an entry per document.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{Filter, GraphOptions, Update, Value, VectorMetric};

use super::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn vec(&mut self, d: usize) -> Value {
        Value::Array(
            (0..d)
                .map(|_| Value::Float(((self.next() >> 40) as f64) / f64::from(1u32 << 24)))
                .collect(),
        )
    }
}

fn count(kv: &Kv, table: &str) -> Option<usize> {
    kv.get(table).map(std::collections::BTreeMap::len)
}

fn check_consistent(kv: &Kv) -> Result<(), String> {
    let d = count(kv, "docs::w").unwrap_or(0);
    for t in ["idx::w::n", "fts_len::w::body", "vec::w::v"] {
        let n = count(kv, t).unwrap_or(0);
        if n != d {
            return Err(format!("{t}: {n} entries for {d} documents"));
        }
    }
    let defined = kv
        .get("meta::indexes")
        .is_some_and(|m| m.contains_key(b"w::tmp".as_slice()));
    let tmp = count(kv, "idx::w::tmp").unwrap_or(0);
    if defined && tmp != d {
        return Err(format!("idx::w::tmp: {tmp} entries for {d} documents"));
    }
    if !defined && tmp != 0 {
        return Err(format!("idx::w::tmp has {tmp} entries but no definition"));
    }
    let h = count(kv, "docs::h").unwrap_or(0);
    let hv = count(kv, "vec::h::v").unwrap_or(0);
    if h != hv {
        return Err(format!("vec::h::v: {hv} entries for {h} documents"));
    }
    Ok(())
}

#[test]
fn backups_under_mixed_writes_are_consistent_and_writers_progress() {
    let dir = tempfile::tempdir().expect("dir");
    let db = Database::open(&dir.path().join("busy.db")).expect("open");
    // Eventual durability: commits are visible before they are synced, which
    // is the case the backup must also capture; and it keeps the writers
    // fast enough to interleave densely with backup steps.
    db.set_durability(true);
    let w = db.collection("w").expect("w");
    w.create_index("n").expect("i");
    w.create_fts_index("body").expect("i");
    w.create_vector_index("v", 16, Some(VectorMetric::Cosine), None)
        .expect("v");
    let h = db.collection("h").expect("h");
    h.create_vector_index("v", 16, Some(VectorMetric::Euclidean), None)
        .expect("v");
    let mut rng = Rng(77);
    for n in 0..200 {
        w.insert(vec![
            ("n".into(), Value::Int(n)),
            ("tmp".into(), Value::Int(n)),
            ("body".into(), Value::Str(format!("word{} common", n % 13))),
            ("v".into(), rng.vec(16)),
        ])
        .expect("seed");
        h.insert(vec![("v".into(), rng.vec(16))]).expect("seed");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let ops: Vec<Arc<AtomicU64>> = (0..5).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let next_n = Arc::new(AtomicU64::new(200));
    let mut threads = Vec::new();

    // 0: inserts. 1: update_many and vector updates. 2: deletes.
    // 3: index create/drop. 4: staged HNSW build steps plus inserts into it.
    for role in 0..5 {
        let (db, stop, ops, next_n) = (db.clone(), stop.clone(), ops[role].clone(), next_n.clone());
        threads.push(std::thread::spawn(move || {
            let mut rng = Rng(1000 + role as u64);
            let w = db.collection("w").expect("w");
            let h = db.collection("h").expect("h");
            let mut build: Option<String> = None;
            while !stop.load(Ordering::SeqCst) {
                let done = match role {
                    0 => {
                        let n = next_n.fetch_add(1, Ordering::SeqCst) as i64;
                        w.insert(vec![
                            ("n".into(), Value::Int(n)),
                            ("tmp".into(), Value::Int(n)),
                            ("body".into(), Value::Str(format!("word{} common", n % 13))),
                            ("v".into(), rng.vec(16)),
                        ])
                        .map(|_| ())
                    }
                    1 => {
                        let lo = (rng.next() % 400) as i64;
                        let r = w.update_many(
                            Filter::And(vec![
                                Filter::Gte("n".into(), Value::Int(lo)),
                                Filter::Lt("n".into(), Value::Int(lo + 5)),
                            ]),
                            Update::Set(vec![
                                ("body".into(), Value::Str(format!("updated {lo}"))),
                                ("v".into(), rng.vec(16)),
                            ]),
                        );
                        r.map(|_| ())
                    }
                    2 => {
                        let n = (rng.next() % 400) as i64;
                        w.delete_one(Filter::Eq("n".into(), Value::Int(n)))
                            .map(|_| ())
                    }
                    3 => {
                        let r = w.create_index("tmp");
                        r.and_then(|()| w.drop_index("tmp"))
                    }
                    _ => {
                        let r = match &build {
                            None => h
                                .begin_vector_build(
                                    "v",
                                    Some(GraphOptions {
                                        m: 8,
                                        ef_construction: 16,
                                        ..Default::default()
                                    }),
                                )
                                .map(|p| build = Some(p.id)),
                            Some(id) => h.step_vector_build("v", id, 5).map(|p| {
                                if p.state != "building" {
                                    build = None;
                                }
                            }),
                        };
                        // A build can be superseded by a concurrent change;
                        // start a new one. Inserts keep the graph churning.
                        if r.is_err() {
                            build = None;
                        }
                        h.insert(vec![("v".into(), rng.vec(16))]).map(|_| ())
                    }
                };
                if done.is_ok() {
                    ops.fetch_add(1, Ordering::SeqCst);
                }
            }
        }));
    }

    // Baseline writer rate with no backup running.
    let rate = |window: Duration| -> Vec<u64> {
        let before: Vec<u64> = ops.iter().map(|o| o.load(Ordering::SeqCst)).collect();
        std::thread::sleep(window);
        ops.iter()
            .zip(before)
            .map(|(o, b)| o.load(Ordering::SeqCst) - b)
            .collect()
    };
    let window = Duration::from_millis(1500);
    let baseline = rate(window);

    // Back-to-back backups in small steps for a while.
    let before: Vec<u64> = ops.iter().map(|o| o.load(Ordering::SeqCst)).collect();
    let started = Instant::now();
    let mut artifacts = Vec::new();
    while started.elapsed() < Duration::from_secs(4) {
        let (bytes, _) = backup_with(
            &db,
            StepBudget {
                max_bytes: 8 * 1024,
                max_records: 64,
            },
        );
        artifacts.push(bytes);
    }
    let during_elapsed = started.elapsed();
    let during: Vec<u64> = ops
        .iter()
        .zip(&before)
        .map(|(o, b)| o.load(Ordering::SeqCst) - b)
        .collect();
    stop.store(true, Ordering::SeqCst);
    for t in threads {
        t.join().expect("writer");
    }

    let mut distinct = std::collections::BTreeSet::new();
    for (i, bytes) in artifacts.iter().enumerate() {
        let restored = restore_mem(bytes, 3000).expect("restore");
        let kv = dump(&restored);
        check_consistent(&kv).unwrap_or_else(|e| panic!("backup {i}: {e}"));
        // The strict and legacy readers agree on every artifact.
        assert_eq!(
            kv,
            dump(&Database::restore_from_snapshot(bytes).expect("legacy"))
        );
        // The restored database works.
        let h = restored.collection("h").expect("h");
        let q: Vec<f32> = vec![0.5; 16];
        h.find_nearest("v", &q, 5, None).expect("search");
        distinct.insert(count(&kv, "docs::w"));
    }
    assert!(
        artifacts.len() >= 3,
        "only {} backups completed",
        artifacts.len()
    );
    // The backups were taken while writes landed: they captured different
    // states, each internally consistent.
    assert!(
        distinct.len() > 1,
        "every backup saw the same state; the test proved nothing about concurrency"
    );
    for (role, n) in during.iter().enumerate() {
        assert!(*n > 0, "writer {role} made no progress during backups");
    }
    println!(
        "{{\"probe\":\"writer_progress\",\"backups\":{},\"distinct_doc_counts\":{},\
         \"baseline_window_ms\":{},\"baseline_ops\":{:?},\"backup_window_ms\":{},\"during_ops\":{:?}}}",
        artifacts.len(),
        distinct.len(),
        window.as_millis(),
        baseline,
        during_elapsed.as_millis(),
        during
    );
}
