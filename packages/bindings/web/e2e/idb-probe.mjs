// v0.14.0 M4-C: backup and restore on the IndexedDB fallback, in real
// browsers. Test-only evidence tooling (like crash-probes.mjs).
//
//   E2E_FIXTURES=<dir> node idb-probe.mjs <chrome|chromium|firefox|webkit> <out.json> [--port N]
//
// The fallback is forced by opening the harness page with `?idb=1`: the
// e2e server then serves workers without OPFS sync access handles, as in a
// browser that has none (server.mjs, fault-prelude.js). One origin and
// server, two persistent profiles: OPFS pages and IndexedDB pages.
//
// <dir> is shared with the Node.js driver: it reads node-*.tdbk from there
// and writes <engine>-idb-*.tdbk and <engine>-opfs-*.tdbk back, so
// directions between Node, OPFS and IndexedDB can each be checked against a
// native snapshot digest. Snapshot digests of IndexedDB databases are taken
// here directly: the fallback stores exactly the bytes export_snapshot makes.
import { writeFile, mkdir } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startServer, launchEngine, PAGE_HELPERS, sleep } from './crash-lib.mjs';

const argv = process.argv.slice(2);
const engine = argv[0];
const out = argv[1];
const opt = (k, d) => { const i = argv.indexOf(`--${k}`); return i >= 0 ? argv[i + 1] : d; };
const PORTS = { chrome: 47431, chromium: 47432, firefox: 47433, webkit: 47434 };
if (!PORTS[engine] || !out || !process.env.E2E_FIXTURES) {
  console.error('usage: E2E_FIXTURES=<dir> idb-probe.mjs <engine> <out.json> [--port N]');
  process.exit(2);
}
const port = Number(opt('port', PORTS[engine]));
const stamp = Date.now().toString(36);
const profiles = { opfs: join(tmpdir(), `taladb-m4c-opfs-${engine}-${stamp}`), idb: join(tmpdir(), `taladb-m4c-idb-${engine}-${stamp}`) };
const log = (...a) => console.log(`[${engine} ${new Date().toISOString().slice(11, 19)}]`, ...a);
const report = { engine, started_at: new Date().toISOString(), version: null, cases: [], measurements: [] };
const save = () => writeFile(out, JSON.stringify(report, null, 1));
const EXPECT = { plain: '336582db4ff096588e2a70ba9167bf6e40197ff4d2e4b29ce9c900ce6a09c362', enc: '929910b97973ad18dced767c31ae22e5da9f06d90cefaba453261e150cadd15f' };

