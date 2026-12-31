// Reference backup transport over presigned HTTP URLs. PROVISIONAL until
// v0.14.0 M4.
//
// The application's backend authenticates the user and returns short-lived,
// narrowly scoped URLs (an S3/R2/GCS/MinIO presigned PUT or GET, or its own
// endpoint). This adapter only moves bytes with `fetch`:
//
// - no signing, no cloud credentials, no account management, nothing stored;
// - HTTPS only, unless a host is explicitly allowed for local testing;
// - only the headers the backend returned (plus `If-None-Match: *` for a
//   conditional create, which a backend header may not weaken), no cookies,
//   no referrer, no redirects followed;
// - URLs, query strings, header values and response bodies never reach an
//   error message;
// - bounded retries with backoff, a fresh URL per attempt, and an explicit
//   "unknown" outcome when an upload may have landed but cannot be confirmed.

import {
  BackupTransportError,
  type BackupDownload,
  type BackupDownloadOptions,
  type BackupListOptions,
  type BackupObject,
  type BackupTransport,
  type BackupTransportErrorCode,
  type BackupUploadOptions,
  type BackupUploadResult,
  type BackupUploadSource,
} from './transport';

/** What the backend returns for one request. */
export interface PresignedRequest {
  /** The URL to call. Treated as a secret: never logged, never in errors. */
  url: string;
  /**
   * Headers the signature covers, or the provider requires, sent exactly as
   * given. `Cookie`, `Set-Cookie`, `Proxy-Authorization` and `Host` are refused.
   */
  headers?: Record<string, string>;
  /** Downloads: the object's size, if the backend knows it. Enforced. */
  size?: number;
}

/** Passed to the URL callbacks. */
export interface PresignContext {
  /** 1 for the first request of an operation, then 2, 3… A retry always asks for a fresh URL. */
  attempt: number;
  /** Uploads: the artifact's size, for a backend that signs `Content-Length`. */
  size?: number;
  signal?: AbortSignal;
}

export interface PresignedHttpRetryOptions {
  /** Requests per operation, the first included. Default 3, at most 10. */
  attempts?: number;
  /** First backoff ceiling in ms; doubles per retry, with full jitter. Default 500. */
  baseDelayMs?: number;
  /** Largest wait in ms, `Retry-After` included. Default 8000. */
  maxDelayMs?: number;
}

export interface PresignedHttpTransportOptions {
  /** A fresh URL to `PUT` the artifact to. Called once per attempt. */
  getUploadUrl(key: string, context: PresignContext): Promise<PresignedRequest>;
  /** A fresh URL to `GET` the artifact from. Called once per attempt. */
  getDownloadUrl(key: string, context: PresignContext): Promise<PresignedRequest>;
  /** Lists backup objects. Presigned URLs cannot list, so the backend must. */
  list(options: BackupListOptions): Promise<BackupObject[]>;
  /**
   * Looks up one object (size and, ideally, SHA-256), or `null` if absent.
   * Optional. Used only to confirm an upload whose earlier attempt may have
   * stored it; without it such an upload reports `outcome-unknown`.
   */
  stat?(key: string, context: { signal?: AbortSignal }): Promise<BackupObject | null>;
  /**
   * Send `If-None-Match: *` on uploads so the provider refuses to replace an
   * existing object. Default `true`. MinIO is tested; Amazon S3 and
   * Cloudflare R2 document support. A backend may send the header itself only
   * with the value `*`: another `If-None-Match` value or an `If-Match` is
   * refused before sending, since either could allow an overwrite. In a
   * browser, the bucket's CORS rules must allow the header.
   *
   * `false` sends the backend's headers unchanged and no precondition of its
   * own. That is weaker: a retry, or a reused key, may replace an existing
   * object. Prefer object versioning or object lock on such a bucket.
   */
  conditionalCreate?: boolean;
  retry?: PresignedHttpRetryOptions;
  /** Largest artifact to upload in one request. Default 5 GiB, Amazon S3's single-PUT limit. */
  maxUploadBytes?: number;
  /** Largest object to download. Default 5 GiB. */
  maxDownloadBytes?: number;
  /**
   * Hosts (`host` or `host:port`, exactly as in the URL) that may be reached
   * over plain HTTP, for local test servers such as MinIO on
   * `127.0.0.1:9000`. Empty by default: everything else must be HTTPS.
   */
  insecureHttpHosts?: readonly string[];
  /** `fetch` to use. Defaults to the global one. */
  fetch?: typeof fetch;
}

const GiB = 1024 * 1024 * 1024;
const DEFAULT_LIMIT = 5 * GiB;
const REFUSED_HEADERS = new Set(['cookie', 'cookie2', 'set-cookie', 'proxy-authorization', 'host']);
/** Statuses worth another attempt. */
const RETRYABLE = new Set([408, 425, 429, 500, 502, 503, 504]);
/**
 * Whether an upload answered with `status` may still have been stored. Any
 * 5xx is ambiguous: a gateway or proxy can fail, time out or shed load
 * (`503`) after forwarding the whole request to a store that kept it. A 4xx
 * means the request was refused before it was processed, by HTTP's own
 * definition; that is the one class taken as "not stored".
 */
