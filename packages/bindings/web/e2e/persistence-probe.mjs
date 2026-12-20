// v0.14.0 M4-B.0: does a completed backup artifact survive a NORMAL browser
// close and relaunch of the same persistent profile? Test-only evidence
// tooling (the M4-A "Restore in a fresh browser launch" NOT_RUN row).
//
//   node persistence-probe.mjs <chrome|chromium|firefox|webkit> <out.json>
//        [--port N] [--other-port M] [--profile DIR] [--mb 150]
//
// 1. Launch the profile on origin A (fixed port), create a database, back it
//    up (the artifact is returned only once published and flushed), close
//    the browser normally (context/browser close).
// 2. Relaunch the same profile on a DIFFERENT port (origin B): what the M4-A
//    runner did, since lib.startServer binds port 0 (a new port each run).
// 3. Relaunch on origin A again: the artifact must be listed; verify it and
//    restore it, and count the documents.
// The profile directory is kept (not deleted) for inspection.
import { mkdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startServer, launchEngine, openHarness } from './crash-lib.mjs';

const argv = process.argv.slice(2);
const engine = argv[0];
const out = argv[1];
const opt = (k, d) => { const i = argv.indexOf(`--${k}`); return i >= 0 ? argv[i + 1] : d; };
const PORTS = { chrome: 47411, chromium: 47412, firefox: 47413, webkit: 47414 };
const portA = Number(opt('port', PORTS[engine]));
const portB = Number(opt('other-port', portA + 100));
const profile = opt('profile', join(tmpdir(), `taladb-m4b-persist-${engine}`));
const mb = Number(opt('mb', 150));
if (!PORTS[engine] || !out) { console.error('usage: persistence-probe.mjs <engine> <out.json> [...]'); process.exit(2); }
const log = (...a) => console.log(`[${engine} ${new Date().toISOString().slice(11, 19)}]`, ...a);

const report = { engine, profile: '<scratch>/' + profile.split('/').pop(), originA: null, originB: null, steps: [], started_at: new Date().toISOString() };
const save = () => writeFile(out, JSON.stringify(report, null, 1));

const LIST = async () => {
  const ck = window.__ck;
  const tree = await ck.tree();
  const est = await navigator.storage.estimate();
  const persisted = await (navigator.storage.persisted?.() ?? Promise.resolve(null));
  return { origin: location.origin, backups: tree.filter(([p]) => p.startsWith('.taladb-backups/')), entries: tree.length, usage: est.usage, quota: est.quota, persisted };
};

async function session(server, label, fn) {
  const B = await launchEngine(engine, profile, { serverPid: server.proc.pid });
  await openHarness(B.page, server.origin);
  const step = { label, origin: server.origin, version: B.version };
  try { Object.assign(step, await fn(B.page)); } catch (e) { step.error = String(e?.message ?? e).slice(0, 400); }
  const t0 = Date.now();
  await B.close();
  step.closeMs = Date.now() - t0;
  step.closedNormally = true;
  report.steps.push(step);
  log(label, JSON.stringify(step).slice(0, 400));
  await save();
  return step;
}

await rm(profile, { recursive: true, force: true });
await mkdir(profile, { recursive: true });
const A = await startServer(portA);
const Bsrv = await startServer(portB);
report.originA = A.origin; report.originB = Bsrv.origin;

// 1. Back up on origin A, then close normally.
const s1 = await session(A, '1-backup-on-origin-A', async (page) => page.evaluate(async (cfg) => {
  const ck = window.__ck;
  const db = await window.taladb.openDB('persist-src');
  const half = 24 * 1024;
  const n = Math.ceil((cfg.mb * 1024 * 1024) / (half * 2));
  for (let i = 0; i < n; i += 100) {
    const batch = [];
    for (let j = i; j < Math.min(n, i + 100); j++) {
      const r = crypto.getRandomValues(new Uint8Array(half));
      let hex = '';
      for (let b = 0; b < r.length; b++) hex += (r[b] < 16 ? '0' : '') + r[b].toString(16);
      batch.push({ i: j, blob: hex });
    }
    await db.collection('big').insertMany(batch);
  }
  const art = await db.backup({ key: ck.RAW_KEY, stepBytes: 8 << 20 });
  await db.close();
  const sha = await ck.sha('.taladb-backups/' + art.name);
  return { docs: n, artifact: { name: art.name, size: art.size, sha256: sha } };
}, { mb }).then(async (r) => ({ ...r, list: await page.evaluate(LIST) })));
const art = s1.artifact;

// 2. Same profile, other origin (port B).
await session(Bsrv, '2-relaunch-other-origin-B', async (page) => {
  const list = await page.evaluate(LIST);
  return { list, artifactListed: list.backups.some(([p]) => p === '.taladb-backups/' + art?.name) };
});

// 3. Same profile, origin A again: listed, verifies, restores.
await session(A, '3-relaunch-same-origin-A', async (page) => {
  const list = await page.evaluate(LIST);
  const listed = list.backups.find(([p]) => p === '.taladb-backups/' + art?.name);
  if (!listed) return { list, artifactListed: false };
  const r = await page.evaluate(async (a) => {
    const ck = window.__ck;
    const file = await ck.file('.taladb-backups/' + a.name);
    const sha = await ck.sha('.taladb-backups/' + a.name);
    const verified = await window.taladb.verifyBackup(file, { key: ck.RAW_KEY });
    const restored = await window.taladb.restoreBackup(file, { key: ck.RAW_KEY });
    const count = await ck.tryCount(restored.name, null, 'big');
    return { sha256: sha, verifiedBackupId: verified.backupId, verifiedBytes: verified.artifactBytes, restoredName: restored.name, count };
  }, art);
  return { list, artifactListed: true, ...r };
});

const last = report.steps.at(-1);
report.result = {
  originB_artifactListed: report.steps[1]?.artifactListed ?? null,
  originA_artifactListed: last?.artifactListed ?? null,
  byteIdentical: last?.sha256 === art?.sha256,
  verified: last?.verifiedBytes === art?.size,
  restoredCount: last?.count ?? null,
  pass: last?.artifactListed === true && last?.sha256 === art?.sha256 && last?.count?.ok === true && last?.count?.count === s1.docs,
};
report.finished_at = new Date().toISOString();
await save();
log('result', JSON.stringify(report.result));
A.kill(); Bsrv.kill();
process.exit(0);