// Page-side helpers for IndexedDB databases, on top of crash-lib's __ck.
const IDB_HELPERS = String.raw`
window.__idb = {
  async keys() {
    const db = await new Promise((res, rej) => { const r = indexedDB.open('taladb', 1); r.onupgradeneeded = () => r.result.createObjectStore('snapshots'); r.onsuccess = () => res(r.result); r.onerror = () => rej(r.error); });
    try {
      return await new Promise((res, rej) => { const tx = db.transaction('snapshots', 'readonly'); const q = tx.objectStore('snapshots').getAllKeys(); q.onsuccess = () => res(q.result.map(String).sort()); q.onerror = () => rej(q.error); });
    } finally { db.close(); }
  },
  async snapshot(name) {
    const db = await new Promise((res, rej) => { const r = indexedDB.open('taladb', 1); r.onsuccess = () => res(r.result); r.onerror = () => rej(r.error); });
    try {
      return await new Promise((res, rej) => { const tx = db.transaction('snapshots', 'readonly'); const q = tx.objectStore('snapshots').get(name); q.onsuccess = () => res(q.result ?? null); q.onerror = () => rej(q.error); });
    } finally { db.close(); }
  },
  async sha(name) {
    const b = await window.__idb.snapshot(name);
    return b ? { sha: await window.__ck.hex(b), bytes: b.byteLength } : null;
  },
  async backupOnce(name) {
    const db = await window.taladb.openDB(name);
    try { return await db.backup({ key: window.__ck.RAW_KEY }); } finally { await db.close(); }
  },
  async fixture(name) {
    const r = await fetch('/fixtures/' + name);
    if (!r.ok) throw new Error('fixture ' + name + ': ' + r.status);
    return r.blob();
  },
  async upload(name, blob) {
    const r = await fetch('/fixtures/' + name, { method: 'POST', body: blob });
    if (!r.ok) throw new Error('upload ' + name + ': ' + r.status);
  },
  async populate(db, n) {
    const docs = db.collection('docs');
    await docs.createIndex('n');
    await docs.createCompoundIndex(['cat', 'n']);
    await docs.createFtsIndex('body');
    await docs.createVectorIndex('v', { dimensions: 8 });
    const rows = [];
    for (let i = 0; i < n; i++) {
      rows.push({ n: i, cat: 'c' + (i % 3), body: 'alpha beta note ' + i, v: Array.from({ length: 8 }, (_, j) => Math.sin(i * 12.9898 + j * 78.233) * 0.5), big: Number.MAX_SAFE_INTEGER, neg: -0.5, nested: { a: [null, true, 'x'] } });
    }
    for (let i = 0; i < rows.length; i += 500) await docs.insertMany(rows.slice(i, i + 500));
    await docs.deleteMany({ n: { $gte: n - 10 } });
    await db.collection('empty').createIndex('x');
    const graph = db.collection('graph');
    await graph.createVectorIndex('v', { dimensions: 8, indexType: 'hnsw' });
    await graph.insertMany(Array.from({ length: 120 }, (_, i) => ({ v: Array.from({ length: 8 }, (_, j) => Math.cos(i + j)) })));
  },
  async fingerprint(db) {
    const docs = db.collection('docs');
    const q = Array.from({ length: 8 }, (_, j) => Math.sin(j * 0.37));
    const ids = (hits) => hits.map((h) => h.document._id);
    return JSON.stringify({
      count: await docs.count(), deletedAbsent: (await docs.count({ n: { $gte: 990 } })) === 0, empty: await db.collection('empty').count(),
      exact: ids(await docs.findNearest('v', q, 10)), bm25: ids(await docs.searchText('body', 'note 42', 10)),
      hybrid: ids(await docs.hybridSearch({ textField: 'body', text: 'beta note 7' }, { vectorField: 'v', vector: q }, 10)),
      hnsw: ids(await db.collection('graph').findNearest('v', q, 10)),
    });
  },
};
`;

async function page(mode) {
  const b = await launchEngine(engine, profiles[mode], { serverPid: srv.proc.pid });
  report.version ??= b.version;
  await b.page.goto(`${srv.origin}/${mode === 'idb' ? '?idb=1' : ''}`, { timeout: 120_000 });
  for (let i = 0; !(await b.page.evaluate('window.__ready === true')); i++) {
    if (i > 1200) throw new Error('harness page not ready');
    await sleep(100);
  }
  await b.page.evaluate(PAGE_HELPERS);
  await b.page.evaluate(IDB_HELPERS);
  return b;
}

async function step(name, fn) {
  const t0 = Date.now();
  try {
    const detail = await fn();
    const ok = detail?.ok !== false;
    report.cases.push({ name, ok, ms: Date.now() - t0, ...detail });
    log(ok ? 'ok  ' : 'FAIL', name, ok ? '' : JSON.stringify(detail).slice(0, 400));
  } catch (e) {
    report.cases.push({ name, ok: false, ms: Date.now() - t0, error: String(e?.message ?? e).slice(0, 500) });
    log('FAIL', name, String(e?.message ?? e).slice(0, 400));
  }
  await save();
}

await mkdir(process.env.E2E_FIXTURES, { recursive: true });
const srv = await startServer(port);
log('server', srv.origin);
const ev = (b, fn, arg) => b.page.evaluate(fn, arg);

