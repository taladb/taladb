// What a browser backup or restore reports when it is aborted, against a fake
// worker port. The worker itself is tested in a browser (e2e phase 10).
import { expect, it, vi } from 'vitest';
import { runBackup, runRestore, type ToolPort } from '../src/browser-backup';

const KEY = new Uint8Array(32).fill(7);

/** Aborts after the first step (or chunk), then answers the cancel with `cancel`. */
function port(controller: AbortController, cancel: () => Promise<unknown>) {
  const send = vi.fn(async (op: string) => {
    if (op.endsWith('Begin')) return { jobId: 'job' };
    if (op.endsWith('Cancel')) return cancel();
    controller.abort();
    return { state: 'pending', artifactBytes: 1 };
  });
  return { send } as unknown as ToolPort & { send: typeof send };
}

const jobs: Array<[string, (c: AbortController, p: ToolPort) => Promise<unknown>]> = [
  ['backup', (c, p) => runBackup(p, { key: KEY, signal: c.signal })],
  ['restore', (c, p) => runRestore(() => ({ port: p, terminate() {} }), new Blob([new Uint8Array(3)]), { key: KEY, signal: c.signal })],
];

for (const [name, run] of jobs) {
  const failure = async (cancel: () => Promise<unknown>) => {
    const c = new AbortController();
    const p = port(c, cancel);
    const e = await run(c, p).then(() => { throw new Error('not rejected'); }, (e: Error) => e);
    expect(p.send.mock.calls.filter(([op]) => op === `${name}Cancel`)).toHaveLength(1);
    return e;
  };

  it(`an aborted ${name} is an AbortError once the worker says nothing is left`, async () => {
    expect((await failure(async () => ({ cancelled: true, leftover: null }))).name).toBe('AbortError');
  });

  it(`an aborted ${name} names what the worker could not remove`, async () => {
    const e = await failure(async () => ({ cancelled: true, leftover: 'could not remove its temporary files (x)' }));
    expect(e.name).toBe('Error');
    expect(e.message).toContain('could not remove its temporary files (x)');
  });

  it(`an aborted ${name} is not a clean cancellation when nobody confirms it`, async () => {
    // The worker is gone, or another tab owns the storage and does not know the job.
    for (const cancel of [async () => { throw new Error('taladb worker closed'); }, async () => ({ cancelled: false, leftover: null })]) {
      const e = await failure(cancel);
      expect(e.name).toBe('Error');
      expect(e.message).toContain('they may remain');
    }
  });
}

it('a restore the worker refused keeps its own error when the job has already ended', async () => {
  const refused = new Error('backup authentication failed: wrong key or damaged');
  const send = async (op: string) => {
    if (op === 'restoreBegin') return { jobId: 'job' };
    // The real worker's answer for a job that its failed push has ended.
    if (op === 'restoreCancel') return { cancelled: false, leftover: null };
    throw refused;
  };
  await expect(runRestore(() => ({ port: { send } as unknown as ToolPort, terminate() {} }), new Blob([new Uint8Array(3)]), { key: KEY })).rejects.toBe(refused);
});

it('a closing database ends its backup and cancels it in the worker', async () => {
  let closing = false;
  const send = vi.fn(async (op: string) => {
    if (op === 'backupBegin') return { jobId: 'job' };
    if (op === 'backupCancel') return { cancelled: true, leftover: null };
    closing = true;
    return { state: 'pending', artifactBytes: 1 };
  });
  await expect(runBackup({ send } as unknown as ToolPort, { key: KEY }, () => closing)).rejects.toThrow('database closed');
  expect(send.mock.calls.map(([op]) => op)).toEqual(['backupBegin', 'backupStep', 'backupCancel']);
});

it('a closing database starts no backup', async () => {
  const send = vi.fn();
  await expect(runBackup({ send } as unknown as ToolPort, { key: KEY }, () => true)).rejects.toThrow('database closed');
  expect(send).not.toHaveBeenCalled();
});

it('any backup failure says that files may remain when the worker does not answer', async () => {
  const send = async (op: string) => {
    if (op === 'backupBegin') return { jobId: 'job' };
    throw new Error('taladb worker closed');
  };
  await expect(runBackup({ send } as unknown as ToolPort, { key: KEY })).rejects.toThrow(/^taladb worker closed, but .*they may remain$/);
});
