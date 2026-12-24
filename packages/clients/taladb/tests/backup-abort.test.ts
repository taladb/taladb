// Which outcome a backup operation reports when an abort races it (RB-M5A-02),
// on Node.js, React Native and in the browser. Native modules are stubs that
// settle exactly when the test says, so each order is deterministic. The real
// engine is covered by node-backup.e2e.test.ts and the Rust tests, which also
// pin the two cancellation texts used here.
import { runInNewContext } from 'node:vm';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { runRestore, runVerify, type ToolWorker } from '../src/browser-backup';
import { runNativeRestore } from '../src/native-backup';
import { runNodeRestore, type NodeBackupModule } from '../src/node-backup';

afterEach(() => vi.unstubAllGlobals());

const KEY = new Uint8Array(32).fill(1);
const RESULT = {
  name: 'restored-x', path: '/d/restored-x', destinationEncrypted: false, leftovers: [],
  manifest: { producer: '0.14.0', storageSchema: 2, sourceEncrypted: false, createdAtMs: 0 },
};

interface Harness {
  /** Start a restore; the native job is running when this returns. */
  start(signal: AbortSignal): Promise<unknown>;
  resolve(v: unknown): void;
  /** Reject as the native layer does: an Error (Node.js) or a string (React Native). */
  reject(message: string): void;
  cancels(): number;
  /** An engine error's message, with the prefix this platform gives it. */
  engine(code: string, message: string): string;
}

function node(): Harness {
  let settle!: { resolve(v: unknown): void; reject(e: unknown): void };
  const cancel = vi.fn();
  const module: NodeBackupModule = {
    startRestoreBackup: () => ({
      job: { cancel, status: () => ({ stage: 'restore', bytes: 1, totalBytes: 2, tablesDone: 0, tablesTotal: 0, entriesDone: 0 }) },
      result: new Promise((resolve, reject) => { settle = { resolve, reject }; }),
    }),
  };
  return {
    start: (signal) => runNodeRestore(module, { path: '/a.tdbk' }, { key: KEY, directory: '/d', signal }),
    resolve: (v) => settle.resolve(v),
    reject: (m) => settle.reject(new Error(m)),
    cancels: () => cancel.mock.calls.length,
    engine: (code, m) => `${code}: ${m}`,
  };
}

function reactNative(): Harness {
  let settle!: { resolve(v: unknown): void; reject(e: unknown): void };
  const call = vi.fn((_op: string, _args: unknown[]) => true);
  vi.stubGlobal('__TalaDBTools__', {
    databaseDirectory: '/d', backupDirectory: '/d/.taladb-backups', call,
    callAsync: () => new Promise((resolve, reject) => { settle = { resolve, reject }; }),
  });
  return {
    start: (signal) => runNativeRestore({ path: '/a.tdbk' }, { key: KEY, signal }),
    resolve: (v) => settle.resolve(v),
    reject: (m) => settle.reject(m),
    cancels: () => call.mock.calls.filter(([op]) => op === 'toolJobCancel').length,
    engine: (_code, m) => m,
  };
}

/** Records every settlement, so a second one would show. */
function observe(p: Promise<unknown>) {
  const seen: { ok?: unknown; error?: Error }[] = [];
  const done = p.then((ok) => { seen.push({ ok }); }, (error: Error) => { seen.push({ error }); });
  return { seen, done };
}

