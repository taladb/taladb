// Backup transport contract (`taladb/backup`). PROVISIONAL until v0.14.0 M4
// connects it to the platform bindings.
//
// A transport moves a *completed, encrypted* TDBK artifact between the device
// and storage the application controls. It never sees a database, a key or a
// passphrase, and TalaDB never calls it: the application decides when to back
// up, upload, download, verify and restore.
//
// This module imports nothing, so it adds no dependency, never loads the
// database engine, and bundles for browsers, Node and React Native alike.

// ---------------------------------------------------------------------------
// Artifacts in and out
// ---------------------------------------------------------------------------

/**
 * An artifact that can be read from the start more than once, so a failed
 * attempt can be retried. `stream()` is called once per attempt and must
 * return a fresh stream over the whole artifact.
 *
 * In a browser, pass a `Blob` (for an OPFS file, `await handle.getFile()`):
 * the browser streams it from disk. On Node 20 or later, `fs.openAsBlob(path)`
 * gives the same. On Node 18, use
 * `{ size, stream: () => Readable.toWeb(fs.createReadStream(path)) }`.
 * On Node, upload with `fetch: createNodeHttpFetch()` from
 * `taladb/backup/node`: Node's built-in fetch holds the whole request body in
 * memory until the connection closes.
 */
export interface ReplayableBackupSource {
  /** Exact size in bytes. Sent as `Content-Length`. */
  readonly size: number;
  /** A new stream over the whole artifact, from its first byte. */
  stream(): ReadableStream<Uint8Array> | Promise<ReadableStream<Uint8Array>>;
}

/**
 * What the reference transport uploads: a `Blob` (browser; Node 20+ through
 * `fs.openAsBlob`) or a {@link ReplayableBackupSource}. A file path string, a
 * one-shot `ReadableStream` or an in-memory buffer is refused: a path is not
 * a body, a one-shot stream cannot be retried, and a buffer would hold the
 * whole artifact in memory.
 */
export type BackupUploadSource = Blob | ReplayableBackupSource;

/** A remote backup object, as the application's backend reports it. */
export interface BackupObject {
  /** The object's key (name). */
  readonly key: string;
  /** Size in bytes, if the backend knows it. Trusted metadata. */
  readonly size?: number;
  /** Lowercase hex SHA-256 of the object, if the backend knows it. */
  readonly sha256?: string;
  /** When the object was created (ISO 8601), if known. Informational. */
  readonly createdAt?: string;
}

export interface BackupUploadOptions {
  signal?: AbortSignal;
  /**
   * Lowercase hex SHA-256 of the artifact, if the application has one from a
   * trusted source. Lets an upload whose earlier attempt may already have
   * stored the object confirm that the stored object is this artifact.
   */
  sha256?: string;
}

export interface BackupUploadResult {
  readonly key: string;
  readonly size: number;
  /** Requests made, including retries. */
  readonly attempts: number;
  /**
   * `created`: the server stored the object and said so.
   * `reconciled`: a retry found the object already stored by an earlier
   * attempt of this upload, and the backend's size and SHA-256 matched.
   */
  readonly outcome: 'created' | 'reconciled';
}

export interface BackupDownloadOptions {
  signal?: AbortSignal;
  /** Exact size the object must have, from trusted metadata (for example {@link BackupObject.size}). */
  expectedSize?: number;
  /** Refuse an object larger than this. Defaults to the transport's limit. */
  maxBytes?: number;
}

/**
 * A download in progress. Read {@link body} once, into a file you then verify
 * and restore: `body.pipeTo(await handle.createWritable())` for an OPFS file
 * in a browser; on Node,
 * `pipeline(Readable.fromWeb(body), fs.createWriteStream(path))` (not
 * `Writable.toWeb`, whose queue counts chunks and can buffer most of the
 * file when the disk is slower than the network). The body errors with a
 * {@link BackupTransportError} if the connection drops, or if the object turns
 * out shorter or longer than its declared size. A download that fails part-way
 * is not resumed: discard the partial file and download again.
 *
 * Arriving intact is not authenticity. Only TDBK verification proves the bytes
 * are a backup made with your key.
 */
export interface BackupDownload {
  readonly key: string;
  /** Declared size: `expectedSize`, else the backend's size, else `Content-Length`. `null` when unknown. */
  readonly size: number | null;
  /** Requests made, including retries. */
  readonly attempts: number;
  readonly body: ReadableStream<Uint8Array>;
}

export interface BackupListOptions {
  prefix?: string;
  signal?: AbortSignal;
}

/**
 * The transport contract. The reference implementation is
 * {@link createPresignedHttpTransport}; an application may implement it
 * itself, for example on React Native with its own native upload module, where
 * `Source` and `Download` are file paths or URIs.
 *
 * There is deliberately no `delete`: removing backups is retention policy and
 * belongs to the application's backend.
 */
