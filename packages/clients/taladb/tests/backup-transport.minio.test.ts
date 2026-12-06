// taladb/backup against a real S3-compatible server (MinIO) and real TDBK
// artifacts from the engine. Opt-in, and skipped unless configured:
//
//   TALADB_MINIO_ENDPOINT=http://127.0.0.1:9000
//   TALADB_MINIO_ACCESS_KEY=…  TALADB_MINIO_SECRET_KEY=…   (local test server only)
//   TALADB_BACKUP_TOOL=…/target/release/examples/backup_memory
//   TALADB_TEST_NODE_FETCH=1   (optional: transfers use taladb/backup/node)
//     (cargo build --release -p taladb --example backup_memory --features backup-internals)
//
// MinIO results say nothing about Amazon S3 or Cloudflare R2.

import { spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { createReadStream, createWriteStream, mkdtempSync, openAsBlob, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import {
  BackupTransportError,
  createBackupObjectKey,
  createPresignedHttpTransport,
  type BackupObject,
  type BackupTransport,
  type PresignedHttpTransportOptions,
} from '../src/backup';
import { createNodeHttpFetch } from '../src/backup/node';
import { presign, type S3Credentials } from './helpers/s3-presign';

const ENDPOINT = process.env.TALADB_MINIO_ENDPOINT;
const TOOL = process.env.TALADB_BACKUP_TOOL;
const creds: S3Credentials | null = ENDPOINT
  ? { endpoint: ENDPOINT, accessKey: process.env.TALADB_MINIO_ACCESS_KEY ?? '', secretKey: process.env.TALADB_MINIO_SECRET_KEY ?? '' }
  : null;
const BUCKET = `taladb-m3-${Date.now().toString(36)}`;
const host = ENDPOINT ? new URL(ENDPOINT).host : '';

/** A minimal application backend: authorises nothing, signs everything. */
function backend(c: S3Credentials, over: Partial<PresignedHttpTransportOptions> & { origin?: string; checksums?: Map<string, string> } = {}) {
  const swap = (url: string) => (over.origin ? url.replace(c.endpoint, over.origin) : url);
  const opts: PresignedHttpTransportOptions = {
    getUploadUrl: async (key) => {
      const sum = over.checksums?.get(key);
      // The backend signs the checksum, so MinIO itself refuses bytes that do not match it.
      const signedHeaders: Record<string, string> = { 'x-amz-meta-format': 'tdbk' };
      if (sum) signedHeaders['x-amz-checksum-sha256'] = Buffer.from(sum, 'hex').toString('base64');
      const p = presign(c, 'PUT', `/${BUCKET}/${key}`, { expires: 120, signedHeaders });
      return { url: swap(p.url), headers: p.headers };
    },
    getDownloadUrl: async (key) => ({ url: swap(presign(c, 'GET', `/${BUCKET}/${key}`, { expires: 120 }).url) }),
    list: async ({ prefix }) => {
      const p = presign(c, 'GET', `/${BUCKET}`, { query: { 'list-type': '2', prefix: prefix ?? '' } });
      const xml = await (await fetch(p.url)).text();
      return [...xml.matchAll(/<Contents>([\s\S]*?)<\/Contents>/g)].map((m) => ({
        key: /<Key>([^<]*)<\/Key>/.exec(m[1])![1],
        size: Number(/<Size>(\d+)<\/Size>/.exec(m[1])![1]),
      }));
    },
    stat: async (key): Promise<BackupObject | null> => {
      const p = presign(c, 'HEAD', `/${BUCKET}/${key}`, { signedHeaders: { 'x-amz-checksum-mode': 'ENABLED' } });
      const r = await fetch(p.url, { method: 'HEAD', headers: p.headers });
      if (r.status === 404) return null;
      if (!r.ok) throw new Error(`stat ${r.status}`);
      const b64 = r.headers.get('x-amz-checksum-sha256');
      return {
        key,
        size: Number(r.headers.get('content-length')),
        ...(b64 ? { sha256: Buffer.from(b64, 'base64').toString('hex') } : {}),
      };
    },
    insecureHttpHosts: [host, ...(over.origin ? [new URL(over.origin).host] : [])],
    retry: { baseDelayMs: 10, maxDelayMs: 100 },
    ...(process.env.TALADB_TEST_NODE_FETCH === '1' ? { fetch: createNodeHttpFetch() } : {}),
  };
  const { origin: _o, checksums: _c, ...rest } = over;
  return createPresignedHttpTransport({ ...opts, ...rest });
}

async function toFile(t: BackupTransport, key: string, dest: string, expectedSize?: number): Promise<void> {
  const d = await t.download(key, { expectedSize });
  // Not Writable.toWeb: its chunk-counting queue can buffer most of the file.
  await pipeline(Readable.fromWeb(d.body as import('node:stream/web').ReadableStream<Uint8Array>), createWriteStream(dest));
}

function fileSha256(p: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const h = createHash('sha256');
    createReadStream(p)
      .on('data', (c) => h.update(c))
      .on('end', () => resolve(h.digest('hex')))
      .on('error', reject);
  });
}

