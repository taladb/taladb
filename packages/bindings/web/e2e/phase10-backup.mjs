// Phase 10 — encrypted backup, verification and restore (v0.14.0 M4-A).
//
// Real browser, real OPFS, the production worker and WASM, through the public
// `taladb` API. Fault injection uses the same worker served with a test
// prelude (see server.mjs and fault-prelude.js); production code has no test
// hooks. Every `page.evaluate` takes one argument, so the file also runs
// under Playwright's engines (see V014_M4A_BROWSER_VALIDATION_REPORT.md).
import { newTab, sleep } from './lib.mjs';

/** Page-side helpers, installed once per page. */
const HELPERS = String.raw`
window.__bk = {
  RAW_KEY: new Uint8Array(32).map((_, i) => (i * 7 + 3) & 255),
  OTHER_KEY: new Uint8Array(32).map((_, i) => (i * 11 + 5) & 255),
  async sha(blob) {
    const d = await crypto.subtle.digest('SHA-256', await blob.arrayBuffer());
    return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, '0')).join('');
  },
  /** Every OPFS entry, recursively: [path, kind, size]. */
  async tree(dir, prefix = '') {
    dir ??= await navigator.storage.getDirectory();
    const out = [];
    for await (const [name, h] of dir.entries()) {
      const p = prefix + name;
      if (h.kind === 'directory') { out.push([p + '/', 'dir', 0]); out.push(...(await window.__bk.tree(h, p + '/'))); }
      else out.push([p, 'file', (await h.getFile()).size]);
    }
    return out.sort((a, b) => (a[0] < b[0] ? -1 : 1));
  },
  async fileSha(path) {
    let dir = await navigator.storage.getDirectory();
    const parts = path.split('/');
    for (const p of parts.slice(0, -1)) dir = await dir.getDirectoryHandle(p);
    return window.__bk.sha(await (await dir.getFileHandle(parts.at(-1))).getFile());
  },
  vec(seed, d) { return Array.from({ length: d }, (_, i) => Math.sin(seed * 12.9898 + i * 78.233) * 0.5 + (i === seed % d ? 1 : 0)); },
  async seed(db, n = 200) {
    const docs = db.collection('docs');
    await docs.createIndex('n');
    await docs.createCompoundIndex(['cat', 'n']);
    await docs.createFtsIndex('body');
    await docs.createVectorIndex('v', { dimensions: 8 });
    const words = ['alpha', 'beta', 'gamma', 'delta', 'omega'];
    const batch = [];
    for (let i = 0; i < n; i++) {
      batch.push({
        n: i, cat: 'c' + (i % 4), body: words[i % 5] + ' ' + words[(i * 3) % 5] + ' note ' + i,
        v: window.__bk.vec(i, 8), f: i + 0.25, neg: -i, b: i % 2 === 0, nul: null,
        arr: [1, 'x', { y: i }], obj: { a: { b: [i, i * 2] } }, big: 9007199254740991, uni: 'ñ😀 ' + i,
      });
    }
    await docs.insertMany(batch);
    await docs.deleteMany({ n: { $gte: n - 20 } });
    await db.collection('empty').createIndex('x');
    const graph = db.collection('graph');
    await graph.createVectorIndex('v', { dimensions: 16 });
    await graph.insertMany(Array.from({ length: 120 }, (_, i) => ({ i, v: window.__bk.vec(i + 1000, 16) })));
    await graph.rebuildVectorIndex('v', { m: 8, efConstruction: 32 });
    const staged = db.collection('staged');
    await staged.createVectorIndex('v', { dimensions: 8 });
    await staged.insertMany(Array.from({ length: 100 }, (_, i) => ({ i, v: window.__bk.vec(i + 2000, 8) })));
    const build = await staged.beginVectorBuild('v', { m: 4, efConstruction: 16 });
    await staged.stepVectorBuild('v', build.id, 10);
  },
  /** Everything a restored database must reproduce exactly. */
  async snapshot(db) {
    const out = {};
    const byId = (a, b) => (a._id < b._id ? -1 : 1);
    for (const name of ['docs', 'empty', 'graph', 'staged']) {
      const c = db.collection(name);
      out[name] = { docs: (await c.find()).sort(byId), indexes: await c.listIndexes() };
    }
    const docs = db.collection('docs');
    const q = window.__bk.vec(3, 8);
    const ids = (hits) => hits.map((h) => [h.document._id, h.score]);
    out.search = {
      text: ids(await docs.searchText('body', 'alpha gamma', 10)),
      nearest: ids(await docs.findNearest('v', q, 10)),
      hybrid: (await docs.hybridSearch({ textField: 'body', text: 'beta' }, { vectorField: 'v', vector: q }, 10)).map((h) => [h.document._id, h.score]),
      filtered: (await docs.find({ cat: 'c1', n: { $gte: 40 } })).map((d) => d._id).sort(),
      count: await docs.count({ b: true }),
    };
    const ann = await db.collection('graph').searchVectors('v', window.__bk.vec(1005, 16), 5, undefined, { mode: 'ann' });
    out.graph = { path: ann.execution.path, hits: ann.hits.map((h) => [h.document._id, h.score]) };
    const st = await db.collection('staged').vectorIndexStatus('v');
    out.staged = { state: st.state, build: st.build?.state ?? null, processed: st.build?.processed ?? null, total: st.build?.total ?? null };
    return out;
  },
  /** A raw worker speaking the worker protocol, optionally a fault variant. */
  raw(query = '') {
    const w = new Worker('/taladb/@taladb/web/worker/taladb.worker.js' + query, { type: 'module' });
    let id = 0;
    const pending = new Map();
    w.onmessage = ({ data }) => {
      const p = pending.get(data.id);
      if (!p) return;
      pending.delete(data.id);
      if (data.error !== undefined) p.rej(new Error(data.error)); else p.res(data.result);
    };
    return {
      call(op, args = {}, transfer = []) {
        return new Promise((res, rej) => { const i = ++id; pending.set(i, { res, rej }); w.postMessage({ id: i, op, ...args }, transfer); });
      },
      terminate() { w.terminate(); },
    };
  },
  /** Run a restore through a raw (fault or forced-name) worker. */
  async rawRestore(query, blob, args) {
    const t = window.__bk.raw(query);
    try {
      const { jobId } = await t.call('restoreBegin', args);
      for (let at = 0; at < blob.size; at += 65536) {
        const buf = await blob.slice(at, at + 65536).arrayBuffer();
        await t.call('restorePush', { jobId, chunk: buf }, [buf]);
      }
      return await t.call('restoreFinish', { jobId });
    } finally { t.terminate(); }
  },
  async mutate(blob, at, xor = 0x01) {
    const b = new Uint8Array(await blob.arrayBuffer());
    b[at] ^= xor;
    return new Blob([b]);
  },
  async rejection(p) {
    try { await p; return null; } catch (e) { return String(e?.message ?? e); }
  },
};
`;