export interface BackupTransport<Source = BackupUploadSource, Download = BackupDownload> {
  upload(key: string, source: Source, options?: BackupUploadOptions): Promise<BackupUploadResult>;
  download(key: string, options?: BackupDownloadOptions): Promise<Download>;
  list(options?: BackupListOptions): Promise<BackupObject[]>;
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

export type BackupTransportErrorCode =
  /** The caller's signal aborted the operation. */
  | 'aborted'
  /** The connection failed or dropped. */
  | 'network'
  /** An HTTP status with no more specific code. See {@link BackupTransportError.status}. */
  | 'http'
  /** 401, still refused after one fresh URL. */
  | 'unauthorized'
  /** 403, still refused after one fresh URL. */
  | 'forbidden'
  /** The signed URL had expired, and so had a fresh one. Check the device clock and the URL lifetime. */
  | 'expired'
  | 'not-found'
  /** Another object already holds this key. Nothing was overwritten. */
  | 'already-exists'
  /** An earlier attempt may have stored the object, and that could not be confirmed or ruled out. */
  | 'outcome-unknown'
  /** The artifact or object exceeds the configured size limit. */
  | 'too-large'
  /** The download ended before its declared size. */
  | 'truncated'
  /** The download ran past its declared size. */
  | 'oversized'
  /** The server redirected. Redirects are refused, so a signed request is never replayed elsewhere. */
  | 'redirect'
  /** The URL is not HTTPS, and its host is not one of `insecureHttpHosts`. */
  | 'insecure-url'
  /** The URL does not parse, or carries a username or password. */
  | 'invalid-url'
  /** The backend's answer, or the server's response, is not usable. */
  | 'invalid-response';

/**
 * Every failure of a transfer. Its message never contains a URL, a query
 * string, a header value or a response body, so it is safe to log.
 */
export class BackupTransportError extends Error {
  override readonly name = 'BackupTransportError';
  readonly code: BackupTransportErrorCode;
  /** HTTP status of the last response, if there was one. */
  readonly status: number | undefined;
  /** Requests made before giving up. */
  readonly attempts: number;
  /**
   * Uploads only. `not-stored`: no attempt stored the object. `unknown`: an
   * attempt may have stored it; check with your backend before assuming
   * either way. Never "stored": a stored upload resolves.
   */
  readonly upload: 'not-stored' | 'unknown' | undefined;

  constructor(
    code: BackupTransportErrorCode,
    message: string,
    details: { status?: number; attempts?: number; upload?: 'not-stored' | 'unknown'; cause?: unknown } = {},
  ) {
    super(message);
    // Set by hand: the package targets ES2020, whose Error has no options.
    if (details.cause !== undefined) {
      Object.defineProperty(this, 'cause', { value: details.cause, configurable: true, writable: true });
    }
    this.code = code;
    this.status = details.status;
    this.attempts = details.attempts ?? 0;
    this.upload = details.upload;
  }
}

// ---------------------------------------------------------------------------
// Object names
// ---------------------------------------------------------------------------

const ID_RE = /^[A-Za-z0-9_-]{16,128}$/;
const PREFIX_SEGMENT_RE = /^[A-Za-z0-9._-]+$/;

/**
 * A new, unique object key for one backup: `{prefix}{id}.tdbk`.
 *
 * `id` is the backup's own id (hex) when given, so uploading the same
 * artifact twice targets the same key; otherwise 128 random bits. The key
 * carries no database, collection or document names. `prefix` is the
 * application's own, for example `users/7f3a…/`: keep it free of anything
 * sensitive, since object keys show up in provider logs and listings.
 *
 * A unique key is not provider-level immutability: that needs conditional
 * writes (`If-None-Match: *`), which the reference transport sends by
 * default, or object lock on the bucket.
 */
export function createBackupObjectKey(options: { prefix?: string; backupId?: string } = {}): string {
  const prefix = options.prefix ?? '';
  if (typeof prefix !== 'string') throw new TypeError('prefix must be a string');
  if (prefix !== '') {
    if (!prefix.endsWith('/')) throw new TypeError("prefix must end with '/'");
    for (const seg of prefix.slice(0, -1).split('/')) {
      if (!PREFIX_SEGMENT_RE.test(seg) || seg === '.' || seg === '..') {
        throw new TypeError("prefix segments may hold only letters, digits, '.', '_' and '-', and may not be '.' or '..'");
      }
    }
  }
  let id: string;
  if (options.backupId !== undefined) {
    if (typeof options.backupId !== 'string' || !ID_RE.test(options.backupId)) {
      throw new TypeError('backupId must be 16 to 128 letters, digits, - or _');
    }
    id = options.backupId;
  } else {
    const c = (globalThis as { crypto?: { getRandomValues?: (a: Uint8Array) => Uint8Array } }).crypto;
    if (!c || typeof c.getRandomValues !== 'function') {
      throw new TypeError('no crypto.getRandomValues here: pass the backup id as backupId');
    }
    const bytes = c.getRandomValues(new Uint8Array(16));
    id = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  }
  return `${prefix}${id}.tdbk`;
}
