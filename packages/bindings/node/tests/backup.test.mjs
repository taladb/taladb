// Encrypted backup and restore through the Node.js binding (v0.14.0 M4-C).
//
// What only a real Node process can show: the work stays off the event loop,
// jobs report progress and cancel, closing the database or ending a worker
// thread stops them cleanly, the job limit is enforced, and the path rules
// hold on this platform. The artifact format and the file layer itself are
// tested in core (`backup::files`) and the FFI crate.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { mkdtempSync, mkdirSync, readdirSync, rmSync, statSync, writeFileSync, symlinkSync, chmodSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, join, sep } from 'node:path';
import { monitorEventLoopDelay } from 'node:perf_hooks';
import { Worker } from 'node:worker_threads';

const require = createRequire(import.meta.url);
const native = require('../index.js');
const { TalaDbNode, startVerifyBackup, startRestoreBackup, inspectBackupFile, removeBackupFile, backupJobsInFlight } = native;

const PASS = 'correct horse battery staple';
const KEY = Buffer.alloc(32, 7);
const isWindows = process.platform === 'win32';

function tempDir(prefix = 'taladb-m4c-') {
  return mkdtempSync(join(tmpdir(), prefix));
}

/** A database with `n` documents (and a text and vector index). */
function makeDb(dir, n = 200, name = 'src.redb') {
  const db = TalaDbNode.open(join(dir, name), null, null);
  const c = db.collection('docs');
  c.createFtsIndex('body');
  const batch = [];
  for (let i = 0; i < n; i++) batch.push({ i, body: `note ${i} alpha beta`, pad: 'x'.repeat(200) });
  for (let i = 0; i < batch.length; i += 1000) c.insertMany(batch.slice(i, i + 1000));
  return db;
}

const backupFiles = (dir) => readdirSync(dir).filter(f => f.includes('.tdbk'));

