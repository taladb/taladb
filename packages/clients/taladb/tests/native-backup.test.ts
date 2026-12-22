// React Native backup client (v0.14.0 M4-B) against mocked JSI hosts. The
// native behaviour itself is tested in the FFI crate and on devices; this
// checks what crosses JSI: paths and options only, job ids, progress,
// cancellation and errors.
import { afterEach, expect, it, vi } from 'vitest';
import { inspectBackup, openDB, removeBackupFile, restoreBackup, verifyBackup } from '../src/index';

afterEach(() => vi.unstubAllGlobals());

const KEY = new Uint8Array(32).fill(0xab);

function stubTools(overrides: Partial<Record<'callAsync' | 'call', (...a: any[]) => any>> = {}) {
  const status = new Map<string, any>();
  const tools = {
    databaseDirectory: '/data/app/files',
    backupDirectory: '/data/app/files/.taladb-backups',
    status,
    callAsync: vi.fn(overrides.callAsync ?? (async () => ({}))),
    call: vi.fn(overrides.call ?? ((op: string, args: any[]) => {
      if (op === 'toolJobStatus') return status.get(args[0]) ?? { state: 'unknown' };
      if (op === 'toolJobCancel') return status.has(args[0]);
      if (op === 'removeBackupArtifact') return true;
    })),
  };
  vi.stubGlobal('nativeCallSyncHook', () => {});
  vi.stubGlobal('__TalaDBTools__', tools);
  return tools;
}

it('db.backup passes a directory and key, never bytes, and returns a removable native file', async () => {
  const tools = stubTools();
  const callAsync = vi.fn(async (op: string, args: any[]) => {
    if (op !== 'backupToFile') return null;
    return { path: `${args[0].directory}/ab.tdbk`, name: 'ab.tdbk', directory: args[0].directory, size: 1234, backupId: 'ab', tables: 3, entries: 9, payloadBytes: 1000 };
  });
  vi.stubGlobal('__TalaDB__', { callAsync, close() {} });
  const db = await openDB('app.db');
  const art = await db.backup({ key: KEY, stepBytes: 65536 });
  const [op, [req]] = callAsync.mock.calls.find(c => c[0] === 'backupToFile')!;
  expect(op).toBe('backupToFile');
  expect(req).toMatchObject({ directory: tools.backupDirectory, rawKeyHex: 'ab'.repeat(32), stepBytes: 65536 });
  expect(req.jobId).toMatch(/^[A-Za-z0-9_-]{1,64}$/);
  expect(req.passphrase).toBeUndefined();
  expect(art).toMatchObject({ kind: 'native-file', path: `${tools.backupDirectory}/ab.tdbk`, size: 1234, backupId: 'ab' });
  expect('file' in art).toBe(false);
  if (art.kind !== 'native-file') throw new Error('expected a native artifact');
  await expect(art.remove()).resolves.toBe(true);
  expect(tools.call).toHaveBeenCalledWith('removeBackupArtifact', [{ path: art.path }]);
  await db.close();
  await expect(db.backup({ passphrase: 'x' })).rejects.toThrow('closed');
});

it('a backup does not wait behind, or block, the ordered request queue', async () => {
  stubTools();
  let finishBackup!: (v: unknown) => void;
  const callAsync = vi.fn((op: string) => {
    if (op === 'backupToFile') return new Promise(r => { finishBackup = r; });
    if (op === 'count') return Promise.resolve(5);
    return Promise.resolve(null);
  });
  vi.stubGlobal('__TalaDB__', { callAsync, close() {} });
  const db = await openDB('app.db');
  const backup = db.backup({ passphrase: 'pw' });
  await expect(db.collection('notes').count()).resolves.toBe(5);
  finishBackup({ path: '/x/a.tdbk', name: 'a.tdbk', directory: '/x', size: 1, backupId: 'a', tables: 0, entries: 0 });
  await expect(backup).resolves.toMatchObject({ kind: 'native-file' });
  await db.close();
});

it('verify, restore and inspect run handle-less on native files and validate inputs', async () => {
  const tools = stubTools({
    callAsync: async (op: string, args: any[]) => {
      if (op === 'verifyBackup') return { backupId: 'ab', kdf: { kind: 'raw-key' }, manifest: { producer: '0.14.0', storageSchema: 2, sourceEncrypted: true, createdAtMs: 0 }, tables: 1, entries: 2, payloadBytes: 3, artifactBytes: 4 };
      if (op === 'restoreBackup') return { name: 'restored-x', path: `${args[0].directory}/restored-x`, destinationEncrypted: true, manifest: { producer: '0.14.0', storageSchema: 2, sourceEncrypted: true, createdAtMs: 0 }, leftovers: [] };
      if (op === 'inspectBackup') return { containerVersion: 1, payloadFormat: 1, chunkSize: 65536, kdf: { kind: 'raw-key' }, backupId: 'ab', authenticated: false };
    },
  });
  const file = { path: '/data/app/files/.taladb-backups/ab.tdbk' };
  await expect(verifyBackup(file, { key: KEY })).resolves.toMatchObject({ backupId: 'ab', manifest: { sourceEncrypted: true } });
  const restored = await restoreBackup(file, { key: KEY, destination: { passphrase: 'new' } });
  expect(restored).toMatchObject({ name: 'restored-x', path: '/data/app/files/restored-x', destinationEncrypted: true });
  const restoreCall = tools.callAsync.mock.calls.find(c => c[0] === 'restoreBackup')!;
  expect(restoreCall[1][0]).toMatchObject({ source: file.path, directory: tools.databaseDirectory, destination: { passphrase: 'new' } });
  await expect(inspectBackup(file)).resolves.toMatchObject({ authenticated: false, backupId: 'ab' });
  await expect(removeBackupFile(file)).resolves.toBe(true);
  expect(tools.call).toHaveBeenCalledWith('removeBackupArtifact', [{ path: file.path }]);
  await expect(removeBackupFile({ path: 'rel.tdbk' })).rejects.toThrow('native file');

  await expect(verifyBackup(new Blob([]) as any, { key: KEY })).rejects.toThrow('native file');
  await expect(verifyBackup({ path: 'relative.tdbk' }, { key: KEY })).rejects.toThrow('native file');
  await expect(verifyBackup(file, { key: new Uint8Array(31) })).rejects.toThrow('32 bytes');
  await expect(verifyBackup(file, { key: KEY, passphrase: 'x' } as any)).rejects.toThrow('not both');
  await expect(restoreBackup(file, { key: KEY, destination: { passphrase: '' } })).rejects.toThrow('nonempty');
  await expect(restoreBackup(file, { key: KEY, directory: 'rel' })).rejects.toThrow('absolute');
});