// --- OPFS page: artifacts for and from the IndexedDB page ------------------
let b = await page('opfs');
await step('opfs: restore Node artifact (node -> browser OPFS), re-back up for the IndexedDB page', () => ev(b, async (eng) => {
  const out = {};
  for (const kind of ['plain', 'enc']) {
    const blob = await window.__idb.fixture(`node-${kind}-raw.tdbk`);
    const r = await window.taladb.restoreBackup(blob, { key: window.__ck.RAW_KEY, allowPlaintextDestination: true });
    const db = await window.taladb.openDB(r.name);
    const art = await db.backup({ key: window.__ck.RAW_KEY });
    await window.__idb.upload(`${eng}-opfs-from-node-${kind}.tdbk`, art.file);
    out[kind] = { storage: r.storage, kind: art.kind, size: art.size, count: await db.collection('docs').count() };
    await art.remove();
    await db.close();
  }
  return { ok: out.plain.storage === 'opfs' && out.plain.count === 100 && out.enc.count === 100, ...out };
}, engine));
await b.close();

// --- IndexedDB page ----------------------------------------------------------
b = await page('idb');
await step('idb: the fallback is in use (no OPFS sync access handles; snapshot in IndexedDB)', () => ev(b, async () => {
  const db = await window.taladb.openDB('m4c-src');
  await window.__idb.populate(db, 1000);
  await db.close();
  const keys = await window.__idb.keys();
  // The snapshot is in IndexedDB, and no OPFS database file holds data.
  let opfsBytes = null;
  try { opfsBytes = (await window.__ck.file('taladb_m4c-src.redb')).size; } catch { opfsBytes = 'absent'; }
  return { ok: keys.includes('m4c-src') && (opfsBytes === 'absent' || opfsBytes === 0), keys, opfsBytes };
}));

await step('idb: backup -> memory artifact; verify; inspect; restore into a new IndexedDB database with an equal snapshot and results', () => ev(b, async (eng) => {
  const db = await window.taladb.openDB('m4c-src');
  const progress = [];
  const t0 = performance.now();
  const art = await db.backup({ key: window.__ck.RAW_KEY, onProgress: (p) => progress.push(p.bytes) });
  const backupMs = performance.now() - t0;
  const pass = await db.backup({ passphrase: 'idb pass m4c' });
  const fp = await window.__idb.fingerprint(db);
  await db.close();
  const src = await window.__idb.sha('m4c-src');
  const v = await window.taladb.verifyBackup(art.file, { key: window.__ck.RAW_KEY });
  const h = await window.taladb.inspectBackup(art.file);
  const t1 = performance.now();
  const r = await window.taladb.restoreBackup(art.file, { key: window.__ck.RAW_KEY });
  const restoreMs = performance.now() - t1;
  const restored = await window.__idb.sha(r.name);
  const rdb = await window.taladb.openDB(r.name);
  const rfp = await window.__idb.fingerprint(rdb);
  await rdb.close();
  await window.__idb.upload(`${eng}-idb-raw.tdbk`, art.file);
  await window.__idb.upload(`${eng}-idb-pass.tdbk`, pass.file);
  return {
    ok: art.kind === 'memory' && art.file.size === art.size && v.backupId === art.backupId && h.authenticated === false
      && r.storage === 'indexeddb' && /^restored-/.test(r.name) && restored?.sha === src?.sha && rfp === fp && progress.length > 0,
    kind: art.kind, artifactBytes: art.size, snapshotBytes: src?.bytes, sourceSha: src?.sha, restoredSha: restored?.sha,
    resultsEqual: rfp === fp, backupMs: Math.round(backupMs), restoreMs: Math.round(restoreMs), progressEvents: progress.length,
  };
}, engine));

await step('node/opfs -> idb: restore Node and OPFS artifacts; snapshot digests equal the native sources', () => ev(b, async ({ eng, EXPECT }) => {
  const out = {};
  for (const [label, file, kind] of [['node-plain', 'node-plain-raw.tdbk', 'plain'], ['node-enc', 'node-enc-raw.tdbk', 'enc'], ['node-plain-pass', 'node-plain-pass.tdbk', 'plain'], ['opfs-from-node-plain', `${eng}-opfs-from-node-plain.tdbk`, 'plain'], ['opfs-from-node-enc', `${eng}-opfs-from-node-enc.tdbk`, 'enc']]) {
    const blob = await window.__idb.fixture(file);
    const key = file.includes('-pass') ? { passphrase: 'node backup pass' } : { key: window.__ck.RAW_KEY };
    const r = await window.taladb.restoreBackup(blob, { ...key, allowPlaintextDestination: true });
    const sha = (await window.__idb.sha(r.name))?.sha;
    out[label] = { storage: r.storage, sha, equal: sha === EXPECT[kind] };
  }
  return { ok: Object.values(out).every((o) => o.equal && o.storage === 'indexeddb'), ...out };
}, { eng: engine, EXPECT }));

