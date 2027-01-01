// taladb/backup: the presigned HTTP transport against a local object server.
// Local HTTP only; MinIO runs in backup-transport.minio.test.ts when
// configured. Neither is evidence about Amazon S3 or Cloudflare R2.

import { readFileSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import {
  BackupTransportError,
  createBackupObjectKey,
  createPresignedHttpTransport,
  type BackupTransport,
  type PresignedHttpTransportOptions,
  type ReplayableBackupSource,
} from '../src/backup';
import { createNodeHttpFetch } from '../src/backup/node';
import { bytes, collect, sha256, startObjectServer, type ObjectServer } from './helpers/backup-object-server';

/** Every transfer test runs with Node's built-in fetch and with taladb/backup/node's. */
const FETCHES: [string, typeof fetch | undefined][] = [
  ['built-in fetch', undefined],
  ['taladb/backup/node fetch', createNodeHttpFetch()],
];
let currentFetch: typeof fetch | undefined;

const SECRET = 'X-Amz-Signature=deadbeefSECRETSIGNATURE';

let srv: ObjectServer;
beforeEach(async () => {
  srv = await startObjectServer();
});
afterEach(async () => {
  await srv.close();
});

interface Calls {
  upload: number;
  download: number;
  stat: number;
}

function setup(over: Partial<PresignedHttpTransportOptions> = {}): { t: BackupTransport; calls: Calls } {
  const calls: Calls = { upload: 0, download: 0, stat: 0 };
  const opts: PresignedHttpTransportOptions = {
    getUploadUrl: async (key) => {
      calls.upload++;
      return { url: srv.url(`/bucket/${key}`, `?${SECRET}`) };
    },
    getDownloadUrl: async (key) => {
      calls.download++;
      return { url: srv.url(`/bucket/${key}`, `?${SECRET}`) };
    },
    list: async ({ prefix }) =>
      [...srv.objects]
        .map(([p, o]) => ({ key: p.slice('/bucket/'.length), size: o.size, sha256: o.sha256 }))
        .filter((o) => !prefix || o.key.startsWith(prefix)),
    stat: async (key) => {
      calls.stat++;
      const o = srv.objects.get(`/bucket/${key}`);
      return o ? { key, size: o.size, sha256: o.sha256 } : null;
    },
    insecureHttpHosts: [srv.host],
    retry: { baseDelayMs: 1, maxDelayMs: 5 },
    ...(currentFetch ? { fetch: currentFetch } : {}),
    ...over,
  };
  return { t: createPresignedHttpTransport(opts), calls };
}

async function rejection(p: Promise<unknown>): Promise<BackupTransportError> {
  try {
    await p;
  } catch (e) {
    return e as BackupTransportError;
  }
  throw new Error('expected a rejection');
}

/** Nothing in an error may reveal the signed URL. */
function assertRedacted(e: unknown): void {
  const dump = [String(e), (e as Error).message, (e as Error).stack ?? '', JSON.stringify(e), String((e as { cause?: unknown }).cause ?? '')].join('\n');
  expect(dump).not.toContain('SECRETSIGNATURE');
  expect(dump).not.toContain('X-Amz-Signature');
  expect(dump).not.toContain('127.0.0.1');
}

const blob = (b: Uint8Array<ArrayBuffer>) => new Blob([b]);

describe('object keys', () => {
  it('are opaque, unique and carry only the application prefix', () => {
    const a = createBackupObjectKey({ prefix: 'users/u1/' });
    const b = createBackupObjectKey({ prefix: 'users/u1/' });
    expect(a).toMatch(/^users\/u1\/[0-9a-f]{32}\.tdbk$/);
    expect(a).not.toBe(b);
    expect(createBackupObjectKey({ backupId: '00112233445566778899aabbccddeeff' })).toBe('00112233445566778899aabbccddeeff.tdbk');
  });
  it('refuse unsafe prefixes and ids', () => {
    for (const prefix of ['users', '/abs/', 'a/../', 'a b/', 'a//', './']) {
      expect(() => createBackupObjectKey({ prefix })).toThrow(TypeError);
    }
    for (const backupId of ['short', 'has/slash/0123456789', '../../etc/passwd/xx']) {
      expect(() => createBackupObjectKey({ backupId })).toThrow(TypeError);
    }
  });
});

describe.each(FETCHES)('%s', (_name, impl) => {
  beforeEach(() => {
    currentFetch = impl;
  });

  describe('upload and download', () => {
    it('round-trips bytes exactly and lists the object', async () => {
      const { t } = setup();
      const data = bytes(300_000, 7);
      const key = createBackupObjectKey({ prefix: 'u1/' });
      const r = await t.upload(key, blob(data));
      expect(r).toEqual({ key, size: data.length, attempts: 1, outcome: 'created' });
      const listed = await t.list({ prefix: 'u1/' });
      expect(listed).toEqual([{ key, size: data.length, sha256: sha256(data) }]);
      const d = await t.download(key, { expectedSize: listed[0].size });
      expect(d.size).toBe(data.length);
      expect(sha256(await collect(d.body))).toBe(sha256(data));
    });

    it('uploads a replayable stream source with an exact Content-Length, not chunked', async () => {
      const { t } = setup();
      const data = bytes(200_000, 3);
      await t.upload('k.tdbk', streamSource(data));
      const put = srv.seen.find((s) => s.method === 'PUT')!;
      expect(put.headers['content-length']).toBe(String(data.length));
      expect(put.headers['transfer-encoding']).toBeUndefined();
      expect(srv.objects.get('/bucket/k.tdbk')!.sha256).toBe(sha256(data));
    });

    it('sends If-None-Match: * by default, and only the headers the backend returned', async () => {
      const signed = { 'x-amz-meta-kind': 'tdbk', 'x-amz-checksum-sha256': 'abc=', 'Content-Type': 'application/octet-stream' };
      srv.requireHeaders.set('/bucket/s.tdbk', { 'x-amz-meta-kind': 'tdbk', 'x-amz-checksum-sha256': 'abc=', 'content-type': 'application/octet-stream' });
      const { t } = setup({ getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, `?${SECRET}`), headers: signed }) });
      await t.upload('s.tdbk', blob(bytes(10)));
      const h = srv.seen[0].headers;
      expect(h['if-none-match']).toBe('*');
      expect(h['x-amz-meta-kind']).toBe('tdbk');
      expect(h['content-type']).toBe('application/octet-stream');
      expect(h.cookie).toBeUndefined();
      expect(h.authorization).toBeUndefined();
      expect(h.referer).toBeUndefined();
    });

    it("sends no Content-Type from a Blob's own MIME type", async () => {
      const { t } = setup();
      await t.upload('typed.tdbk', new Blob([bytes(10)], { type: 'application/octet-stream' }));
      expect(srv.seen[0].headers['content-type']).toBeUndefined();
      expect(srv.objects.get('/bucket/typed.tdbk')!.size).toBe(10);
    });

    it('accepts a backend that sends If-None-Match: * itself', async () => {
      const { t } = setup({ getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, `?${SECRET}`), headers: { 'if-none-match': '*' } }) });
      await t.upload('c.tdbk', blob(bytes(10)));
      expect(srv.seen[0].headers['if-none-match']).toBe('*');
    });

    it('refuses a backend precondition that would allow overwriting, before sending (M4-A §4)', async () => {
      for (const headers of [{ 'If-None-Match': '"etag"' }, { 'If-Match': '"etag"' }, { 'if-match': '*' }]) {
        srv.seen.length = 0;
        const { t } = setup({ getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, `?${SECRET}`), headers }) });
        const e = await rejection(t.upload('p.tdbk', blob(bytes(10))));
        expect([e.code, e.upload]).toEqual(['invalid-response', 'not-stored']);
        expect(srv.seen).toHaveLength(0);
        assertRedacted(e);
      }
    });

    it('passes backend preconditions through only when conditional create is off', async () => {
      const { t } = setup({ conditionalCreate: false, getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, `?${SECRET}`), headers: { 'If-Match': '"etag"' } }) });
      await t.upload('q.tdbk', blob(bytes(10)));
      expect(srv.seen[0].headers['if-match']).toBe('"etag"');
      expect(srv.seen[0].headers['if-none-match']).toBeUndefined();
    });

    it('can leave out If-None-Match for providers that reject it', async () => {
      const { t } = setup({ conditionalCreate: false });
      await t.upload('n.tdbk', blob(bytes(10)));
      expect(srv.seen[0].headers['if-none-match']).toBeUndefined();
    });

    it('refuses headers it must never send, before any request', async () => {
      const refused: Record<string, string>[] = [{ Cookie: 'a=b' }, { 'Proxy-Authorization': 'x' }, { Host: 'evil' }, { 'Content-Length': '1' }];
      for (const bad of refused) {
        const { t } = setup({ getUploadUrl: async () => ({ url: srv.url('/bucket/x'), headers: bad }) });
        const e = await rejection(t.upload('x', blob(bytes(10))));
        expect(e.code).toBe('invalid-response');
      }
      expect(srv.seen).toHaveLength(0);
    });

    it('handles concurrent uploads independently', async () => {
      const { t } = setup();
      const items = Array.from({ length: 12 }, (_, i) => ({ key: createBackupObjectKey(), data: bytes(50_000 + i * 997, i + 1) }));
      const results = await Promise.all(items.map((x) => t.upload(x.key, blob(x.data))));
      expect(results.every((r) => r.outcome === 'created')).toBe(true);
      for (const x of items) expect(srv.objects.get(`/bucket/${x.key}`)!.sha256).toBe(sha256(x.data));
      const back = await Promise.all(items.map(async (x) => sha256(await collect((await t.download(x.key)).body))));
      expect(back).toEqual(items.map((x) => sha256(x.data)));
    });
  });

  describe('inputs', () => {
    it('refuses non-replayable or whole-buffer sources without sending anything', async () => {
      const { t } = setup();
      const once = new ReadableStream<Uint8Array>({ start: (c) => c.close() });
      for (const src of [once, '/data/backup.tdbk', bytes(10), bytes(10).buffer, { size: 10 }, null]) {
        await expect(t.upload('x', src as never)).rejects.toThrow(TypeError);
      }
      expect(srv.seen).toHaveLength(0);
    });

    it('reports a stream that disagrees with its stated size, without retrying', async () => {
      const { t, calls } = setup();
      const src: ReplayableBackupSource = { size: 5000, stream: () => streamSource(bytes(1000)).stream() as ReadableStream<Uint8Array> };
      await expect(t.upload('x', src)).rejects.toThrow(/exactly source.size/);
      expect(calls.upload).toBe(1);
      expect(srv.objects.size).toBe(0);
    });

    it('never lets an over-long source complete a request (review finding 2)', async () => {
      // The first chunk is exactly `size`: without holding it back the server
      // would hold a complete (truncated) body before the overflow is seen.
      const src: ReplayableBackupSource = {
        size: 10,
        stream: () => {
          let step = 0;
          return new ReadableStream<Uint8Array>(
            {
              // The overflow arrives late: time enough for an unguarded client
              // to finish the request and for the server to store it.
              async pull(c) {
                step++;
                if (step === 1) c.enqueue(bytes(10));
                else if (step === 2) {
                  await new Promise((r) => setTimeout(r, 200));
                  c.enqueue(bytes(5));
                } else c.close();
              },
            },
            { highWaterMark: 0 },
          );
        },
      };
      await expect(setup().t.upload('x', src)).rejects.toThrow(/exactly source.size/);
      expect(srv.objects.size).toBe(0);
    });

    it('releases streams that a failed attempt never sent (review finding 4)', async () => {
      const closed = await startObjectServer();
      const host = closed.host;
      await closed.close();
      let opened = 0;
      let cancelled = 0;
      // Like a file: read lazily, chunk by chunk, so it stays open until read
      // to the end or cancelled.
      const size = 1024 * 1024;
      const src: ReplayableBackupSource = {
        size,
        stream: () => {
          opened++;
          let left = size;
          return new ReadableStream<Uint8Array>(
            {
              pull: (c) => {
                if (left <= 0) return c.close();
                c.enqueue(new Uint8Array(64 * 1024));
                left -= 64 * 1024;
              },
              cancel: () => {
                cancelled++;
              },
            },
            { highWaterMark: 0 },
          );
        },
      };
      const { t } = setup({ getUploadUrl: async () => ({ url: `http://${host}/x?${SECRET}` }), insecureHttpHosts: [host] });
      await expect(t.upload('x', src)).rejects.toBeInstanceOf(BackupTransportError);
      expect(opened).toBe(3);
      expect(cancelled).toBe(3);
    });

    it('refuses header values fetch would reject, without sending (review finding 5)', async () => {
      const { t } = setup({ getUploadUrl: async () => ({ url: srv.url('/bucket/x'), headers: { 'x-amz-meta-a': 'ok\r\nInjected: 1' } }) });
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect([e.code, e.upload, e.attempts]).toEqual(['invalid-response', 'not-stored', 0]);
      expect(srv.seen).toHaveLength(0);
    });

    it('enforces the upload size limit before sending', async () => {
      const { t } = setup({ maxUploadBytes: 100 });
      const e = await rejection(t.upload('x', blob(bytes(101))));
      expect([e.code, e.upload]).toEqual(['too-large', 'not-stored']);
      expect(srv.seen).toHaveLength(0);
    });
  });

  describe('URL safety', () => {
    it('requires HTTPS unless the host is explicitly allowed', async () => {
      const { t } = setup({ insecureHttpHosts: [] });
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect(e.code).toBe('insecure-url');
      assertRedacted(e);
      expect(srv.seen).toHaveLength(0);
    });

    it('refuses URLs with embedded credentials', async () => {
      const { t } = setup({ getUploadUrl: async () => ({ url: `http://user:pw@${srv.host}/bucket/x?${SECRET}` }) });
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect(e.code).toBe('invalid-url');
      assertRedacted(e);
    });

    it('does not follow redirects', async () => {
      const other = await startObjectServer();
      try {
        srv.faults.push({ kind: 'redirect', location: other.url('/steal', `?${SECRET}`) });
        const { t } = setup();
        const e = await rejection(t.upload('x', blob(bytes(10))));
        expect([e.code, e.status, e.upload]).toEqual(['redirect', 307, 'not-stored']);
        srv.faults.push({ kind: 'redirect', location: other.url('/steal'), status: 302 });
        srv.objects.set('/bucket/y', { bytes: Buffer.from('abc'), size: 3, sha256: '' });
        const d = await rejection(t.download('y'));
        expect(d.code).toBe('redirect');
        expect(other.seen).toHaveLength(0);
        assertRedacted(e);
        assertRedacted(d);
      } finally {
        await other.close();
      }
    });

    it('keeps URLs out of every error, including network failures', async () => {
      const closed = await startObjectServer();
      const host = closed.host;
      await closed.close(); // nothing listens on this port now
      const { t } = setup({ getUploadUrl: async () => ({ url: `http://${host}/bucket/x?${SECRET}` }), insecureHttpHosts: [host] });
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect(e.code).toBe('network');
      expect(e.upload).toBe('not-stored'); // connection refused: nothing was sent
      expect(e.message).toMatch(/ECONNREFUSED/);
      assertRedacted(e);
    });
  });

  describe('retries', () => {
    it('retries 5xx with a fresh URL each time, then succeeds', async () => {
      srv.faults.push({ kind: 'status', status: 503 }, { kind: 'status', status: 503 });
      const { t, calls } = setup();
      const data = bytes(1000);
      const r = await t.upload('x', blob(data));
      expect([r.attempts, r.outcome, calls.upload]).toEqual([3, 'created', 3]);
      expect(srv.objects.get('/bucket/x')!.sha256).toBe(sha256(data));
    });

    it('stops after the configured attempts', async () => {
      srv.faults.push(...[1, 2, 3, 4].map(() => ({ kind: 'status' as const, status: 503 })));
      const { t } = setup();
      const e = await rejection(t.upload('x', blob(bytes(10))));
      // A 503 can come from a proxy after the store kept the object (M4-A §4).
      expect([e.code, e.status, e.attempts, e.upload]).toEqual(['http', 503, 3, 'unknown']);
      expect(srv.seen).toHaveLength(3);
    });

    it('stops after the configured attempts of a definite refusal, reporting nothing stored', async () => {
      srv.faults.push(...[1, 2, 3, 4].map(() => ({ kind: 'status' as const, status: 429 })));
      const { t } = setup();
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect([e.code, e.status, e.attempts, e.upload]).toEqual(['http', 429, 3, 'not-stored']);
    });

    it('marks the outcome unknown after a 500, which may follow a stored write', async () => {
      srv.faults.push(...[1, 2, 3].map(() => ({ kind: 'status' as const, status: 500 })));
      const { t } = setup();
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect([e.code, e.upload]).toEqual(['http', 'unknown']);
    });

    it('does not retry permanent client errors', async () => {
      srv.faults.push({ kind: 'status', status: 400 });
      const { t } = setup();
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect([e.code, e.status, e.attempts]).toEqual(['http', 400, 1]);
      expect(srv.seen).toHaveLength(1);
    });

    it('retries a download after a 5xx', async () => {
      const data = bytes(5000);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      srv.faults.push({ kind: 'status', status: 502 });
      const { t } = setup();
      const d = await t.download('x');
      expect(d.attempts).toBe(2);
      expect(sha256(await collect(d.body))).toBe(sha256(data));
    });

    it('honours Retry-After up to the configured maximum', async () => {
      srv.faults.push({ kind: 'status', status: 429, headers: { 'Retry-After': '1' } });
      const { t } = setup({ retry: { baseDelayMs: 1, maxDelayMs: 200 } });
      const start = Date.now();
      await t.upload('x', blob(bytes(10)));
      const took = Date.now() - start;
      expect(took).toBeGreaterThanOrEqual(190);
      expect(took).toBeLessThan(1000);
    });
  });

  describe('authorization', () => {
    it('gets one fresh URL after an expired one, then succeeds', async () => {
      let n = 0;
      const { t } = setup({
        getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, n++ === 0 ? `?expired=1&${SECRET}` : `?${SECRET}`) }),
      });
      const r = await t.upload('x', blob(bytes(10)));
      expect([r.attempts, n]).toEqual([2, 2]);
    });

    it('reports expiry when the fresh URL is expired too, without retrying further', async () => {
      const { t } = setup({ getUploadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, `?expired=1&${SECRET}`) }), retry: { attempts: 5, baseDelayMs: 1 } });
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect([e.code, e.status, e.attempts, e.upload]).toEqual(['expired', 403, 2, 'not-stored']);
      assertRedacted(e);
    });

    it('does not keep retrying permission errors', async () => {
      const { t } = setup({ getDownloadUrl: async (key) => ({ url: srv.url(`/bucket/${key}`, `?deny=1&${SECRET}`) }), retry: { attempts: 5, baseDelayMs: 1 } });
      const e = await rejection(t.download('x'));
      expect([e.code, e.attempts]).toEqual(['forbidden', 2]);
      srv.faults.push({ kind: 'status', status: 401 }, { kind: 'status', status: 401 });
      const u = await rejection(setup({ retry: { attempts: 5, baseDelayMs: 1 } }).t.upload('y', blob(bytes(10))));
      expect([u.code, u.attempts]).toEqual(['unauthorized', 2]);
    });

    it('passes the application backend errors through untouched', async () => {
      const boom = new Error('backend says no');
      const { t } = setup({ getUploadUrl: async () => Promise.reject(boom) });
      await expect(t.upload('x', blob(bytes(10)))).rejects.toBe(boom);
    });
  });

  describe('existing objects', () => {
    it('never overwrites an existing object', async () => {
      const original = bytes(4000, 11);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(original), size: original.length, sha256: sha256(original) });
      const { t } = setup();
      const e = await rejection(t.upload('x', blob(bytes(4000, 12))));
      expect([e.code, e.status, e.upload]).toEqual(['already-exists', 412, 'not-stored']);
      expect(srv.objects.get('/bucket/x')!.sha256).toBe(sha256(original));
    });

    it('leaves other backups alone when an upload fails', async () => {
      const keep = bytes(3000, 5);
      srv.objects.set('/bucket/old', { bytes: Buffer.from(keep), size: keep.length, sha256: sha256(keep) });
      srv.faults.push({ kind: 'drop-upload-after', bytes: 1 }, { kind: 'status', status: 503 }, { kind: 'status', status: 503 });
      const { t } = setup();
      await expect(t.upload('new', blob(bytes(100_000)))).rejects.toBeInstanceOf(BackupTransportError);
      expect([...srv.objects.keys()]).toEqual(['/bucket/old']);
      expect(srv.objects.get('/bucket/old')!.sha256).toBe(sha256(keep));
    });
  });

  describe('interrupted transfers', () => {
    it('retries an upload whose connection dropped mid-body, and stores it whole', async () => {
      const data = bytes(2_000_000, 9);
      srv.faults.push({ kind: 'drop-upload-after', bytes: 300_000 });
      const { t } = setup();
      const r = await t.upload('x', streamSource(data));
      expect(r.attempts).toBe(2);
      expect(srv.objects.get('/bucket/x')!.sha256).toBe(sha256(data));
    });

    it('reports a download that drops mid-body as a network error, and a new download succeeds', async () => {
      const data = bytes(1_000_000, 4);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      srv.faults.push({ kind: 'drop-download-after', bytes: 100_000 });
      const { t } = setup();
      const d = await t.download('x');
      const e = await rejection(collect(d.body));
      expect(e).toBeInstanceOf(BackupTransportError);
      expect(e.code).toBe('network');
      assertRedacted(e);
      expect(sha256(await collect((await t.download('x')).body))).toBe(sha256(data));
    });

    it('detects a body that ends early', async () => {
      const data = bytes(10_000);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      srv.faults.push({ kind: 'chunked-body', bytes: 6000 });
      const { t } = setup();
      const d = await t.download('x', { expectedSize: data.length });
      const e = await rejection(collect(d.body));
      expect(e.code).toBe('truncated');
    });

    it('detects a body that runs past its declared size', async () => {
      const data = bytes(10_000);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      srv.faults.push({ kind: 'chunked-body', bytes: 12_000 });
      const { t } = setup();
      const d = await t.download('x', { expectedSize: data.length });
      expect((await rejection(collect(d.body))).code).toBe('oversized');
    });

    it('refuses a declared size that disagrees with the trusted one, before streaming', async () => {
      const data = bytes(10_000);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      const { t } = setup();
      expect((await rejection(t.download('x', { expectedSize: 20_000 }))).code).toBe('truncated');
      expect((await rejection(t.download('x', { expectedSize: 5_000 }))).code).toBe('oversized');
    });

    it('enforces the download limit, by header and while streaming', async () => {
      const data = bytes(10_000);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      const { t } = setup({ maxDownloadBytes: 4096 });
      expect((await rejection(t.download('x'))).code).toBe('too-large');
      srv.faults.push({ kind: 'chunked-body', bytes: 10_000 });
      const d = await t.download('x');
      expect((await rejection(collect(d.body))).code).toBe('too-large');
    });

    it('reports a missing object', async () => {
      const { t } = setup();
      const e = await rejection(t.download('absent'));
      expect([e.code, e.status, e.attempts]).toEqual(['not-found', 404, 1]);
    });
  });

  describe('ambiguous uploads', () => {
    it('confirms an upload whose response was lost, using the backend size and SHA-256', async () => {
      const data = bytes(50_000, 21);
      srv.faults.push({ kind: 'store-then-drop' });
      const { t, calls } = setup();
      const r = await t.upload('x', blob(data), { sha256: sha256(data) });
      expect([r.outcome, r.attempts, calls.stat]).toEqual(['reconciled', 2, 1]);
    });

    it('never takes a 503 after a stored write as proof that nothing was stored (M4-A §4)', async () => {
      const data = bytes(5000, 24);
      // The store keeps the object, then a proxy answers 503; the retry finds
      // the key taken (412). That object is this upload, not someone else's.
      srv.faults.push({ kind: 'store-then-status', status: 503 });
      const confirmed = await setup().t.upload('x', blob(data), { sha256: sha256(data) });
      expect([confirmed.outcome, confirmed.attempts]).toEqual(['reconciled', 2]);

      srv.objects.clear();
      srv.faults.push({ kind: 'store-then-status', status: 503 });
      const e = await rejection(setup({ stat: undefined }).t.upload('x', blob(data)));
      expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
      expect(srv.objects.get('/bucket/x')!.sha256).toBe(sha256(data));
    });

    it('confirms after a 500 that followed a stored write', async () => {
      const data = bytes(5000, 22);
      srv.faults.push({ kind: 'store-then-status', status: 500 });
      const { t } = setup();
      expect((await t.upload('x', blob(data), { sha256: sha256(data) })).outcome).toBe('reconciled');
    });

    it('reports an unknown outcome when it cannot confirm (no stat, no hash, or size only)', async () => {
      const data = bytes(5000, 23);
      for (const over of [{ stat: undefined }, {}]) {
        srv.objects.clear();
        srv.faults.push({ kind: 'store-then-drop' });
        const e = await rejection(setup(over).t.upload('x', blob(data)));
        expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
      }
      srv.objects.clear();
      srv.faults.push({ kind: 'store-then-drop' });
      const sizeOnly = setup({ stat: async (key) => ({ key, size: data.length }) });
      const e = await rejection(sizeOnly.t.upload('x', blob(data), { sha256: sha256(data) }));
      expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
    });

    it('keeps the outcome unknown when a retry fails before sending (review finding 1)', async () => {
      const fresh = () => ({ url: srv.url('/bucket/x', `?${SECRET}`) });
      const second: [string, PresignedHttpTransportOptions['getUploadUrl']][] = [
        ['insecure URL', async (_k, c) => (c.attempt === 1 ? fresh() : { url: `http://elsewhere.invalid/x?${SECRET}` })],
        ['refused header', async (_k, c) => (c.attempt === 1 ? fresh() : { ...fresh(), headers: { Cookie: 'a=b' } })],
        ['backend throws', async (_k, c) => (c.attempt === 1 ? fresh() : Promise.reject(new Error('backend down')))],
      ];
      for (const [name, getUploadUrl] of second) {
        srv.objects.clear();
        srv.faults.push({ kind: 'store-then-status', status: 500 });
        const e = await rejection(setup({ getUploadUrl }).t.upload('x', blob(bytes(100))));
        expect([name, e.code, e.upload, e.attempts]).toEqual([name, 'outcome-unknown', 'unknown', 1]);
        assertRedacted(e);
      }
      srv.objects.clear();
      srv.faults.push({ kind: 'store-then-status', status: 500 });
      let opens = 0;
      const flaky: ReplayableBackupSource = {
        size: 100,
        stream: () => {
          if (++opens === 2) throw new Error('disk gone');
          return streamSource(bytes(100)).stream() as ReadableStream<Uint8Array>;
        },
      };
      const e = await rejection(setup().t.upload('x', flaky));
      expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
      expect(e.message).toMatch(/artifact source failed \(Error\)/);
      expect((e as { cause?: unknown }).cause).toBeUndefined();
    });

    it('never nests an application callback error, which may quote a presigned URL (M4-A §4)', async () => {
      const leaky = new Error(`backend failed for https://bucket.example/x?${SECRET}`);
      const getUploadUrl: PresignedHttpTransportOptions['getUploadUrl'] = async (_k, c) =>
        c.attempt === 1 ? { url: srv.url('/bucket/x', `?${SECRET}`) } : Promise.reject(leaky);
      srv.faults.push({ kind: 'store-then-status', status: 500 });
      const e = await rejection(setup({ getUploadUrl }).t.upload('x', blob(bytes(100))));
      expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
      expect(e.message).toMatch(/getUploadUrl callback failed \(Error\)/);
      assertRedacted(e);
      // Nothing to wrap on a first attempt: the application's own error is
      // passed through unchanged (it is the application's to log).
      const first = setup({ getUploadUrl: async () => Promise.reject(leaky) });
      await expect(first.t.upload('y', blob(bytes(10)))).rejects.toBe(leaky);
    });

    it('fills in upload and attempts on a first-attempt validation error', async () => {
      const { t } = setup({ getUploadUrl: async () => ({ url: `http://elsewhere.invalid/x?${SECRET}` }) });
      const e = await rejection(t.upload('x', blob(bytes(10))));
      expect([e.code, e.upload, e.attempts]).toEqual(['insecure-url', 'not-stored', 0]);
    });

    it('does not trust a stat answer for another key', async () => {
      const data = bytes(5000, 31);
      srv.faults.push({ kind: 'store-then-drop' });
      const { t } = setup({ stat: async () => ({ key: 'other', size: data.length, sha256: sha256(data) }) });
      const e = await rejection(t.upload('x', blob(data), { sha256: sha256(data) }));
      expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
    });

    it('does not mistake a different object for its own', async () => {
      const data = bytes(5000, 24);
      srv.faults.push({ kind: 'drop-upload-after', bytes: 1 });
      const { t } = setup({
        // The connection drops; meanwhile someone else stores a different object at the key.
        getUploadUrl: async (key, ctx) => {
          if (ctx.attempt === 2) srv.objects.set(`/bucket/${key}`, { bytes: Buffer.from('other'), size: 5, sha256: sha256(Buffer.from('other')) });
          return { url: srv.url(`/bucket/${key}`, `?${SECRET}`) };
        },
      });
      const e = await rejection(t.upload('x', blob(data), { sha256: sha256(data) }));
      expect([e.code, e.upload]).toEqual(['already-exists', 'not-stored']);
      expect(srv.objects.get('/bucket/x')!.size).toBe(5);
    });
  });

  describe('cancellation', () => {
    it('aborts an upload in flight and reports the outcome as unknown', async () => {
      const ac = new AbortController();
      const { t } = setup();
      const src = slowSource(4_000_000, 64 * 1024, 5);
      setTimeout(() => ac.abort(new Error('user cancelled')), 60);
      const e = await rejection(t.upload('x', src, { signal: ac.signal }));
      expect([e.code, e.upload]).toEqual(['aborted', 'unknown']);
      expect((e as { cause?: Error }).cause?.message).toBe('user cancelled');
      expect(srv.objects.size).toBe(0);
    });

    it('aborts during a retry delay promptly', async () => {
      // 429: refused before processing, so nothing can have been stored. After
      // a 503 the same abort reports 'unknown' (a proxy may answer 503 after
      // the store kept the object).
      for (const [status, upload] of [[429, 'not-stored'], [503, 'unknown']] as const) {
        srv.seen.length = 0;
        srv.faults.push({ kind: 'status', status, headers: { 'Retry-After': '30' } });
        const ac = new AbortController();
        const { t } = setup({ retry: { baseDelayMs: 1, maxDelayMs: 30_000 } });
        const start = Date.now();
        setTimeout(() => ac.abort(), 50);
        const e = await rejection(t.upload('x', blob(bytes(10)), { signal: ac.signal }));
        expect([status, e.code, e.upload]).toEqual([status, 'aborted', upload]);
        expect(Date.now() - start).toBeLessThan(2000);
        expect(srv.seen).toHaveLength(1);
      }
    });

    it('aborts a download mid-body', async () => {
      const data = bytes(3_000_000, 2);
      srv.objects.set('/bucket/x', { bytes: Buffer.from(data), size: data.length, sha256: sha256(data) });
      const ac = new AbortController();
      const { t } = setup();
      const d = await t.download('x', { signal: ac.signal });
      const r = d.body.getReader();
      await r.read();
      ac.abort();
      const e = await rejection((async () => { for (;;) if ((await r.read()).done) return; })());
      expect(e.code).toBe('aborted');
    });

    it('settles promptly on abort even when a callback ignores the signal (review finding 3)', async () => {
      const slow = () => new Promise<never>(() => {});
      const ac = new AbortController();
      setTimeout(() => ac.abort(), 30);
      const start = Date.now();
      const e = await rejection(setup({ getUploadUrl: slow }).t.upload('x', blob(bytes(10)), { signal: ac.signal }));
      expect([e.code, e.upload]).toEqual(['aborted', 'not-stored']);
      const ac2 = new AbortController();
      setTimeout(() => ac2.abort(), 30);
      expect((await rejection(setup({ list: slow }).t.list({ signal: ac2.signal }))).code).toBe('aborted');
      expect(Date.now() - start).toBeLessThan(1000);
    });

    it('refuses to start when already aborted, and during the URL callback', async () => {
      const { t, calls } = setup();
      const e = await rejection(t.upload('x', blob(bytes(10)), { signal: AbortSignal.abort() }));
      expect([e.code, calls.upload]).toEqual(['aborted', 0]);
      const ac = new AbortController();
      const slow = setup({
        getDownloadUrl: (_key, ctx) =>
          new Promise((_, reject) => ctx.signal?.addEventListener('abort', () => reject(new DOMException('x', 'AbortError')))),
      });
      setTimeout(() => ac.abort(), 20);
      expect((await rejection(slow.t.download('x', { signal: ac.signal }))).code).toBe('aborted');
      expect((await rejection(t.list({ signal: AbortSignal.abort() }))).code).toBe('aborted');
    });
  });

  describe('listing', () => {
    it('validates what the backend returns', async () => {
      const bad = setup({ list: async () => [{ key: 1 }] as never });
      expect((await rejection(bad.t.list())).code).toBe('invalid-response');
      const notArray = setup({ list: async () => ({}) as never });
      expect((await rejection(notArray.t.list())).code).toBe('invalid-response');
    });
  });
});