it('reports progress from job status and turns an abort into a native cancel', async () => {
  let reject!: (e: unknown) => void;
  const tools = stubTools({
    callAsync: (_op: string, args: any[]) => {
      tools.status.set(args[0].jobId, { state: 'running', stage: 'restore', bytes: 10, totalBytes: 100 });
      return new Promise((_, rj) => { reject = rj; });
    },
    call: (op: string, args: any[]) => {
      if (op === 'toolJobStatus') return tools.status.get(args[0]) ?? { state: 'unknown' };
      if (op === 'toolJobCancel') { tools.status.delete(args[0]); reject('backup job was cancelled'); return true; }
    },
  });
  const progress: unknown[] = [];
  const ac = new AbortController();
  const running = restoreBackup({ path: '/a.tdbk' }, { key: KEY, signal: ac.signal, onProgress: p => progress.push(p) });
  await vi.waitFor(() => expect(progress.length).toBeGreaterThan(0), { timeout: 2000 });
  expect(progress[0]).toEqual({ stage: 'restore', bytes: 10, totalBytes: 100 });
  ac.abort();
  await expect(running).rejects.toThrow('aborted');
  expect(tools.call).toHaveBeenCalledWith('toolJobCancel', [expect.stringMatching(/^rn-/)]);
});

it('an abort whose job could not remove its temporary files rejects with that error, not an AbortError', async () => {
  const left = 'storage error: backup job was cancelled, but it could not remove its temporary files (/data/app/files/restored-x.restoring-ab). A restore\'s staging file can hold the restored data.';
  let reject!: (e: unknown) => void;
  const tools = stubTools({
    callAsync: (_op: string, args: any[]) => {
      tools.status.set(args[0].jobId, { state: 'running', stage: 'restore', bytes: 10, totalBytes: 100 });
      return new Promise((_, rj) => { reject = rj; });
    },
    call: (op: string, args: any[]) => {
      if (op === 'toolJobStatus') return tools.status.get(args[0]) ?? { state: 'unknown' };
      if (op === 'toolJobCancel') { tools.status.delete(args[0]); reject(left); return true; }
    },
  });
  const ac = new AbortController();
  const running = restoreBackup({ path: '/a.tdbk' }, { key: KEY, signal: ac.signal });
  await vi.waitFor(() => expect(tools.callAsync).toHaveBeenCalled(), { timeout: 2000 });
  ac.abort();
  const e = await running.then(() => null, (x: Error) => x);
  expect(e).toBeInstanceOf(Error);
  expect(e!.name).not.toBe('AbortError');
  expect(e!.message).toBe(left);
});

it('after an abort, only a Storage error with the marker is passed through', async () => {
  let reject!: (e: unknown) => void;
  const tools = stubTools({
    callAsync: (_op: string, args: any[]) => {
      tools.status.set(args[0].jobId, { state: 'running', stage: 'restore', bytes: 10, totalBytes: 100 });
      return new Promise((_, rj) => { reject = rj; });
    },
    call: (op: string, args: any[]) => {
      if (op === 'toolJobStatus') return tools.status.get(args[0]) ?? { state: 'unknown' };
      // Not a Storage error: a message that merely quotes the words.
      if (op === 'toolJobCancel') { tools.status.delete(args[0]); reject('backup source /x/could not remove its temporary files/a.tdbk: not found'); return true; }
    },
  });
  const ac = new AbortController();
  const running = restoreBackup({ path: '/a.tdbk' }, { key: KEY, signal: ac.signal });
  await vi.waitFor(() => expect(tools.callAsync).toHaveBeenCalled(), { timeout: 2000 });
  ac.abort();
  await expect(running).rejects.toThrow('aborted');
});

it('native errors arrive as Error objects, and a missing tools entry says what to do', async () => {
  stubTools({ callAsync: () => Promise.reject('backup authentication failed: wrong key') });
  await expect(verifyBackup({ path: '/a.tdbk' }, { key: KEY })).rejects.toThrow('wrong key');
  vi.stubGlobal('__TalaDBTools__', undefined);
  await expect(verifyBackup({ path: '/a.tdbk' }, { key: KEY })).rejects.toThrow('installBackupTools');
});