await step('idb: refusals publish nothing (encrypted destination, encrypted source without opt-in, wrong key, tampered, truncated, oversize)', () => ev(b, async () => {
  const before = await window.__idb.keys();
  const art = await window.__idb.backupOnce('m4c-src');
  const enc = await window.__idb.fixture('node-enc-raw.tdbk');
  const bytes = new Uint8Array(await art.file.arrayBuffer());
  const flip = (at) => { const c = bytes.slice(); c[at] ^= 1; return new Blob([c]); };
  const big = new Blob([new Uint8Array(34 * 1024 * 1024)]);
  const tries = {
    destinationPassphrase: () => window.taladb.restoreBackup(art.file, { key: window.__ck.RAW_KEY, destination: { passphrase: 'x' } }),
    encryptedSourceNoOptIn: () => window.taladb.restoreBackup(enc, { key: window.__ck.RAW_KEY }),
    wrongKey: () => window.taladb.restoreBackup(art.file, { key: new Uint8Array(32) }),
    tamperedChunk: () => window.taladb.restoreBackup(flip(200), { key: window.__ck.RAW_KEY }),
    tamperedHeader: () => window.taladb.restoreBackup(flip(30), { key: window.__ck.RAW_KEY }),
    truncated: () => window.taladb.restoreBackup(new Blob([bytes.slice(0, bytes.length - 20)]), { key: window.__ck.RAW_KEY }),
    trailing: () => window.taladb.restoreBackup(new Blob([bytes, new Uint8Array(1)]), { key: window.__ck.RAW_KEY }),
    oversize34MiB: () => window.taladb.restoreBackup(big, { passphrase: 'never derived' }),
  };
  const out = {};
  for (const [k, f] of Object.entries(tries)) {
    const t0 = performance.now();
    const e = await window.__ck.rejection(f());
    out[k] = { refused: e !== null, ms: Math.round(performance.now() - t0), error: e?.slice(0, 160) };
  }
  const after = await window.__idb.keys();
  return { ok: Object.values(out).every((o) => o.refused) && JSON.stringify(after) === JSON.stringify(before) && out.oversize34MiB.ms < 500, nothingPublished: JSON.stringify(after) === JSON.stringify(before), ...out };
}));

await step('idb: a generated name that exists is refused, not replaced (forced collision)', () => ev(b, async () => {
  const art = await window.__idb.backupOnce('m4c-src');
  const restoreWith = async (query) => {
    const t = window.__ck.raw(query);
    try {
      const { jobId } = await t.call('restoreBegin', { rawKey: window.__ck.RAW_KEY.slice() });
      const buf = await art.file.arrayBuffer();
      await t.call('restorePush', { jobId, chunk: buf }, [buf]);
      return await t.call('restoreFinish', { jobId });
    } finally { t.terminate(); }
  };
  const first = await restoreWith('?forceName=restored-m4c-collide');
  const sha1 = (await window.__idb.sha('restored-m4c-collide'))?.sha;
  const second = await window.__ck.rejection(restoreWith('?forceName=restored-m4c-collide'));
  const sha2 = (await window.__idb.sha('restored-m4c-collide'))?.sha;
  return { ok: first.storage === 'indexeddb' && second !== null && /already exists/.test(second) && sha1 === sha2, second };
}));

await step('idb: an aborted publishing transaction (quota or eviction) publishes nothing', () => ev(b, async () => {
  const before = await window.__idb.keys();
  const art = await window.__idb.backupOnce('m4c-src');
  const t = window.__ck.raw('?fault=idb-add-abort');
  let error = null;
  try {
    const { jobId } = await t.call('restoreBegin', { rawKey: window.__ck.RAW_KEY.slice() });
    const buf = await art.file.arrayBuffer();
    await t.call('restorePush', { jobId, chunk: buf }, [buf]);
    await t.call('restoreFinish', { jobId });
  } catch (e) { error = String(e.message); } finally { t.terminate(); }
  const after = await window.__idb.keys();
  return { ok: error !== null && JSON.stringify(after) === JSON.stringify(before), error: error?.slice(0, 200) };
}));

