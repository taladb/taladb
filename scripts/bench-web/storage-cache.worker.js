// v0.14.0 M4-A (RB-04): storage-cache measurements in a dedicated worker.
// Drives WorkerDB directly over OPFS, so the numbers are the engine's, and
// reads the WASM instance's `memory` export: linear memory never shrinks, so
// its size after a phase is that phase's high-water mark.
//
// Messages: { op: 'run', dataset, cacheBytes, iters, backup } → result JSON.
import init, * as wasm from '../../packages/bindings/web/pkg/taladb_web.js'

let exports
const mem = () => exports.memory.buffer.byteLength
const now = () => performance.now()

const DATASETS = {
  small: { docs: 1000, dims: 384, hnsw: false },
  medium: { docs: 10000, dims: 768, hnsw: true },
}
const WORDS = ['river', 'mountain', 'archive', 'lantern', 'harbor', 'vector', 'orchid', 'granite', 'meadow',
  'signal', 'copper', 'willow', 'canyon', 'ember', 'glacier', 'quartz', 'saffron', 'tundra']
const CATS = ['news', 'blog', 'paper', 'note', 'memo']

// The native fixture's generator (examples/backup_memory.rs), in BigInt.
function rng(seed) {
  let x = BigInt(seed)
  const M = (1n << 64n) - 1n
  return {
    next() { x ^= (x << 13n) & M; x ^= x >> 7n; x ^= (x << 17n) & M; return x },
    f32() { return Number(this.next() >> 40n) / 2 ** 24 * 2 - 1 },
  }
}

async function file(root, name, create = true) {
  return root.getFileHandle(name, { create })
}

async function build(root, name, spec, post) {
  const h = await (await file(root, name)).createSyncAccessHandle()
  const db = wasm.WorkerDB.openWithConfigAndOpfs(h, null, null, null)
  db.createIndex('docs', 'category')
  db.createFtsIndex('docs', 'body')
  db.createVectorIndex('docs', 'emb', spec.dims, 'cosine', null, null, null)
  const r = rng(0xDEADBEEF12345678n)
  for (let i = 0; i < spec.docs; i += 500) {
    const batch = []
    for (let k = 0; k < Math.min(500, spec.docs - i); k++) {
      const len = [8, 32, 128, 512][(i + k) % 4]
      batch.push({
        title: `doc ${i + k}`,
        body: Array.from({ length: len }, () => WORDS[Number(r.next() % BigInt(WORDS.length))]).join(' '),
        category: CATS[Number(r.next() % 5n)],
        n: i + k,
        emb: Array.from({ length: spec.dims }, () => r.f32()),
      })
    }
    db.insertMany('docs', JSON.stringify(batch))
    post({ progress: `build ${name}: ${i + batch.length}/${spec.docs}` })
  }
  if (spec.hnsw) {
    const cmd = (req) => JSON.parse(db.vectorCommand('docs', JSON.stringify(req)))
    cmd({ op: 'create', field: 'emb', dimensions: spec.dims, options: { m: 16, efConstruction: 100 }, deferBuild: true })
    const b = cmd({ op: 'beginBuild', field: 'emb', options: { m: 16, efConstruction: 100 } })
    for (;;) {
      const s = cmd({ op: 'stepBuild', field: 'emb', id: b.id, batchSize: 1000 })
      post({ progress: `hnsw ${s.processed}/${s.total}` })
      if (s.state === 'ready') break
      if (s.state !== 'building') throw new Error(`build ${s.state}`)
    }
  }
  db.flush()
  db.free()
  h.close()
}

async function copy(root, from, to) {
  try { await root.removeEntry(to) } catch {}
  const src = await (await file(root, from, false)).createSyncAccessHandle()
  const dst = await (await file(root, to)).createSyncAccessHandle()
  const buf = new Uint8Array(4 * 1024 * 1024)
  const size = src.getSize()
  for (let at = 0; at < size; at += buf.byteLength) {
    const n = src.read(buf, { at })
    if (dst.write(buf.subarray(0, n), { at }) !== n) throw new Error('short copy')
  }
  dst.flush(); src.close(); dst.close()
}

function times(iters, fn) {
  const v = []
  for (let i = 0; i < iters; i++) { const t = now(); fn(i); v.push(now() - t) }
  v.sort((a, b) => a - b)
  return { p50_ms: v[Math.floor((v.length - 1) / 2)], p95_ms: v[Math.round((v.length - 1) * 0.95)], max_ms: v[v.length - 1] }
}

function open(handle, cacheBytes) {
  const config = cacheBytes ? JSON.stringify({ storage_cache_bytes: cacheBytes }) : null
  return wasm.WorkerDB.openWithConfigAndOpfs(handle, config, null, null)
}