function maybeStoredAfter(status: number): boolean {
  return status >= 500;
}
/** Bytes of an error body read to recognise an expired signature, then discarded. */
const ERROR_PEEK_BYTES = 4096;

/**
 * Creates the reference {@link BackupTransport} over presigned HTTP URLs.
 *
 * @example
 * const transport = createPresignedHttpTransport({
 *   getUploadUrl: (key, { size }) => api.post('/backups/upload-url', { key, size }),
 *   getDownloadUrl: (key) => api.post('/backups/download-url', { key }),
 *   list: ({ prefix }) => api.get('/backups', { prefix }),
 * })
 */
export function createPresignedHttpTransport(options: PresignedHttpTransportOptions): BackupTransport {
  if (!options || typeof options !== 'object') throw new TypeError('options are required');
  for (const fn of ['getUploadUrl', 'getDownloadUrl', 'list'] as const) {
    if (typeof options[fn] !== 'function') throw new TypeError(`${fn} must be a function`);
  }
  if (options.stat !== undefined && typeof options.stat !== 'function') throw new TypeError('stat must be a function');
  const doFetch = options.fetch ?? (globalThis as { fetch?: typeof fetch }).fetch;
  if (typeof doFetch !== 'function') throw new TypeError('no fetch here: pass one as options.fetch');
  const attempts = intOption(options.retry?.attempts, 3, 1, 10, 'retry.attempts');
  const baseDelay = intOption(options.retry?.baseDelayMs, 500, 0, 60_000, 'retry.baseDelayMs');
  const maxDelay = intOption(options.retry?.maxDelayMs, 8_000, 0, 300_000, 'retry.maxDelayMs');
  const maxUpload = intOption(options.maxUploadBytes, DEFAULT_LIMIT, 0, Number.MAX_SAFE_INTEGER, 'maxUploadBytes');
  const maxDownload = intOption(options.maxDownloadBytes, DEFAULT_LIMIT, 0, Number.MAX_SAFE_INTEGER, 'maxDownloadBytes');
  const conditional = options.conditionalCreate ?? true;
  const insecureHosts = new Set((options.insecureHttpHosts ?? []).map((h) => String(h).toLowerCase()));

  const backoff = (attempt: number, res?: Response): number => {
    const ceiling = Math.min(maxDelay, baseDelay * 2 ** (attempt - 1));
    const jittered = Math.floor(Math.random() * (ceiling + 1));
    const after = res ? retryAfterMs(res.headers.get('retry-after')) : null;
    return Math.min(maxDelay, Math.max(jittered, after ?? 0));
  };

  /** Bind `fetch` to the global object: some runtimes throw on a detached call. */
  const send = (url: string, init: RequestInit & { duplex?: 'half' }): Promise<Response> =>
    doFetch.call(globalThis, url, init);

  async function upload(key: string, source: BackupUploadSource, opts: BackupUploadOptions = {}): Promise<BackupUploadResult> {
    checkKey(key);
    const body = uploadBody(source);
    const size = body.size;
    const signal = opts.signal;
    const sha256 = opts.sha256 === undefined ? undefined : checkSha256(opts.sha256);
    if (size > maxUpload) {
      throw new BackupTransportError('too-large', `artifact is ${size} bytes; this transport uploads at most ${maxUpload}`, {
        upload: 'not-stored',
      });
    }
    // Whether some earlier attempt of this upload may have stored the object.
    let maybeStored = false;
    let refreshed = false;
    let attempt = 0;
    const fail = (code: BackupTransportErrorCode, message: string, status?: number, cause?: unknown) =>
      new BackupTransportError(code, message, { status, attempts: attempt, upload: maybeStored ? 'unknown' : 'not-stored', cause });

    for (;;) {
      attempt += 1;
      // Everything before the request is sent. A failure here sends nothing,
      // but an earlier attempt may still have stored the object, so the
      // error must say so (`upload: 'unknown'`), whatever its origin.
      let url: string;
      let headers: Record<string, string>;
      let opened: OpenedBody;
      let stage: PreSendStage = 'getUploadUrl';
      try {
        if (signal?.aborted) throw fail('aborted', 'upload aborted', undefined, signal.reason);
        const req = await askBackend(
          () => options.getUploadUrl(key, { attempt, size, signal }),
          'getUploadUrl',
          signal,
          () => fail('aborted', 'upload aborted', undefined, signal?.reason),
        );
        url = checkUrl(req.url, insecureHosts);
        headers = requestHeaders(req.headers, size);
        if (conditional) requireCreateOnly(headers);
        // Opened per attempt, so every attempt sends the artifact from byte 0.
        stage = 'source';
        opened = await body.open();
      } catch (e) {
        throw preSendFailure(e, maybeStored, attempt - 1, stage);
      }
      let res: Response;
      // From here until a definite answer arrives, the object may be stored.
      const before: boolean = maybeStored;
      maybeStored = true;
      try {
        res = await send(url, { method: 'PUT', headers, body: opened.body, ...(opened.duplex ? { duplex: opened.duplex } : {}), ...SAFE_INIT, signal });
      } catch (e) {
        opened.release?.();
        if (signal?.aborted) throw fail('aborted', 'upload aborted; the object may or may not be stored', undefined, signal.reason);
        // A connection that never opened carried no request.
        if (neverConnected(e)) maybeStored = before;
        // fetch refused the request before sending it (an invalid header,
        // say): nothing went out.
        if (refusedLocally(e)) {
          maybeStored = before;
          throw preSendFailure(
            new BackupTransportError('invalid-response', 'fetch refused to send the request'),
            before,
            attempt - 1,
            'request',
          );
        }
        if (lengthMismatch(e)) {
          // The source broke its stated size. The guard holds back the last
          // chunk, so the request never completed and nothing was stored by it.
          maybeStored = before;
          throw preSendFailure(
            new TypeError(`source.stream() did not produce exactly source.size (${size}) bytes`),
            before,
            attempt,
            'source',
          );
        }
        if (attempt >= attempts) throw fail('network', `upload failed after ${attempt} attempts: ${networkReason(e)}`);
        await sleep(backoff(attempt), signal, () => fail('aborted', 'upload aborted while waiting to retry', undefined, signal?.reason));
        continue;
      }
      // The server has answered: whatever of the source it has not read is no
      // longer needed (an early 4xx can arrive before the body is sent).
      opened.release?.();
      const status = res.status;
      if (isRedirect(res)) {
        maybeStored = before;
        await drain(res);
        throw fail('redirect', `upload refused: the server answered with a redirect (${status || 'opaque'})`, status || undefined);
      }
      if (status >= 200 && status < 300) {
        await drain(res);
        return { key, size, attempts: attempt, outcome: 'created' };
      }
      if (status === 412) {
        // The object exists. Under a conditional create nothing was replaced.
        await drain(res);
        if (!before) {
          maybeStored = false;
          throw fail('already-exists', 'another object already holds this key; nothing was overwritten', status);
        }
        return reconcile(key, size, sha256, signal, attempt);
      }
      if (status === 401 || status === 403) {
        const expired = await looksExpired(res);
        maybeStored = before;
        if (!refreshed && attempt < attempts) {
          refreshed = true;
          continue; // one fresh URL: covers an expired or clock-skewed signature
        }
        const code = expired ? 'expired' : status === 401 ? 'unauthorized' : 'forbidden';
        throw fail(code, `upload refused (${status}${expired ? ', signature expired' : ''})`, status);
      }
      if (status === 409) {
        // S3: a concurrent conditional write to this key. Possibly our own
        // earlier attempt still completing: retry, then reconcile on 412.
        await drain(res);
        maybeStored = before;
        if (attempt >= attempts) {
          throw fail(before ? 'outcome-unknown' : 'http', `upload conflicted with another write to this key (${status})`, status);
        }
        await sleep(backoff(attempt, res), signal, () => fail('aborted', 'upload aborted while waiting to retry', undefined, signal?.reason));
        continue;
      }
      if (status === 413) {
        await drain(res);
        maybeStored = before;
        throw fail('too-large', 'the server refused the artifact as too large (413)', status);
      }
      await drain(res);
      maybeStored = before || maybeStoredAfter(status);
      if (!RETRYABLE.has(status)) throw fail('http', `upload refused (${status})`, status);
      if (attempt >= attempts) throw fail('http', `upload failed after ${attempt} attempts (last status ${status})`, status);
      await sleep(backoff(attempt, res), signal, () => fail('aborted', 'upload aborted while waiting to retry', undefined, signal?.reason));
    }
  }

  async function reconcile(
    key: string,
    size: number,
    sha256: string | undefined,
    signal: AbortSignal | undefined,
    attempt: number,
  ): Promise<BackupUploadResult> {
    const unknown = (why: string) =>
      new BackupTransportError(
        'outcome-unknown',
        `an earlier attempt may have stored this upload, and it could not be confirmed: ${why}`,
        { status: 412, attempts: attempt, upload: 'unknown' },
      );
    if (!options.stat) throw unknown('no stat callback');
    let remote: BackupObject | null;
    const stat = options.stat;
    try {
      remote = await raceAbort(() => stat(key, { signal }), signal);
    } catch (e) {
      if (signal?.aborted) {
        throw new BackupTransportError('aborted', 'upload aborted while confirming its outcome', {
          attempts: attempt,
          upload: 'unknown',
          cause: signal.reason,
        });
      }
      throw unknown('stat failed');
    }
    if (remote === null || remote === undefined) throw unknown('stat found no object');
    checkObject(remote, 'stat');
    if (remote.key !== key) throw unknown('stat answered for a different key');
    if (remote.size !== undefined && remote.size !== size) {
      // A different object holds the key; the conditional write left it alone.
      throw new BackupTransportError(
        'already-exists',
        'another object already holds this key; nothing was overwritten',
        { status: 412, attempts: attempt, upload: 'not-stored' },
      );
    }
    if (sha256 === undefined) throw unknown('no sha256 for this artifact');
    if (remote.sha256 === undefined) throw unknown('the backend reported no sha256');
    if (remote.sha256.toLowerCase() !== sha256) {
      throw new BackupTransportError(
        'already-exists',
        'another object already holds this key; nothing was overwritten',
        { status: 412, attempts: attempt, upload: 'not-stored' },
      );
    }
    if (remote.size === undefined) throw unknown('the backend reported no size');
    return { key, size, attempts: attempt, outcome: 'reconciled' };
  }

  async function download(key: string, opts: BackupDownloadOptions = {}): Promise<BackupDownload> {
    checkKey(key);
    const signal = opts.signal;
    const limit = intOption(opts.maxBytes, maxDownload, 0, Number.MAX_SAFE_INTEGER, 'maxBytes');
    const expectedOpt = opts.expectedSize === undefined ? undefined : sizeOption(opts.expectedSize, 'expectedSize');
    let refreshed = false;
    let attempt = 0;
    const fail = (code: BackupTransportErrorCode, message: string, status?: number, cause?: unknown) =>
      new BackupTransportError(code, message, { status, attempts: attempt, cause });

    for (;;) {
      attempt += 1;
      if (signal?.aborted) throw fail('aborted', 'download aborted', undefined, signal.reason);
      const req = await askBackend(
        () => options.getDownloadUrl(key, { attempt, signal }),
        'getDownloadUrl',
        signal,
        () => fail('aborted', 'download aborted', undefined, signal?.reason),
      );
      const url = checkUrl(req.url, insecureHosts);
      const headers = requestHeaders(req.headers, undefined);
      const backendSize = req.size === undefined ? undefined : sizeFromBackend(req.size, attempt);
      let res: Response;
      try {
        res = await send(url, { method: 'GET', headers, ...SAFE_INIT, signal });
      } catch (e) {
        if (signal?.aborted) throw fail('aborted', 'download aborted', undefined, signal.reason);
        if (attempt >= attempts) throw fail('network', `download failed after ${attempt} attempts: ${networkReason(e)}`);
        await sleep(backoff(attempt), signal, () => fail('aborted', 'download aborted while waiting to retry', undefined, signal?.reason));
        continue;
      }
      const status = res.status;
      if (isRedirect(res)) {
        await drain(res);
        throw fail('redirect', `download refused: the server answered with a redirect (${status || 'opaque'})`, status || undefined);
      }
      if (status === 200) {
        const expected = expectedOpt ?? backendSize;
        if (expectedOpt !== undefined && backendSize !== undefined && expectedOpt !== backendSize) {
          await drain(res);
          throw fail('invalid-response', `the backend reports ${backendSize} bytes, expected ${expectedOpt}`, status);
        }
        // Content-Length counts encoded bytes; fetch hands over decoded ones.
        const encoded = (res.headers.get('content-encoding') ?? 'identity').toLowerCase() !== 'identity';
        const length = encoded ? undefined : contentLength(res.headers.get('content-length'));
        const declared = expected ?? length;
        if (declared !== undefined && declared > limit) {
          await drain(res);
          throw fail('too-large', `object is ${declared} bytes; the limit is ${limit}`, status);
        }
        if (expected !== undefined && length !== undefined && length !== expected) {
          await drain(res);
          throw fail(length < expected ? 'truncated' : 'oversized', `object is ${length} bytes, expected ${expected}`, status);
        }
        if (!res.body) {
          throw fail('invalid-response', 'the response has no readable body', status);
        }
        return {
          key,
          size: declared ?? null,
          attempts: attempt,
          body: guardBody(res.body, declared, limit, signal, attempt),
        };
      }
      if (status === 401 || status === 403) {
        const expired = await looksExpired(res);
        if (!refreshed && attempt < attempts) {
          refreshed = true;
          continue;
        }
        const code = expired ? 'expired' : status === 401 ? 'unauthorized' : 'forbidden';
        throw fail(code, `download refused (${status}${expired ? ', signature expired' : ''})`, status);
      }
      await drain(res);
      if (status === 404) throw fail('not-found', 'no object with this key', status);
      if (!RETRYABLE.has(status)) {
        throw fail('http', status === 206 ? 'unexpected partial content (206)' : `download refused (${status})`, status);
      }
      if (attempt >= attempts) throw fail('http', `download failed after ${attempt} attempts (last status ${status})`, status);
      await sleep(backoff(attempt, res), signal, () => fail('aborted', 'download aborted while waiting to retry', undefined, signal?.reason));
    }
  }

  async function list(opts: BackupListOptions = {}): Promise<BackupObject[]> {
    if (opts.signal?.aborted) {
      throw new BackupTransportError('aborted', 'list aborted', { cause: opts.signal.reason });
    }
    const signal = opts.signal;
    let result: BackupObject[];
    try {
      result = await raceAbort(() => options.list({ prefix: opts.prefix, signal }), signal);
    } catch (e) {
      if (signal?.aborted) throw new BackupTransportError('aborted', 'list aborted', { cause: signal.reason });
      throw e;
    }
    if (!Array.isArray(result)) throw new BackupTransportError('invalid-response', 'list must return an array');
    return result.map((o) => {
      checkObject(o, 'list');
      return Object.freeze({ ...o });
    });
  }

  return Object.freeze({ upload, download, list });
}

