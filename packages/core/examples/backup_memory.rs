//! v0.14.0 M1 memory and storage measurements for the internal streaming
//! backup and restore engine. Synthetic data only. Needs the unstable
//! `backup-internals` feature; not a supported tool.
//!
//! Run each phase as its own process (under `/usr/bin/time -l` on macOS or
//! `-v` on Linux) so that peak RSS is per phase. Every phase prints one JSON
//! line. Heap figures come from a counting global allocator: `peak_heap` is
//! the high-water mark of live heap bytes in this process, which covers
//! TalaDB's buffers and redb's page cache (heap-allocated) but not the OS page
//! cache or memory-mapped I/O.
//!
//! ```text
//! build   <db> <docs> <dims> <flat|hnsw>
//! backup  <db> <out> [step_bytes]          streaming job -> file
//! backup2 <db> [step_bytes]                two passes: source cache vs engine memory
//! export  <db> <out>                       existing export_snapshot (baseline)
//! restore <in> <dest> [cache_mib]          streaming job -> new file (staging + publish)
//! legacy  <in>                             existing restore_from_snapshot (in memory, baseline)
//! churn   <db> <commits>                   file growth while a backup holds its snapshot
//! cancel  <db>                             cancellation latency mid-backup
//! verify  <db> <restored> [src-pass] [dest-pass]   KV digests equal
//!
//! M2, the encrypted and authenticated container (`TDBK`). `<key>` is `raw`
//! (a fixed synthetic 32-byte key) or `pass` (a synthetic passphrase,
//! PBKDF2 600,000 iterations). `<src-pass>`/`<dest-pass>` = `-` for a
//! plaintext database, anything else is the database passphrase.
//!
//! ebuild   <db> <src-pass> <docs> <dims> <flat|hnsw>   encrypted source
//! bigrec   <db> <count> <mib>                          near-limit records
//! sbackup  <db> <src-pass> <out> <key> [step_bytes]
//! sbackup2 <db> <src-pass> <key> [step_bytes]          source cache vs engine
//! sverify  <in> <key>
//! srestore <in> <dest> <dest-pass> <key> [cache_mib]
//! scancel  <db> <src-pass>
//! ```
//!
//! `TALADB_STORAGE_CACHE_MIB` sets the source database's redb page cache for
//! the `s*` phases (v0.14.0 M4-A); unset keeps redb's default.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use taladb::backup::{BackupStep, RestoreJob, RestoreOptions, StepBudget, begin_backup};
use taladb::{Database, GraphOptions, Value, VectorMetric};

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
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: `ptr` came from this allocator with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
        grew(new_size);
        // SAFETY: `ptr` came from this allocator with `layout`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

type R<T> = Result<T, Box<dyn std::error::Error>>;

