// v0.14.0 M4-C: real process termination during Node.js backup jobs.
// Evidence tooling, not a CI test.
//
//   node tests/interrupt.mjs <out.json> [rounds-per-phase]
//
// A child process runs one job and prints `READY` once the phase under test
// has begun (bytes moved, so the snapshot, staging or verification is under
// way). The parent sends SIGKILL after a delay from a sweep (0 ms to beyond
// the job's end, so kills land before, during and after publication), then
// checks what is on disk:
//   - the source database opens and holds every document;
//   - a `<id>.tdbk` artifact present verifies (it was published complete);
//   - a `restored-<id>` database present opens and holds every document
//     (publication is the last step, so nothing incomplete has that name);
//   - leftovers are only `*.tdbk.partial` and `restored-*.restoring-*`
//     staging names (the documented recovery contract), never anything else.
import { spawn } from 'node:child_process';
import { mkdtempSync, readdirSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [outFile, roundsArg = '12'] = process.argv.slice(2);
const require = createRequire(import.meta.url);
const index = require.resolve('../index.js');
const n = require(index);
const KEY = Buffer.alloc(32, 7);
const DOCS = 60000;

const base = mkdtempSync(join(tmpdir(), 'taladb-m4c-kill-'));
const srcDb = join(base, 'src.redb');
{
  const db = n.TalaDbNode.open(srcDb, null, null);
  const c = db.collection('docs');
  const batch = Array.from({ length: DOCS }, (_, i) => ({ i, body: `row ${i}`, pad: 'y'.repeat(300) }));
  for (let i = 0; i < batch.length; i += 2000) c.insertMany(batch.slice(i, i + 2000));
  db.close();
}
const artDir = mkdtempSync(join(base, 'art-'));
const art = await (() => {
  const db = n.TalaDbNode.open(srcDb, null, null);
  return db.startBackup({ directory: artDir, rawKey: KEY }).result.finally(() => db.close());
})();

const child = (phase, dir) => `
  const n = require(${JSON.stringify(index)});
  const KEY = Buffer.alloc(32, 7);
  let started;
  if (${JSON.stringify(phase)} === 'backup') {
    const db = n.TalaDbNode.open(${JSON.stringify(srcDb)}, null, null);
    started = db.startBackup({ directory: ${JSON.stringify(dir)}, rawKey: KEY, stepBytes: 65536 });
  } else if (${JSON.stringify(phase)} === 'verify') {
    started = n.startVerifyBackup({ source: ${JSON.stringify(art.path)}, rawKey: KEY });
  } else {
    started = n.startRestoreBackup({ source: ${JSON.stringify(art.path)}, directory: ${JSON.stringify(dir)}, rawKey: KEY });
  }
  const t = setInterval(() => { if (started.job.status().bytes > 0) { clearInterval(t); process.stdout.write('READY\\n'); } }, 1);
  started.result.then(() => process.stdout.write('DONE\\n'), (e) => process.stdout.write('ERR ' + e.message + '\\n'));
`;

/**
 * Run one job in a child; SIGKILL it `delayMs` after READY (never, for
 * `null`). The exit promise is taken at spawn: a child that ends on its own
 * must not be waited for again.
 */
async function killDuring(phase, delayMs) {
  const dir = mkdtempSync(join(base, `${phase}-`));
  const p = spawn(process.execPath, ['-e', child(phase, dir)], { stdio: ['ignore', 'pipe', 'inherit'] });
  const exited = new Promise((r) => p.on('exit', r));
  let out = '';
  let readyAt = null;
  let doneAt = null;
  const ready = new Promise((resolve) => {
    p.stdout.on('data', (d) => {
      out += d;
      if (readyAt === null && /READY|DONE|ERR/.test(out)) { readyAt = performance.now(); resolve(); }
      if (doneAt === null && /DONE|ERR/.test(out)) doneAt = performance.now();
    });
    exited.then(resolve);
  });
  await ready;
  if (delayMs === null) {
    await exited;
    return { dir, jobMs: Math.round((doneAt ?? performance.now()) - (readyAt ?? 0)), childOut: out.trim().split('\n') };
  }
  await new Promise((r) => setTimeout(r, delayMs));
  const finishedBeforeKill = /DONE/.test(out);
  p.kill('SIGKILL');
  await exited;
  return { dir, finishedBeforeKill, killedAfterMs: delayMs, childOut: out.trim().split('\n') };
}

async function inspect(phase, { dir, finishedBeforeKill, killedAfterMs }) {
  const files = readdirSync(dir);
  const result = { phase, killedAfterMs, finishedBeforeKill, files: files.map((f) => f.replace(/[0-9a-f]{32}|[0-9a-z]{26}/g, '<id>')), violations: [] };
  for (const f of files) {
    const path = join(dir, f);
    if (/^[0-9a-f]{32}\.tdbk$/.test(f)) {
      try { await n.startVerifyBackup({ source: path, rawKey: KEY }).result; }
      catch (e) { result.violations.push(`artifact ${f} does not verify: ${e.message}`); }
    } else if (/^restored-[0-9a-z]{26}$/.test(f)) {
      try {
        const db = n.TalaDbNode.open(path, null, null);
        const count = db.collection('docs').count(null);
        db.close();
        if (count !== DOCS) result.violations.push(`restored ${f} has ${count} documents`);
      } catch (e) { result.violations.push(`restored ${f} does not open: ${e.message}`); }
    } else if (/\.tdbk\.partial$/.test(f) || /^restored-[0-9a-z]{26}\.restoring-/.test(f)) {
      // Leftovers under the documented recovery contract.
    } else {
      result.violations.push(`unexpected file ${f}`);
    }
  }
  const db = n.TalaDbNode.open(srcDb, null, null);
  const count = db.collection('docs').count(null);
  db.close();
  if (count !== DOCS) result.violations.push(`source has ${count} documents`);
  return result;
}

const rounds = Number(roundsArg);
const report = { docs: DOCS, artifactBytes: art.size, phases: {} };
for (const phase of ['backup', 'verify', 'restore']) {
  // Learn the job's length, then sweep kill delays across it and past its end.
  const probe = await killDuring(phase, null);
  const span = Math.max(20, probe.jobMs);
  const runs = [];
  for (let i = 0; i < rounds; i++) {
    const delay = Math.round((span * 1.2 * i) / Math.max(1, rounds - 1));
    runs.push(await inspect(phase, await killDuring(phase, delay)));
  }
  report.phases[phase] = {
    approxJobMs: span,
    runs: runs.length,
    finishedBeforeKill: runs.filter((r) => r.finishedBeforeKill).length,
    violations: runs.flatMap((r) => r.violations),
    leftoverKinds: [...new Set(runs.flatMap((r) => r.files))].sort(),
    detail: runs,
  };
  console.log(phase, 'runs', runs.length, 'completed-before-kill', report.phases[phase].finishedBeforeKill, 'violations', report.phases[phase].violations.length, 'leftovers', report.phases[phase].leftoverKinds.join(' '));
  void probe;
}
writeFileSync(outFile, JSON.stringify(report, null, 1));
const bad = Object.values(report.phases).reduce((s, p) => s + p.violations.length, 0);
process.exit(bad === 0 ? 0 : 1);