// ---------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------

/**
 * Applied to every request: no cookies or HTTP auth from the page, no
 * referrer, no cache, and redirects handed back instead of followed. Node's
 * fetch ignores the browser-only fields.
 */
const SAFE_INIT: RequestInit = {
  credentials: 'omit',
  referrerPolicy: 'no-referrer',
  cache: 'no-store',
  redirect: 'manual',
};

interface OpenedBody {
  body: BodyInit;
  duplex?: 'half';
  /** Stop reading the source (closing its file handle). Safe to call twice. */
  release?: () => void;
}

interface UploadBody {
  size: number;
  open(): Promise<OpenedBody>;
}

function uploadBody(source: unknown): UploadBody {
  if (typeof Blob !== 'undefined' && source instanceof Blob) {
    // fetch turns a Blob's MIME type into a Content-Type header (an OPFS
    // `.bin` file has one), which a signature may not cover and a bucket's
    // CORS rules may not allow. A type-less slice is a view, not a copy:
    // only the headers the backend returned are sent.
    const body = source.type ? source.slice(0, source.size, '') : source;
    return { size: source.size, open: async () => ({ body }) };
  }
  if (typeof source === 'string') {
    throw new TypeError(
      'a path string is not an upload body: pass a Blob (OPFS getFile(); Node 20+ fs.openAsBlob(path)) or { size, stream() }',
    );
  }
  if (source && typeof source === 'object') {
    const s = source as { size?: unknown; stream?: unknown; getReader?: unknown };
    if (typeof s.stream === 'function' && s.size !== undefined) {
      const size = sizeOption(s.size, 'source.size');
      const stream = s.stream as () => ReadableStream<Uint8Array> | Promise<ReadableStream<Uint8Array>>;
      return {
        size,
        open: async () => {
          const body = await stream.call(source);
          if (!body || typeof (body as { getReader?: unknown }).getReader !== 'function') {
            throw new TypeError('source.stream() must return a ReadableStream');
          }
          const guarded = exactLength(body, size);
          return { body: guarded.stream, duplex: 'half', release: guarded.release };
        },
      };
    }
    if (typeof s.getReader === 'function') {
      throw new TypeError('a ReadableStream can be read only once, so it cannot be retried: pass { size, stream: () => newStream() }');
    }
  }
  throw new TypeError('upload source must be a Blob or { size, stream() }');
}