fn reset_peak() {
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}
fn peak() -> u64 {
    PEAK.load(Ordering::Relaxed)
}
fn live() -> u64 {
    LIVE.load(Ordering::Relaxed)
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
    fn f32(&mut self) -> f32 {
        ((self.next() >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
}

const WORDS: &[&str] = &[
    "river", "mountain", "archive", "lantern", "harbor", "vector", "orchid", "granite", "meadow",
    "signal", "copper", "willow", "canyon", "ember", "glacier", "quartz", "saffron", "tundra",
];
const CATS: &[&str] = &["news", "blog", "paper", "note", "memo"];

fn emb(rng: &mut Rng, d: usize) -> Value {
    Value::Array((0..d).map(|_| Value::Float(f64::from(rng.f32()))).collect())
}

fn text(rng: &mut Rng, n: usize) -> String {
    (0..n)
        .map(|_| WORDS[(rng.next() % WORDS.len() as u64) as usize])
        .collect::<Vec<_>>()
        .join(" ")
}

/// The M0 scale fixture, unchanged, so M0 and M1 numbers compare.
fn build(path: &Path, n: usize, dims: usize, kind: &str) -> R<()> {
    let _ = std::fs::remove_file(path);
    let db = Database::open(path)?;
    build_into(&db, path, n, dims, kind, "build")
}

fn build_into(db: &Database, path: &Path, n: usize, dims: usize, kind: &str, phase: &str) -> R<()> {
    db.set_durability(true);
    let c = db.collection("docs")?;
    c.create_index("category")?;
    c.create_fts_index("body")?;
    c.create_vector_index("emb", dims, Some(VectorMetric::Cosine), None)?;
    db.collection("meta_small")?
        .insert(vec![("k".into(), Value::Str("v".into()))])?;
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    let t = Instant::now();
    let mut i = 0;
    while i < n {
        let m = 500.min(n - i);
        let items: Vec<Vec<(String, Value)>> = (0..m)
            .map(|k| {
                let len = [8usize, 32, 128, 512][(i + k) % 4];
                vec![
                    ("title".to_string(), Value::Str(format!("doc {}", i + k))),
                    ("body".to_string(), Value::Str(text(&mut rng, len))),
                    (
                        "category".to_string(),
                        Value::Str(CATS[(rng.next() % 5) as usize].into()),
                    ),
                    ("n".to_string(), Value::Int((i + k) as i64)),
                    (
                        "meta".to_string(),
                        Value::Object(vec![
                            ("src".into(), Value::Str("synthetic".into())),
                            (
                                "lvl".into(),
                                Value::Array(vec![Value::Int(1), Value::Float(2.5)]),
                            ),
                        ]),
                    ),
                    ("emb".to_string(), emb(&mut rng, dims)),
                ]
            })
            .collect();
        c.insert_many(items)?;
        i += m;
    }
    if kind == "hnsw" {
        let p = c.begin_vector_build(
            "emb",
            Some(GraphOptions {
                m: 16,
                ef_construction: 100,
                ..Default::default()
            }),
        )?;
        let mut p = c.step_vector_build("emb", &p.id, 1000)?;
        while p.state == "building" {
            p = c.step_vector_build("emb", &p.id, 1000)?;
        }
    }
    db.flush()?;
    let build_s = t.elapsed().as_secs_f64();
    db.close()?;
    println!(
        "{{\"phase\":\"{phase}\",\"docs\":{n},\"dims\":{dims},\"kind\":\"{kind}\",\"build_s\":{build_s:.2},\"file_bytes\":{}}}",
        std::fs::metadata(path)?.len()
    );
    Ok(())
}

fn backup(db_path: &Path, out: &Path, step_bytes: usize) -> R<()> {
    let db = Database::open(db_path)?;
    let file_before = std::fs::metadata(db_path)?.len();
    reset_peak();
    let base = live();
    let t = Instant::now();
    let mut job = begin_backup(&db)?;
    let mut w = BufWriter::with_capacity(64 * 1024, std::fs::File::create(out)?);
    let budget = StepBudget {
        max_bytes: step_bytes,
        max_records: usize::MAX,
    };
    let (mut steps, mut slowest, mut largest_step) = (0u64, Duration::ZERO, 0u64);
    let mut last = 0u64;
    let progress = loop {
        let s = Instant::now();
        let step = job.step(&mut w, budget)?;
        slowest = slowest.max(s.elapsed());
        steps += 1;
        let p = match step {
            BackupStep::Pending(p) | BackupStep::Finished(p) => p,
        };
        largest_step = largest_step.max(p.bytes_written - last);
        last = p.bytes_written;
        if matches!(step, BackupStep::Finished(_)) {
            break p;
        }
    };
    w.flush()?;
    w.get_ref().sync_all()?;
    let secs = t.elapsed().as_secs_f64();
    let largest_record = largest_record(&db)?;
    println!(
        "{{\"phase\":\"backup\",\"step_bytes\":{step_bytes},\"payload_bytes\":{},\"tables\":{},\"entries\":{},\
         \"steps\":{steps},\"slowest_step_ms\":{:.2},\"largest_step_bytes\":{largest_step},\"largest_record_bytes\":{largest_record},\
         \"secs\":{secs:.2},\"peak_heap_bytes\":{},\"heap_at_start\":{base},\"source_file_bytes\":{file_before}}}",
        progress.bytes_written,
        progress.tables_total,
        progress.entries_done,
        slowest.as_secs_f64() * 1e3,
        peak()
    );
    Ok(())
}

/// Two backups in one process. The first warms redb's page cache for the
/// source (heap-allocated, up to redb's 1 GiB default, which TalaDB does not
/// change); the second pass's peak above its starting heap is then the
/// engine's own working memory, separated from the source cache.
fn backup_twice(db_path: &Path, step_bytes: usize) -> R<()> {
    let db = Database::open(db_path)?;
    let budget = StepBudget {
        max_bytes: step_bytes,
        max_records: usize::MAX,
    };
    let run = |db: &Database| -> R<u64> {
        let mut job = begin_backup(db)?;
        let mut w = BufWriter::with_capacity(64 * 1024, std::io::sink());
        loop {
            match job.step(&mut w, budget)? {
                BackupStep::Pending(_) => {}
                BackupStep::Finished(p) => return Ok(p.bytes_written),
            }
        }
    };
    let base = live();
    reset_peak();
    let bytes = run(&db)?;
    let first_peak = peak();
    let warm = live();
    reset_peak();
    run(&db)?;
    let second_peak = peak();
    println!(
        "{{\"phase\":\"backup_twice\",\"step_bytes\":{step_bytes},\"payload_bytes\":{bytes},\"heap_before\":{base},\
         \"first_pass_peak_heap\":{first_peak},\"heap_after_first_pass\":{warm},\"second_pass_peak_heap\":{second_peak},\
         \"engine_working_heap\":{}}}",
        second_peak - warm
    );
    Ok(())
}

/// The largest single record (key + value + 8) in the database.
fn largest_record(db: &Database) -> R<u64> {
    let txn = db.backend().begin_read()?;
    let mut max = 0u64;
    for t in txn.list_tables()? {
        txn.scan(
            &t,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
            &mut |k, v| {
                max = max.max((k.len() + v.len() + 8) as u64);
                Ok(taladb::engine::ScanFlow::Continue)
            },
        )?;
    }
    Ok(max)
}

fn export(db_path: &Path, out: &Path) -> R<()> {
    let db = Database::open(db_path)?;
    reset_peak();
    let t = Instant::now();
    let snap = db.export_snapshot()?;
    let export_s = t.elapsed().as_secs_f64();
    std::fs::write(out, &snap)?;
    println!(
        "{{\"phase\":\"export_snapshot\",\"payload_bytes\":{},\"secs\":{export_s:.2},\"peak_heap_bytes\":{}}}",
        snap.len(),
        peak()
    );
    Ok(())
}

fn restore(input: &Path, dest: &Path, cache_mib: usize) -> R<()> {
    let _ = std::fs::remove_file(dest);
    reset_peak();
    let t = Instant::now();
    let options = RestoreOptions {
        staging_cache_bytes: Some(cache_mib * 1024 * 1024),
        ..RestoreOptions::default()
    };
    let mut job = RestoreJob::to_path(dest, &options)?;
    let mut f = std::fs::File::open(input)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let (mut steps, mut slowest) = (0u64, Duration::ZERO);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let s = Instant::now();
        job.push(&buf[..n])?;
        slowest = slowest.max(s.elapsed());
        steps += 1;
    }
    let fs = Instant::now();
    job.finish()?;
    let finish_s = fs.elapsed().as_secs_f64();
    let secs = t.elapsed().as_secs_f64();
    let heap = peak();
    let t2 = Instant::now();
    let db = Database::open(dest)?;
    let docs = db.collection("docs")?.count(taladb::Filter::All)?;
    println!(
        "{{\"phase\":\"restore\",\"staging_cache_bytes\":{},\"fragment_bytes\":1048576,\"steps\":{steps},\
         \"slowest_step_ms\":{:.2},\"finish_s\":{finish_s:.2},\"secs\":{secs:.2},\"peak_heap_bytes\":{heap},\
         \"restored_file_bytes\":{},\"open_and_count_ms\":{:.1},\"docs\":{docs}}}",
        cache_mib * 1024 * 1024,
        slowest.as_secs_f64() * 1e3,
        std::fs::metadata(dest)?.len(),
        t2.elapsed().as_secs_f64() * 1e3
    );
    Ok(())
}

fn legacy(input: &Path) -> R<()> {
    reset_peak();
    let t = Instant::now();
    let bytes = std::fs::read(input)?;
    let db = Database::restore_from_snapshot(&bytes)?;
    let secs = t.elapsed().as_secs_f64();
    let docs = db.collection("docs")?.count(taladb::Filter::All)?;
    println!(
        "{{\"phase\":\"legacy_restore_in_memory\",\"input_bytes\":{},\"secs\":{secs:.2},\"peak_heap_bytes\":{},\"docs\":{docs}}}",
        bytes.len(),
        peak()
    );
    Ok(())
}

/// File growth while a backup holds its read transaction: `commits` single
/// updates with and without a backup in flight.
fn churn(db_path: &Path, commits: usize) -> R<()> {
    let run = |hold: bool| -> R<(u64, f64)> {
        let db = Database::open(db_path)?;
        let c = db.collection("docs")?;
        let before = std::fs::metadata(db_path)?.len();
        let job = if hold { Some(begin_backup(&db)?) } else { None };
        let t = Instant::now();
        let mut rng = Rng(5);
        for i in 0..commits {
            c.update_many(
                taladb::Filter::Eq("n".into(), Value::Int((i % 1000) as i64)),
                taladb::Update::Set(vec![("emb".into(), emb(&mut rng, 768))]),
            )?;
        }
        let rate = commits as f64 / t.elapsed().as_secs_f64();
        drop(job);
        db.close()?;
        Ok((std::fs::metadata(db_path)?.len() - before, rate))
    };
    let (growth_without, rate_without) = run(false)?;
    let (growth_with, rate_with) = run(true)?;
    println!(
        "{{\"phase\":\"churn\",\"commits\":{commits},\"file_growth_without_backup\":{growth_without},\
         \"file_growth_with_backup_held\":{growth_with},\"commits_per_s_without\":{rate_without:.1},\
         \"commits_per_s_with_backup_held\":{rate_with:.1}}}"
    );
    Ok(())
}

/// Latency from `cancel()` on another thread to the step returning, and from
/// then until compaction (which needs no live read transaction) succeeds.
fn cancel(db_path: &Path) -> R<()> {
    let db = Database::open(db_path)?;
    let mut samples = Vec::new();
    for _ in 0..5 {
        let mut job = begin_backup(&db)?;
        let token = job.cancel_token();
        let mut sink = std::io::sink();
        // Get well into the data first.
        for _ in 0..20 {
            job.step(&mut sink, StepBudget::default())?;
        }
        let cancelled_at = std::sync::Arc::new(std::sync::Mutex::new(None));
        let at = std::sync::Arc::clone(&cancelled_at);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            *at.lock().expect("lock") = Some(Instant::now());
            token.cancel();
        });
        // One very large step, so the cancel lands mid-step.
        let r = job.step(
            &mut sink,
            StepBudget {
                max_bytes: usize::MAX,
                max_records: usize::MAX,
            },
        );
        let returned = Instant::now();
        canceller.join().expect("canceller");
        assert!(r.is_err(), "cancelled step must fail");
        let at = cancelled_at.lock().expect("lock").expect("set");
        let latency = returned.saturating_duration_since(at);
        let t = Instant::now();
        db.compact()?;
        samples.push((latency.as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3));
    }
    let lat: Vec<String> = samples.iter().map(|s| format!("{:.3}", s.0)).collect();
    println!(
        "{{\"phase\":\"cancel\",\"cancel_to_return_ms\":[{}],\"transaction_released\":true}}",
        lat.join(",")
    );
    Ok(())
}

