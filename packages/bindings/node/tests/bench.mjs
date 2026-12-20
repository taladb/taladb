// v0.14.0 M4-C: Node.js backup performance. Evidence tooling, not a CI test.
//
//   node tests/bench.mjs <db> <work-dir> <reps> <label> [--writer]
//
// Every phase runs in a child process of its own, so `maxRSS` is that
// phase's peak (process.resourceUsage, KiB). Phases, each repeated <reps>
// times, interleaved:
//   idle     the event loop with nothing running, for the backup's duration
//   backup   raw-key backup of <db> into <work-dir>
//   verify   the artifact
//   restore  the artifact into <work-dir>, then the restored file is removed
//   cancel   a backup cancelled at its first progress, and one cancelled
//            during key derivation (PBKDF2, 600,000 iterations)
//   writer   (with --writer) 1-document inserts alone, then during a backup
// Event-loop delay is perf_hooks.monitorEventLoopDelay (10 ms resolution):
// median, p95, p99 and max, in ms. Heap is sampled every 50 ms: V8 heapUsed
// (JavaScript) and external + arrayBuffers (memory V8 tracks outside its
// heap); neither includes the engine's own native allocations, which only
// RSS shows. All raw rows are printed as JSON lines.
import { spawn } from 'node:child_process';
import { mkdirSync, readdirSync, rmSync, statSync, appendFileSync } from 'node:fs';
import { join } from 'node:path';
import os from 'node:os';

const [db, work, repsArg, label] = process.argv.slice(2);
const withWriter = process.argv.includes('--writer');
if (!label) { console.error('usage: bench.mjs <db> <work-dir> <reps> <label> [--writer]'); process.exit(2); }
const index = new URL('../index.js', import.meta.url).pathname;
mkdirSync(work, { recursive: true });
const out = join(work, `${label}.jsonl`);