function requestHeaders(given: unknown, size: number | undefined): Record<string, string> {
  const out: Record<string, string> = {};
  if (given === undefined) return withLength(out, size);
  if (!given || typeof given !== 'object' || Array.isArray(given)) {
    throw new BackupTransportError('invalid-response', 'headers from the backend must be an object of strings');
  }
  for (const [name, value] of Object.entries(given as Record<string, unknown>)) {
    const lower = name.toLowerCase();
    if (typeof value !== 'string' || !/^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(name) || !/^[\t\x20-\x7e\x80-\xff]*$/.test(value)) {
      throw new BackupTransportError('invalid-response', 'headers from the backend must be valid names with string values');
    }
    if (REFUSED_HEADERS.has(lower)) {
      throw new BackupTransportError('invalid-response', `the backend returned a ${lower} header, which this transport never sends`);
    }
    if (lower === 'content-length') {
      if (size === undefined || value.trim() !== String(size)) {
        throw new BackupTransportError('invalid-response', 'the signed Content-Length does not match the artifact size');
      }
      continue; // set below
    }
    out[name] = value;
  }
  return withLength(out, size);
}

function withLength(headers: Record<string, string>, size: number | undefined): Record<string, string> {
  // A Blob body carries its own length. A stream body needs it stated, or the
  // request goes out chunked, which presigned PUTs (S3 among them) refuse.
  // Browsers ignore it, and in browsers uploads are Blobs.
  if (size !== undefined) headers['Content-Length'] = String(size);
  return headers;
}