describe('module boundary', () => {
  it('imports nothing outside src/backup (no engine, no Node built-ins), except the Node-only entry', () => {
    const dir = path.join(__dirname, '../src/backup');
    const files = readdirSync(dir);
    expect(files.sort()).toEqual(['index.ts', 'node.ts', 'presigned-http.ts', 'transport.ts']);
    for (const f of files) {
      const src = readFileSync(path.join(dir, f), 'utf8');
      const allowed = f === 'node.ts' ? /^node:(http|https|stream)$/ : /^\.\/(transport|presigned-http)$/;
      for (const m of src.matchAll(/(?:^|\n)\s*(?:import|export)[^'"]*?from\s+['"]([^'"]+)['"]/g)) {
        expect(m[1], `${f} imports ${m[1]}`).toMatch(allowed);
      }
      expect(src).not.toMatch(/\brequire\(|[^.]import\(['"](?!node:stream\/web)/);
    }
  });

  it('never logs', () => {
    const dir = path.join(__dirname, '../src/backup');
    for (const f of readdirSync(dir)) expect(readFileSync(path.join(dir, f), 'utf8')).not.toMatch(/console\./);
  });
});

// ---------------------------------------------------------------------------

function streamSource(data: Uint8Array, chunk = 64 * 1024): ReplayableBackupSource {
  return {
    size: data.length,
    stream: () => {
      let o = 0;
      return new ReadableStream<Uint8Array>({
        pull(c) {
          if (o >= data.length) return c.close();
          c.enqueue(data.slice(o, o + chunk));
          o += chunk;
        },
      });
    },
  };
}

function slowSource(size: number, chunk: number, delayMs: number): ReplayableBackupSource {
  return {
    size,
    stream: () => {
      let o = 0;
      return new ReadableStream<Uint8Array>({
        async pull(c) {
          if (o >= size) return c.close();
          await new Promise((r) => setTimeout(r, delayMs));
          const n = Math.min(chunk, size - o);
          c.enqueue(new Uint8Array(n));
          o += n;
        },
      });
    },
  };
}