fn verify(a: &Path, b: &Path, a_pass: &str, b_pass: &str) -> R<()> {
    let digest = |p: &Path, pass: &str| -> R<(u64, u64)> {
        let db = open_src(p, pass)?;
        let txn = db.backend().begin_read()?;
        let (mut h, mut n) = (0xcbf2_9ce4_8422_2325u64, 0u64);
        let mut mix = |bytes: &[u8]| {
            for x in (bytes.len() as u64).to_le_bytes().iter().chain(bytes) {
                h ^= u64::from(*x);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
        };
        for t in txn.list_tables()? {
            mix(t.as_bytes());
            txn.scan(
                &t,
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
                &mut |k, v| {
                    mix(k);
                    mix(v);
                    n += 1;
                    Ok(taladb::engine::ScanFlow::Continue)
                },
            )?;
        }
        Ok((h, n))
    };
    let (x, y) = (digest(a, a_pass)?, digest(b, b_pass)?);
    println!(
        "{{\"phase\":\"verify\",\"source_digest\":\"{:016x}\",\"restored_digest\":\"{:016x}\",\"entries\":{},\"equal\":{}}}",
        x.0,
        y.0,
        x.1,
        x == y
    );
    if x != y {
        return Err("restored database differs from the source".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// M2: encrypted container
// ---------------------------------------------------------------------------

use taladb::backup::container::BackupKey;
use taladb::backup::secure::{
    BackupOptions, SecureBackupStep, SecureRestoreJob, SecureRestoreOptions, VerifyOptions,
    begin_secure_backup, verify_backup,
};

const RAW_KEY: [u8; 32] = [0x42; 32];
const PASSPHRASE: &str = "synthetic benchmark passphrase";

fn key(kind: &str) -> R<BackupKey<'static>> {
    match kind {
        "raw" => Ok(BackupKey::Raw(&RAW_KEY)),
        "pass" => Ok(BackupKey::Passphrase(PASSPHRASE)),
        k => Err(format!("unknown key kind {k}").into()),
    }
}

/// The source's redb page cache: `TALADB_STORAGE_CACHE_MIB` (v0.14.0 M4-A,
/// RB-04), or redb's default when unset.
fn storage_cache() -> R<Option<usize>> {
    match std::env::var("TALADB_STORAGE_CACHE_MIB") {
        Ok(mib) => Ok(Some(mib.parse::<usize>()? * 1024 * 1024)),
        Err(_) => Ok(None),
    }
}

fn open_src(path: &Path, pass: &str) -> R<Database> {
    let cache = storage_cache()?;
    Ok(if pass == "-" {
        Database::open_with_storage_cache(path, cache)?
    } else {
        Database::open_encrypted_with_storage_cache(path, pass, cache)?
    })
}

fn ebuild(path: &Path, pass: &str, n: usize, dims: usize, kind: &str) -> R<()> {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("db.taladb-salt"));
    let db = Database::open_encrypted(path, pass)?;
    build_into(&db, path, n, dims, kind, "ebuild")
}

/// `count` records of `mib` MiB each, written straight to a table (backup is
/// key/value level, so no document layer is needed to exercise the cap).
fn bigrec(path: &Path, count: usize, mib: usize) -> R<()> {
    let _ = std::fs::remove_file(path);
    let db = Database::open(path)?;
    db.collection("small")?
        .insert(vec![("k".into(), Value::Str("v".into()))])?;
    let value = vec![0xA5u8; mib * 1024 * 1024];
    for i in 0..count {
        let mut w = db.backend().begin_write()?;
        w.put("blob::near_limit", format!("k{i:04}").as_bytes(), &value)?;
        w.commit()?;
    }
    println!(
        "{{\"phase\":\"bigrec\",\"records\":{count},\"record_bytes\":{},\"file_bytes\":{}}}",
        value.len(),
        std::fs::metadata(path)?.len()
    );
    Ok(())
}

fn sbackup(db_path: &Path, pass: &str, out: &Path, kind: &str, step_bytes: usize) -> R<()> {
    let db = open_src(db_path, pass)?;
    reset_peak();
    let base = live();
    let t = Instant::now();
    let mut job = begin_secure_backup(&db, key(kind)?, &BackupOptions::default())?;
    let kdf_ms = t.elapsed().as_secs_f64() * 1e3;
    let mut w = BufWriter::with_capacity(64 * 1024, std::fs::File::create(out)?);
    let budget = StepBudget {
        max_bytes: step_bytes,
        max_records: usize::MAX,
    };
    let (mut steps, mut slowest) = (0u64, Duration::ZERO);
    let info = loop {
        let s = Instant::now();
        let step = job.step(&mut w, budget)?;
        slowest = slowest.max(s.elapsed());
        steps += 1;
        if let SecureBackupStep::Finished(info) = step {
            break info;
        }
    };
    w.flush()?;
    w.get_ref().sync_all()?;
    let secs = t.elapsed().as_secs_f64();
    let heap = peak();
    let largest_record = largest_record(&db)?;
    println!(
        "{{\"phase\":\"sbackup\",\"key\":\"{kind}\",\"source_encrypted\":{},\"step_bytes\":{step_bytes},\
         \"kdf_ms\":{kdf_ms:.1},\"tdbs_bytes\":{},\"artifact_bytes\":{},\"tables\":{},\"entries\":{},\
         \"steps\":{steps},\"slowest_step_ms\":{:.2},\"largest_record_bytes\":{largest_record},\"secs\":{secs:.2},\
         \"peak_heap_bytes\":{heap},\"heap_at_start\":{base},\"source_file_bytes\":{}}}",
        pass != "-",
        info.tdbs_bytes,
        info.artifact_bytes,
        info.tables,
        info.entries,
        slowest.as_secs_f64() * 1e3,
        std::fs::metadata(db_path)?.len()
    );
    Ok(())
}

/// Two encrypted backups in one process: the second pass's peak above its
/// starting heap is the engine plus container working memory, without the
/// source cache's first fill.
fn sbackup_twice(db_path: &Path, pass: &str, kind: &str, step_bytes: usize) -> R<()> {
    let db = open_src(db_path, pass)?;
    let budget = StepBudget {
        max_bytes: step_bytes,
        max_records: usize::MAX,
    };
    let run = |db: &Database| -> R<u64> {
        let mut job = begin_secure_backup(db, key(kind)?, &BackupOptions::default())?;
        let mut w = BufWriter::with_capacity(64 * 1024, std::io::sink());
        loop {
            if let SecureBackupStep::Finished(i) = job.step(&mut w, budget)? {
                return Ok(i.artifact_bytes);
            }
        }
    };
    let base = live();
    reset_peak();
    let bytes = run(&db)?;
    let first_peak = peak();
    let warm = live();
    reset_peak();
    run(&db)?;
    let second_peak = peak();
    println!(
        "{{\"phase\":\"sbackup_twice\",\"key\":\"{kind}\",\"source_encrypted\":{},\"step_bytes\":{step_bytes},\
         \"artifact_bytes\":{bytes},\"heap_before\":{base},\"first_pass_peak_heap\":{first_peak},\
         \"heap_after_first_pass\":{warm},\"second_pass_peak_heap\":{second_peak},\"engine_working_heap\":{}}}",
        pass != "-",
        second_peak - warm
    );
    Ok(())
}

fn sverify(input: &Path, kind: &str) -> R<()> {
    reset_peak();
    let t = Instant::now();
    let mut f = std::io::BufReader::with_capacity(1024 * 1024, std::fs::File::open(input)?);
    let v = verify_backup(&mut f, key(kind)?, &VerifyOptions::default())?;
    println!(
        "{{\"phase\":\"sverify\",\"key\":\"{kind}\",\"artifact_bytes\":{},\"tables\":{},\"entries\":{},\
         \"secs\":{:.2},\"peak_heap_bytes\":{}}}",
        v.artifact_bytes,
        v.trailer.tables,
        v.trailer.entries,
        t.elapsed().as_secs_f64(),
        peak()
    );
    Ok(())
}

fn srestore(input: &Path, dest: &Path, dest_pass: &str, kind: &str, cache_mib: usize) -> R<()> {
    let _ = std::fs::remove_file(dest);
    let _ = std::fs::remove_file(dest.with_extension("db.taladb-salt"));
    reset_peak();
    let t = Instant::now();
    let options = SecureRestoreOptions {
        restore: RestoreOptions {
            staging_cache_bytes: Some(cache_mib * 1024 * 1024),
            destination_passphrase: (dest_pass != "-")
                .then(|| zeroize::Zeroizing::new(dest_pass.to_owned())),
            ..RestoreOptions::default()
        },
        allow_plaintext_destination: true,
        ..SecureRestoreOptions::default()
    };
    let mut job = SecureRestoreJob::to_path(dest, key(kind)?, &options)?;
    let mut f = std::fs::File::open(input)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let (mut steps, mut slowest, mut first_push_ms) = (0u64, Duration::ZERO, None);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let s = Instant::now();
        job.push(&buf[..n])?;
        first_push_ms.get_or_insert(s.elapsed().as_secs_f64() * 1e3);
        slowest = slowest.max(s.elapsed());
        steps += 1;
    }
    let fs = Instant::now();
    job.finish()?;
    let finish_s = fs.elapsed().as_secs_f64();
    let secs = t.elapsed().as_secs_f64();
    let heap = peak();
    println!(
        "{{\"phase\":\"srestore\",\"key\":\"{kind}\",\"destination_encrypted\":{},\"staging_cache_bytes\":{},\
         \"fragment_bytes\":1048576,\"steps\":{steps},\"first_push_ms_incl_kdf\":{:.1},\"slowest_step_ms\":{:.2},\
         \"finish_s\":{finish_s:.2},\"secs\":{secs:.2},\"peak_heap_bytes\":{heap},\"restored_file_bytes\":{}}}",
        dest_pass != "-",
        cache_mib * 1024 * 1024,
        first_push_ms.unwrap_or(0.0),
        slowest.as_secs_f64() * 1e3,
        std::fs::metadata(dest)?.len()
    );
    Ok(())
}

fn scancel(db_path: &Path, pass: &str) -> R<()> {
    let db = open_src(db_path, pass)?;
    let mut samples = Vec::new();
    for _ in 0..5 {
        let mut job = begin_secure_backup(&db, key("raw")?, &BackupOptions::default())?;
        let token = job.cancel_token();
        let mut sink = std::io::sink();
        for _ in 0..20 {
            job.step(&mut sink, StepBudget::default())?;
        }
        let cancelled_at = std::sync::Arc::new(std::sync::Mutex::new(None));
        let at = std::sync::Arc::clone(&cancelled_at);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            *at.lock().expect("lock") = Some(Instant::now());
            token.cancel();
        });
        let r = job.step(
            &mut sink,
            StepBudget {
                max_bytes: usize::MAX,
                max_records: usize::MAX,
            },
        );
        let returned = Instant::now();
        canceller.join().expect("canceller");
        assert!(r.is_err(), "cancelled step must fail");
        assert!(!job.holds_transaction());
        let at = cancelled_at.lock().expect("lock").expect("set");
        samples.push(returned.saturating_duration_since(at).as_secs_f64() * 1e3);
    }
    let lat: Vec<String> = samples.iter().map(|s| format!("{s:.3}")).collect();
    println!(
        "{{\"phase\":\"scancel\",\"source_encrypted\":{},\"cancel_to_return_ms\":[{}],\"transaction_released\":true}}",
        pass != "-",
        lat.join(",")
    );
    Ok(())
}

