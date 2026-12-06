//! v0.14.0 M4-A (RB-04): how the redb page cache (`storage_cache_bytes`)
//! changes memory and latency. Synthetic data only; not a supported tool.
//!
//! Databases come from `backup_memory build` (the M0/M1/M2 fixture). Run one
//! process per measurement under `/usr/bin/time -l` (macOS) or `-v` (Linux)
//! for peak RSS; heap figures come from a counting global allocator and cover
//! redb's page cache, which is heap-allocated.
//!
//! ```text
//! reads  <db> <cache_mib|default> <iters>          read-only: safe on any database
//! writes <db> <cache_mib|default> <iters>          writes a scratch collection: use a copy
//! mixed  <db> <cache_mib|default> <secs>           4 reader threads + 1 writer: use a copy
//! ```
//!
//! Every phase prints one JSON line.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use taladb::{
    Database, Filter, Update, Value, VectorQueryOptions, VectorSearchMode, fts::HybridQuery,
};

struct Counting;
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

fn grew(n: usize) {
    let now = LIVE.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's layout and
// pointer unchanged; the counters only observe sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        // SAFETY: forwarded unchanged; the caller upholds `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: forwarded unchanged; `ptr` came from this allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size >= layout.size() {
            grew(new_size - layout.size());
        } else {
            LIVE.fetch_sub((layout.size() - new_size) as u64, Ordering::Relaxed);
        }
        // SAFETY: forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

type R<T> = Result<T, Box<dyn std::error::Error>>;

fn cache_arg(s: &str) -> R<Option<usize>> {
    Ok(if s == "default" {
        None
    } else {
        Some(s.parse::<usize>()? * 1024 * 1024)
    })
}

fn open(path: &Path, cache: Option<usize>) -> R<(Database, f64)> {
    let t = Instant::now();
    let db = Database::open_with_storage_cache(path, cache)?;
    Ok((db, t.elapsed().as_secs_f64() * 1e3))
}

