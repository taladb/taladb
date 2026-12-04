//! Report-only mixed read/write workload: concurrent readers and writers on one
//! database, with per-operation latency, per-writer counts and a commit-order
//! fairness measure. Not a gate; it reports.
//!
//! Run:
//!   cargo run -p taladb --release --example mixed_workload -- \
//!       --storage file --readers 1 --writers 4 --warmup 1 --duration 4
//!
//! `--storage`: `memory`, `file` (immediate durability, the default) or
//! `file-eventual` (`set_durability(true)`, one `flush` after the run; never
//! compare its numbers with `file`).
//! `--op`: `insert` (default; `Collection::insert` of one document with two
//! indexed fields) or `txn` (one `put` per write transaction straight on the
//! backend, timing the wait for the write slot apart from the commit).
//! `--raw PATH` writes one CSV line per measured operation.
//!
//! Latency covers every operation that overlaps the measured window, including
//! one still waiting when the window ends (it is waited for), so a starved
//! writer's longest wait is never dropped. Throughput and per-writer `ops`
//! count operations that completed inside the window. `edge_samples` says how
//! many latency samples began or ended outside it.
//!
//! Commit order: with `--op txn` each write takes its ticket while it holds the
//! write slot, so `commit_run_*` is exact. With `--op insert` the ticket is
//! taken after `insert` returns, so a preempted thread can show a spurious run
//! of 2; treat small runs there as noise.
//!
//! Prints one JSON object. After the run it checks that every acknowledged
//! write is stored exactly once: for `insert`, that indexed and unindexed
//! counts agree and every (writer, sequence) pair is present once; for `txn`,
//! that every acknowledged key is present and the next one is not. On file
//! storage it reopens the file and checks again.
//!
//! Uses only API that exists unchanged since v0.13.1, so the same file builds in
//! older trees for comparison.
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use taladb::{Collection, Database, Filter, Value};

const BUCKETS: i64 = 1000;
const BODY: &str = "mixed workload body text, about eighty bytes long, constant across runs";

struct Args {
    storage: String,
    op: String,
    readers: usize,
    writers: usize,
    warmup: f64,
    duration: f64,
    seed_docs: usize,
    dir: PathBuf,
    raw: Option<PathBuf>,
    label: String,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        storage: "file".into(),
        op: "insert".into(),
        readers: 0,
        writers: 2,
        warmup: 1.0,
        duration: 4.0,
        seed_docs: 10_000,
        dir: std::env::temp_dir(),
        raw: None,
        label: String::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let val = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let bad = |e: &dyn std::fmt::Display| format!("{flag} {val}: {e}");
        match flag.as_str() {
            "--storage" => a.storage = val,
            "--op" => a.op = val,
            "--readers" => a.readers = val.parse().map_err(|e| bad(&e))?,
            "--writers" => a.writers = val.parse().map_err(|e| bad(&e))?,
            "--warmup" => a.warmup = val.parse().map_err(|e| bad(&e))?,
            "--duration" => a.duration = val.parse().map_err(|e| bad(&e))?,
            "--seed-docs" => a.seed_docs = val.parse().map_err(|e| bad(&e))?,
            "--dir" => a.dir = PathBuf::from(val),
            "--raw" => a.raw = Some(PathBuf::from(val)),
            "--label" => a.label = val,
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    if !matches!(a.storage.as_str(), "memory" | "file" | "file-eventual") {
        return Err(format!(
            "--storage {}: memory, file or file-eventual",
            a.storage
        ));
    }
    if !matches!(a.op.as_str(), "insert" | "txn") {
        return Err(format!("--op {}: insert or txn", a.op));
    }
    if a.writers == 0 && a.readers == 0 {
        return Err("need at least one reader or writer".into());
    }
    if !(a.duration > 0.0 && a.warmup >= 0.0) {
        return Err("--duration must be > 0 and --warmup >= 0".into());
    }
    Ok(a)
}

/// One measured operation. `wait`/`commit` are only set for `--op txn`.
#[derive(Clone, Copy)]
struct Sample {
    /// Ended inside the measured window (counts toward throughput).
    completed: bool,
    start_ns: u64,
    lat_ns: u64,
    wait_ns: u64,
    commit_ns: u64,
}

#[derive(Default)]
struct WorkerOut {
    samples: Vec<Sample>,
    /// Acknowledged writes over the whole run (warm-up and tail included).
    acked: u64,
    failed: u64,
    first_error: Option<String>,
    /// (global completion ticket, writer) for every measured write.
    order: Vec<u64>,
}

struct XorShift(u64);
impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn bucket(&mut self) -> i64 {
        i64::try_from(self.next() % BUCKETS.unsigned_abs()).unwrap_or(0)
    }
}