async function install(page) {
  await page.evaluate(HELPERS);
}

const RESTORE_NAMES = (tree) => tree.filter(([p]) => /^taladb_restored-/.test(p)).map(([p]) => p);

export async function run(browser, r) {
  const page = await newTab(browser, { label: 'B1' });
  await install(page);

  await r.test('backup → verify → restore → open: every value, index, search and build state is reproduced', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB, restoreBackup, verifyBackup, inspectBackup } = window.taladb;
      const db = await openDB('bk-src.db');
      window.src = db;
      await window.__bk.seed(db);
      const before = await window.__bk.snapshot(db);
      const progress = [];
      const art = await db.backup({ key: window.__bk.RAW_KEY, stepBytes: 65536, onProgress: (p) => progress.push(p.bytes) });
      window.art = art;
      const header = await inspectBackup(art.file);
      const verified = await verifyBackup(art.file, { key: window.__bk.RAW_KEY });
      const restored = await restoreBackup(art.file, { key: window.__bk.RAW_KEY });
      const copy = await openDB(restored.name);
      const after = await window.__bk.snapshot(copy);
      const srcAfter = await window.__bk.snapshot(db);
      await copy.close();
      await art.remove();
      return {
        same: JSON.stringify(before) === JSON.stringify(after),
        srcSame: JSON.stringify(before) === JSON.stringify(srcAfter),
        diff: JSON.stringify(before) === JSON.stringify(after) ? null : [JSON.stringify(before).slice(0, 400), JSON.stringify(after).slice(0, 400)],
        graphPath: after.graph.path, staged: after.staged, docs: after.docs.docs.length, empty: after.empty,
        art: { name: art.name, size: art.size, fileSize: art.file.size, backupId: art.backupId, entries: art.entries },
        header, verified: { ...verified, manifest: { ...verified.manifest, createdAt: String(verified.manifest.createdAt) } },
        restored: { name: restored.name, destinationEncrypted: restored.destinationEncrypted, sourceEncrypted: restored.manifest.sourceEncrypted },
        steps: progress.length, monotone: progress.every((b, i) => i === 0 || b >= progress[i - 1]),
      };
    });
    r.ok(out.same, 'restored database equals the source (documents, ids, indexes, text/vector/hybrid search, HNSW, staged build)');
    if (!out.same) r.note(`diff: ${out.diff}`);
    r.ok(out.srcSame, 'the source is unchanged and still usable');
    r.eq(out.graphPath, 'hnsw', 'the restored HNSW graph answers ANN queries (no rebuild)');
    r.eq(out.staged.build, 'building', 'an in-progress HNSW build is restored as in progress');
    r.ok(out.staged.processed > 0 && out.staged.processed < out.staged.total, `at the same point (${out.staged.processed}/${out.staged.total})`);
    r.eq(out.docs, 180, 'deleted documents stay deleted (200 − 20)');
    r.eq(out.empty.docs.length, 0, 'an empty collection is restored');
    r.ok(out.empty.indexes.btree.includes('x'), 'with its index');
    r.ok(/^restored-[0-9a-hjkmnp-tv-z]{26}$/.test(out.restored.name), 'a generated 128-bit identity');
    r.eq([out.restored.destinationEncrypted, out.restored.sourceEncrypted], [false, false], 'plaintext → plaintext');
    r.ok(/^[0-9a-z]{26}\.tdbk$/.test(out.art.name), 'artifact named <random>.tdbk');
    r.eq(out.art.size, out.art.fileSize, 'artifact size matches the OPFS file');
    r.eq(out.header.backupId, out.art.backupId, 'inspect reads the id (unauthenticated)');
    r.eq(out.header.authenticated, false, 'inspect says it is unauthenticated');
    r.eq(out.verified.backupId, out.art.backupId, 'verify authenticates the same id');
    r.eq(out.verified.artifactBytes, out.art.size, 'verify read the whole artifact');
    r.ok(out.steps >= 2 && out.monotone, `progress reported per step (${out.steps} steps of 64 KiB)`);
  });

  await r.test('passphrase backup → encrypted destination with independent credentials and a fresh salt', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB, restoreBackup, verifyBackup } = window.taladb;
      const t0 = performance.now();
      const art = await window.src.backup({ passphrase: 'backup pass' });
      const backupMs = performance.now() - t0;
      const verified = await verifyBackup(art.file, { passphrase: 'backup pass' });
      const restored = await restoreBackup(art.file, { passphrase: 'backup pass', destination: { passphrase: 'db pass 2' } });
      const tree = await window.__bk.tree();
      const salt = tree.find(([p]) => p === `taladb_${restored.name}.redb.salt`);
      const wrongDbPass = await window.__bk.rejection(openDB(restored.name, { passphrase: 'backup pass' }));
      const copy = await openDB(restored.name, { passphrase: 'db pass 2' });
      const n = await copy.collection('docs').count();
      await copy.close();
      await art.remove();
      return { kdf: verified.kdf, encrypted: restored.destinationEncrypted, salt, wrongDbPass, n, backupMs };
    });
    r.eq(out.kdf, { kind: 'pbkdf2-sha256', iterations: 600000 }, 'PBKDF2-SHA256 at 600,000 iterations');
    r.eq(out.encrypted, true, 'destination encrypted');
    r.eq(out.salt?.[2], 16, 'a 16-byte salt published beside it');
    r.ok(out.wrongDbPass !== null, 'the backup passphrase does not open the restored database');
    r.eq(out.n, 180, 'the destination passphrase does');
    r.note(`passphrase backup ${out.backupMs.toFixed(0)} ms (includes PBKDF2 in WASM)`);
  });

  await r.test('encrypted source: plaintext destination refused unless explicitly allowed', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB, restoreBackup } = window.taladb;
      const enc = await openDB('bk-enc.db', { passphrase: 'source pass' });
      await enc.collection('s').insertMany([{ secret: 1 }, { secret: 2 }]);
      const art = await enc.backup({ key: window.__bk.RAW_KEY });
      await enc.close();
      const before = RESTORE_NAMES(await window.__bk.tree());
      const refused = await window.__bk.rejection(restoreBackup(art.file, { key: window.__bk.RAW_KEY }));
      const between = RESTORE_NAMES(await window.__bk.tree());
      const allowed = await restoreBackup(art.file, { key: window.__bk.RAW_KEY, allowPlaintextDestination: true });
      const toEncrypted = await restoreBackup(art.file, { key: window.__bk.RAW_KEY, destination: { passphrase: 'other' } });
      const copy = await openDB(allowed.name);
      const n = await copy.collection('s').count();
      await copy.close();
      await art.remove();
      return { refused, created: between.length - before.length, sourceEncrypted: allowed.manifest.sourceEncrypted, n, toEnc: toEncrypted.destinationEncrypted };
      function RESTORE_NAMES(tree) { return tree.filter(([p]) => /^taladb_restored-/.test(p)); }
    });
    r.ok(/plaintext|unencrypted|encrypted source/i.test(out.refused ?? ''), `refused: ${out.refused}`);
    r.eq(out.created, 0, 'nothing created by the refused restore');
    r.eq(out.sourceEncrypted, true, 'manifest records an encrypted source (OPFS classification, RB-M2-05)');
    r.eq(out.n, 2, 'explicitly allowed plaintext restore works');
    r.eq(out.toEnc, true, 'encrypted → encrypted works');
  });

  await r.test('security: wrong keys, tampering, truncation, trailing bytes, versions and KDF cost never publish', async (r) => {
    const out = await page.evaluate(async () => {
      const { restoreBackup, verifyBackup } = window.taladb;
      const K = window.__bk.RAW_KEY;
      const art = await window.src.backup({ key: K });
      const pass = await window.src.backup({ passphrase: 'pp' });
      const f = art.file;
      const cases = {
        wrongRawKey: [f, { key: window.__bk.OTHER_KEY }],
        wrongPassphrase: [pass.file, { passphrase: 'not it' }],
        wrongKeyType: [f, { passphrase: 'pp' }],
        headerTamper: [await window.__bk.mutate(f, 30), { key: K }],
        versionField: [await window.__bk.mutate(f, 4, 0x02), { key: K }],
        chunkTamper: [await window.__bk.mutate(f, Math.floor(f.size / 2)), { key: K }],
        lastByteTamper: [await window.__bk.mutate(f, f.size - 1), { key: K }],
        truncated: [f.slice(0, f.size - 17), { key: K }],
        truncatedToHeader: [f.slice(0, 96), { key: K }],
        trailingBytes: [new Blob([f, new Uint8Array([0])]), { key: K }],
        empty: [new Blob([]), { key: K }],
        kdfTooCostly: [pass.file, { passphrase: 'pp', maxIterations: 100000 }],
        sizeLimit: [f, { key: K, maxBytes: 1024 }],
      };
      const before = (await window.__bk.tree()).filter(([p]) => /^taladb_restored-|^\.taladb-restore\/./.test(p)).length;
      const results = {};
      for (const [name, [src, opts]] of Object.entries(cases)) {
        results[name] = {
          restore: await window.__bk.rejection(restoreBackup(src, opts)),
          verify: await window.__bk.rejection(verifyBackup(src, opts)),
        };
      }
      const after = (await window.__bk.tree()).filter(([p]) => /^taladb_restored-|^\.taladb-restore\/./.test(p)).length;
      await art.remove(); await pass.remove();
      return { results, created: after - before };
    });
    for (const [name, res] of Object.entries(out.results)) {
      r.ok(res.restore !== null, `${name}: restore refused (${(res.restore ?? '').slice(0, 70)})`);
      r.ok(!/may remain|temporary files/.test(res.restore ?? ''), `${name}: no leftover is claimed`);
      r.ok(res.verify !== null, `${name}: verify refused`);
    }
    r.eq(out.created, 0, 'no restored database and no staging left behind by any refusal');
  });

  await r.test('reads and writes interleave with a backup; the backup is the snapshot at its start', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB, restoreBackup } = window.taladb;
      const db = await openDB('bk-busy.db');
      const c = db.collection('busy');
      await c.createIndex('k');
      const big = 'x'.repeat(2000);
      for (let i = 0; i < 4000; i += 500) await c.insertMany(Array.from({ length: 500 }, (_, j) => ({ k: i + j, big })));
      let reads = 0, writes = 0, done = false;
      const latencies = [];
      const backup = db.backup({ key: window.__bk.RAW_KEY, stepBytes: 65536 }).finally(() => { done = true; });
      const traffic = (async () => {
        while (!done) {
          const t = performance.now();
          await c.count({ k: { $gte: 100 } });
          latencies.push(performance.now() - t);
          reads++;
          await c.insert({ k: 100000 + writes, big: 'late' });
          writes++;
        }
      })();
      const art = await backup;
      await traffic;
      const restored = await restoreBackup(art.file, { key: window.__bk.RAW_KEY });
      const copy = await openDB(restored.name);
      const inCopy = await copy.collection('busy').count();
      const late = await copy.collection('busy').count({ big: 'late' });
      await copy.close();
      const inSource = await c.count();
      await art.remove();
      await db.close();
      latencies.sort((a, b) => a - b);
      return { reads, writes, inCopy, late, inSource, p50: latencies[latencies.length >> 1], max: latencies.at(-1) };
    });
    r.ok(out.reads > 0 && out.writes > 0, `${out.reads} reads and ${out.writes} writes completed during the backup`);
    r.eq(out.inCopy, 4000, 'the backup holds the snapshot taken at its start');
    r.eq(out.late, 0, 'no write made during the backup is in it');
    r.eq(out.inSource, 4000 + out.writes, 'every concurrent write landed in the source');
    r.note(`read latency during backup p50 ${out.p50?.toFixed(1)} ms, max ${out.max?.toFixed(1)} ms`);
  });

  await r.test('cancellation, close and simultaneous jobs: no partial artifact, transactions released', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB } = window.taladb;
      const partials = async () => (await window.__bk.tree()).filter(([p]) => p.startsWith('.taladb-backups/') && p.endsWith('.partial')).length;
      const ac = new AbortController();
      const db = window.src;
      let steps = 0;
      const cancelled = window.__bk.rejection(db.backup({ key: window.__bk.RAW_KEY, stepBytes: 65536, signal: ac.signal, onProgress: () => { if (++steps === 2) ac.abort(); } }));
      const cancelErr = await cancelled;
      const afterCancel = await partials();
      const [a, b] = await Promise.all([db.backup({ key: window.__bk.RAW_KEY }), db.backup({ key: window.__bk.OTHER_KEY })]);
      const twoDistinct = a.name !== b.name && a.backupId !== b.backupId;
      await a.remove(); await b.remove();
      const other = await openDB('bk-close.db');
      await other.collection('x').insertMany(Array.from({ length: 3000 }, (_, i) => ({ i, pad: 'y'.repeat(500) })));
      // Close at the first progress report, with small steps so many
      // remain: a fixed delay raced the backup, which a fast machine finished
      // before the close arrived (first CI run).
      let closing = null;
      const p = window.__bk.rejection(other.backup({
        key: window.__bk.RAW_KEY,
        stepBytes: 65536,
        onProgress: () => { closing ??= other.close(); },
      }));
      const closeErr = await p;
      await closing;
      await new Promise((res) => setTimeout(res, 100));
      // A failure that the application ignores must not be swallowed.
      const unhandled = new Promise((res) => {
        const timer = setTimeout(() => res(null), 5_000);
        window.addEventListener('unhandledrejection', (e) => { e.preventDefault(); clearTimeout(timer); res(String(e.reason?.message)); }, { once: true });
      });
      void db.backup({ key: new Uint8Array(3) });
      return { unhandled: await unhandled, cancelErr, afterCancel, twoDistinct, closeErr, afterClose: await partials(), srcUsable: await db.collection('docs').count() };
    });
    r.ok(out.cancelErr !== null, `abort rejects (${out.cancelErr})`);
    r.eq(out.afterCancel, 0, 'no partial file after cancel');
    r.ok(out.twoDistinct, 'two simultaneous backups produce two distinct artifacts');
    r.ok(/database closed/.test(out.closeErr ?? ''), `closing the database ends its backup (${(out.closeErr ?? 'no error').slice(0, 80)})`);
    r.eq(out.afterClose, 0, 'no partial file after close');
    r.ok(/32 bytes/.test(out.unhandled ?? ''), `an ignored failure is an unhandled rejection (${out.unhandled})`);
    r.eq(out.srcUsable, 180, 'the source stays usable');
  });

  await r.test('fault injection: a failed flush, short write or publication never yields a backup artifact', async (r) => {
    const out = await page.evaluate(async () => {
      const results = {};
      const backups = async () => (await window.__bk.tree()).filter(([p]) => p.startsWith('.taladb-backups/') && !p.endsWith('/')).map(([p]) => p);
      for (const fault of ['backup-flush', 'backup-short-write', 'backup-publish']) {
        const pre = new Set(await backups());
        const w = window.__bk.raw('?fault=' + fault);
        try {
          await w.call('init', { dbName: 'bk-fault-' + fault });
          await w.call('insertMany', { collection: 'f', docsJson: JSON.stringify(Array.from({ length: 300 }, (_, i) => ({ i, pad: 'z'.repeat(400) }))) });
          const { jobId } = await w.call('backupBegin', { rawKey: window.__bk.RAW_KEY });
          let err = null, finished = null;
          for (;;) {
            try {
              const s = await w.call('backupStep', { jobId, maxBytes: 65536 });
              if (s.state === 'finished') { finished = s; break; }
            } catch (e) { err = String(e.message); break; }
          }
          const files = (await backups()).filter((p) => !pre.has(p));
          results[fault] = { err, finished: finished !== null, files };
          await w.call('close');
        } finally { w.terminate(); }
      }
      return results;
    });
    for (const [fault, res] of Object.entries(out)) {
      r.ok(res.err !== null && !res.finished, `${fault}: the job reports failure (${(res.err ?? '').slice(0, 70)})`);
      r.eq(res.files, [], `${fault}: nothing left in .taladb-backups`);
    }
  });

  await r.test('restore safety: forced name collision, held lock, crash mid-restore, failed flush and publication', async (r) => {
    const out = await page.evaluate(async () => {
      const K = window.__bk.RAW_KEY;
      const art = await window.src.backup({ key: K });
      const root = await navigator.storage.getDirectory();
      const results = {};
      // 1. A database already holds the generated name: refused, untouched.
      await window.writeRootFile('taladb_restored-collision.redb', new Uint8Array([1, 2, 3, 4, 5]));
      const shaBefore = await window.__bk.fileSha('taladb_restored-collision.redb');
      results.collision = await window.__bk.rejection(window.__bk.rawRestore('?forceName=restored-collision', art.file, { rawKey: K }));
      results.collisionIntact = shaBefore === await window.__bk.fileSha('taladb_restored-collision.redb');
      // 2. Only a stray salt holds the name: refused too (never adopt it).
      await window.writeRootFile('taladb_restored-saltonly.redb.salt', new Uint8Array(16));
      results.saltOnly = await window.__bk.rejection(window.__bk.rawRestore('?forceName=restored-saltonly', art.file, { rawKey: K }));
      // 3. Another context holds the lock for the name: refused.
      let release;
      await new Promise((res) => navigator.locks.request('taladb:taladb_restored-locked.redb', () => new Promise((r2) => { release = r2; res(); })));
      results.locked = await window.__bk.rejection(window.__bk.rawRestore('?forceName=restored-locked', art.file, { rawKey: K }));
      release();
      // 4. Crash mid-restore (the worker dies): nothing at any database name.
      const dbsBefore = (await window.__bk.tree()).filter(([p]) => /^taladb_restored-[0-9a-z]{26}\.redb/.test(p)).length;
      const crash = window.__bk.raw('');
      const { jobId } = await crash.call('restoreBegin', { rawKey: K });
      const half = await art.file.slice(0, Math.floor(art.file.size / 2)).arrayBuffer();
      await crash.call('restorePush', { jobId, chunk: half }, [half]);
      crash.terminate();
      await new Promise((res) => setTimeout(res, 200));
      const tree = await window.__bk.tree();
      results.crashRootDbs = tree.filter(([p]) => /^taladb_restored-[0-9a-z]{26}\.redb/.test(p)).length - dbsBefore;
      results.crashStaging = tree.filter(([p]) => /^\.taladb-restore\/[0-9a-z]{26}\/db\.redb$/.test(p)).length;
      // 5. Faults in staging and publication.
      for (const [fault, dest] of [['staging-flush', null], ['salt-short-write', 'p'], ['publish-db', null], ['publish-salt', 'p']]) {
        const pre = (await window.__bk.tree()).filter(([p]) => /^taladb_restored-[0-9a-z]{26}/.test(p)).length;
        const err = await window.__bk.rejection(window.__bk.rawRestore('?fault=' + fault, art.file, { rawKey: K, destinationPassphrase: dest }));
        const post = (await window.__bk.tree()).filter(([p]) => /^taladb_restored-[0-9a-z]{26}/.test(p)).length;
        results[fault] = { err, published: post - pre };
      }
      await art.remove();
      // Manual recovery documented: clean what the crash left, by hand.
      await root.removeEntry('.taladb-restore', { recursive: true }).catch(() => {});
      await root.removeEntry('taladb_restored-collision.redb');
      await root.removeEntry('taladb_restored-saltonly.redb.salt');
      return results;
    });
    r.ok(out.collision !== null, `existing database name refused (${(out.collision ?? '').slice(0, 70)})`);
    r.ok(out.collisionIntact, 'the existing database is byte-identical afterwards');
    r.ok(out.saltOnly !== null, 'a stray salt at the name is refused, never adopted');
    r.ok(out.locked !== null, 'a held lock for the name is refused');
    r.eq(out.crashRootDbs, 0, 'a crash mid-restore leaves nothing at any database name');
    r.eq(out.crashStaging, 1, 'its leftovers stay in .taladb-restore/ for manual recovery');
    for (const fault of ['staging-flush', 'salt-short-write', 'publish-db', 'publish-salt']) {
      r.ok(out[fault].err !== null, `${fault}: restore fails (${(out[fault].err ?? '').slice(0, 60)})`);
      r.eq(out[fault].published, 0, `${fault}: nothing published`);
    }
  });

  // RB-M5AF-01: a job that cannot remove its own OPFS files says so, instead of
  // reporting a clean cancellation or only its first error.
  await r.test('a cancelled or failed job that cannot remove its temporary files names them', async (r) => {
    const art = await page.evaluate(async () => {
      const a = await window.src.backup({ key: window.__bk.RAW_KEY });
      return { name: a.name, bytes: [...new Uint8Array(await a.file.arrayBuffer())] };
    });
    const faulty = await newTab(browser, { label: 'B-cleanup', query: '?workerFault=cleanup' });
    await install(faulty);
    const out = await faulty.evaluate(async ({ bytes, name }) => {
      const { openDB, restoreBackup } = window.taladb;
      const K = window.__bk.RAW_KEY;
      const blob = new Blob([new Uint8Array(bytes)]);
      const files = async (re) => (await window.__bk.tree()).filter(([p]) => re.test(p)).map(([p]) => p);
      const temporary = /^\.taladb-restore\/.*db\.redb$|\.tdbk\.partial$/;
      const failure = async (work) => {
        const pre = new Set(await files(temporary));
        const published = (await files(/^taladb_restored-/)).length;
        let error = null;
        try { await work(); } catch (e) { error = { name: e.name, message: String(e.message) }; }
        return { error, left: (await files(temporary)).filter((p) => !pre.has(p)), published: (await files(/^taladb_restored-/)).length - published };
      };
      const results = {};
      results.restoreAbort = await failure(() => {
        const c = new AbortController();
        return restoreBackup(blob, { key: K, signal: c.signal, onProgress: () => c.abort() });
      });
      const damaged = await window.__bk.mutate(blob, blob.size - 40);
      results.restoreDamaged = await failure(() => restoreBackup(damaged, { key: K }));
      const db = await openDB('bk-cleanup');
      await db.collection('c').insertMany(Array.from({ length: 300 }, (_, i) => ({ i, pad: 'z'.repeat(400) })));
      results.backupAbort = await failure(() => {
        const c = new AbortController();
        return db.backup({ key: K, stepBytes: 65536, signal: c.signal, onProgress: () => c.abort() });
      });
      // The database closes while its backup runs, with and without an abort.
      for (const abort of [true, false]) {
        const other = await openDB('bk-cleanup-close');
        if (abort) await other.collection('c').insertMany(Array.from({ length: 300 }, (_, i) => ({ i, pad: 'z'.repeat(400) })));
        let closed = null;
        results[abort ? 'backupAbortClose' : 'backupClose'] = await failure(() => {
          const c = new AbortController();
          return other.backup({ key: K, stepBytes: 65536, signal: c.signal, onProgress: () => { if (abort) c.abort(); closed ??= other.close(); } });
        });
        await closed;
      }
      await db.close();
      // This context has no fault: clean up by hand, as the guide says.
      const root = await navigator.storage.getDirectory();
      const backups = await root.getDirectoryHandle('.taladb-backups');
      for (const job of ['backupAbort', 'backupAbortClose', 'backupClose']) {
        for (const p of results[job].left) await backups.removeEntry(p.split('/').pop());
      }
      await backups.removeEntry(name);
      await root.removeEntry('.taladb-restore', { recursive: true });
      return results;
    }, art);
    for (const [job, res] of Object.entries(out)) {
      r.eq(res.left.length, 1, `${job}: the fault left one temporary file`);
      r.eq(res.published, 0, `${job}: nothing published`);
      const named = (res.left[0] ?? '?').replace(/\/db\.redb$/, '');
      r.ok(res.error?.message.includes('could not remove its temporary files') && res.error.message.includes(named),
        `${job}: the error names what it left (${(res.error?.message ?? 'none').slice(0, 90)})`);
      r.ok(res.error?.name !== 'AbortError', `${job}: not reported as a clean cancellation`);
    }
    r.ok(/authenticat|damaged|wrong key|tamper/i.test(out.restoreDamaged.error?.message ?? ''), 'the original failure is still reported');
    r.ok(!/may remain/.test(out.restoreDamaged.error?.message ?? ''), 'and what is left is stated once, as a fact');
    await faulty.close();
  });

  await r.test('concurrent restores get distinct identities; reopen after restore', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB, restoreBackup } = window.taladb;
      const art = await window.src.backup({ key: window.__bk.RAW_KEY });
      const [a, b, c] = await Promise.all([1, 2, 3].map(() => restoreBackup(art.file, { key: window.__bk.RAW_KEY })));
      const names = new Set([a.name, b.name, c.name]);
      const db = await openDB(a.name);
      await db.collection('docs').insert({ n: 999 });
      await db.close();
      const again = await openDB(a.name);
      const n = await again.collection('docs').count();
      await again.close();
      await art.remove();
      return { distinct: names.size, n };
    });
    r.eq(out.distinct, 3, 'three concurrent restores, three names');
    r.eq(out.n, 181, 'a restored database reopens and keeps writes');
  });

  await r.test('upload → list → streamed download → verify → restore → query (taladb/backup, local server)', async (r) => {
    const out = await page.evaluate(async () => {
      const { openDB, restoreBackup, verifyBackup } = window.taladb;
      const { createPresignedHttpTransport, createBackupObjectKey } = await import('/taladb/backup.mjs');
      const host = location.host;
      const transport = createPresignedHttpTransport({
        getUploadUrl: async (key) => ({ url: `${location.origin}/objects/${encodeURIComponent(key)}` }),
        getDownloadUrl: async (key) => ({ url: `${location.origin}/objects/${encodeURIComponent(key)}` }),
        list: async () => (await (await fetch('/ctl/objects')).json()),
        insecureHttpHosts: [host],
      });
      const art = await window.src.backup({ key: window.__bk.RAW_KEY });
      const key = createBackupObjectKey({ prefix: 'e2e/', backupId: art.backupId });
      const up = await transport.upload(key, art.file);
      const again = await window.__bk.rejection(transport.upload(key, art.file));
      const listed = (await transport.list({ prefix: 'e2e/' })).some((o) => o.key === key);
      const dl1 = await transport.download(key, { expectedSize: art.size });
      const verified = await verifyBackup(dl1.body, { key: window.__bk.RAW_KEY });
      const dl2 = await transport.download(key, { expectedSize: art.size });
      const restored = await restoreBackup(dl2.body, { key: window.__bk.RAW_KEY });
      const copy = await openDB(restored.name);
      const hits = await copy.collection('docs').hybridSearch({ textField: 'body', text: 'alpha' }, { vectorField: 'v', vector: window.__bk.vec(3, 8) }, 5);
      await copy.close();
      await art.remove();
      return { up: up.outcome, again, listed, verifiedId: verified.backupId === art.backupId, hits: hits.length };
    });
    r.eq(out.up, 'created', 'uploaded the completed artifact');
    r.ok(/already|412|exists/i.test(out.again ?? ''), 'a second upload to the key never overwrites');
    r.ok(out.listed, 'listed');
    r.ok(out.verifiedId, 'a streamed download verifies');
    r.eq(out.hits, 5, 'a streamed download restores and answers hybrid queries');
  });

  await r.test('a follower tab starts a backup on the owner; a stale job id is refused after takeover', async (r) => {
    const A = await newTab(browser, { label: 'A' });
    const B = await newTab(browser, { label: 'F' });
    await install(A);
    await install(B);
    await A.evaluate(async () => {
      window.db = await window.taladb.openDB('bk-mt.db');
      const pad = 'q'.repeat(2000);
      for (let i = 0; i < 6000; i += 1000) await window.db.collection('m').insertMany(Array.from({ length: 1000 }, (_, j) => ({ i: i + j, pad })));
    });
    let out;
    try {
      out = await B.evaluate(async () => {
      window.__stage = 'open';
      window.db = await window.taladb.openDB('bk-mt.db');
      const primary = await window.db.isPrimary();
      window.__stage = 'follower backup';
      const art = await window.db.backup({ key: window.__bk.RAW_KEY });
      window.__stage = 'restore and count';
      const restored = await window.taladb.restoreBackup(art.file, { key: window.__bk.RAW_KEY });
      const copy = await window.taladb.openDB(restored.name);
      const n = await copy.collection('m').count();
      await copy.close();
      await art.remove();
      // A follower worker speaking the protocol directly, to hold a job id.
      window.__stage = 'raw follower init';
      window.rawF = window.__bk.raw('');
      // The same (empty) configuration openDB sends, or the owner refuses it.
      await window.rawF.call('init', { dbName: 'bk-mt.db', configJson: '{}' });
      window.__stage = 'raw follower backupBegin/step';
      const begun = await window.rawF.call('backupBegin', { rawKey: window.__bk.RAW_KEY });
      window.staleJob = begun.jobId;
      const first = await window.rawF.call('backupStep', { jobId: begun.jobId, maxBytes: 65536 });
      // And a slow backup through the public API, signalled at its first step.
      window.__stage = 'interrupted backup';
      window.firstStep = new Promise((res) => { window.markStep = res; });
      window.pending = window.__bk.rejection(window.db.backup({ key: window.__bk.RAW_KEY, stepBytes: 65536, onProgress: () => window.markStep() }));
      await window.firstStep;
      return { primary, n, first: first.state };
      });
    } catch (e) {
      const stage = await B.evaluate(() => window.__stage).catch(() => '?');
      throw new Error(`${e.message} [stage: ${stage}]`);
    }
    await A.close();
    const after = await B.evaluate(async () => {
      const err = await window.pending;
      // Wait for a takeover (this tab's or the raw worker's).
      for (let i = 0; i < 50; i++) {
        if (await window.db.isPrimary() || (await window.rawF.call('isPrimary'))) break;
        await new Promise((res) => setTimeout(res, 100));
      }
      const stale = await window.__bk.rejection(window.rawF.call('backupStep', { jobId: window.staleJob, maxBytes: 65536 }));
      const primary = (await window.db.isPrimary()) || (await window.rawF.call('isPrimary'));
      const art = await window.db.backup({ key: window.__bk.RAW_KEY });
      const ok = art.size > 0;
      await art.remove();
      const leftovers = (await window.__bk.tree()).filter(([p]) => p.endsWith('.partial'));
      await window.rawF.call('close').catch(() => {});
      window.rawF.terminate();
      await window.db.close();
      return { err, stale, primary, ok, leftovers: leftovers.length };
    });
    await B.close();
    r.eq(out.primary, false, 'the follower is not the owner');
    r.eq(out.n, 6000, "the follower's backup restores the owner's data");
    r.eq(out.first, 'pending', 'a follower job id steps on the owner');
    r.ok(after.err !== null, `a follower backup interrupted by the owner's departure fails, never resumes (${(after.err ?? '').slice(0, 70)})`);
    r.ok(after.stale !== null, `a job id from the previous owner is refused (${(after.stale ?? '').slice(0, 70)})`);
    r.eq(after.primary, true, 'a remaining tab took over ownership');
    r.ok(after.ok, 'and backups work under the new owner');
    r.note(`partial files left by the departed owner (crash leftovers): ${after.leftovers}`);
  });

  await page.evaluate(async () => { await window.src.close(); });
  await page.close();
}