await step('idb: writes during a backup; the artifact holds a consistent snapshot', () => ev(b, async () => {
  const db = await window.taladb.openDB('m4c-src');
  const docs = db.collection('docs');
  const base = await docs.count();
  let written = 0;
  let done = false;
  const backup = db.backup({ key: window.__ck.RAW_KEY, stepBytes: 64 * 1024 }).finally(() => { done = true; });
  while (!done) { await docs.insert({ late: written++, n: -1 }); }
  const art = await backup;
  const r = await window.taladb.restoreBackup(art.file, { key: window.__ck.RAW_KEY });
  const rdb = await window.taladb.openDB(r.name);
  const n = await rdb.collection('docs').count();
  const late = await rdb.collection('docs').count({ late: { $exists: true } });
  await rdb.close();
  await docs.deleteMany({ late: { $exists: true } });
  await db.close();
  return { ok: written > 0 && n >= base && n <= base + written && late === n - base, base, written, restored: n };
}));

await step('idb: cancel a backup with AbortSignal, then back up again', () => ev(b, async () => {
  const db = await window.taladb.openDB('m4c-src');
  const ac = new AbortController();
  const p = db.backup({ passphrase: 'idb pass m4c', iterations: 2_000_000, signal: ac.signal });
  setTimeout(() => ac.abort(new Error('stop')), 10);
  const e = await window.__ck.rejection(p);
  const again = await db.backup({ key: window.__ck.RAW_KEY });
  await db.close();
  return { ok: e === 'stop' && again.kind === 'memory', error: e };
}));

/** A second tab in the same browser (and profile) as `b`. */
async function secondTab(b) {
  const p = typeof b.page.context === 'function' ? await b.page.context().newPage() : await b.page.browser().newPage();
  await p.goto(`${srv.origin}/?idb=1`, { timeout: 120_000 });
  for (let i = 0; !(await p.evaluate('window.__ready === true')); i++) {
    if (i > 1200) throw new Error('second tab not ready');
    await sleep(100);
  }
  await p.evaluate(PAGE_HELPERS);
  await p.evaluate(IDB_HELPERS);
  return { page: p, close: () => p.close() };
}

await step('idb: a follower tab backs up through the owner', async () => {
  const b2 = await secondTab(b);
  try {
    const owner = await ev(b, async () => { window.__ownerDb = await window.taladb.openDB('m4c-src'); return window.__ownerDb.isPrimary(); });
    const r = await ev(b2, async () => {
      const db = await window.taladb.openDB('m4c-src');
      const primary = await db.isPrimary();
      const art = await db.backup({ key: window.__ck.RAW_KEY });
      const v = await window.taladb.verifyBackup(art.file, { key: window.__ck.RAW_KEY });
      await db.close();
      return { primary, kind: art.kind, entries: v.entries };
    });
    await ev(b, async () => window.__ownerDb.close());
    return { ok: owner === true && r.primary === false && r.kind === 'memory' && r.entries > 0, owner, ...r };
  } finally { await b2.close(); }
});

await step('idb: limits — near the 32 MiB boundary works, past it is refused before publication', () => ev(b, async () => {
  const db = await window.taladb.openDB('m4c-big', { durability: { flush_every_write: false } });
  const docs = db.collection('docs');
  const blob = 'k'.repeat(1024 * 1024 - 64);
  // About 30 MiB of payload.
  for (let i = 0; i < 30; i++) await docs.insert({ i, blob });
  await db.flush();
  const snap = await window.__idb.sha('m4c-big');
  let t0 = performance.now();
  const art = await db.backup({ key: window.__ck.RAW_KEY });
  const backupMs = performance.now() - t0;
  t0 = performance.now();
  const r = await window.taladb.restoreBackup(art.file, { key: window.__ck.RAW_KEY });
  const restoreMs = performance.now() - t0;
  const restored = await window.__idb.sha(r.name);
  // Past the limit: 4 more MiB in memory (persisting them fails, as the
  // fallback reports), then a backup.
  let writeError = null;
  for (let i = 0; i < 4; i++) { try { await docs.insert({ over: i, blob }); } catch (e) { writeError = String(e.message).slice(0, 160); } }
  const over = await window.__ck.rejection(db.backup({ key: window.__ck.RAW_KEY }));
  await db.close().catch(() => {});
  const mem = performance.memory ? { usedJSHeapSize: performance.memory.usedJSHeapSize, totalJSHeapSize: performance.memory.totalJSHeapSize } : null;
  return {
    ok: art.kind === 'memory' && restored?.sha === snap?.sha && over !== null && /IndexedDB fallback/.test(over),
    snapshotBytes: snap?.bytes, artifactBytes: art.size, backupMs: Math.round(backupMs), restoreMs: Math.round(restoreMs), overLimitError: over?.slice(0, 200), writeError, jsHeap: mem,
  };
}));
await b.close();