fn main() -> R<()> {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize| a.get(i).map(String::as_str).ok_or("missing argument");
    match arg(1)? {
        "build" => build(
            Path::new(arg(2)?),
            arg(3)?.parse()?,
            arg(4)?.parse()?,
            arg(5)?,
        ),
        "backup" => backup(
            Path::new(arg(2)?),
            Path::new(arg(3)?),
            a.get(4).map_or(Ok(1024 * 1024), |s| s.parse())?,
        ),
        "backup2" => backup_twice(
            Path::new(arg(2)?),
            a.get(3).map_or(Ok(1024 * 1024), |s| s.parse())?,
        ),
        "export" => export(Path::new(arg(2)?), Path::new(arg(3)?)),
        "restore" => restore(
            Path::new(arg(2)?),
            Path::new(arg(3)?),
            a.get(4).map_or(Ok(32), |s| s.parse())?,
        ),
        "legacy" => legacy(Path::new(arg(2)?)),
        "churn" => churn(Path::new(arg(2)?), arg(3)?.parse()?),
        "cancel" => cancel(Path::new(arg(2)?)),
        "verify" => verify(
            Path::new(arg(2)?),
            Path::new(arg(3)?),
            a.get(4).map_or("-", String::as_str),
            a.get(5).map_or("-", String::as_str),
        ),
        "ebuild" => ebuild(
            Path::new(arg(2)?),
            arg(3)?,
            arg(4)?.parse()?,
            arg(5)?.parse()?,
            arg(6)?,
        ),
        "bigrec" => bigrec(Path::new(arg(2)?), arg(3)?.parse()?, arg(4)?.parse()?),
        "sbackup" => sbackup(
            Path::new(arg(2)?),
            arg(3)?,
            Path::new(arg(4)?),
            arg(5)?,
            a.get(6).map_or(Ok(1024 * 1024), |s| s.parse())?,
        ),
        "sbackup2" => sbackup_twice(
            Path::new(arg(2)?),
            arg(3)?,
            arg(4)?,
            a.get(5).map_or(Ok(1024 * 1024), |s| s.parse())?,
        ),
        "sverify" => sverify(Path::new(arg(2)?), arg(3)?),
        "srestore" => srestore(
            Path::new(arg(2)?),
            Path::new(arg(3)?),
            arg(4)?,
            arg(5)?,
            a.get(6).map_or(Ok(32), |s| s.parse())?,
        ),
        "scancel" => scancel(Path::new(arg(2)?), arg(3)?),
        other => Err(format!("unknown phase {other}").into()),
    }
}