describe('Node.js: a native error from another realm', () => {
  // Jest runs the client in a `vm` context and loads the native module outside
  // it, so the module's errors are not `instanceof` the client's `Error`.
  const foreign = (m: string) => runInNewContext('new Error(m)', { m }) as Error;
  const reason = new Error('stop now');

  it.each([
    ['a clean cancellation is an AbortError', 'backup job was cancelled', undefined, { name: 'AbortError' }],
    ["a clean cancellation gives the signal's own reason", 'backup job was cancelled', reason, reason],
    ['a cleanup failure is passed on as it is', 'Storage: storage error: backup job was cancelled, but it could not remove its temporary files (/d/x)', reason, null],
    ['a wrong key is passed on as it is', 'Encryption: encryption error: backup key check failed', reason, null],
  ] as const)('%s', async (_what, message, abortWith, expected) => {
    const error = foreign(message);
    expect(error instanceof Error).toBe(false);
    let reject!: (e: unknown) => void;
    const module: NodeBackupModule = {
      startRestoreBackup: () => ({ job: { cancel() {}, status: () => { throw new Error('unused'); } }, result: new Promise((_, r) => { reject = r; }) }),
    };
    const ac = new AbortController();
    const { seen, done } = observe(runNodeRestore(module, { path: '/a.tdbk' }, { key: KEY, directory: '/d', signal: ac.signal }));
    ac.abort(abortWith);
    reject(error);
    await done;
    expect(seen).toHaveLength(1);
    if (abortWith === undefined) expect(seen[0].error).toMatchObject(expected!);
    else expect(seen[0].error).toBe(expected ?? error);
  });
});

describe.each([['Node.js', node], ['React Native', reactNative]] as const)('%s: an abort racing a backup job', (_name, make) => {
  it('rejects with an AbortError when the engine cancelled, in both of its forms', async () => {
    for (const form of ['file', 'engine'] as const) {
      const h = make();
      const ac = new AbortController();
      const { seen, done } = observe(h.start(ac.signal));
      ac.abort();
      expect(h.cancels()).toBe(1);
      expect(seen, 'settled before the engine did').toEqual([]);
      h.reject(form === 'file' ? 'backup job was cancelled' : h.engine('InvalidOperation', 'invalid operation: backup job was cancelled'));
      await done;
      expect(seen).toHaveLength(1);
      expect(seen[0].error?.name).toBe('AbortError');
    }
  });

  it("rejects with the signal's own reason when it is an Error", async () => {
    const h = make();
    const ac = new AbortController();
    const { seen, done } = observe(h.start(ac.signal));
    const reason = new Error('stop now');
    ac.abort(reason);
    h.reject('backup job was cancelled');
    await done;
    expect(seen).toEqual([{ error: reason }]);
  });

  const terminal: [string, string, string][] = [
    ['a cleanup failure', 'Storage', "storage error: backup job was cancelled, but it could not remove its temporary files (/d/restored-x.restoring-ab). Delete them; no published file was affected"],
    ['a cleanup failure whose files are unknown', 'Storage', 'storage error: invalid operation: backup job was cancelled, but it could not remove its temporary files (unknown: they could not be listed (Permission denied))'],
    ['a published restore whose directory sync failed', 'Storage', 'storage error: restore published the database, but syncing its directory failed (I/O error); the database is in place and complete, but its directory entry may not survive a crash'],
    ['a failed publication', 'InvalidOperation', 'invalid operation: restore destination already exists (the database or its salt file); restore only creates new databases. Nothing was changed'],
    ['a wrong key', 'Encryption', 'encryption error: backup key check failed'],
    ['a closed database', 'InvalidOperation', 'invalid operation: the database was closed during the backup'],
  ];
  // iOS only, and a file-level message on every platform.
  const plain: [string, string][] = [
    ['a published restore that could not be excluded from device backup', 'restore published /d/restored-x but could not exclude it from device backup (denied); the database is complete: remove it, or open it to apply the app\'s policy'],
    ['a path that contains the words', 'backup source: /x/backup job was cancelled: No such file or directory (os error 2)'],
  ];

  it.each([...terminal.map(([what, code, m]) => [what, (h: Harness) => h.engine(code, m)] as const), ...plain.map(([what, m]) => [what, () => m] as const)])(
    'keeps the error of %s, whenever and however often the signal aborts',
    async (_what, text) => {
      // Aborted before the job ended; after it ended but before the caller
      // heard; and after the caller heard.
      for (const when of ['before', 'undelivered', 'after'] as const) {
        const h = make();
        const message = text(h);
        const ac = new AbortController();
        const { seen, done } = observe(h.start(ac.signal));
        const abort = () => { ac.abort(); ac.abort(new Error('again')); };
        if (when === 'before') abort();
        h.reject(message);
        if (when === 'undelivered') abort();
        await done;
        if (when === 'after') abort();
        await new Promise((r) => setTimeout(r, 0));
        expect(seen, when).toHaveLength(1);
        expect(seen[0].error, when).toBeInstanceOf(Error);
        expect(seen[0].error!.name, when).toBe('Error');
        expect(seen[0].error!.message, when).toBe(message);
        // Nothing is cancelled once the job has ended for the caller.
        expect(h.cancels(), when).toBe(when === 'after' ? 0 : 1);
      }
    },
  );

  it('keeps the result of a restore that published, whenever the signal aborts', async () => {
    for (const when of ['before', 'undelivered', 'after'] as const) {
      const h = make();
      const ac = new AbortController();
      const { seen, done } = observe(h.start(ac.signal));
      if (when === 'before') ac.abort();
      h.resolve(RESULT);
      if (when === 'undelivered') ac.abort();
      await done;
      if (when === 'after') ac.abort();
      await new Promise((r) => setTimeout(r, 0));
      expect(seen, when).toHaveLength(1);
      expect(seen[0].ok, when).toMatchObject({ name: 'restored-x', path: '/d/restored-x' });
    }
  });

  it('without an abort, even a cancellation is reported as the engine worded it', async () => {
    const h = make();
    const { seen, done } = observe(h.start(new AbortController().signal));
    h.reject('backup job was cancelled');
    await done;
    expect(seen[0].error).toMatchObject({ name: 'Error', message: 'backup job was cancelled' });
  });
});