function hasHeader(headers: Record<string, string>, lower: string): boolean {
  return Object.keys(headers).some((k) => k.toLowerCase() === lower);
}

/**
 * Under a conditional create, the request must carry `If-None-Match: *` and
 * nothing that weakens it. A backend may send the header itself, but only
 * with the value `*`: any other `If-None-Match` (an entity tag) or an
 * `If-Match` would let the provider replace an existing object, so such a
 * request is refused before it is sent.
 */
function requireCreateOnly(headers: Record<string, string>): void {
  for (const [k, v] of Object.entries(headers)) {
    const name = k.toLowerCase();
    if ((name === 'if-none-match' && v.trim() !== '*') || name === 'if-match') {
      throw new BackupTransportError(
        'invalid-response',
        'the backend returned a precondition that allows overwriting; conditional create needs If-None-Match: * (or set conditionalCreate: false)',
      );
    }
  }
  if (!hasHeader(headers, 'if-none-match')) headers['If-None-Match'] = '*';
}

function checkUrl(raw: unknown, insecureHosts: Set<string>): string {
  if (typeof raw !== 'string') throw new BackupTransportError('invalid-url', 'the backend returned no URL');
  let u: URL;
  try {
    u = new URL(raw);
  } catch {
    throw new BackupTransportError('invalid-url', 'the backend returned a URL that does not parse');
  }
  if (u.username || u.password) {
    throw new BackupTransportError('invalid-url', 'the backend returned a URL with embedded credentials');
  }
  if (u.protocol === 'https:') return raw;
  if (u.protocol === 'http:' && insecureHosts.has(u.host.toLowerCase())) return raw;
  throw new BackupTransportError('insecure-url', `refusing a ${u.protocol.replace(':', '')} URL: only HTTPS, or a host listed in insecureHttpHosts`);
}