/// Median and 95th percentile of `iters` timed calls, in ms.
fn time(iters: usize, mut f: impl FnMut(usize) -> R<()>) -> R<(f64, f64)> {
    let mut v = Vec::with_capacity(iters);
    for i in 0..iters {
        let t = Instant::now();
        f(i)?;
        v.push(t.elapsed().as_secs_f64() * 1e3);
    }
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    Ok((at(0.5), at(0.95)))
}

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
    fn vec(&mut self, d: usize) -> Vec<f32> {
        (0..d)
            .map(|_| ((self.next() >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0)
            .collect()
    }
}

fn dims(db: &Database) -> R<usize> {
    let docs = db
        .collection("docs")?
        .find(Filter::Eq("n".into(), Value::Int(0)))?;
    let doc = docs.first().ok_or("fixture has no doc n=0")?;
    match doc.get("emb") {
        Some(Value::Array(a)) => Ok(a.len()),
        _ => Err("fixture doc has no embedding".into()),
    }
}

fn json_case(name: &str, (p50, p95): (f64, f64)) -> String {
    format!("\"{name}\":{{\"p50_ms\":{p50:.4},\"p95_ms\":{p95:.4}}}")
}

fn reads(path: &Path, cache: Option<usize>, iters: usize) -> R<()> {
    let heap_start = LIVE.load(Ordering::Relaxed);
    let (db, open_ms) = open(path, cache)?;
    let docs = db.collection("docs")?;
    let t = Instant::now();
    let first = docs.count(Filter::Eq("category".into(), Value::Str("memo".into())))?;
    let first_query_ms = t.elapsed().as_secs_f64() * 1e3;
    let d = dims(&db)?;
    let mut rng = Rng(0x5EED_CAFE_F00D_0001);
    let queries: Vec<Vec<f32>> = (0..32).map(|_| rng.vec(d)).collect();
    // A ready HNSW graph answers an ANN query on the `hnsw` path; a flat
    // index answers it exactly.
    let probe = VectorQueryOptions {
        mode: VectorSearchMode::Ann,
        ..Default::default()
    };
    // A flat index refuses ANN mode outright: that also means "not HNSW".
    let hnsw = docs
        .search_vectors("emb", &queries[0], 10, None, &probe)
        .is_ok_and(|r| r.execution.path == "hnsw");
    let mut cases = vec![
        json_case(
            "find_indexed_eq",
            time(iters, |i| {
                let cat = ["news", "blog", "paper", "note", "memo"][i % 5];
                docs.find(Filter::Eq("category".into(), Value::Str(cat.into())))?;
                Ok(())
            })?,
        ),
        json_case(
            "count_indexed_eq",
            time(iters, |i| {
                let cat = ["news", "blog", "paper", "note", "memo"][i % 5];
                docs.count(Filter::Eq("category".into(), Value::Str(cat.into())))?;
                Ok(())
            })?,
        ),
        json_case(
            "vector_exact_top10",
            time(iters, |i| {
                let o = VectorQueryOptions {
                    mode: VectorSearchMode::Exact,
                    ..Default::default()
                };
                docs.search_vectors("emb", &queries[i % 32], 10, None, &o)?;
                Ok(())
            })?,
        ),
        json_case(
            "bm25_top10",
            time(iters, |i| {
                let q = ["river lantern", "archive harbor", "quartz meadow ember"][i % 3];
                docs.search_text("body", q, 10)?;
                Ok(())
            })?,
        ),
        json_case(
            "hybrid_top10",
            time(iters, |i| {
                docs.hybrid_search(HybridQuery::new(
                    "body",
                    ["river lantern", "archive harbor"][i % 2],
                    "emb",
                    &queries[i % 32],
                    10,
                ))?;
                Ok(())
            })?,
        ),
    ];
    if hnsw {
        cases.push(json_case(
            "vector_hnsw_top10",
            time(iters, |i| {
                let o = VectorQueryOptions {
                    mode: VectorSearchMode::Ann,
                    ..Default::default()
                };
                let r = docs.search_vectors("emb", &queries[i % 32], 10, None, &o)?;
                if r.execution.path != "hnsw" {
                    return Err(format!("ANN not used: {}", r.execution.path).into());
                }
                Ok(())
            })?,
        ));
    }
    let peak = PEAK.load(Ordering::Relaxed);
    db.close()?;
    drop(db);
    // Reopen and answer one query, cold for this process's cache.
    let (db, reopen_ms) = open(path, cache)?;
    let t = Instant::now();
    db.collection("docs")?
        .count(Filter::Eq("category".into(), Value::Str("news".into())))?;
    let reopen_query_ms = t.elapsed().as_secs_f64() * 1e3;
    db.close()?;
    println!(
        "{{\"phase\":\"reads\",\"cache_bytes\":{},\"hnsw\":{hnsw},\"open_ms\":{open_ms:.3},\"first_query_ms\":{first_query_ms:.3},\"first_count\":{first},\"reopen_plus_query_ms\":{:.3},{},\"peak_heap_bytes\":{},\"heap_at_start\":{heap_start}}}",
        cache.map_or("null".into(), |c| c.to_string()),
        reopen_ms + reopen_query_ms,
        cases.join(","),
        PEAK.load(Ordering::Relaxed).max(peak),
    );
    Ok(())
}

fn scratch_doc(i: usize, d: usize, rng: &mut Rng) -> Vec<(String, Value)> {
    vec![
        ("n".into(), Value::Int(i as i64)),
        ("body".into(), Value::Str(format!("scratch river {i}"))),
        (
            "emb".into(),
            Value::Array(
                rng.vec(d)
                    .into_iter()
                    .map(|x| Value::Float(f64::from(x)))
                    .collect(),
            ),
        ),
    ]
}

fn writes(path: &Path, cache: Option<usize>, iters: usize) -> R<()> {
    let (db, _) = open(path, cache)?;
    let d = dims(&db)?;
    let col = db.collection("scratch")?;
    col.create_index("n")?;
    col.create_vector_index("emb", d, None, None)?;
    let mut rng = Rng(0x5EED_CAFE_F00D_0002);
    let insert = time(iters, |i| {
        col.insert(scratch_doc(i, d, &mut rng))?;
        Ok(())
    })?;
    let mut next = iters;
    let batches = (iters / 10).max(5);
    let insert_many = time(batches, |_| {
        let docs = (0..100)
            .map(|k| scratch_doc(next + k, d, &mut rng))
            .collect();
        next += 100;
        col.insert_many(docs)?;
        Ok(())
    })?;
    let update = time(iters, |i| {
        col.update_one(
            Filter::Eq("n".into(), Value::Int(i as i64)),
            Update::Set(vec![("seen".into(), Value::Int(1))]),
        )?;
        Ok(())
    })?;
    let delete = time(iters, |i| {
        col.delete_one(Filter::Eq("n".into(), Value::Int(i as i64)))?;
        Ok(())
    })?;
    db.close()?;
    println!(
        "{{\"phase\":\"writes\",\"cache_bytes\":{},{},{},{},{},\"insert_many_batch\":100,\"peak_heap_bytes\":{}}}",
        cache.map_or("null".into(), |c| c.to_string()),
        json_case("insert_one", insert),
        json_case("insert_many_100", insert_many),
        json_case("update_one_indexed", update),
        json_case("delete_one_indexed", delete),
        PEAK.load(Ordering::Relaxed),
    );
    Ok(())
}

fn mixed(path: &Path, cache: Option<usize>, secs: u64) -> R<()> {
    let (db, _) = open(path, cache)?;
    let d = dims(&db)?;
    let db = Arc::new(db);
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    for r in 0..4u64 {
        let (db, stop, reads) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&reads));
        handles.push(std::thread::spawn(move || -> Result<(), String> {
            let docs = db.collection("docs").map_err(|e| e.to_string())?;
            let mut rng = Rng(0x5EED_0000_0000_0010 + r);
            while !stop.load(Ordering::Relaxed) {
                let q = rng.vec(d);
                docs.find_nearest("emb", &q, 10, None)
                    .map_err(|e| e.to_string())?;
                docs.search_text("body", "river lantern", 10)
                    .map_err(|e| e.to_string())?;
                reads.fetch_add(2, Ordering::Relaxed);
            }
            Ok(())
        }));
    }
    let col = db.collection("scratch_mixed")?;
    let mut rng = Rng(0x5EED_CAFE_F00D_0003);
    let (mut writes, mut slowest) = (0u64, Duration::ZERO);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        let t = Instant::now();
        col.insert(scratch_doc(writes as usize, d, &mut rng))?;
        slowest = slowest.max(t.elapsed());
        writes += 1;
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().map_err(|_| "reader panicked")??;
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "{{\"phase\":\"mixed\",\"cache_bytes\":{},\"secs\":{elapsed:.2},\"reader_threads\":4,\"reads_per_s\":{:.1},\"writes_per_s\":{:.1},\"slowest_write_ms\":{:.3},\"peak_heap_bytes\":{}}}",
        cache.map_or("null".into(), |c| c.to_string()),
        reads.load(Ordering::Relaxed) as f64 / elapsed,
        writes as f64 / elapsed,
        slowest.as_secs_f64() * 1e3,
        PEAK.load(Ordering::Relaxed),
    );
    Ok(())
}

fn main() -> R<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize| args.get(i).map(String::as_str).ok_or("missing argument");
    let path = Path::new(arg(2)?);
    let cache = cache_arg(arg(3)?)?;
    match arg(1)? {
        "reads" => reads(path, cache, arg(4)?.parse()?),
        "writes" => writes(path, cache, arg(4)?.parse()?),
        "mixed" => mixed(path, cache, arg(4)?.parse()?),
        other => Err(format!("unknown phase {other}").into()),
    }
}