async function rejection(p: Promise<unknown>): Promise<BackupTransportError> {
  try {
    await p;
  } catch (e) {
    return e as BackupTransportError;
  }
  throw new Error('expected a rejection');
}

/** Forwards to MinIO; the first PUT is forwarded and stored, then its response is dropped. */
async function lossyProxy(target: string): Promise<{ origin: string; close(): Promise<void> }> {
  let dropped = false;
  const t = new URL(target);
  const server = http.createServer((req, res) => {
    const up = http.request(
      { host: t.hostname, port: t.port, method: req.method, path: req.url, headers: { ...req.headers, host: t.host } },
      (upRes) => {
        if (req.method === 'PUT' && !dropped) {
          dropped = true;
          upRes.resume();
          upRes.on('end', () => req.socket.destroy());
          return;
        }
        res.writeHead(upRes.statusCode ?? 502, upRes.headers);
        upRes.pipe(res);
      },
    );
    up.on('error', () => res.destroy());
    req.pipe(up);
  });
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  return {
    origin: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    close: () => new Promise<void>((r) => { server.closeAllConnections(); server.close(() => r()); }),
  };
}

describe.skipIf(!creds)('MinIO (S3-compatible, local)', () => {
  const c = creds as S3Credentials;
  let dir: string;

  beforeAll(async () => {
    dir = mkdtempSync(path.join(tmpdir(), 'taladb-m3-minio-'));
    const r = await fetch(presign(c, 'PUT', `/${BUCKET}`).url, { method: 'PUT' });
    expect([200, 409]).toContain(r.status);
  });
  afterAll(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it('round-trips bytes and lists them, with signed headers and a provider-checked checksum', async () => {
    const data = randomBytes(3 * 1024 * 1024 + 17);
    const sum = createHash('sha256').update(data).digest('hex');
    const key = createBackupObjectKey({ prefix: 'u1/' });
    const t = backend(c, { checksums: new Map([[key, sum]]) });
    const r = await t.upload(key, new Blob([data]), { sha256: sum });
    expect(r.outcome).toBe('created');
    const [o] = await t.list({ prefix: 'u1/' });
    expect(o).toEqual({ key, size: data.length });
    const back = Buffer.from(await new Response((await t.download(key, { expectedSize: o.size })).body).arrayBuffer());
    expect(back.equals(data)).toBe(true);
  });

  it('is refused by MinIO when the signed checksum does not match the bytes', async () => {
    const key = createBackupObjectKey();
    const t = backend(c, { checksums: new Map([[key, 'ab'.repeat(32)]]) });
    const e = await rejection(t.upload(key, new Blob([randomBytes(1000)])));
    expect(e.code).toBe('http');
    expect(e.status).toBe(400);
    expect(e.upload).toBe('not-stored');
    expect(await backend(c).list({ prefix: key })).toEqual([]);
  });

  it('keeps an existing object: MinIO honours If-None-Match: *', async () => {
    const key = createBackupObjectKey();
    const first = randomBytes(5000);
    await backend(c).upload(key, new Blob([first]));
    const e = await rejection(backend(c).upload(key, new Blob([randomBytes(6000)])));
    expect([e.code, e.status, e.upload]).toEqual(['already-exists', 412, 'not-stored']);
    const back = Buffer.from(await new Response((await backend(c).download(key)).body).arrayBuffer());
    expect(back.equals(first)).toBe(true);
  });

  it('replaces an expired URL once, and stops when the fresh one is expired too', async () => {
    const key = createBackupObjectKey();
    const old = new Date(Date.now() - 3600_000);
    let n = 0;
    const t = backend(c, {
      getUploadUrl: async (k) => {
        const p = presign(c, 'PUT', `/${BUCKET}/${k}`, { expires: 60, now: n++ === 0 ? old : undefined });
        return { url: p.url };
      },
    });
    const r = await t.upload(key, new Blob([randomBytes(100)]));
    expect([r.attempts, n]).toEqual([2, 2]);
    const always = backend(c, { getDownloadUrl: async (k) => ({ url: presign(c, 'GET', `/${BUCKET}/${k}`, { expires: 60, now: old }).url }) });
    const e = await rejection(always.download(key));
    expect([e.code, e.status, e.attempts]).toEqual(['expired', 403, 2]);
    expect(e.message).not.toMatch(/X-Amz|127\.0\.0\.1/);
  });

  it('does not keep retrying a bad signature', async () => {
    const bad: S3Credentials = { ...c, secretKey: 'wrong-secret' };
    const t = backend(c, { getUploadUrl: async (k) => ({ url: presign(bad, 'PUT', `/${BUCKET}/${k}`).url }), retry: { attempts: 5, baseDelayMs: 1 } });
    const e = await rejection(t.upload(createBackupObjectKey(), new Blob([randomBytes(10)])));
    expect([e.code, e.status, e.attempts, e.upload]).toEqual(['forbidden', 403, 2, 'not-stored']);
  });

  it('confirms an upload whose response was lost, from MinIO size and stored checksum', async () => {
    const proxy = await lossyProxy(c.endpoint);
    try {
      const data = randomBytes(200_000);
      const sum = createHash('sha256').update(data).digest('hex');
      const key = createBackupObjectKey();
      const t = backend(c, { origin: proxy.origin, checksums: new Map([[key, sum]]) });
      const r = await t.upload(key, new Blob([data]), { sha256: sum });
      expect([r.outcome, r.attempts]).toEqual(['reconciled', 2]);
      // Without a checksum to compare, the same situation is reported as unknown.
      const key2 = createBackupObjectKey();
      const proxy2 = await lossyProxy(c.endpoint);
      try {
        const e = await rejection(backend(c, { origin: proxy2.origin }).upload(key2, new Blob([data])));
        expect([e.code, e.upload]).toEqual(['outcome-unknown', 'unknown']);
      } finally {
        await proxy2.close();
      }
    } finally {
      await proxy.close();
    }
  });

  it('streams a file upload and a file download (Node fs.openAsBlob / pipeline)', async () => {
    const src = path.join(dir, 'big.bin');
    const size = 64 * 1024 * 1024 + 5;
    const w = createWriteStream(src);
    for (let left = size; left > 0; left -= 1 << 20) w.write(randomBytes(Math.min(left, 1 << 20)));
    await new Promise((r) => w.end(r));
    const key = createBackupObjectKey();
    await backend(c).upload(key, await openAsBlob(src));
    const dst = path.join(dir, 'big.out');
    await toFile(backend(c), key, dst, size);
    expect(await fileSha256(dst)).toBe(await fileSha256(src));
    // The Node 18 form: a replayable stream source.
    const key2 = createBackupObjectKey();
    await backend(c).upload(key2, { size, stream: () => Readable.toWeb(createReadStream(src)) as ReadableStream<Uint8Array> });
    const [o] = await backend(c).list({ prefix: key2 });
    expect(o.size).toBe(size);
  }, 120_000);

  describe.skipIf(!TOOL)('real TDBK artifacts from the engine', () => {
    const run = (...args: string[]) => {
      const r = spawnSync(TOOL as string, args, { encoding: 'utf8', maxBuffer: 1 << 24 });
      if (r.status !== 0) throw new Error(`backup tool ${args[0]} failed: ${r.stderr}`);
      return r.stdout.trim().split('\n').map((l) => JSON.parse(l));
    };

    it('uploads, downloads byte-identically, verifies and restores documents, vectors and indexes', async () => {
      const db = path.join(dir, 'source.db');
      const artifact = path.join(dir, 'source.tdbk');
      run('build', db, '3000', '64', 'hnsw');
      const [made] = run('sbackup', db, '-', artifact, 'raw');
      const sum = await fileSha256(artifact);
      const key = createBackupObjectKey({ prefix: 'tdbk/' });
      const t = backend(c, { checksums: new Map([[key, sum]]) });
      const up = await t.upload(key, await openAsBlob(artifact), { sha256: sum });
      expect(up.size).toBe(statSync(artifact).size);

      const [listed] = await t.list({ prefix: 'tdbk/' });
      const got = path.join(dir, 'downloaded.tdbk');
      await toFile(t, listed.key, got, listed.size);
      expect(await fileSha256(got)).toBe(sum);
      expect(readFileSync(got).equals(readFileSync(artifact))).toBe(true);

      const [verified] = run('sverify', got, 'raw');
      expect(verified.artifact_bytes).toBe(statSync(artifact).size);
      const restored = path.join(dir, 'restored.db');
      run('srestore', got, restored, '-', 'raw');
      const [same] = run('verify', db, restored, '-', '-');
      expect(same.equal).toBe(true);
      expect(same.entries).toBeGreaterThan(3000);
      expect(made.phase).toBe('sbackup');

      // Transport integrity is not authenticity: one flipped byte arrives
      // "intact" as far as HTTP knows, and verification refuses it.
      const tampered = readFileSync(got);
      tampered[tampered.length - 100] ^= 1;
      const bad = path.join(dir, 'tampered.tdbk');
      writeFileSync(bad, tampered);
      const badKey = createBackupObjectKey({ prefix: 'tdbk-bad/' });
      await backend(c).upload(badKey, await openAsBlob(bad));
      const back = path.join(dir, 'tampered.back.tdbk');
      await toFile(backend(c), badKey, back);
      expect(() => run('sverify', back, 'raw')).toThrow(/failed/);
    }, 300_000);
  });
});