function checkKey(key: unknown): void {
  // The adapter never builds a URL from the key; it only hands it to the
  // backend. This keeps obviously broken values out of those callbacks.
  if (typeof key !== 'string' || key.length === 0 || key.length > 1024 || /[\u0000-\u001f\u007f]/.test(key)) {
    throw new TypeError('key must be a non-empty string of at most 1024 characters, without control characters');
  }
}

function checkSha256(v: unknown): string {
  if (typeof v !== 'string' || !/^[0-9a-fA-F]{64}$/.test(v)) throw new TypeError('sha256 must be 64 hex digits');
  return v.toLowerCase();
}

function checkObject(o: unknown, from: string): void {
  const x = o as BackupObject;
  const ok =
    !!x &&
    typeof x === 'object' &&
    typeof x.key === 'string' &&
    (x.size === undefined || (Number.isSafeInteger(x.size) && x.size >= 0)) &&
    (x.sha256 === undefined || (typeof x.sha256 === 'string' && /^[0-9a-fA-F]{64}$/.test(x.sha256))) &&
    (x.createdAt === undefined || typeof x.createdAt === 'string');
  if (!ok) throw new BackupTransportError('invalid-response', `${from} returned an entry that is not a backup object`);
}

async function askBackend(
  call: () => Promise<PresignedRequest>,
  name: string,
  signal: AbortSignal | undefined,
  aborted: () => BackupTransportError,
): Promise<PresignedRequest> {
  // The application's own errors pass through untouched: they are its to
  // classify, and they never contain a URL this adapter produced. An abort is
  // reported as this adapter's own, whatever the callback threw.
  let req: PresignedRequest;
  try {
    req = await raceAbort(call, signal);
  } catch (e) {
    if (signal?.aborted) throw aborted();
    throw e;
  }
  if (signal?.aborted) throw aborted();
  if (!req || typeof req !== 'object') throw new BackupTransportError('invalid-response', `${name} returned no request`);
  return req;
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

function isRedirect(res: Response): boolean {
  return res.type === 'opaqueredirect' || (res.status >= 300 && res.status < 400);
}

/** Release a response's connection without reading what it holds. */
async function drain(res: Response): Promise<void> {
  try {
    await res.body?.cancel();
  } catch {
    // Already closed or errored: nothing left to release.
  }
}

/** Reads at most a few KiB of an auth error to recognise an expired signature. */
async function looksExpired(res: Response): Promise<boolean> {
  const reader = res.body?.getReader();
  if (!reader) return false;
  let text = '';
  try {
    let seen = 0;
    const dec = new TextDecoder();
    while (seen < ERROR_PEEK_BYTES) {
      const r = await reader.read();
      if (r.done) break;
      seen += r.value.byteLength;
      text += dec.decode(r.value, { stream: true });
    }
  } catch {
    return false;
  } finally {
    reader.cancel().catch(() => {});
  }
  return /request has expired|expiredtoken|token has expired|signature expired|expired_token/i.test(text.slice(0, ERROR_PEEK_BYTES));
}

function contentLength(v: string | null): number | undefined {
  if (v === null || !/^\d+$/.test(v.trim())) return undefined;
  const n = Number(v.trim());
  return Number.isSafeInteger(n) ? n : undefined;
}

function sizeFromBackend(v: unknown, attempt: number): number {
  if (typeof v !== 'number' || !Number.isSafeInteger(v) || v < 0) {
    throw new BackupTransportError('invalid-response', 'the backend returned an invalid size', { attempts: attempt - 1 });
  }
  return v;
}

/**
 * The download body, checked as it streams: never more than `declared` (or
 * `limit`) bytes, and exactly `declared` when known. Errors carry no URL.
 */
function guardBody(
  src: ReadableStream<Uint8Array>,
  declared: number | undefined,
  limit: number,
  signal: AbortSignal | undefined,
  attempts: number,
): ReadableStream<Uint8Array> {
  const reader = src.getReader();
  const cap = declared ?? limit;
  let total = 0;
  const err = (code: BackupTransportErrorCode, message: string, cause?: unknown) =>
    new BackupTransportError(code, message, { status: 200, attempts, cause });
  return new ReadableStream<Uint8Array>(
    {
      async pull(controller) {
        let r: ReadableStreamReadResult<Uint8Array>;
        try {
          r = await reader.read();
        } catch (e) {
          controller.error(
            signal?.aborted
              ? err('aborted', 'download aborted', signal.reason)
              : err('network', `download interrupted after ${total} bytes: ${networkReason(e)}`),
          );
          return;
        }
        if (r.done) {
          if (declared !== undefined && total !== declared) {
            controller.error(err('truncated', `download ended after ${total} of ${declared} bytes`));
          } else {
            controller.close();
          }
          return;
        }
        total += r.value.byteLength;
        if (total > cap) {
          reader.cancel().catch(() => {});
          controller.error(
            declared !== undefined
              ? err('oversized', `download ran past its declared ${declared} bytes`)
              : err('too-large', `download ran past the ${limit}-byte limit`),
          );
          return;
        }
        controller.enqueue(r.value);
      },
      cancel(reason) {
        return reader.cancel(reason);
      },
    },
    { highWaterMark: 0 },
  );
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/**
 * A safe description of a fetch failure: its error name and, if present, a
 * system error code such as ECONNRESET. Never the message, which may quote
 * the URL.
 */
function errorName(e: unknown): string {
  const name = e instanceof Error ? e.name : typeof e;
  return /^[A-Za-z][A-Za-z0-9_]{0,63}$/.test(name) ? name : 'error';
}

function networkReason(e: unknown): string {
  const name = e instanceof Error ? e.name : 'error';
  const cause = (e as { cause?: { code?: unknown } } | null)?.cause;
  const code = cause && typeof cause.code === 'string' && /^[A-Z0-9_]{2,40}$/.test(cause.code) ? ` ${cause.code}` : '';
  return `${name}${code}`;
}

/** What an upload attempt was doing when it failed before sending. */
type PreSendStage = 'getUploadUrl' | 'source' | 'request';

/**
 * A failure before a request was sent. If an earlier attempt may have stored
 * the object, the outcome is unknown whatever went wrong now; otherwise the
 * error keeps its own form (the application's errors pass through, argument
 * errors stay TypeErrors), with `upload` and `attempts` filled in.
 *
 * An error this adapter creates nests only its own errors as `cause` (and an
 * abort's `signal.reason`, which the application chose). An error from the
 * application's callback or source is never nested in one: it may quote a
 * presigned URL, and the adapter's errors are documented as safe to log. The
 * message names the stage that failed and the error's name instead.
 */
function preSendFailure(e: unknown, maybeStored: boolean, attempts: number, stage: PreSendStage): unknown {
  if (maybeStored) {
    if (e instanceof BackupTransportError && e.code === 'aborted') {
      return new BackupTransportError('aborted', `${e.message}; the object may or may not be stored`, {
        attempts,
        upload: 'unknown',
        cause: (e as { cause?: unknown }).cause,
      });
    }
    const own = e instanceof BackupTransportError;
    const what = own
      ? `${e.code}`
      : stage === 'getUploadUrl'
        ? `the getUploadUrl callback failed (${errorName(e)})`
        : stage === 'source'
          ? `the artifact source failed (${errorName(e)})`
          : `the request could not be made (${errorName(e)})`;
    return new BackupTransportError(
      'outcome-unknown',
      `an earlier attempt may have stored this upload, and the retry could not be made: ${what}`,
      { attempts, upload: 'unknown', ...(own ? { cause: e } : {}) },
    );
  }
  if (e instanceof BackupTransportError) {
    return new BackupTransportError(e.code, e.message, {
      status: e.status,
      attempts,
      upload: 'not-stored',
      cause: (e as { cause?: unknown }).cause,
    });
  }
  return e;
}

/**
 * A stream source checked against its stated size. The latest chunk is held
 * back until the next one arrives (or the source ends), so a source longer
 * than `size` fails before the request's final byte goes out, and a server
 * waiting for exactly `size` bytes never sees a complete body.
 */
function exactLength(src: ReadableStream<Uint8Array>, size: number): { stream: ReadableStream<Uint8Array>; release: () => void } {
  const reader = src.getReader();
  let held: Uint8Array | null = null;
  let total = 0;
  const mismatch = () =>
    Object.assign(new Error('source length does not match its stated size'), { code: 'ERR_TALADB_SOURCE_LENGTH' });
  const stream = new ReadableStream<Uint8Array>(
    {
      async pull(controller) {
        for (;;) {
          const r = await reader.read();
          if (r.done) {
            if (total !== size) {
              controller.error(mismatch());
              return;
            }
            if (held) controller.enqueue(held);
            held = null;
            controller.close();
            return;
          }
          total += r.value.byteLength;
          if (total > size) {
            reader.cancel().catch(() => {});
            controller.error(mismatch());
            return;
          }
          const out = held;
          held = r.value;
          if (out) {
            controller.enqueue(out);
            return;
          }
        }
      },
      cancel(reason) {
        return reader.cancel(reason);
      },
    },
    { highWaterMark: 0 },
  );
  // fetch does not always cancel a body it failed to send (a refused
  // connection leaves it untouched). The source is released through its own
  // reader, which works even while fetch holds the outer stream.
  const release = () => {
    reader.cancel().catch(() => {});
  };
  return { stream, release };
}

/**
 * Runs an application callback, but settles as soon as `signal` aborts, even
 * if the callback ignores the signal.
 */
function raceAbort<T>(call: () => Promise<T>, signal: AbortSignal | undefined): Promise<T> {
  if (!signal) return call();
  if (signal.aborted) return Promise.reject(signal.reason);
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(signal.reason);
    signal.addEventListener('abort', onAbort, { once: true });
    let p: Promise<T>;
    try {
      p = Promise.resolve(call());
    } catch (e) {
      signal.removeEventListener('abort', onAbort);
      reject(e);
      return;
    }
    p.then(
      (v) => {
        signal.removeEventListener('abort', onAbort);
        resolve(v);
      },
      (e) => {
        signal.removeEventListener('abort', onAbort);
        reject(e);
      },
    );
  });
}