async function run({ dataset, cacheBytes, iters, backup }, post) {
  exports ??= await init()
  const spec = DATASETS[dataset]
  const root = await navigator.storage.getDirectory()
  const base = `bench_cache_${dataset}.redb`
  try { await file(root, base, false) } catch { await build(root, base, spec, post) }
  const out = { dataset, cacheBytes: cacheBytes ?? null, wasm_memory_start: mem() }
  const r = rng(0x5EEDCAFEF00D0001n)
  const queries = Array.from({ length: 32 }, () => JSON.stringify(Array.from({ length: spec.dims }, () => r.f32())))

  // Reads, on the dataset itself (read-only).
  let h = await (await file(root, base, false)).createSyncAccessHandle()
  let t = now()
  let db = open(h, cacheBytes)
  out.open_ms = now() - t
  t = now(); db.count('docs', JSON.stringify({ category: 'memo' })); out.first_query_ms = now() - t
  const cats = CATS
  out.find_indexed_eq = times(iters, (i) => db.find('docs', JSON.stringify({ category: cats[i % 5] })))
  out.count_indexed_eq = times(iters, (i) => db.count('docs', JSON.stringify({ category: cats[i % 5] })))
  const vcmd = (req) => JSON.parse(db.vectorCommand('docs', JSON.stringify(req)))
  out.vector_exact_top10 = times(iters, (i) => vcmd({ op: 'search', field: 'emb', query: JSON.parse(queries[i % 32]), topK: 10, options: { mode: 'exact' } }))
  if (spec.hnsw) {
    const first = vcmd({ op: 'search', field: 'emb', query: JSON.parse(queries[0]), topK: 10, options: { mode: 'ann' } })
    if (first.execution.path !== 'hnsw') throw new Error(`ANN not used: ${first.execution.path}`)
    out.vector_hnsw_top10 = times(iters, (i) => vcmd({ op: 'search', field: 'emb', query: JSON.parse(queries[i % 32]), topK: 10, options: { mode: 'ann' } }))
  }
  out.bm25_top10 = times(iters, (i) => db.searchText('docs', 'body', ['river lantern', 'archive harbor', 'quartz meadow ember'][i % 3], 10, 'null', 'null'))
  out.hybrid_top10 = times(iters, (i) => db.hybridSearch('docs', 'body', ['river lantern', 'archive harbor'][i % 2], 'emb', queries[i % 32], 10, 'null', 'null'))
  out.wasm_memory_after_reads = mem()
  db.free(); h.close()
  h = await (await file(root, base, false)).createSyncAccessHandle()
  t = now(); db = open(h, cacheBytes); db.count('docs', JSON.stringify({ category: 'news' })); out.reopen_plus_query_ms = now() - t

  // Backup of the dataset (needs the M4-A bindings; recorded as null without).
  if (backup && typeof db.beginBackup === 'function') {
    try { await root.removeEntry('bench_cache.tdbk') } catch {}
    const ah = await (await file(root, 'bench_cache.tdbk')).createSyncAccessHandle()
    const before = mem()
    t = now()
    const raw = new Uint8Array(32).map((_, i) => (i * 7 + 3) & 255)
    const job = db.beginBackup(ah, null, raw, null)
    const steps = []
    for (;;) {
      const s = now()
      const res = JSON.parse(job.step(0))
      steps.push(now() - s)
      if (res.state === 'finished') { out.backup_artifact_bytes = res.artifactBytes; break }
    }
    job.free(); ah.close()
    out.backup_ms = now() - t
    out.backup_steps = steps.length
    out.backup_max_step_ms = Math.max(...steps)
    out.wasm_memory_after_backup = mem()
    out.wasm_memory_added_by_backup = mem() - before
  }
  db.free(); h.close()

  // Writes, on a copy of the dataset.
  await copy(root, base, 'bench_cache_scratch.redb')
  h = await (await file(root, 'bench_cache_scratch.redb', false)).createSyncAccessHandle()
  db = open(h, cacheBytes)
  db.createIndex('scratch', 'n')
  db.createVectorIndex('scratch', 'emb', spec.dims, 'cosine', null, null, null)
  const doc = (i) => JSON.stringify({ n: i, body: `scratch river ${i}`, emb: JSON.parse(queries[i % 32]) })
  out.insert_one = times(iters, (i) => db.insert('scratch', doc(i)))
  let next = iters
  out.insert_many_100 = times(Math.max(5, iters / 10 | 0), () => {
    const docs = Array.from({ length: 100 }, (_, k) => JSON.parse(doc(next + k))); next += 100
    db.insertMany('scratch', JSON.stringify(docs))
  })
  out.update_one_indexed = times(iters, (i) => db.updateOne('scratch', JSON.stringify({ n: i }), JSON.stringify({ $set: { seen: 1 } })))
  out.delete_one_indexed = times(iters, (i) => db.deleteOne('scratch', JSON.stringify({ n: i })))
  db.free(); h.close()
  await root.removeEntry('bench_cache_scratch.redb')

  // Restore of the artifact into a fresh staging file (32 MiB staging cache).
  if (backup && wasm.RestoreJob && out.backup_artifact_bytes) {
    try { await root.removeEntry('bench_cache_restore.redb') } catch {}
    const sh = await (await file(root, 'bench_cache_restore.redb')).createSyncAccessHandle()
    const art = await (await file(root, 'bench_cache.tdbk', false)).getFile()
    const raw = new Uint8Array(32).map((_, i) => (i * 7 + 3) & 255)
    const before = mem()
    t = now()
    const job = new wasm.RestoreJob(sh, null, null, null, raw, false, null, null)
    const reader = art.stream().getReader()
    let maxPush = 0
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      const s = now(); job.push(value); maxPush = Math.max(maxPush, now() - s)
    }
    const s = now(); job.finish(); const finishMs = now() - s
    job.free(); sh.close()
    out.restore_ms = now() - t
    out.restore_max_push_ms = maxPush
    out.restore_finish_ms = finishMs
    out.wasm_memory_added_by_restore = mem() - before
    await root.removeEntry('bench_cache_restore.redb')
  }
  out.wasm_memory_end = mem()
  return out
}

self.onmessage = async ({ data }) => {
  const post = (m) => self.postMessage(m)
  try { post({ result: await run(data, post) }) } catch (e) { post({ error: String(e?.stack ?? e) }) }
}
