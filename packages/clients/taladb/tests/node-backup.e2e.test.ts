// Node.js backup and restore through the public client API (v0.14.0 M4-C),
// against the real native engine, plus the documented transport recipe
// against the local object server. Skipped when the native module isn't
// built. Lifecycle and path cases live in the binding's own tests
// (packages/bindings/node/tests/backup.test.mjs).
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, openAsBlob, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { open } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import {
  inspectBackup,
  openDB,
  removeBackupFile,
  restoreBackup,
  verifyBackup,
  type BackupProgress,
  type NativeBackupArtifact,
} from '../src/index';
import { runNodeRestore, runNodeVerify, type NodeBackupModule } from '../src/node-backup';
import { createPresignedHttpTransport, BackupTransportError } from '../src/backup/index';
import { createNodeHttpFetch } from '../src/backup/node';
import { startObjectServer, type ObjectServer } from './helpers/backup-object-server';

let nativeAvailable = true;
try {
  const m = (await import('@taladb/node')) as Record<string, unknown>;
  nativeAvailable = typeof m.startRestoreBackup === 'function';
} catch {
  nativeAvailable = false;
}

const PASS = 'correct horse battery staple';

// Each passphrase operation derives a 600,000-iteration key on a job thread.
describe.skipIf(!nativeAvailable)('Node.js backup (native engine)', { timeout: 60_000 }, () => {
  let dir: string;
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'taladb-m4c-client-'));
  });
  afterEach(() => rmSync(dir, { recursive: true, force: true }));

  async function seeded(n = 200) {
    const db = await openDB(join(dir, 'app.db'));
    const notes = db.collection<{ i: number; body: string; v: number[] }>('notes');
    await notes.createFtsIndex('body');
    await notes.createVectorIndex('v', { dimensions: 4 });
    await notes.insertMany(Array.from({ length: n }, (_, i) => ({ i, body: `note ${i} alpha`, v: [i % 7, 1, 0, (i % 3) / 3] })));
    return db;
  }

  it('backs up, inspects, verifies and restores into a new database that opens with openDB', async () => {
    const db = await seeded();
    const progress: BackupProgress[] = [];
    const art = (await db.backup({ passphrase: PASS, directory: dir, onProgress: (p) => progress.push(p) })) as NativeBackupArtifact;
    expect(art.kind).toBe('native-file');
    expect(art.path).toBe(join(dir, art.name));
    expect(statSync(art.path).size).toBe(art.size);
    expect('file' in art).toBe(false);

    const header = await inspectBackup(art);
    expect(header).toMatchObject({ backupId: art.backupId, authenticated: false, kdf: { kind: 'pbkdf2-sha256' } });

    const verified = await verifyBackup(art, { passphrase: PASS, onProgress: (p) => progress.push(p) });
    expect(verified).toMatchObject({ backupId: art.backupId, artifactBytes: art.size });
    expect(verified.manifest.createdAt).toBeInstanceOf(Date);

    const restored = await restoreBackup(art, { passphrase: PASS, directory: dir, destination: { passphrase: 'dest' } });
    expect(restored.name).toMatch(/^restored-/);
    expect(restored.destinationEncrypted).toBe(true);
    const back = await openDB(restored.path, { passphrase: 'dest' });
    const notes = back.collection('notes');
    expect(await notes.count()).toBe(200);
    const want = await db.collection('notes').findNearest('v', [3, 1, 0, 0], 5);
    const got = await notes.findNearest('v', [3, 1, 0, 0], 5);
    expect(got.map(h => h.document._id)).toEqual(want.map(h => h.document._id));
    const text = await notes.searchText('body', 'note 42', 3);
    expect(text[0]?.document.i).toBe(42);
    await back.close();

    await expect(art.remove()).resolves.toBe(true);
    await expect(removeBackupFile(art)).resolves.toBe(false);
    await db.close();
    await expect(db.backup({ passphrase: PASS, directory: dir })).rejects.toThrow('closed');
  });

  it('takes a raw key without detaching or changing the caller\'s buffer', async () => {
    const db = await seeded(20);
    const key = new Uint8Array(32).fill(0x5a);
    const art = (await db.backup({ key, directory: dir })) as NativeBackupArtifact;
    expect([...key].every(b => b === 0x5a)).toBe(true);
    await expect(verifyBackup(art, { key })).resolves.toMatchObject({ kdf: { kind: 'raw-key' } });
    await expect(verifyBackup(art, { key: new Uint8Array(32) })).rejects.toThrow(/key check failed/);
    await db.close();
  });

  it('requires a directory, resolves relative paths against process.cwd(), and refuses non-file sources', async () => {
    const db = await seeded(10);
    await expect(db.backup({ passphrase: PASS })).rejects.toThrow(/needs a directory/);
    await expect(restoreBackup({ path: join(dir, 'x.tdbk') }, { passphrase: PASS })).rejects.toThrow(/needs a directory/);
    const cwd = process.cwd();
    process.chdir(dir);
    try {
      const art = (await db.backup({ passphrase: PASS, directory: '.' })) as NativeBackupArtifact;
      expect(existsSync(join(dir, art.name))).toBe(true);
      await expect(verifyBackup({ path: art.name }, { passphrase: PASS })).resolves.toMatchObject({ backupId: art.backupId });
    } finally {
      process.chdir(cwd);
    }
    await expect(verifyBackup(new Blob(['x']) as never, { passphrase: PASS })).rejects.toThrow(/pass \{ path \}/);
    await db.close();
  });

  it('an abort cancels the native job and rejects with the signal\'s reason', async () => {
    const db = await seeded(20);
    const ac = new AbortController();
    const pending = db.backup({ passphrase: PASS, iterations: 2_000_000, directory: dir, signal: ac.signal });
    ac.abort(new Error('stop now'));
    await expect(pending).rejects.toThrow('stop now');
    expect(readdirSync(dir).filter(f => f.includes('.tdbk'))).toEqual([]);
    const already = new AbortController();
    already.abort();
    await expect(verifyBackup({ path: join(dir, 'x.tdbk') }, { passphrase: PASS, signal: already.signal })).rejects.toThrow(/abort/i);
    await db.close();
  });

  it('an abort during key derivation is an abort, also when the database then closes or the key is wrong', async () => {
    const db = await seeded(20);
    const native = (await import('@taladb/node')) as unknown as NodeBackupModule;
    // Derives its key for hundreds of milliseconds, and the calls below start
    // the native job at once: the abort lands during the derivation.
    const art = (await db.backup({ passphrase: PASS, iterations: 2_000_000, directory: dir })) as NativeBackupArtifact;
    const before = readdirSync(dir).sort();
    const reason = new Error('stop now');
    for (const start of [
      (signal: AbortSignal) => runNodeVerify(native, art, { passphrase: 'wrong', signal }),
      (signal: AbortSignal) => runNodeRestore(native, art, { passphrase: 'wrong', directory: dir, signal }),
    ]) {
      const ac = new AbortController();
      const pending = start(ac.signal);
      ac.abort(reason);
      await expect(pending).rejects.toBe(reason);
    }
    const ac = new AbortController();
    const pending = db.backup({ passphrase: PASS, iterations: 2_000_000, directory: dir, signal: ac.signal });
    const outcome = pending.then(() => null, (e: Error) => e);
    ac.abort(reason);
    await db.close();
    expect(await outcome).toBe(reason);
    expect(readdirSync(dir).sort()).toEqual(before);
  });

  // RB-M5A-02: the client's outcome is the engine's, whenever the abort
  // lands: at once (the engine cancels, unless it failed first: a wrong raw key
  // takes microseconds), while the engine's result is being delivered (too late
  // to change it), or at a random moment. For a restore that succeeds, one with
  // a wrong key and one whose last chunk is damaged.
  it('an abort never replaces the outcome the engine reported', async () => {
    const native = (await import('@taladb/node')) as unknown as NodeBackupModule;
    const db = await seeded(200);
    const key = new Uint8Array(32).fill(9);
    const art = (await db.backup({ key, directory: dir })) as NativeBackupArtifact;
    await db.close();
    const damaged = join(dir, 'damaged.tdbk');
    const bytes = readFileSync(art.path);
    bytes[bytes.length - 40] ^= 0x55;
    writeFileSync(damaged, bytes);
    const out = join(dir, 'out');
    mkdirSync(out);
    const sources = {
      good: { path: art.path, key },
      'wrong key': { path: art.path, key: new Uint8Array(32) },
      damaged: { path: damaged, key },
    };
    for (const [kind, source] of Object.entries(sources)) {
      for (const when of ['at once', 'delivery', 'random', 'random', 'random', 'random']) {
        const round = `${kind}, ${when}`;
        const ac = new AbortController();
        let raw: { error?: string } | undefined;
        const module: NodeBackupModule = {
          startRestoreBackup: (o) => {
            const started = native.startRestoreBackup!(o);
            // Registered before the client's own handler, so it runs first.
            const settled = (r: { error?: string }) => {
              raw = r;
              if (when === 'delivery') ac.abort();
            };
            started.result.then(() => settled({}), (e: Error) => settled({ error: e.message }));
            return started;
          },
        };
        const pending = runNodeRestore(module, { path: source.path }, { key: source.key, directory: out, signal: ac.signal })
          .then(() => null, (e: Error) => e);
        if (when === 'at once') ac.abort();
        const timer = when === 'random' ? setTimeout(() => ac.abort(), Math.random() * 20) : undefined;
        const error = await pending;
        clearTimeout(timer);
        const cancelled = /^(InvalidOperation: invalid operation: )?backup job was cancelled$/.test(raw?.error ?? '');
        if (when === 'delivery') expect([cancelled, raw?.error === undefined], round).toEqual([false, kind === 'good']);
        if (cancelled) expect(error?.name, round).toBe('AbortError');
        else expect(error?.message, round).toBe(raw?.error);
        // Published: one database. Otherwise nothing at all.
        const left = readdirSync(out);
        expect(left, round).toHaveLength(error ? 0 : 1);
        for (const f of left) rmSync(join(out, f));
      }
    }
  });

  // RB-M4CF-02. Removing the partial file fails because its directory turns
  // read-only mid-job (POSIX only; root ignores directory permissions).
  it.skipIf(process.platform === 'win32' || process.getuid?.() === 0)(
    'an abort whose partial file cannot be removed rejects with that error, naming it',
    async () => {
      // Large enough that the abort lands long before the backup publishes.
      const db = await seeded(60_000);
      const out = mkdtempSync(join(tmpdir(), 'taladb-m5a-left-'));
      const ac = new AbortController();
      const pending = db.backup({ key: new Uint8Array(32).fill(3), stepBytes: 1024, directory: out, signal: ac.signal });
      const outcome = pending.then(() => null, (e: Error) => e);
      try {
        await new Promise<void>((resolve, reject) => {
          const t0 = Date.now();
          const tick = () => {
            // Past the location probe once the partial file has content.
            const partial = readdirSync(out).find(f => f.endsWith('.tdbk.partial'));
            if (partial && statSync(join(out, partial), { throwIfNoEntry: false })?.size) return resolve();
            if (Date.now() - t0 > 30_000) return reject(new Error('the partial file never appeared'));
            setTimeout(tick, 1);
          };
          tick();
        });
        chmodSync(out, 0o500);
        ac.abort(new Error('stop now'));
        const e = await outcome;
        expect(e).toBeInstanceOf(Error);
        expect(e!.message).not.toBe('stop now');
        expect(e!.message).toMatch(/^Storage: .*backup job was cancelled, but it could not remove its temporary files \(.*\.tdbk\.partial\)/);
        chmodSync(out, 0o700);
        const left = readdirSync(out);
        expect(left).toHaveLength(1);
        expect(e!.message).toContain(join(out, left[0]));
        await expect(removeBackupFile({ path: join(out, left[0]) })).resolves.toBe(true);
      } finally {
        chmodSync(out, 0o700);
        rmSync(out, { recursive: true, force: true });
        await db.close();
      }
    },
  );

  describe('transport: the documented Node recipe against a local object server', () => {
    let srv: ObjectServer;
    beforeEach(async () => {
      srv = await startObjectServer();
    });
    afterEach(async () => {
      await srv.close();
    });

    function transport() {
      return createPresignedHttpTransport({
        getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, '?X-Amz-Signature=secret-sig') }),
        getDownloadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, '?X-Amz-Signature=secret-sig') }),
        list: async ({ prefix }) =>
          [...srv.objects]
            .map(([p, o]) => ({ key: p.slice('/bucket/'.length), size: o.size, sha256: o.sha256 }))
            .filter((o) => !prefix || o.key.startsWith(prefix)),
        stat: async (key) => {
          const o = srv.objects.get(`/bucket/${key}`);
          return o ? { key, size: o.size, sha256: o.sha256 } : null;
        },
        insecureHttpHosts: [srv.host],
        retry: { baseDelayMs: 1, maxDelayMs: 5 },
        fetch: createNodeHttpFetch(),
      });
    }

    /** The recipe in docs/guide/backup.md: keep the two the same. The file is opened outside the `try`, so the cleanup never sees a file this download did not create. */
    async function download(key: string, path: string, expectedSize?: number) {
      const file = await open(path, 'wx', 0o600);
      try {
        const { body } = await transport().download(key, { expectedSize });
        await pipeline(Readable.fromWeb(body as never), file.createWriteStream());
      } catch (e) {
        await file.close().catch(() => {});
        await removeBackupFile({ path }).catch(() => {});
        throw e;
      }
      return path;
    }

    it('uploads from the file, refuses a duplicate, downloads to a file, verifies and restores', async () => {
      const db = await seeded(500);
      const art = (await db.backup({ passphrase: PASS, directory: dir })) as NativeBackupArtifact;
      const t = transport();
      const up = await t.upload(art.name, await openAsBlob(art.path));
      expect(up).toMatchObject({ key: art.name, size: art.size });
      const dup = await t.upload(art.name, await openAsBlob(art.path)).catch((e: unknown) => e);
      expect(dup).toBeInstanceOf(BackupTransportError);
      expect((dup as BackupTransportError).code).toBe('already-exists');
      expect(srv.objects.get(`/bucket/${art.name}`)?.size).toBe(art.size);
      expect((await t.list({ prefix: art.name.slice(0, 8) })).map(o => o.key)).toEqual([art.name]);

      const local = await download(art.name, join(dir, `dl-${art.name}`), art.size);
      expect(readFileSync(local).equals(readFileSync(art.path))).toBe(true);
      await expect(verifyBackup({ path: local }, { passphrase: PASS })).resolves.toMatchObject({ backupId: art.backupId });
      const restored = await restoreBackup({ path: local }, { passphrase: PASS, directory: dir });
      const back = await openDB(restored.path);
      expect(await back.collection('notes').count()).toBe(500);
      await back.close();
      await db.close();
    });

    it('an interrupted or truncated download fails and leaves no partial file; a wrong length is refused', async () => {
      const db = await seeded(500);
      const art = (await db.backup({ passphrase: PASS, directory: dir })) as NativeBackupArtifact;
      await transport().upload(art.name, await openAsBlob(art.path));

      srv.faults.push({ kind: 'drop-download-after', bytes: 1000 });
      const p1 = join(dir, 'drop.tdbk');
      await expect(download(art.name, p1, art.size)).rejects.toBeInstanceOf(BackupTransportError);
      expect(existsSync(p1)).toBe(false);

      const p2 = join(dir, 'short.tdbk');
      await expect(download(art.name, p2, art.size + 1)).rejects.toBeInstanceOf(BackupTransportError);
      expect(existsSync(p2)).toBe(false);

      // An existing file is never overwritten by a download.
      const p3 = join(dir, 'taken.tdbk');
      writeFileSync(p3, 'mine');
      await expect(download(art.name, p3, art.size)).rejects.toThrow(/EEXIST/);
      expect(readFileSync(p3, 'utf8')).toBe('mine');
      // Nor deleted by the cleanup, which does remove TDBK files: here the
      // file in the way is an older backup.
      const p4 = join(dir, 'older.tdbk');
      writeFileSync(p4, readFileSync(art.path));
      await expect(download(art.name, p4, art.size)).rejects.toThrow(/EEXIST/);
      expect(readFileSync(p4).equals(readFileSync(art.path))).toBe(true);

      // A truncated artifact that reached disk anyway is caught by verification.
      const cut = join(dir, 'cut.tdbk');
      writeFileSync(cut, readFileSync(art.path).subarray(0, art.size - 64));
      await expect(verifyBackup({ path: cut }, { passphrase: PASS })).rejects.toThrow();
      await expect(removeBackupFile({ path: cut })).resolves.toBe(true);
      await db.close();
    });

    it('authentication failures and HTTP errors surface as transport errors without leaking the signature', async () => {
      const db = await seeded(20);
      const art = (await db.backup({ passphrase: PASS, directory: dir })) as NativeBackupArtifact;
      // 403 twice: the transport tries one fresh URL, then reports it.
      const denied = { kind: 'status', status: 403, body: '<Error><Code>AccessDenied</Code></Error>' } as const;
      srv.faults.push(denied, denied);
      const e = await transport().upload(art.name, await openAsBlob(art.path)).catch((x: unknown) => x);
      expect(e).toBeInstanceOf(BackupTransportError);
      expect((e as BackupTransportError).code).toBe('forbidden');
      expect(String((e as Error).message)).not.toContain('secret-sig');
      expect(JSON.stringify(e)).not.toContain('secret-sig');
      srv.faults.push({ kind: 'status', status: 500 }, { kind: 'status', status: 500 }, { kind: 'status', status: 500 }, { kind: 'status', status: 500 });
      await expect(transport().upload(art.name, await openAsBlob(art.path))).rejects.toBeInstanceOf(BackupTransportError);
      await db.close();
    });
  });
});