// The browser drives its job step by step and stops between steps, so an
// abort never sees a step's error to replace. This keeps it that way.
describe('browser: an abort racing a backup job', () => {
  function worker(onOp: (op: string) => unknown) {
    const ops: string[] = [];
    const terminate = vi.fn();
    const spawn = (): ToolWorker => ({
      port: {
        send: async (op: string) => {
          ops.push(op);
          return (op.endsWith('Begin') ? { jobId: 'j' } : await onOp(op)) as never;
        },
      },
      terminate,
    });
    return { spawn, ops, terminate };
  }
  const source = () => new Blob([new Uint8Array(100)]);

  it.each([['restorePush', runRestore], ['restoreFinish', runRestore], ['verifyFinish', runVerify]] as const)('keeps an error of %s', async (failing, run) => {
    const ac = new AbortController();
    const w = worker((op) => {
      if (op !== failing) return {};
      ac.abort();
      throw new Error('storage error: engine failure');
    });
    await expect(run(w.spawn, source(), { key: KEY, signal: ac.signal })).rejects.toThrow('storage error: engine failure');
    expect(w.terminate).toHaveBeenCalledTimes(1);
  });

  it('keeps the result of a restore that published during the abort', async () => {
    const ac = new AbortController();
    const w = worker((op) => {
      if (op === 'restoreFinish') { ac.abort(); return RESULT; }
      return {};
    });
    await expect(runRestore(w.spawn, source(), { key: KEY, signal: ac.signal })).resolves.toMatchObject({ name: 'restored-x' });
    expect(w.ops).not.toContain('restoreCancel');
  });

  it('rejects with an AbortError when aborted between steps, after the job was cancelled', async () => {
    const ac = new AbortController();
    const w = worker((op) => {
      if (op === 'restorePush') ac.abort();
      // What the real worker answers once the staging files are gone.
      return op === 'restoreCancel' ? { cancelled: true, leftover: null } : {};
    });
    await expect(runRestore(w.spawn, source(), { key: KEY, signal: ac.signal })).rejects.toMatchObject({ name: 'AbortError' });
    expect(w.ops.at(-1)).toBe('restoreCancel');
    expect(w.ops).not.toContain('restoreFinish');
  });
});
