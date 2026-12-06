// `taladb/backup/node`: a `fetch` for the backup transport on Node.js, built
// on `node:http` / `node:https`. PROVISIONAL until v0.14.0 M4.
//
// Why it exists: Node's built-in `fetch` (undici 6.x in Node 22, 7.x in
// Node 24) keeps every chunk of a streamed request body alive until the
// keep-alive connection closes. Uploading a 512 MiB artifact held about
// 500 MiB of live ArrayBuffers (v0.14.0 M3 measurement), whatever the body
// type: Blob, ReadableStream or async iterable. `node:http` streams the same
// body with flat memory. Downloads through the built-in fetch stream fine;
// this covers both for consistency.
//
// It implements only what the backup transport uses: a string URL, `method`,
// plain-object `headers`, a `Blob` or `ReadableStream` body, and `signal`.
// It never follows redirects and never sends cookies (Node has no cookie jar).

import * as http from 'node:http';
import * as https from 'node:https';
import { Readable, Transform, pipeline } from 'node:stream';

export interface NodeHttpFetchOptions {
  /** Agents to use, for example with `keepAlive: true` or a custom CA. */
  httpAgent?: http.Agent;
  httpsAgent?: https.Agent;
}

/**
 * A `fetch` for `createPresignedHttpTransport({ fetch })` on Node.js that
 * streams upload bodies without retaining them.
 */
export function createNodeHttpFetch(options: NodeHttpFetchOptions = {}): typeof fetch {
  const nodeFetch = (input: string | URL, init: RequestInit = {}): Promise<Response> => {
    const url = new URL(typeof input === 'string' ? input : input.href);
    const mod = url.protocol === 'https:' ? https : url.protocol === 'http:' ? http : null;
    if (!mod) return Promise.reject(new TypeError('only http: and https: URLs are supported'));
    const method = (init.method ?? 'GET').toUpperCase();
    const headers = plainHeaders(init.headers);
    let source: ReadableStream<Uint8Array> | null = null;
    if (init.body !== undefined && init.body !== null) {
      if (typeof Blob !== 'undefined' && init.body instanceof Blob) source = init.body.stream();
      else if (typeof (init.body as ReadableStream).getReader === 'function') source = init.body as ReadableStream<Uint8Array>;
      else return Promise.reject(new TypeError('body must be a Blob or a ReadableStream'));
    }
    const signal = init.signal ?? undefined;
    // A source that is never read must still be released (it may hold a
    // file handle).
    const release = () => {
      if (source && !source.locked) source.cancel().catch(() => {});
    };
    if (signal?.aborted) {
      release();
      return Promise.reject(signal.reason);
    }

    return new Promise<Response>((resolve, reject) => {
      // Set when the body broke its Content-Length, or failed. `pipeline`
      // tears the request down with abort(), which reports a bare ECONNRESET.
      let broken: Error | null = null;
      const agent = mod === https ? options.httpsAgent : options.httpAgent;
      let req: http.ClientRequest;
      try {
        req = mod.request(url, { method, headers, signal, ...(agent ? { agent } : {}) }, (res) => {
          const status = res.statusCode ?? 0;
          const out = new Headers();
          for (let i = 0; i + 1 < res.rawHeaders.length; i += 2) out.append(res.rawHeaders[i], res.rawHeaders[i + 1]);
          const noBody = method === 'HEAD' || status === 204 || status === 205 || status === 304;
          if (noBody) res.resume();
          try {
            resolve(new Response(noBody ? null : responseBody(res), { status, headers: out }));
          } catch (e) {
            res.destroy();
            reject(e);
          }
        });
      } catch (e) {
        // Invalid header names or values are refused before anything is sent.
        release();
        reject(Object.assign(new TypeError('fetch failed'), { cause: e }));
        return;
      }
      // Shaped like the built-in fetch's failure: a TypeError whose `cause`
      // carries the system error code (ECONNRESET, ECONNREFUSED, …).
      req.on('error', (e) =>
        reject(signal?.aborted ? signal.reason : Object.assign(new TypeError('fetch failed'), { cause: broken ?? e })),
      );
      if (source) {
        // Count what is sent: a body that disagrees with its Content-Length
        // fails at once (as the built-in fetch does) instead of leaving the
        // server waiting for bytes that never come.
        const declared = contentLength(headers);
        let sent = 0;
        // The latest chunk is held back until the next one (or the end)
        // arrives, so a body longer than declared fails before its final
        // declared byte is sent: the server never sees a complete request.
        let held: Buffer | null = null;
        const counter = new Transform({
          transform(chunk: Buffer, _enc, done) {
            sent += chunk.length;
            if (declared !== undefined && sent > declared) {
              broken = lengthMismatch();
              done(broken);
              return;
            }
            const out = held;
            held = chunk;
            done(null, out ?? undefined);
          },
          flush(done) {
            if (declared !== undefined && sent !== declared) {
              broken = lengthMismatch();
              done(broken);
              return;
            }
            if (held) this.push(held);
            held = null;
            done();
          },
        });
        const body = Readable.fromWeb(source as import('node:stream/web').ReadableStream<Uint8Array>);
        body.on('error', (e) => {
          broken ??= e;
        });
        pipeline(body, counter, req, (e) => {
          if (e) req.destroy(e);
        });
      } else {
        req.end();
      }
    });
  };
  return nodeFetch as typeof fetch;
}

/**
 * The response as a web stream that reads only as fast as it is consumed.
 * `Readable.toWeb()` is not used: its queue counts chunks, not bytes, and a
 * download written to a slower disk piled up hundreds of MiB in it (M3).
 */
function responseBody(res: http.IncomingMessage): ReadableStream<Uint8Array> {
  let settled = false;
  return new ReadableStream<Uint8Array>(
    {
      start(controller) {
        const fail = (e: unknown) => {
          if (settled) return;
          settled = true;
          controller.error(e);
        };
        res.on('data', (chunk: Buffer) => {
          if (settled) return;
          controller.enqueue(new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength));
          if ((controller.desiredSize ?? 0) <= 0) res.pause();
        });
        res.on('end', () => {
          if (settled) return;
          settled = true;
          controller.close();
        });
        res.on('error', fail);
        // A connection that closes before the body ends is an error, never a
        // short but "complete" body.
        res.on('close', () => fail(Object.assign(new Error('response closed before its end'), { code: 'ECONNRESET' })));
        res.pause();
      },
      pull() {
        res.resume();
      },
      cancel() {
        settled = true;
        res.destroy();
      },
    },
    { highWaterMark: 1024 * 1024, size: (chunk) => chunk.byteLength },
  );
}

function contentLength(headers: Record<string, string>): number | undefined {
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === 'content-length' && /^\d+$/.test(v.trim())) return Number(v.trim());
  }
  return undefined;
}

function lengthMismatch(): Error {
  return Object.assign(new Error('request body length does not match Content-Length'), {
    code: 'ERR_HTTP_CONTENT_LENGTH_MISMATCH',
  });
}

function plainHeaders(h: HeadersInit | undefined): Record<string, string> {
  if (h === undefined) return {};
  if (typeof Headers !== 'undefined' && h instanceof Headers) {
    const out: Record<string, string> = {};
    h.forEach((v, k) => {
      out[k] = v;
    });
    return out;
  }
  if (Array.isArray(h)) return Object.fromEntries(h);
  return { ...(h as Record<string, string>) };
}
