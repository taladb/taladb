// Phase 3 — multi-tab. Tab A owns storage; later tabs route operations to A.
import { newTab, sleep } from './lib.mjs';

const open = (page, dbName, opts = {}) =>
  page.evaluate(
    async (n, o) => {
      window.db = await window.taladb.openDB(n, o);
      window.c = window.db.collection('notes');
      window.mode = window.__logs;
      return true;
    },
    dbName,
    opts,
  );

const count = (page, filter = null) =>
  page.evaluate((f) => window.c.count(f ?? undefined), filter);

/** Poll a page-side expression until it matches, or time out. */
async function until(page, fn, arg, predicate, timeout = 4000) {
  const deadline = Date.now() + timeout;
  let last;
  for (;;) {
    last = await page.evaluate(fn, arg);
    if (predicate(last)) return last;
    if (Date.now() > deadline) return last;
    await sleep(100);
  }
}

export async function run(browser, r) {
  const A = await newTab(browser, { label: 'A' });
  const B = await newTab(browser, { label: 'B' });

  await r.test('tab A owns OPFS, tab B routes reads and writes to A', async (r) => {
    await open(A, 'mt.db');
    await A.evaluate(async () => {
      await window.c.insertMany([
        { t: 'from-A-1' },
        { t: 'from-A-2' },
      ]);
      await window.db.flush?.();
    });
    await open(B, 'mt.db');
    const modes = {
      a: await A.evaluate(() => window.__logs.map((l) => l[1]).join(' | ')),
      b: await B.evaluate(() => window.__logs.map((l) => l[1]).join(' | ')),
    };
    const bCount = await until(B, () => window.c.count(), null, (n) => n >= 2);
    r.eq(await count(A), 2, 'A has both documents');
    r.eq(bCount, 2, 'B sees the documents A wrote before it opened');
    r.note(`B warnings: ${modes.b.slice(0, 100) || '(none)'}`);
  });

  await r.test('isPrimary: A owns the file, B does not', async (r) => {
    r.eq(await A.evaluate(() => window.db.isPrimary()), true, 'A holds the OPFS lock');
    r.eq(await B.evaluate(() => window.db.isPrimary()), false, 'B forwards its writes');
  });

  await r.test("A's later writes become visible in B", async (r) => {
    await A.evaluate(() => window.c.insert({ t: 'from-A-3' }));
    const n = await until(B, () => window.c.count(), null, (x) => x >= 3);
    r.eq(n, 3, 'B picks up a write made by A after both were open');
  });

  await r.test("B's writes reach A (cross-tab write forwarding)", async (r) => {
    const localCount = await B.evaluate(async () => {
      await window.c.insert({ t: 'from-B-1' });
      return window.c.count();
    });
    r.eq(localCount, 4, 'B reads its own write back immediately');
    const aCount = await until(A, () => window.c.count(), null, (x) => x >= 4);
    r.eq(aCount, 4, "A (the durable tab) received B's write");
    const stillInB = await until(
      B,
      () => window.c.count({ t: 'from-B-1' }),
      null,
      (x) => x === 1,
    );
    r.eq(stillInB, 1, "B reads its committed write");
  });

  await r.test("B's update/delete are re-evaluated by A", async (r) => {
    const res = await B.evaluate(async () => {
      const updated = await window.c.updateMany({ t: 'from-A-1' }, { $set: { seen: true } });
      const deleted = await window.c.deleteOne({ t: 'from-A-2' });
      return { updated, deleted };
    });
    r.eq(res.updated, 1, "B reports the owner update result");
    r.eq(res.deleted, true, "B reports the owner delete result");
    const a = await until(
      A,
      async () => ({
        seen: await window.c.count({ seen: true }),
        gone: await window.c.count({ t: 'from-A-2' }),
      }),
      null,
      (x) => x.seen === 1 && x.gone === 0,
    );
    r.eq(a.seen, 1, "A applied B's update");
    r.eq(a.gone, 0, "A applied B's delete");
  });

  await r.test('live query in the fallback tab sees the primary tab writes', async (r) => {
    await B.evaluate(() => {
      window.snaps = [];
      window.unsub = window.c.subscribe({ live: true }, (docs) => window.snaps.push(docs.length));
    });
    await sleep(600);
    await A.evaluate(() => window.c.insert({ live: true, n: 1 }));
    await sleep(1500);
    await A.evaluate(() => window.c.insert({ live: true, n: 2 }));
    await sleep(1500);
    const snaps = await B.evaluate(() => {
      window.unsub?.();
      return window.snaps;
    });
    r.eq(snaps, [0, 1, 2], 'the fallback tab live query saw both inserts');
    r.note(`snapshots=${JSON.stringify(snaps)}`);
  });

  await r.test('live query in the primary tab sees the fallback tab writes', async (r) => {
    await A.evaluate(() => {
      window.snaps = [];
      window.unsub = window.c.subscribe({ live2: true }, (docs) => window.snaps.push(docs.length));
    });
    await sleep(600);
    await B.evaluate(() => window.c.insert({ live2: true, n: 1 }));
    await sleep(1500);
    const snaps = await A.evaluate(() => {
      window.unsub?.();
      return window.snaps;
    });
    r.eq(snaps, [0, 1], "the primary tab live query saw the fallback tab's insert");
  });

  await r.test('a third tab also converges', async (r) => {
    const C = await newTab(browser, { label: 'C' });
    await open(C, 'mt.db');
    const aCount = await count(A);
    const cCount = await until(C, () => window.c.count(), null, (x) => x === aCount);
    r.eq(cCount, aCount, 'tab C converges on the same document count as A');
    await C.evaluate(() => window.c.insert({ t: 'from-C-1' }));
    const seenByA = await until(A, () => window.c.count({ t: 'from-C-1' }), null, (x) => x === 1);
    r.eq(seenByA, 1, "A received C's write");
    const seenByB = await until(B, () => window.c.count({ t: 'from-C-1' }), null, (x) => x === 1);
    r.eq(seenByB, 1, "B also converges on C's write");
    await C.close();
  });

  await r.test('when the primary tab closes, a fallback tab takes over persistence', async (r) => {
    const before = await count(A);
    await A.evaluate(() => window.db.close());
    // Give B a chance to notice the lock is free.
    await sleep(1500);
    await B.evaluate(() => window.c.insert({ t: 'after-A-closed' }));
    await sleep(1500);
    // A fresh tab reads whatever is durable now.
    const D = await newTab(browser, { label: 'D' });
    await open(D, 'mt.db');
    const durable = await until(
      D,
      () => window.c.count({ t: 'after-A-closed' }),
      null,
      (x) => x === 1,
    );
    const total = await count(D);
    r.eq(durable, 1, 'a write made after the primary closed is durable');
    r.note(`before=${before} totalAfter=${total}`);
    // Primary status is not fixed for a tab's lifetime — B was a secondary and
    // is now the owner. Anything gated on isPrimary must re-check, not cache.
    r.eq(await B.evaluate(() => window.db.isPrimary()), true, 'B reports primary after promotion');
    await D.close();
  });

  await r.test('unknown handover outcomes can be reconciled by stable document id', async (r) => {
    const P = await newTab(browser, { label: 'rA' });
    const Q = await newTab(browser, { label: 'rB' });
    await open(P, 'race.db');
    await P.evaluate(() => window.c.insert({ t: 'seed' }));
    await open(Q, 'race.db');
    await until(Q, () => window.c.count(), null, (x) => x === 1);
    // Close the owner and write from the survivor in the same instant. The
    // request may commit before the reply is lost, so the worker deliberately
    // rejects instead of replaying a potentially non-idempotent mutation.
    const [, outcomes] = await Promise.all([
      P.evaluate(() => window.db.close()),
      Q.evaluate(async () => {
        const rows = Array.from({ length: 5 }, (_, i) => ({
          _id: window.taladb.deriveDocId('notes', `race-${i}`),
          t: `race-${i}`,
        }));
        const outcomes = [];
        for (const row of rows) {
          try {
            await window.c.insert(row);
            outcomes.push('committed');
          } catch (error) {
            outcomes.push(String(error.message ?? error));
          }
        }
        return outcomes;
      }),
    ]);
    await until(Q, () => window.db.isPrimary(), null, Boolean);
    // Reconcile unknown outcomes against the new owner. Retrying only missing
    // stable ids cannot duplicate a write that committed before handover.
    await Q.evaluate(async () => {
      for (let i = 0; i < 5; i++) {
        const _id = window.taladb.deriveDocId('notes', `race-${i}`);
        if (!(await window.c.findOne({ _id }))) {
          await window.c.insert({ _id, t: `race-${i}` });
        }
      }
    });
    await Q.evaluate(() => window.db.flush?.());
    const R = await newTab(browser, { label: 'rC' });
    await open(R, 'race.db');
    const durable = await until(
      R,
      () => window.c.count({ t: { $ne: 'seed' } }),
      null,
      (x) => x === 5,
    );
    r.eq(durable, 5, 'all reconciled writes are durable');
    r.note(`initial outcomes: ${outcomes.join(', ')}`);
    await P.close();
    await Q.close();
    await R.close();
  });

  await r.test('two tabs writing concurrently converge', async (r) => {
    const P = await newTab(browser, { label: 'cA' });
    const Q = await newTab(browser, { label: 'cB' });
    await open(P, 'conc.db');
    await open(Q, 'conc.db');
    await sleep(300);
    await Promise.all([
      P.evaluate(async () => {
        for (let i = 0; i < 20; i++) await window.c.insert({ from: 'P', i });
      }),
      Q.evaluate(async () => {
        for (let i = 0; i < 20; i++) await window.c.insert({ from: 'Q', i });
      }),
    ]);
    const pTotal = await until(P, () => window.c.count(), null, (x) => x === 40);
    const qTotal = await until(Q, () => window.c.count(), null, (x) => x === 40);
    r.eq(pTotal, 40, 'the owning tab holds all 40 documents');
    r.eq(qTotal, 40, 'the fallback tab converges on all 40 documents');
    const dupes = await P.evaluate(async () => {
      const docs = await window.c.find();
      const keys = docs.map((d) => `${d.from}-${d.i}`);
      return keys.length - new Set(keys).size;
    });
    r.eq(dupes, 0, 'no document was applied twice');
    await P.close();
    await Q.close();
  });

  await r.test('data survives every tab closing and a fresh open', async (r) => {
    const expected = await count(B);
    await B.evaluate(() => window.db.close().catch(() => {}));
    await B.close();
    await A.close();
    await sleep(500);
    const E = await newTab(browser, { label: 'E' });
    await open(E, 'mt.db');
    const got = await until(E, () => window.c.count(), null, (x) => x === expected);
    r.eq(got, expected, 'all documents survived every tab closing');
    await E.close();
  });

  await r.test('encrypted database refuses a second tab (no plaintext fallback)', async (r) => {
    const P = await newTab(browser, { label: 'P' });
    const Q = await newTab(browser, { label: 'Q' });
    const first = await P.evaluate(async () => {
      try {
        window.db = await window.taladb.openDB('enc.db', { passphrase: 'correct horse battery' });
        await window.db.collection('secret').insert({ s: 1 });
        return 'ok';
      } catch (e) {
        return String(e.message ?? e).slice(0, 120);
      }
    });
    const second = await Q.evaluate(async () => {
      try {
        const db = await window.taladb.openDB('enc.db', { passphrase: 'correct horse battery' });
        await db.collection('secret').insert({ s: 2 });
        return 'ok';
      } catch (e) {
        return String(e.message ?? e).slice(0, 120);
      }
    });
    r.eq(first, 'ok', 'first tab opens the encrypted database');
    r.ok(second !== 'ok', 'second tab is refused rather than downgraded');
    r.note(`second: ${second}`);
    const wrongPass = await P.evaluate(async () => {
      await window.db.close();
      try {
        await window.taladb.openDB('enc.db', { passphrase: 'wrong' });
        return 'OPENED-WITH-WRONG-PASSPHRASE';
      } catch (e) {
        return String(e.message ?? e).slice(0, 80);
      }
    });
    r.ok(wrongPass !== 'OPENED-WITH-WRONG-PASSPHRASE', 'a wrong passphrase is rejected');
    r.note(`wrong passphrase: ${wrongPass}`);
    await P.close();
    await Q.close();
  });

  // v0.13.4 M2 (E-02, E-03): real Wasm, real OPFS. Every failed open is
  // checked against stored state, not only against the error text: the salt
  // file's bytes, and the exact documents a correct open reads afterwards.
  // (Raw file bytes are not compared: redb rewrites its allocator state on
  // every clean close, including a correct open's; the control below shows
  // it. Stored keys and values are compared byte for byte in the core tests
  // of the same open path, `opfs_open_classifies_every_failure_...`.)
  await r.test('encryption failures are classified, change nothing, and never replace the salt', async (r) => {
    const R = await newTab(browser, { label: 'R' });
    await R.evaluate(() => {
      window.opfsState = async (name) => {
        const root = await navigator.storage.getDirectory();
        const read = async (f) => {
          try { return new Uint8Array(await (await (await root.getFileHandle(f)).getFile()).arrayBuffer()); }
          catch (e) { if (e.name === 'NotFoundError') return null; throw e; }
        };
        const db = await read(`taladb_${name}.redb`);
        const salt = await read(`taladb_${name}.redb.salt`);
        const sha = db && [...new Uint8Array(await crypto.subtle.digest('SHA-256', db))]
          .map((x) => x.toString(16).padStart(2, '0')).join('');
        const text = db && new TextDecoder('latin1').decode(db);
        return { db: sha, dbBytes: db?.length ?? null, salt: salt && [...salt].join(','), saltBytes: salt?.length ?? null,
          plaintextOnDisk: text ? text.includes('top-secret') : null };
      };
      window.docsOf = async (name, opts) => {
        const db = await window.taladb.openDB(name, opts);
        const docs = await db.collection('secret').find({});
        await db.close();
        return JSON.stringify(docs.map((d) => [d._id, d.s]).sort());
      };
      window.tryOpen = async (name, opts) => {
        try { const db = await window.taladb.openDB(name, opts); await db.close(); return 'OPENED'; }
        catch (e) { return String(e.message ?? e); }
      };
    });
    const PASS = { passphrase: 'synthetic e2e passphrase' };
    await R.evaluate(async (opts) => {
      const db = await window.taladb.openDB('enc-m2.db', opts);
      const c = db.collection('secret');
      for (let i = 0; i < 200; i++) await c.insert({ n: i, s: `top-secret-${i}`, pad: 'x'.repeat(1000) });
      await c.deleteMany({ n: { $gte: 3 } });
      await db.close();
    }, PASS);
    // Compact in a separate open, so the sizes on either side are of a
    // closed file and only compaction differs between them.
    const preCompact = await R.evaluate(() => window.opfsState('enc-m2.db'));
    const created = await R.evaluate(async (opts) => {
      const db = await window.taladb.openDB('enc-m2.db', opts);
      await db.compact();
      const n = await db.collection('secret').count();
      await db.close();
      return { n };
    }, PASS);
    r.eq(created.n, 3, 'encrypted compaction keeps every record');
    const base = await R.evaluate(() => window.opfsState('enc-m2.db'));
    r.ok(base.dbBytes < preCompact.dbBytes,
      `encrypted compaction shrank the OPFS file: ${preCompact.dbBytes} -> ${base.dbBytes} bytes`);
    r.eq(base.salt, preCompact.salt, 'compaction left the salt byte-identical');
    r.eq(base.saltBytes, 16, 'a new encrypted database has a 16-byte salt');
    r.eq(base.plaintextOnDisk, false, 'no document plaintext in the OPFS file');
    const docs = await R.evaluate((o) => window.docsOf('enc-m2.db', o), PASS);
    const control = await R.evaluate(() => window.opfsState('enc-m2.db'));
    r.note(`control: a correct open and close ${control.db === base.db ? 'kept' : 'changed'} the raw file hash`);

    const wrong = await R.evaluate((n) => window.tryOpen(n, { passphrase: 'synthetic wrong input' }), 'enc-m2.db');
    r.ok(/wrong passphrase, or the file was not encrypted with it/.test(wrong), `wrong passphrase is named: ${wrong.slice(0, 160)}`);
    r.ok(!wrong.includes('synthetic wrong input'), 'the passphrase is not echoed');
    const none = await R.evaluate((n) => window.tryOpen(n, {}), 'enc-m2.db');
    r.ok(none !== 'OPENED', `an open without the passphrase is refused: ${none.slice(0, 160)}`);
    const afterFailures = await R.evaluate(() => window.opfsState('enc-m2.db'));
    r.eq(afterFailures.salt, base.salt, 'failed opens left the salt byte-identical');
    r.eq(afterFailures.plaintextOnDisk, false, 'and wrote no plaintext');

    // Lose the salt: refused, and no replacement is created.
    const saltBytes = await R.evaluate(async () => {
      const root = await navigator.storage.getDirectory();
      const bytes = [...new Uint8Array(await (await (await root.getFileHandle('taladb_enc-m2.db.redb.salt')).getFile()).arrayBuffer())];
      await root.removeEntry('taladb_enc-m2.db.redb.salt');
      return bytes;
    });
    const missing = await R.evaluate((a) => window.tryOpen(a.n, a.o), { n: 'enc-m2.db', o: PASS });
    r.ok(/salt file is missing/.test(missing), `a missing salt is named: ${missing.slice(0, 160)}`);
    const afterMissing = await R.evaluate(() => window.opfsState('enc-m2.db'));
    r.eq(afterMissing.salt, null, 'no replacement salt was created');

    // Restore it: the original data opens again.
    const restored = await R.evaluate(async (a) => {
      const root = await navigator.storage.getDirectory();
      const w = await (await root.getFileHandle('taladb_enc-m2.db.redb.salt', { create: true })).createWritable();
      await w.write(new Uint8Array(a.bytes)); await w.close();
      return window.docsOf('enc-m2.db', a.o);
    }, { bytes: saltBytes, o: PASS });
    r.eq(restored, docs, 'restoring the original salt opens exactly the same documents');
    r.ok(restored.includes('top-secret-2') && !restored.includes('top-secret-3'), 'the three surviving records');

    // A plaintext database opened with a passphrase: refused, no stray salt.
    await R.evaluate(async () => {
      const db = await window.taladb.openDB('plain-m2.db');
      await db.collection('notes').insert({ t: 'plain' });
      await db.close();
    });
    const plain = await R.evaluate((a) => window.tryOpen(a.n, a.o), { n: 'plain-m2.db', o: PASS });
    r.ok(/this database is not encrypted/.test(plain), `plaintext database is named: ${plain.slice(0, 160)}`);
    const plainAfter = await R.evaluate(() => window.opfsState('plain-m2.db'));
    r.eq(plainAfter.salt, null, 'no salt file was left behind');
    const plainDocs = await R.evaluate(async () => {
      const db = await window.taladb.openDB('plain-m2.db');
      const docs = await db.collection('notes').find({});
      await db.close();
      return docs.map((d) => d.t);
    });
    r.eq(JSON.stringify(plainDocs), JSON.stringify(['plain']), 'it still opens without a passphrase, unchanged');
    await R.close();
  });

  // `page.close()` without `db.close()` destroys the owner's worker mid-session:
  // no flush, no lock release by TalaDB. Only what was acknowledged may count.
  await r.test('an owner tab destroyed without close() hands over with acknowledged data intact', async (r) => {
    const P = await newTab(browser, { label: 'kA' });
    const Q = await newTab(browser, { label: 'kB' });
    await open(P, 'killed.db');
    await P.evaluate(async () => {
      await window.c.createIndex('n');
      await window.c.createFtsIndex('body');
      for (let i = 0; i < 10; i++) await window.c.insert({ n: i, body: `owner note ${i}` });
    });
    await open(Q, 'killed.db');
    await Q.evaluate(() => window.c.insert({ n: 100, body: 'forwarded note' }));
    await P.close();
    const t0 = Date.now();
    const promoted = await until(Q, () => window.db.isPrimary(), null, Boolean, 10000);
    r.eq(promoted, true, 'the surviving tab takes ownership');
    r.ok(Date.now() - t0 < 10000, 'takeover does not wait out the RPC timeout');
    r.note(`takeover after ${Date.now() - t0} ms`);
    const seen = await Q.evaluate(async () => ({
      total: await window.c.count(),
      indexed: await window.c.count({ n: { $gte: 5 } }),
      fts: (await window.c.searchText('body', 'forwarded', 5)).length,
      indexes: await window.c.listIndexes(),
    }));
    r.eq(seen.total, 11, 'every acknowledged write survives the owner being destroyed');
    r.eq(seen.indexed, 6, 'the scalar index answers without a rebuild');
    r.eq(seen.fts, 1, 'the FTS index answers without a rebuild');
    r.ok(seen.indexes.btree?.includes('n') && seen.indexes.fts?.includes('body'), 'index definitions survive');
    await Q.evaluate(() => window.c.insert({ n: 200, body: 'after takeover' }));
    await Q.close();
    const R = await newTab(browser, { label: 'kC' });
    await open(R, 'killed.db');
    const reopened = await R.evaluate(async () => ({
      total: await window.c.count(),
      after: await window.c.count({ n: 200 }),
      fts: (await window.c.searchText('body', 'takeover', 5)).length,
    }));
    r.eq(reopened, { total: 12, after: 1, fts: 1 }, 'a fresh tab reads every acknowledged write, before and after takeover');
    await R.close();
  });

  await r.test('eventual durability: flushed writes survive an abrupt owner termination', async (r) => {
    const opts = { durability: { flush_every_write: false } };
    const P = await newTab(browser, { label: 'eA' });
    await open(P, 'eventual.db', opts);
    await P.evaluate(async () => {
      await window.c.createIndex('k');
      await window.c.insertMany(Array.from({ length: 50 }, (_, i) => ({ k: 'flushed', i })));
      await window.db.flush();
      // Acknowledged under eventual durability, never flushed.
      for (let i = 0; i < 20; i++) await window.c.insert({ k: 'unflushed', i });
    });
    await P.close();
    const R = await newTab(browser, { label: 'eB' });
    await open(R, 'eventual.db', opts);
    const got = await R.evaluate(async () => ({
      flushed: await window.c.count({ k: 'flushed' }),
      unflushed: await window.c.count({ k: 'unflushed' }),
      scanned: (await window.c.find()).length,
      total: await window.c.count(),
    }));
    r.eq(got.flushed, 50, 'every write acknowledged before flush() resolved survives');
    r.ok(got.unflushed >= 0 && got.unflushed <= 20, 'unflushed writes are allowed, not required, to survive');
    r.eq(got.scanned, got.total, 'the reopened file is internally consistent');
    r.note(`unflushed survivors: ${got.unflushed}/20 (not a guarantee)`);
    await R.close();
  });

  await r.test('an OPFS file that cannot be opened is an error, not an IndexedDB fallback', async (r) => {
    const P = await newTab(browser, { label: 'hA' });
    const out = await P.evaluate(async () => {
      // A foreign worker holds the file's only sync access handle.
      const src = `onmessage = async () => {
        const root = await navigator.storage.getDirectory();
        const f = await root.getFileHandle('taladb_held.db.redb', { create: true });
        self.h = await f.createSyncAccessHandle();
        postMessage('held');
      };`;
      const holder = new Worker(URL.createObjectURL(new Blob([src], { type: 'text/javascript' })));
      await new Promise((resolve) => { holder.onmessage = resolve; holder.postMessage(0); });
      let opened;
      try {
        await window.taladb.openDB('held.db');
        opened = 'OPENED';
      } catch (e) {
        opened = String(e.message ?? e).slice(0, 120);
      }
      holder.terminate();
      const snapshot = await new Promise((resolve) => {
        const req = indexedDB.open('taladb', 1);
        req.onupgradeneeded = () => req.result.createObjectStore('snapshots');
        req.onsuccess = () => {
          const get = req.result.transaction('snapshots').objectStore('snapshots').get('held.db');
          get.onsuccess = () => { resolve(get.result ?? null); req.result.close(); };
          get.onerror = () => resolve('read-failed');
        };
        req.onerror = () => resolve('open-failed');
      });
      return { opened, snapshot };
    });
    r.ok(out.opened !== 'OPENED', 'opening rejects while the OPFS file is unavailable');
    r.eq(out.snapshot, null, 'no IndexedDB snapshot database was created instead');
    r.note(`error: ${out.opened}`);
    await P.close();
  });
}