// --- Tab termination around publication --------------------------------------
async function killedRestore(fault, point, delayMs) {
  let k = await page('idb');
  const from = srv.probes.length;
  await ev(k, async (fault) => {
    const art = await window.__idb.backupOnce('m4c-src');
    const t = window.__ck.raw('?fault=' + fault);
    const { jobId } = await t.call('restoreBegin', { rawKey: window.__ck.RAW_KEY.slice() });
    const buf = await art.file.arrayBuffer();
    await t.call('restorePush', { jobId, chunk: buf }, [buf]);
    t.call('restoreFinish', { jobId }).catch(() => {});
    return true;
  }, fault);
  const hit = await srv.waitProbe((p) => p.point === point, { from, timeoutMs: 120_000 });
  if (delayMs) await sleep(delayMs);
  const list = k.pids();
  k.kill(list);
  await k.waitGone(list);
  k = await page('idb');
  const state = await ev(k, async (name) => {
    const keys = await window.__idb.keys();
    const present = keys.includes(name);
    let count = null;
    if (present) { const db = await window.taladb.openDB(name); count = await db.collection('docs').count(); await db.close(); }
    const src = await window.taladb.openDB('m4c-src');
    const srcCount = await src.collection('docs').count();
    await src.close();
    return { present, count, srcCount };
  }, hit.name);
  await k.close();
  return { delayMs, restoredName: hit.name, ...state };
}
await step('idb: browser killed before the IndexedDB add — nothing published, source intact', async () => {
  const r = await killedRestore('pause-before-idb-add', 'before-idb-add', 0);
  return { ok: r.present === false && r.srcCount === 990, ...r };
});
await step('idb: browser killed around the add commit — either absent or complete', async () => {
  const runs = [];
  for (const d of [0, 1, 3, 10, 30]) runs.push(await killedRestore('signal-idb-add', 'idb-add-start', d));
  return { ok: runs.every((r) => (r.present ? r.count === 990 : true) && r.srcCount === 990), runs };
});

// --- IndexedDB -> OPFS -----------------------------------------------------------
b = await page('opfs');
await step('opfs: restore the IndexedDB page\'s artifacts (idb -> browser OPFS), re-back up for a native digest', () => ev(b, async (eng) => {
  const out = {};
  for (const [file, key] of [[`${eng}-idb-raw.tdbk`, { key: window.__ck.RAW_KEY }], [`${eng}-idb-pass.tdbk`, { passphrase: 'idb pass m4c' }]]) {
    const r = await window.taladb.restoreBackup(await window.__idb.fixture(file), key);
    const db = await window.taladb.openDB(r.name);
    const art = await db.backup({ key: window.__ck.RAW_KEY });
    await window.__idb.upload(`${eng}-opfs-from-${file}`, art.file);
    out[file] = { storage: r.storage, count: await db.collection('docs').count() };
    await art.remove();
    await db.close();
  }
  return { ok: Object.values(out).every((o) => o.storage === 'opfs' && o.count === 990), ...out };
}, engine));
await b.close();

report.finished_at = new Date().toISOString();
await save();
srv.kill();
const failed = report.cases.filter((c) => !c.ok).length;
log(`${report.cases.length - failed}/${report.cases.length} pass`);
process.exit(failed === 0 ? 0 : 1);