const CHILD = String.raw`
const { monitorEventLoopDelay } = require('node:perf_hooks');
const fs = require('node:fs');
const n = require(process.env.IDX);
const [phase, db, work, arg] = JSON.parse(process.env.ARGS);
const KEY = Buffer.alloc(32, 42);
const h = monitorEventLoopDelay({ resolution: 10 });
let heap = 0, ext = 0;
const sampler = setInterval(() => { const m = process.memoryUsage(); heap = Math.max(heap, m.heapUsed); ext = Math.max(ext, m.external + m.arrayBuffers); }, 50);
const ms = (v) => Math.round(v / 1e4) / 100;
const report = (o) => {
  clearInterval(sampler); h.disable();
  const m = process.memoryUsage(); heap = Math.max(heap, m.heapUsed); ext = Math.max(ext, m.external + m.arrayBuffers);
  process.stdout.write(JSON.stringify({ phase, ...o, maxRssKiB: process.resourceUsage().maxRSS, peakJsHeap: heap, peakExternal: ext,
    loop: { p50: ms(h.percentile(50)), p95: ms(h.percentile(95)), p99: ms(h.percentile(99)), max: ms(h.max) } }) + '\n');
  process.exit(0);
};
(async () => {
  h.enable();
  const t0 = performance.now();
  if (phase === 'idle') {
    await new Promise((r) => setTimeout(r, Number(arg)));
    return report({ ms: Math.round(performance.now() - t0) });
  }
  if (phase === 'backup' || phase === 'writer-during') {
    const d = n.TalaDbNode.open(db, null, null);
    const t = performance.now();
    const { result } = d.startBackup({ directory: work, rawKey: KEY });
    let writes = 0, done = false;
    result.finally(() => { done = true; }).catch(() => {});
    if (phase === 'writer-during') { const c = d.collection('bench_writes'); while (!done) { await c.insertAsync({ w: writes++ }); } }
    const a = await result;
    const took = performance.now() - t;
    d.close();
    return report({ ms: Math.round(took), artifactBytes: a.size, mibPerS: Math.round((a.size / 1048576) / (took / 1000) * 10) / 10, path: a.path, writes, writesPerS: Math.round(writes / (took / 1000)) });
  }
  if (phase === 'writer-alone') {
    const d = n.TalaDbNode.open(db, null, null);
    const c = d.collection('bench_writes');
    let writes = 0;
    const end = performance.now() + Number(arg);
    while (performance.now() < end) { await c.insertAsync({ w: writes++ }); }
    d.close();
    return report({ ms: Math.round(performance.now() - t0), writes, writesPerS: Math.round(writes / ((performance.now() - t0) / 1000)) });
  }
  if (phase === 'verify') {
    const t = performance.now();
    const v = await n.startVerifyBackup({ source: arg, rawKey: KEY }).result;
    const took = performance.now() - t;
    return report({ ms: Math.round(took), artifactBytes: v.artifactBytes, mibPerS: Math.round((v.artifactBytes / 1048576) / (took / 1000) * 10) / 10 });
  }
  if (phase === 'restore') {
    const t = performance.now();
    const r = await n.startRestoreBackup({ source: arg, directory: work, rawKey: KEY }).result;
    const took = performance.now() - t;
    const size = fs.statSync(r.path).size;
    fs.rmSync(r.path, { force: true });
    return report({ ms: Math.round(took), restoredBytes: size, mibPerS: Math.round((fs.statSync(arg).size / 1048576) / (took / 1000) * 10) / 10 });
  }
  if (phase === 'cancel') {
    const d = n.TalaDbNode.open(db, null, null);
    const a = d.startBackup({ directory: work, rawKey: KEY, stepBytes: 1 << 20 });
    while (a.job.status().bytes === 0) await new Promise((r) => setTimeout(r, 1));
    let t = performance.now(); a.job.cancel(); await a.result.catch(() => {});
    const stepMs = Math.round((performance.now() - t) * 10) / 10;
    const b = d.startBackup({ directory: work, passphrase: 'bench pass phrase', iterations: 600000 });
    t = performance.now(); b.job.cancel(); await b.result.catch(() => {});
    const kdfMs = Math.round((performance.now() - t) * 10) / 10;
    d.close();
    return report({ cancelDuringSnapshotMs: stepMs, cancelDuringKdfMs: kdfMs, leftovers: fs.readdirSync(work).filter((f) => f.includes('.partial')).length });
  }
})().catch((e) => { process.stdout.write(JSON.stringify({ phase, error: String(e.message) }) + '\n'); process.exit(1); });
`;

function run(phase, arg) {
  return new Promise((resolve, reject) => {
    const p = spawn(process.execPath, ['-e', CHILD], { env: { ...process.env, IDX: index, ARGS: JSON.stringify([phase, db, work, arg]) }, stdio: ['ignore', 'pipe', 'inherit'] });
    let o = '';
    p.stdout.on('data', (d) => { o += d; });
    p.on('exit', () => {
      try { resolve(JSON.parse(o.trim().split('\n').pop())); } catch (e) { reject(new Error(`${phase}: ${o}`)); }
    });
  });
}

const reps = Number(repsArg);
const dbBytes = statSync(db).size;
for (let i = 0; i < reps; i++) {
  const rows = [];
  const b = await run('backup');
  rows.push(b);
  rows.push(await run('idle', b.ms));
  rows.push(await run('verify', b.path));
  rows.push(await run('restore', b.path));
  rows.push(await run('cancel'));
  if (withWriter) {
    rows.push(await run('writer-alone', Math.max(1000, b.ms)));
    const wd = await run('writer-during');
    rows.push(wd);
    rmSync(wd.path, { force: true });
  }
  rmSync(b.path, { force: true });
  for (const f of readdirSync(work)) if (f.endsWith('.partial')) rmSync(join(work, f), { force: true });
  for (const r of rows) {
    const row = { label, rep: i + 1, dbBytes, load1: os.loadavg()[0], ...r };
    delete row.path;
    appendFileSync(out, JSON.stringify(row) + '\n');
    console.log(JSON.stringify(row));
  }
}