test('backup, inspect, verify, restore and remove round-trip with a passphrase and a raw key', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 300);
    for (const key of [{ passphrase: PASS }, { rawKey: KEY }]) {
      const { job, result } = db.startBackup({ directory: dir, ...key });
      const art = await result;
      assert.match(art.name, /^[0-9a-f]{32}\.tdbk$/);
      assert.equal(art.path, join(dir, art.name));
      assert.equal(statSync(art.path).size, art.size);
      assert.equal(art.entries > 300, true);
      assert.equal(typeof art.directorySynced, 'boolean');
      if (!isWindows) assert.equal(statSync(art.path).mode & 0o777, 0o600, 'artifact is owner-only');
      assert.deepEqual(backupFiles(dir).filter(f => f.endsWith('.partial')), [], 'no partial name remains');
      assert.equal(job.status().bytes, art.size);

      const header = await inspectBackupFile(art.path);
      assert.equal(header.backupId, art.backupId);
      assert.equal(header.authenticated, false);
      assert.equal(header.kdf.kind, key.passphrase ? 'pbkdf2-sha256' : 'raw-key');

      const v = await startVerifyBackup({ source: art.path, ...key }).result;
      assert.equal(v.backupId, art.backupId);
      assert.equal(v.artifactBytes, art.size);
      assert.equal(v.manifest.sourceEncrypted, false);

      const r = await startRestoreBackup({ source: art.path, directory: dir, ...key }).result;
      assert.match(r.name, /^restored-[0-9a-hjkmnp-tv-z]{26}$/);
      assert.deepEqual(r.leftovers, []);
      const back = TalaDbNode.open(r.path, null, null);
      assert.equal(back.collection('docs').count(null), 300);
      assert.equal(back.collection('docs').searchText('body', 'note 7', 3, null, null).length > 0, true);
      back.close();

      assert.equal(await removeBackupFile(art.path), true);
      assert.equal(await removeBackupFile(art.path), false);
    }
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('wrong keys, tampering and truncation are refused and write nothing', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 50);
    const art = await db.startBackup({ directory: dir, rawKey: KEY }).result;
    db.close();
    const before = readdirSync(dir).sort();
    await assert.rejects(startVerifyBackup({ source: art.path, rawKey: Buffer.alloc(32, 8) }).result, /key check failed/);
    await assert.rejects(startVerifyBackup({ source: art.path, passphrase: PASS }).result, /./);
    await assert.rejects(startRestoreBackup({ source: art.path, directory: dir, rawKey: Buffer.alloc(32, 8) }).result, /key check failed/);
    const bytes = require('node:fs').readFileSync(art.path);
    const cut = join(dir, 'cut.tdbk');
    writeFileSync(cut, bytes.subarray(0, bytes.length - 100));
    await assert.rejects(startRestoreBackup({ source: cut, directory: dir, rawKey: KEY }).result, /./);
    const flipped = Buffer.from(bytes);
    flipped[flipped.length - 200] ^= 1;
    const bad = join(dir, 'flip.tdbk');
    writeFileSync(bad, flipped);
    await assert.rejects(startVerifyBackup({ source: bad, rawKey: KEY }).result, /./);
    await assert.rejects(startRestoreBackup({ source: bad, directory: dir, rawKey: KEY }).result, /./);
    const after = readdirSync(dir).filter(f => f !== 'cut.tdbk' && f !== 'flip.tdbk').sort();
    assert.deepEqual(after, before, 'no database, staging file or salt was left behind');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('key and option errors are thrown before any work starts', () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 5);
    assert.throws(() => db.startBackup({ directory: dir }), /passphrase or raw key is required/);
    assert.throws(() => db.startBackup({ directory: dir, passphrase: PASS, rawKey: KEY }), /not both/);
    assert.throws(() => db.startBackup({ directory: dir, passphrase: '' }), /nonempty/);
    assert.throws(() => db.startBackup({ directory: dir, rawKey: Buffer.alloc(31) }), /32 bytes/);
    assert.throws(() => db.startBackup({ directory: dir, rawKey: KEY, stepBytes: 0 }), /stepBytes/);
    assert.throws(() => startVerifyBackup({ source: join(dir, 'x.tdbk'), rawKey: KEY, maxBytes: 0.5 }), /maxBytes/);
    assert.throws(() => startRestoreBackup({ source: join(dir, 'x.tdbk'), directory: dir, rawKey: KEY, destinationPassphrase: '' }), /nonempty/);
    assert.equal(backupJobsInFlight(), 0);
    db.close();
    assert.throws(() => db.startBackup({ directory: dir, rawKey: KEY }), /closed/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('key derivation, snapshot reads and encryption run off the event loop', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 5000);
    const h = monitorEventLoopDelay({ resolution: 10 });
    h.enable();
    const t0 = performance.now();
    // 2,000,000 PBKDF2 iterations: about a second of CPU on the job thread.
    const art = await db.startBackup({ directory: dir, passphrase: PASS, iterations: 2_000_000 }).result;
    const elapsed = performance.now() - t0;
    await startVerifyBackup({ source: art.path, passphrase: PASS }).result;
    await startRestoreBackup({ source: art.path, directory: dir, passphrase: PASS }).result;
    h.disable();
    const maxMs = h.max / 1e6;
    // A blocked loop would show the whole key derivation (≥ hundreds of ms)
    // as one delay. Generous for shared CI runners.
    assert.ok(maxMs < 250, `event loop blocked for ${maxMs.toFixed(1)} ms during a ${elapsed.toFixed(0)} ms backup`);
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('progress is reported while a backup runs', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 20000);
    const { job, result } = db.startBackup({ directory: dir, rawKey: KEY, stepBytes: 64 * 1024 });
    const seen = [];
    const timer = setInterval(() => seen.push(job.status()), 2);
    const art = await result;
    clearInterval(timer);
    const s = job.status();
    assert.equal(s.stage, 'backup');
    assert.equal(s.bytes, art.size);
    assert.equal(s.tablesDone, art.tables);
    assert.equal(s.tablesTotal, art.tables);
    assert.equal(s.entriesDone, art.entries);
    for (let i = 1; i < seen.length; i++) assert.ok(seen[i].bytes >= seen[i - 1].bytes, 'bytes never decrease');
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// The two texts the TypeScript client turns into an AbortError, and no other.
const CANCELLED = { message: /^(InvalidOperation: invalid operation: )?backup job was cancelled$/ };

test('cancel before the first step, during the snapshot and during key derivation leaves no file', async () => {
  const dir = tempDir();
  const out = tempDir();
  try {
    const db = makeDb(dir, 30000);
    // Immediately.
    {
      const { job, result } = db.startBackup({ directory: out, rawKey: KEY });
      job.cancel();
      await assert.rejects(result, CANCELLED);
    }
    // After the first progress.
    {
      const { job, result } = db.startBackup({ directory: out, rawKey: KEY, stepBytes: 16 * 1024 });
      while (job.status().bytes === 0) await new Promise(r => setTimeout(r, 1));
      const t = performance.now();
      job.cancel();
      await assert.rejects(result, CANCELLED);
      assert.ok(performance.now() - t < 1000, 'cancel takes effect within a step');
    }
    // During PBKDF2: takes effect when it ends, before any file exists.
    {
      const { job, result } = db.startBackup({ directory: out, passphrase: PASS, iterations: 2_000_000 });
      job.cancel();
      assert.equal(job.status().cancelRequested, true);
      await assert.rejects(result, CANCELLED);
    }
    // Verify and restore.
    const art = await db.startBackup({ directory: dir, rawKey: KEY }).result;
    for (const started of [
      startVerifyBackup({ source: art.path, rawKey: KEY }),
      startRestoreBackup({ source: art.path, directory: out, rawKey: KEY }),
    ]) {
      started.job.cancel();
      await assert.rejects(started.result, CANCELLED);
    }
    assert.deepEqual(readdirSync(out), [], 'nothing was created in the output directory');
    // The source is untouched and still usable.
    assert.equal(db.collection('docs').count(null), 30000);
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
    rmSync(out, { recursive: true, force: true });
  }
});

test('closing the database during a backup ends it and keeps the database intact', async () => {
  const dir = tempDir();
  const out = tempDir();
  try {
    const db = makeDb(dir, 30000);
    // close() flushes and drops the storage first (slow on Windows runners)
    // and the job stops at its first step after that, so a backup that ends
    // while close() runs completes normally. One-byte steps keep this one
    // running far longer than close() takes.
    const { job, result } = db.startBackup({ directory: out, rawKey: KEY, stepBytes: 1 });
    while (job.status().bytes === 0) await new Promise(r => setTimeout(r, 1));
    db.close();
    const s = job.status();
    assert.ok(s.tablesTotal === 0 || s.tablesDone < s.tablesTotal,
      `precondition: the backup was still running when close() returned (${JSON.stringify(s)})`);
    // The text depends on where the close finds the job, but it is always about
    // the close: nobody cancelled.
    await assert.rejects(result, (e) => /closed/i.test(e.message) && !/cancelled/.test(e.message));
    assert.deepEqual(readdirSync(out), [], 'the partial artifact was removed');
    const again = TalaDbNode.open(join(dir, 'src.redb'), null, null);
    assert.equal(again.collection('docs').count(null), 30000);
    again.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
    rmSync(out, { recursive: true, force: true });
  }
});

test('writes continue during a backup, which holds the moment its snapshot was taken', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 20000);
    const c = db.collection('docs');
    const { result } = db.startBackup({ directory: dir, rawKey: KEY, stepBytes: 16 * 1024 });
    let written = 0;
    let finished = false;
    result.finally(() => { finished = true; }).catch(() => {});
    while (!finished) {
      await c.insertAsync({ late: written++ });
    }
    const art = await result;
    assert.ok(written > 0, 'writers made progress during the backup');
    const r = await startRestoreBackup({ source: art.path, directory: dir, rawKey: KEY }).result;
    const back = TalaDbNode.open(r.path, null, null);
    const n = back.collection('docs').count(null);
    assert.ok(n >= 20000 && n <= 20000 + written, 'a consistent snapshot between start and end');
    assert.equal(back.collection('docs').count({ late: { $exists: true } }), n - 20000);
    back.close();
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('concurrent jobs run in parallel up to the limit, and the next is refused, not queued', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 100);
    const art = await db.startBackup({ directory: dir, passphrase: PASS, iterations: 2_000_000 }).result;
    const parallel = await Promise.all([0, 1, 2, 3].map(() => db.startBackup({ directory: dir, rawKey: KEY }).result));
    assert.equal(new Set(parallel.map(a => a.name)).size, 4, 'four distinct artifacts');
    // 16 slow verifications (each derives a 2,000,000-iteration key).
    const started = Array.from({ length: 16 }, () => startVerifyBackup({ source: art.path, passphrase: PASS }));
    assert.equal(backupJobsInFlight(), 16);
    assert.throws(() => startVerifyBackup({ source: art.path, passphrase: PASS }), /too many backup jobs in flight \(limit 16\)/);
    assert.throws(() => db.startBackup({ directory: dir, rawKey: KEY }), /too many/);
    const results = await Promise.all(started.map(s => s.result));
    assert.ok(results.every(r => r.backupId === art.backupId));
    // Slots are given back as threads end.
    for (let i = 0; i < 100 && backupJobsInFlight() > 0; i++) await new Promise(r => setTimeout(r, 10));
    assert.equal(backupJobsInFlight(), 0);
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// RB-M4CF-02: staging a cancelled restore cannot remove (its directory turns
// read-only mid-restore) is reported, by name, and the job's slot is freed.
test('a cancelled restore that cannot remove its staging rejects naming it and frees its slot', { skip: (isWindows || process.getuid?.() === 0) && 'POSIX directory permissions' }, async () => {
  const dir = tempDir();
  const out = join(dir, 'restore');
  mkdirSync(out);
  try {
    const db = makeDb(dir, 20000);
    const art = await db.startBackup({ directory: dir, rawKey: KEY }).result;
    db.close();
    const before = backupJobsInFlight();
    const { job, result } = startRestoreBackup({ source: art.path, directory: out, rawKey: KEY, allowPlaintextDestination: true });
    const settled = result.then(() => null, (e) => e);
    const t0 = Date.now();
    // Past the staging probe once redb has written to the staging file.
    const staged = () => readdirSync(out).filter((f) => f.includes('.restoring-')).some((f) => (statSync(join(out, f), { throwIfNoEntry: false })?.size ?? 0) > 0);
    while (!staged()) {
      assert.ok(Date.now() - t0 < 30000, 'staging never appeared');
      await new Promise((r) => setTimeout(r, 1));
    }
    chmodSync(out, 0o500);
    job.cancel();
    job.cancel();
    const e = await settled;
    // Inspected immediately: the answer is final when the result settles.
    const left = readdirSync(out);
    chmodSync(out, 0o700);
    assert.ok(e instanceof Error, 'the restore was cancelled');
    assert.match(e.message, /^Storage: .*backup job was cancelled, but it could not remove its temporary files/);
    assert.equal(left.length, 1, `${left}`);
    assert.ok(left[0].includes('.restoring-'));
    assert.ok(e.message.includes(join(out, left[0])), e.message);
    assert.equal(backupJobsInFlight(), before, 'the slot is free');
    rmSync(join(out, left[0]));
    // And the next job runs.
    const again = await startRestoreBackup({ source: art.path, directory: out, rawKey: KEY, allowPlaintextDestination: true }).result;
    assert.deepEqual(readdirSync(out), [again.name]);
  } finally {
    chmodSync(out, 0o700);
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a result settles even when the job object is unreachable', async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 1000);
    const result = (() => db.startBackup({ directory: dir, rawKey: KEY }).result)();
    globalThis.gc?.();
    const art = await result;
    assert.ok(existsSync(art.path));
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('path contract: relative paths, .., missing and wrong-kind paths, Unicode and spaces', async () => {
  const dir = tempDir();
  const cwd = process.cwd();
  try {
    const db = makeDb(dir, 20);
    // Relative to the working directory at the call.
    process.chdir(dir);
    const here = process.cwd();
    const rel = await db.startBackup({ directory: '.', rawKey: KEY }).result;
    assert.equal(rel.directory, here, '"." is resolved against the working directory and normalised');
    assert.ok(existsSync(join(dir, rel.name)));
    const v = await startVerifyBackup({ source: rel.name, rawKey: KEY }).result;
    assert.equal(v.backupId, rel.backupId);
    process.chdir(cwd);

    // String concatenation: path.join would normalise the '..' away.
    assert.throws(() => db.startBackup({ directory: `${dir}${sep}..${sep}${basename(dir)}`, rawKey: KEY }), /without '\.\.'/);
    assert.throws(() => startVerifyBackup({ source: `..${sep}x.tdbk`, rawKey: KEY }), /without '\.\.'/);
    assert.throws(() => db.startBackup({ directory: '', rawKey: KEY }), /nonempty/);
    await assert.rejects(db.startBackup({ directory: join(dir, 'missing', 'child'), rawKey: KEY }).result, /backup directory/);
    writeFileSync(join(dir, 'plain-file'), 'x');
    await assert.rejects(db.startBackup({ directory: join(dir, 'plain-file'), rawKey: KEY }).result, /not a directory/);
    await assert.rejects(startVerifyBackup({ source: dir, rawKey: KEY }).result, /not a regular file|backup source/);
    await assert.rejects(startVerifyBackup({ source: join(dir, 'absent.tdbk'), rawKey: KEY }).result, /backup source/);
    await assert.rejects(startRestoreBackup({ source: rel.path, directory: join(dir, 'missing'), rawKey: KEY }).result, /backup directory/);

    const odd = join(dir, 'Ünïcødé dir 名前 ✓');
    mkdirSync(odd);
    const u = await db.startBackup({ directory: odd, rawKey: KEY }).result;
    assert.ok(u.path.startsWith(odd));
    const ur = await startRestoreBackup({ source: u.path, directory: odd, rawKey: KEY }).result;
    assert.ok(existsSync(ur.path));
    if (isWindows) {
      // Windows conventions: forward slashes and a drive-relative path.
      const fwd = odd.replaceAll('\\', '/');
      const w = await db.startBackup({ directory: fwd, rawKey: KEY }).result;
      assert.ok(existsSync(w.path));
      assert.throws(() => db.startBackup({ directory: `${odd.slice(0, 2)}..${sep}x`, rawKey: KEY }), /\.\./);
    }
    db.close();
  } finally {
    process.chdir(cwd);
    rmSync(dir, { recursive: true, force: true });
  }
});

test('symbolic links, permissions and existing names: refused or followed as documented', { skip: isWindows && 'POSIX permissions and symlinks' }, async () => {
  const dir = tempDir();
  try {
    const db = makeDb(dir, 20);
    const real = join(dir, 'real');
    mkdirSync(real);
    // A directory reached through a link is the directory the caller chose.
    symlinkSync(real, join(dir, 'link'));
    const viaLink = await db.startBackup({ directory: join(dir, 'link'), rawKey: KEY }).result;
    assert.ok(existsSync(join(real, viaLink.name)));
    // removeBackupFile never follows a link.
    symlinkSync(viaLink.path, join(dir, 'alias.tdbk'));
    await assert.rejects(removeBackupFile(join(dir, 'alias.tdbk')), /not a regular file/);
    assert.ok(existsSync(viaLink.path));
    // It removes only TDBK content with a TDBK name.
    await assert.rejects(removeBackupFile(join(dir, 'src.redb')), /only a backup artifact/);
    writeFileSync(join(dir, 'other.tdbk'), 'not a backup');
    await assert.rejects(removeBackupFile(join(dir, 'other.tdbk')), /TDBK signature/);
    assert.ok(existsSync(join(dir, 'other.tdbk')));
    // An unwritable directory fails cleanly (not when running as root).
    if (process.getuid?.() !== 0) {
      const ro = join(dir, 'ro');
      mkdirSync(ro);
      chmodSync(ro, 0o500);
      await assert.rejects(db.startBackup({ directory: ro, rawKey: KEY }).result, /backup output|denied/i);
      await assert.rejects(startRestoreBackup({ source: viaLink.path, directory: ro, rawKey: KEY }).result, /denied|staging|restore/i);
      chmodSync(ro, 0o700);
      assert.deepEqual(readdirSync(ro), []);
    }
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('restore creates only new databases; encrypted destinations and plaintext downgrade rules hold', async () => {
  const dir = tempDir();
  try {
    const plainDb = makeDb(dir, 30);
    const art = await plainDb.startBackup({ directory: dir, rawKey: KEY }).result;
    plainDb.close();
    const existing = readdirSync(dir).sort();

    // Encrypted destination: a fresh salt beside a new database.
    const enc = await startRestoreBackup({ source: art.path, directory: dir, rawKey: KEY, destinationPassphrase: 'dest pass' }).result;
    assert.equal(enc.destinationEncrypted, true);
    assert.ok(existsSync(`${enc.path}.taladb-salt`));
    assert.throws(() => TalaDbNode.open(enc.path, null, null), /./, 'needs its passphrase');
    const encDb = TalaDbNode.open(enc.path, null, 'dest pass');
    assert.equal(encDb.collection('docs').count(null), 30);

    // An encrypted source does not become plaintext unless asked.
    const encArt = await encDb.startBackup({ directory: dir, rawKey: KEY }).result;
    encDb.close();
    await assert.rejects(startRestoreBackup({ source: encArt.path, directory: dir, rawKey: KEY }).result, /plaintext|encrypted/i);
    const down = await startRestoreBackup({ source: encArt.path, directory: dir, rawKey: KEY, allowPlaintextDestination: true }).result;
    assert.equal(down.destinationEncrypted, false);
    assert.equal(down.manifest.sourceEncrypted, true);

    // Every database that existed before is still there, unchanged in name.
    for (const f of existing) assert.ok(readdirSync(dir).includes(f));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('a worker thread that ends mid-job cancels its jobs and does not take the process down', async () => {
  const dir = tempDir();
  const out = tempDir();
  try {
    makeDb(dir, 40000).close();
    const code = `
      const { parentPort, workerData } = require('node:worker_threads');
      const n = require(workerData.index);
      const db = n.TalaDbNode.open(workerData.db, null, null);
      const { job, result } = db.startBackup({ directory: workerData.out, rawKey: Buffer.alloc(32, 7), stepBytes: 16384 });
      result.then(() => parentPort.postMessage('done'), e => parentPort.postMessage('rejected: ' + e.message));
      const t = setInterval(() => { if (job.status().bytes > 0) { clearInterval(t); parentPort.postMessage('running'); } }, 1);
    `;
    const w = new Worker(code, { eval: true, workerData: { index: require.resolve('../index.js'), db: join(dir, 'src.redb'), out } });
    await new Promise((resolve, reject) => {
      w.on('message', m => (m === 'running' ? resolve() : reject(new Error(`unexpected: ${m}`))));
      w.on('error', reject);
    });
    await w.terminate();
    // The job thread stops at its next step and removes its partial file.
    for (let i = 0; i < 200 && (backupJobsInFlight() > 0 || readdirSync(out).length > 0); i++) {
      await new Promise(r => setTimeout(r, 25));
    }
    assert.equal(backupJobsInFlight(), 0);
    assert.deepEqual(readdirSync(out), []);
    const db = TalaDbNode.open(join(dir, 'src.redb'), null, null);
    assert.equal(db.collection('docs').count(null), 40000);
    db.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
    rmSync(out, { recursive: true, force: true });
  }
});

test('backup runs inside a worker thread', async () => {
  const dir = tempDir();
  try {
    makeDb(dir, 500).close();
    const code = `
      const { parentPort, workerData } = require('node:worker_threads');
      const n = require(workerData.index);
      const db = n.TalaDbNode.open(workerData.db, null, null);
      db.startBackup({ directory: workerData.dir, rawKey: Buffer.alloc(32, 7) }).result
        .then(a => n.startVerifyBackup({ source: a.path, rawKey: Buffer.alloc(32, 7) }).result)
        .then(v => { db.close(); parentPort.postMessage(v.entries); }, e => parentPort.postMessage('error: ' + e.message));
    `;
    const w = new Worker(code, { eval: true, workerData: { index: require.resolve('../index.js'), db: join(dir, 'src.redb'), dir } });
    const entries = await new Promise((resolve, reject) => { w.on('message', resolve); w.on('error', reject); });
    assert.equal(typeof entries, 'number');
    assert.ok(entries > 500);
    await w.terminate();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('review fixes: a FIFO source is refused at once; mistyped secrets are refused without quoting them', async () => {
  const dir = tempDir();
  try {
    if (!isWindows) {
      const fifo = join(dir, 'pipe.tdbk');
      require('node:child_process').execFileSync('mkfifo', [fifo]);
      const t0 = performance.now();
      await assert.rejects(startVerifyBackup({ source: fifo, rawKey: KEY }).result, /not a regular file/);
      await assert.rejects(startRestoreBackup({ source: fifo, directory: dir, rawKey: KEY }).result, /not a regular file/);
      await assert.rejects(inspectBackupFile(fifo), /not a regular file/);
      assert.ok(performance.now() - t0 < 2000, 'no open() blocked on the FIFO');
      for (let i = 0; i < 100 && backupJobsInFlight() > 0; i++) await new Promise((r) => setTimeout(r, 10));
      assert.equal(backupJobsInFlight(), 0);
    }
    const secret = 'top-secret-passphrase-value';
    const secretBytes = Buffer.from(secret);
    const probes = [
      () => startVerifyBackup({ source: join(dir, 'x.tdbk'), passphrase: secretBytes }),
      () => startVerifyBackup({ source: join(dir, 'x.tdbk'), passphrase: { secret } }),
      () => startVerifyBackup({ source: join(dir, 'x.tdbk'), rawKey: secret }),
      () => startVerifyBackup({ source: join(dir, 'x.tdbk'), rawKey: [...secretBytes] }),
      () => startRestoreBackup({ source: join(dir, 'x.tdbk'), directory: dir, rawKey: KEY, destinationPassphrase: { secret } }),
    ];
    for (const p of probes) {
      let message = null;
      try { p(); } catch (e) { message = String(e.message); }
      assert.ok(message !== null, 'refused synchronously');
      assert.ok(!message.includes('secret') && !message.includes('116,111,112') && !message.includes('top-'), `no secret in: ${message}`);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
