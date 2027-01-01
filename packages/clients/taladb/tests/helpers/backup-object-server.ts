// A local, S3-like object store for the backup transport tests. Not S3: it
// models only what the transport relies on (single PUT, If-None-Match: *,
// GET with Content-Length, an expiry error body) and lets a test script
// faults per request.

import { createHash } from 'node:crypto';
import http from 'node:http';
import type { AddressInfo } from 'node:net';

export interface StoredObject {
  bytes: Buffer | null; // null when the test asked to hash only (large transfers)
  size: number;
  sha256: string;
}

export interface SeenRequest {
  method: string;
  path: string;
  query: string;
  headers: http.IncomingHttpHeaders;
}

/**
 * What to do with one request, in order of arrival. Anything not scripted is
 * served normally.
 */
export type Fault =
  | { kind: 'status'; status: number; headers?: Record<string, string>; body?: string }
  /** Read the whole upload and store it, then drop the connection without answering (lost response). */
  | { kind: 'store-then-drop' }
  /** Store the upload, then answer with this status (for example 500 after the object landed). */
  | { kind: 'store-then-status'; status: number }
  /** Drop the connection after receiving this many upload bytes; nothing is stored. */
  | { kind: 'drop-upload-after'; bytes: number }
  /** Declare the full length, send this many bytes, then drop the connection. */
  | { kind: 'drop-download-after'; bytes: number }
  /** Chunked response (no Content-Length) holding this many bytes of the object, or of filler past its end. */
  | { kind: 'chunked-body'; bytes: number }
  | { kind: 'redirect'; location: string; status?: number }
  /** Hold the response until the client goes away. */
  | { kind: 'hang' };

export interface ObjectServer {
  url: (path: string, query?: string) => string;
  host: string;
  objects: Map<string, StoredObject>;
  seen: SeenRequest[];
  faults: Fault[];
  /** Upload paths whose request must carry these exact header values (signed headers). */
  requireHeaders: Map<string, Record<string, string>>;
  /** Store hashes only (no bytes) from now on. */
  hashOnly: boolean;
  close(): Promise<void>;
}

export async function startObjectServer(): Promise<ObjectServer> {
  const objects = new Map<string, StoredObject>();
  const seen: SeenRequest[] = [];
  const faults: Fault[] = [];
  const requireHeaders = new Map<string, Record<string, string>>();
  const state = { hashOnly: false };

  const server = http.createServer((req, res) => {
    const u = new URL(req.url ?? '/', 'http://x');
    const path = decodeURIComponent(u.pathname);
    seen.push({ method: req.method ?? '', path, query: u.search, headers: req.headers });
    const fault = faults.shift();

    if (u.searchParams.get('expired') === '1') {
      res.writeHead(403, { 'Content-Type': 'application/xml' });
      res.end('<Error><Code>AccessDenied</Code><Message>Request has expired</Message></Error>');
      req.resume();
      return;
    }
    if (u.searchParams.get('deny') === '1') {
      res.writeHead(403, { 'Content-Type': 'application/xml' });
      res.end('<Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>');
      req.resume();
      return;
    }
    if (fault?.kind === 'status') {
      res.writeHead(fault.status, fault.headers ?? {});
      res.end(fault.body ?? '');
      req.resume();
      return;
    }
    if (fault?.kind === 'redirect') {
      res.writeHead(fault.status ?? 307, { Location: fault.location });
      res.end();
      req.resume();
      return;
    }
    if (fault?.kind === 'hang') {
      req.resume();
      return;
    }

    if (req.method === 'PUT') {
      const need = requireHeaders.get(path);
      if (need) {
        for (const [k, v] of Object.entries(need)) {
          if (req.headers[k.toLowerCase()] !== v) {
            res.writeHead(403);
            res.end('<Error><Code>SignatureDoesNotMatch</Code></Error>');
            req.resume();
            return;
          }
        }
      }
      if (req.headers['if-none-match'] === '*' && objects.has(path)) {
        res.writeHead(412);
        res.end('<Error><Code>PreconditionFailed</Code></Error>');
        req.resume();
        return;
      }
      const hash = createHash('sha256');
      const parts: Buffer[] = [];
      let n = 0;
      const keep = !state.hashOnly;
      req.on('data', (c: Buffer) => {
        n += c.length;
        hash.update(c);
        if (keep) parts.push(c);
        if (fault?.kind === 'drop-upload-after' && n >= fault.bytes) {
          req.socket.destroy();
        }
      });
      req.on('end', () => {
        if (fault?.kind === 'drop-upload-after') return;
        const declared = Number(req.headers['content-length']);
        if (Number.isFinite(declared) && declared !== n) {
          res.writeHead(400);
          res.end('IncompleteBody');
          return;
        }
        // A single PUT is atomic: the object appears only once complete.
        objects.set(path, { bytes: keep ? Buffer.concat(parts) : null, size: n, sha256: hash.digest('hex') });
        if (fault?.kind === 'store-then-drop') {
          req.socket.destroy();
          return;
        }
        if (fault?.kind === 'store-then-status') {
          res.writeHead(fault.status);
          res.end();
          return;
        }
        res.writeHead(200, { ETag: '"x"' });
        res.end();
      });
      req.on('error', () => {});
      return;
    }

    if (req.method === 'GET') {
      req.resume();
      const o = objects.get(path);
      if (!o || !o.bytes) {
        res.writeHead(404);
        res.end('<Error><Code>NoSuchKey</Code></Error>');
        return;
      }
      if (fault?.kind === 'drop-download-after') {
        res.writeHead(200, { 'Content-Length': String(o.size) });
        res.write(o.bytes.subarray(0, fault.bytes), () => res.socket?.destroy());
        return;
      }
      if (fault?.kind === 'chunked-body') {
        res.writeHead(200, { 'Transfer-Encoding': 'chunked' });
        const body = fault.bytes <= o.size ? o.bytes.subarray(0, fault.bytes) : Buffer.concat([o.bytes, Buffer.alloc(fault.bytes - o.size, 0x41)]);
        res.end(body);
        return;
      }
      res.writeHead(200, { 'Content-Length': String(o.size), 'Content-Type': 'application/octet-stream' });
      res.end(o.bytes);
      return;
    }

    res.writeHead(405);
    res.end();
    req.resume();
  });

  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  const port = (server.address() as AddressInfo).port;
  const host = `127.0.0.1:${port}`;
  return {
    url: (path, query = '') => `http://${host}${path}${query}`,
    host,
    objects,
    seen,
    faults,
    requireHeaders,
    get hashOnly() {
      return state.hashOnly;
    },
    set hashOnly(v: boolean) {
      state.hashOnly = v;
    },
    close: () =>
      new Promise<void>((r) => {
        server.closeAllConnections();
        server.close(() => r());
      }),
  };
}

export function sha256(b: Uint8Array): string {
  return createHash('sha256').update(b).digest('hex');
}

/** Deterministic pseudo-random bytes. */
export function bytes(n: number, seed = 1): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(n);
  let x = seed >>> 0 || 1;
  for (let i = 0; i < n; i++) {
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    out[i] = x & 0xff;
  }
  return out;
}

/** Collect a stream (small test objects only). */
export async function collect(s: ReadableStream<Uint8Array>): Promise<Uint8Array> {
  const parts: Uint8Array[] = [];
  let n = 0;
  const r = s.getReader();
  for (;;) {
    const x = await r.read();
    if (x.done) break;
    parts.push(x.value);
    n += x.value.byteLength;
  }
  const out = new Uint8Array(n);
  let o = 0;
  for (const p of parts) {
    out.set(p, o);
    o += p.byteLength;
  }
  return out;
}