/** fetch rejecting a request it never sent: invalid headers or init. */
function refusedLocally(e: unknown): boolean {
  const cause = (e as { cause?: { code?: unknown } } | null)?.cause;
  const code = cause?.code;
  return code === 'UND_ERR_INVALID_ARG' || code === 'ERR_INVALID_CHAR' || code === 'ERR_INVALID_HTTP_TOKEN';
}

/** Failures that happen before a connection exists, so no request was sent. */
function neverConnected(e: unknown): boolean {
  const code = (e as { cause?: { code?: unknown } } | null)?.cause?.code;
  return code === 'ECONNREFUSED' || code === 'ENOTFOUND' || code === 'EAI_AGAIN' || code === 'UND_ERR_CONNECT_TIMEOUT';
}

/** A Node fetch refusing a body that does not match its stated length. */
function lengthMismatch(e: unknown): boolean {
  const code = (e as { cause?: { code?: unknown } } | null)?.cause?.code;
  // undici (the built-in fetch), and node:http (taladb/backup/node).
  return (
    code === 'UND_ERR_REQ_CONTENT_LENGTH_MISMATCH' ||
    code === 'ERR_HTTP_CONTENT_LENGTH_MISMATCH' ||
    code === 'ERR_TALADB_SOURCE_LENGTH'
  );
}

function retryAfterMs(v: string | null): number | null {
  if (!v) return null;
  const t = v.trim();
  if (/^\d+$/.test(t)) return Number(t) * 1000;
  const when = Date.parse(t);
  return Number.isNaN(when) ? null : Math.max(0, when - Date.now());
}

function sleep(ms: number, signal: AbortSignal | undefined, aborted: () => Error): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(aborted());
    const onAbort = () => {
      clearTimeout(timer);
      reject(aborted());
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

function intOption(v: unknown, dflt: number, min: number, max: number, name: string): number {
  if (v === undefined) return dflt;
  if (typeof v !== 'number' || !Number.isSafeInteger(v) || v < min || v > max) {
    throw new TypeError(`${name} must be an integer from ${min} to ${max}`);
  }
  return v;
}

function sizeOption(v: unknown, name: string): number {
  if (typeof v !== 'number' || !Number.isSafeInteger(v) || v < 0) throw new TypeError(`${name} must be a non-negative integer`);
  return v;
}