fn doc(w: i64, s: i64, k: i64) -> Vec<(String, Value)> {
    vec![
        ("w".into(), Value::Int(w)),
        ("s".into(), Value::Int(s)),
        ("k".into(), Value::Int(k)),
        ("body".into(), Value::Str(BODY.into())),
    ]
}

fn quantile(sorted: &[u64], q: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    // Nearest rank: the smallest value with at least q of the samples at or below it.
    let rank = (q * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted.get(rank.min(sorted.len()) - 1).copied()
}

fn us(ns: Option<u64>) -> String {
    ns.map_or_else(|| "null".into(), |v| format!("{:.1}", v as f64 / 1000.0))
}

fn dist_json(values: &mut [u64]) -> String {
    values.sort_unstable();
    format!(
        "{{\"n\":{},\"p50_us\":{},\"p95_us\":{},\"p99_us\":{},\"p999_us\":{},\"max_us\":{},\"mean_us\":{}}}",
        values.len(),
        us(quantile(values, 0.50)),
        us(quantile(values, 0.95)),
        us(quantile(values, 0.99)),
        us(quantile(values, 0.999)),
        us(values.last().copied()),
        if values.is_empty() {
            "null".into()
        } else {
            format!(
                "{:.1}",
                values.iter().map(|&v| v as f64).sum::<f64>() / values.len() as f64 / 1000.0
            )
        },
    )
}

fn open(args: &Args, path: &std::path::Path) -> Result<Database, taladb::TalaDbError> {
    if args.storage == "memory" {
        Database::open_in_memory()
    } else {
        Database::open(path)
    }
}

#[allow(clippy::too_many_lines)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = args
        .dir
        .join(format!("taladb-mixed-{}-{stamp}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = Arc::new(open(&args, &path)?);
    let col = db.collection("mixed")?;
    col.create_index("k")?;
    col.create_index("w")?;

    // Seed (immediate durability, outside the measurement).
    let seed_start = Instant::now();
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let seed_w = -1;
    for start in (0..args.seed_docs).step_by(500) {
        let end = (start + 500).min(args.seed_docs);
        col.insert_many(
            (start..end)
                .map(|i| doc(seed_w, i64::try_from(i).unwrap_or(i64::MAX), rng.bucket()))
                .collect(),
        )?;
    }
    let seed_secs = seed_start.elapsed().as_secs_f64();
    if args.storage == "file-eventual" {
        db.set_durability(true);
    }

    let n = args.readers + args.writers;
    let barrier = Arc::new(Barrier::new(n + 1));
    let ticket = Arc::new(AtomicU64::new(0));
    let warm = Duration::from_secs_f64(args.warmup);
    let measure = Duration::from_secs_f64(args.duration);
    // Set after the barrier releases; every worker reads it once.
    let epoch = Arc::new(std::sync::OnceLock::<Instant>::new());

    let mut handles = Vec::with_capacity(n);
    for idx in 0..n {
        let is_writer = idx < args.writers;
        let db = Arc::clone(&db);
        let barrier = Arc::clone(&barrier);
        let ticket = Arc::clone(&ticket);
        let epoch = Arc::clone(&epoch);
        let txn_op = args.op == "txn";
        handles.push(std::thread::spawn(move || {
            let mut out = WorkerOut::default();
            // Each worker opens its own handle, as separate callers would.
            let col: Option<Collection> = match db.collection("mixed") {
                Ok(c) => Some(c),
                Err(e) => {
                    out.failed += 1;
                    out.first_error = Some(e.to_string());
                    None
                }
            };
            let mut rng = XorShift(0x2545_F491_4F6C_DD1D ^ (idx as u64 + 1).wrapping_mul(0x9E37));
            barrier.wait();
            let t0 = *epoch.wait();
            let from = t0 + warm;
            let until = from + measure;
            let Some(col) = col else {
                return out;
            };
            let w = i64::try_from(idx).unwrap_or(i64::MAX);
            let mut seq: i64 = 0;
            loop {
                let start = Instant::now();
                if start >= until {
                    break;
                }
                let (ok, wait_ns, commit_ns) = if is_writer {
                    if txn_op {
                        let r = (|| {
                            let mut txn = db.backend().begin_write()?;
                            let begun = Instant::now();
                            let key = format!("{w}:{seq}");
                            txn.put("m3_mixed_txn", key.as_bytes(), BODY.as_bytes())?;
                            // Taken while this transaction holds the slot: exact commit order.
                            let tk = ticket.fetch_add(1, Ordering::SeqCst);
                            let put_done = Instant::now();
                            txn.commit()?;
                            Ok::<_, taladb::TalaDbError>((begun, put_done, tk))
                        })();
                        match r {
                            Ok((begun, put_done, tk)) => (
                                Ok(Some(tk)),
                                (begun - start).as_nanos() as u64,
                                put_done.elapsed().as_nanos() as u64,
                            ),
                            Err(e) => (Err(e), 0, 0),
                        }
                    } else {
                        (col.insert(doc(w, seq, rng.bucket())).map(|_| None), 0, 0)
                    }
                } else {
                    (
                        col.find(Filter::Eq("k".into(), Value::Int(rng.bucket())))
                            .map(|_| None),
                        0,
                        0,
                    )
                };
                let end = Instant::now();
                match ok {
                    Ok(txn_ticket) => {
                        if is_writer {
                            out.acked += 1;
                            seq += 1;
                        }
                        let tk = match (is_writer, txn_ticket) {
                            (true, Some(tk)) => tk,
                            (true, None) => ticket.fetch_add(1, Ordering::SeqCst),
                            (false, _) => 0,
                        };
                        // Every operation overlapping the window is a latency
                        // sample; the loop stops starting new ones at `until`
                        // but waits for one in flight.
                        if end > from {
                            out.samples.push(Sample {
                                completed: end <= until,
                                start_ns: (start - t0).as_nanos() as u64,
                                lat_ns: (end - start).as_nanos() as u64,
                                wait_ns,
                                commit_ns,
                            });
                            if is_writer {
                                out.order.push(tk);
                            }
                        }
                    }
                    Err(e) => {
                        out.failed += 1;
                        out.first_error.get_or_insert_with(|| e.to_string());
                    }
                }
            }
            out
        }));
    }
    barrier.wait();
    let _ = epoch.set(Instant::now());
    let mut outs = Vec::with_capacity(n);
    for h in handles {
        outs.push(h.join().map_err(|_| "worker thread panicked")?);
    }

    let flush_start = Instant::now();
    let flush_ok = if args.storage == "file-eventual" {
        db.flush().map_err(|e| e.to_string())
    } else {
        Ok(())
    };
    let flush_ms = flush_start.elapsed().as_secs_f64() * 1000.0;

    // ---- correctness ------------------------------------------------------
    let acked_by_writer: Vec<u64> = outs.iter().take(args.writers).map(|o| o.acked).collect();
    let acked_total: u64 = acked_by_writer.iter().sum();
    let mut correctness = String::new();
    let mut ok_all = flush_ok.is_ok();
    if args.op == "insert" {
        let expected = args.seed_docs as u64 + acked_total;
        let total = col.count(Filter::All)?;
        let mut indexed_k = 0u64;
        for b in 0..BUCKETS {
            indexed_k += col.count(Filter::Eq("k".into(), Value::Int(b)))?;
        }
        // Unindexed pass: every (w, s) pair exactly once, seqs contiguous from 0.
        let mut seen: HashMap<i64, Vec<i64>> = HashMap::new();
        for d in col.find(Filter::All)? {
            let (Some(Value::Int(w)), Some(Value::Int(s))) = (d.get("w"), d.get("s")) else {
                continue;
            };
            seen.entry(*w).or_default().push(*s);
        }
        let mut dup = 0u64;
        let mut missing = 0u64;
        let mut per_writer_indexed_ok = true;
        for (wi, &acked) in acked_by_writer.iter().enumerate() {
            let w = i64::try_from(wi)?;
            let mut s = seen.remove(&w).unwrap_or_default();
            s.sort_unstable();
            let before = s.len();
            s.dedup();
            dup += (before - s.len()) as u64;
            let expect_set: Vec<i64> = (0..i64::try_from(acked)?).collect();
            missing += expect_set
                .iter()
                .filter(|x| s.binary_search(x).is_err())
                .count() as u64;
            if col.count(Filter::Eq("w".into(), Value::Int(w)))? != acked {
                per_writer_indexed_ok = false;
            }
        }
        let seed_rows = seen.remove(&-1).map_or(0, |v| v.len() as u64);
        let stray = seen.values().map(|v| v.len() as u64).sum::<u64>();
        let reopen_total = if args.storage == "memory" {
            None
        } else {
            drop(col);
            drop(Arc::try_unwrap(db).map_err(|_| "database still shared")?);
            let db = Database::open(&path)?;
            Some(db.collection("mixed")?.count(Filter::All)?)
        };
        let ok = total == expected
            && indexed_k == total
            && dup == 0
            && missing == 0
            && stray == 0
            && seed_rows == args.seed_docs as u64
            && per_writer_indexed_ok
            && reopen_total.is_none_or(|t| t == expected);
        ok_all &= ok;
        write!(
            correctness,
            "{{\"ok\":{ok},\"expected_total\":{expected},\"total\":{total},\"indexed_k_total\":{indexed_k},\
             \"duplicates\":{dup},\"missing\":{missing},\"stray\":{stray},\"seed_rows\":{seed_rows},\
             \"per_writer_indexed_count_ok\":{per_writer_indexed_ok},\"reopen_total\":{}}}",
            reopen_total.map_or_else(|| "null".into(), |t| t.to_string())
        )?;
    } else {
        // Every acknowledged txn put a distinct key `{writer}:{seq}` with seq
        // from 0; the key after each writer's last acknowledged one must not
        // exist (nothing committed that was not acknowledged).
        let check = |db: &Database| -> Result<(u64, u64), taladb::TalaDbError> {
            let rtxn = db.backend().begin_read()?;
            let (mut stored, mut extra) = (0u64, 0u64);
            for (wi, &acked) in acked_by_writer.iter().enumerate() {
                for s in 0..acked {
                    if rtxn
                        .get("m3_mixed_txn", format!("{wi}:{s}").as_bytes())?
                        .is_some()
                    {
                        stored += 1;
                    }
                }
                if rtxn
                    .get("m3_mixed_txn", format!("{wi}:{acked}").as_bytes())?
                    .is_some()
                {
                    extra += 1;
                }
            }
            Ok((stored, extra))
        };
        let (stored, extra) = check(&db)?;
        drop(col);
        drop(Arc::try_unwrap(db).map_err(|_| "database still shared")?);
        let reopened = if args.storage == "memory" {
            None
        } else {
            Some(check(&Database::open(&path)?)?)
        };
        let ok = stored == acked_total
            && extra == 0
            && reopened.is_none_or(|(s, x)| s == acked_total && x == 0);
        ok_all &= ok;
        write!(
            correctness,
            "{{\"ok\":{ok},\"acked\":{acked_total},\"stored\":{stored},\"unacknowledged_extra\":{extra},\"reopen_stored\":{}}}",
            reopened.map_or_else(|| "null".into(), |(s, _)| s.to_string())
        )?;
    }
    let _ = std::fs::remove_file(&path);

    // ---- statistics -------------------------------------------------------
    let secs = args.duration;
    let mut write_lat: Vec<u64> = Vec::new();
    let mut read_lat: Vec<u64> = Vec::new();
    let mut wait: Vec<u64> = Vec::new();
    let mut commit: Vec<u64> = Vec::new();
    let mut per_writer = Vec::new();
    let mut order: Vec<(u64, usize)> = Vec::new();
    for (i, o) in outs.iter().enumerate() {
        let mut lat: Vec<u64> = o.samples.iter().map(|s| s.lat_ns).collect();
        if i < args.writers {
            write_lat.extend(&lat);
            wait.extend(o.samples.iter().map(|s| s.wait_ns));
            commit.extend(o.samples.iter().map(|s| s.commit_ns));
            order.extend(o.order.iter().map(|&t| (t, i)));
            per_writer.push(format!(
                "{{\"writer\":{i},\"ops\":{},\"latency_samples\":{},\"acked_total\":{},\"failed\":{},\"latency\":{}}}",
                o.samples.iter().filter(|s| s.completed).count(),
                o.samples.len(),
                o.acked,
                o.failed,
                dist_json(&mut lat)
            ));
        } else {
            read_lat.extend(&lat);
        }
    }
    // Commit-order runs: how many consecutive acknowledged writes came from the
    // same writer. Strict turns give 1; barging gives long runs.
    order.sort_unstable();
    let mut runs: Vec<u64> = Vec::new();
    let mut prev: Option<usize> = None;
    for &(_, w) in &order {
        if prev == Some(w) {
            if let Some(last) = runs.last_mut() {
                *last += 1;
            }
        } else {
            runs.push(1);
        }
        prev = Some(w);
    }
    let run_mean = if runs.is_empty() {
        "null".to_string()
    } else {
        format!("{:.3}", runs.iter().sum::<u64>() as f64 / runs.len() as f64)
    };
    let run_max = runs
        .iter()
        .max()
        .map_or_else(|| "null".into(), u64::to_string);
    runs.sort_unstable();
    let run_p99 = quantile(&runs, 0.99).map_or_else(|| "null".into(), |v| v.to_string());
    let counts: Vec<usize> = outs
        .iter()
        .take(args.writers)
        .map(|o| o.samples.iter().filter(|s| s.completed).count())
        .collect();
    let fairness = match (counts.iter().min(), counts.iter().max()) {
        (Some(&lo), Some(&hi)) if hi > 0 => format!("{:.4}", lo as f64 / hi as f64),
        _ => "null".into(),
    };
    let failed: u64 = outs.iter().map(|o| o.failed).sum();
    let first_error = outs
        .iter()
        .find_map(|o| o.first_error.clone())
        .map_or_else(|| "null".into(), |e| format!("{e:?}"));

    if let Some(raw) = &args.raw {
        let mut f = std::io::BufWriter::new(std::fs::File::create(raw)?);
        writeln!(f, "kind,worker,start_ns,lat_ns,wait_ns,commit_ns,completed")?;
        for (i, o) in outs.iter().enumerate() {
            let kind = if i < args.writers { "w" } else { "r" };
            for s in &o.samples {
                writeln!(
                    f,
                    "{kind},{i},{},{},{},{},{}",
                    s.start_ns,
                    s.lat_ns,
                    s.wait_ns,
                    s.commit_ns,
                    u8::from(s.completed)
                )?;
            }
        }
        f.flush()?;
    }

    let completed = |range: std::ops::Range<usize>| -> usize {
        outs.get(range)
            .unwrap_or_default()
            .iter()
            .map(|o| o.samples.iter().filter(|s| s.completed).count())
            .sum()
    };
    let wops = completed(0..args.writers);
    let rops = completed(args.writers..outs.len());
    let edge_samples = write_lat.len() + read_lat.len() - wops - rops;
    let txn_extra = if args.op == "txn" {
        format!(
            ",\"write_slot_wait\":{},\"write_put_commit\":{}",
            dist_json(&mut wait),
            dist_json(&mut commit)
        )
    } else {
        String::new()
    };
    println!(
        "{{\"harness\":\"mixed_workload\",\"label\":{:?},\"storage\":{:?},\"op\":{:?},\"readers\":{},\"writers\":{},\
         \"warmup_s\":{},\"duration_s\":{},\"seed_docs\":{},\"seed_s\":{:.3},\"cpus\":{},\"os\":{:?},\"arch\":{:?},\
         \"write_ops\":{wops},\"read_ops\":{rops},\"write_ops_per_s\":{:.1},\"read_ops_per_s\":{:.1},\
         \"total_ops_per_s\":{:.1},\"edge_samples\":{edge_samples},\"failed\":{failed},\"first_error\":{first_error},\
         \"write\":{},\"read\":{}{txn_extra},\"per_writer\":[{}],\"writer_count_min_over_max\":{fairness},\
         \"commit_run_mean\":{run_mean},\"commit_run_p99\":{run_p99},\"commit_run_max\":{run_max},\
         \"flush_ms\":{:.2},\"flush_ok\":{},\"correctness\":{correctness},\"ok\":{}}}",
        args.label,
        args.storage,
        args.op,
        args.readers,
        args.writers,
        args.warmup,
        args.duration,
        args.seed_docs,
        seed_secs,
        std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        std::env::consts::OS,
        std::env::consts::ARCH,
        wops as f64 / secs,
        rops as f64 / secs,
        (wops + rops) as f64 / secs,
        dist_json(&mut write_lat),
        dist_json(&mut read_lat),
        per_writer.join(","),
        flush_ms,
        flush_ok.is_ok(),
        ok_all && failed == 0,
    );
    if ok_all && failed == 0 {
        Ok(())
    } else {
        Err("correctness check failed or operations failed".into())
    }
}
