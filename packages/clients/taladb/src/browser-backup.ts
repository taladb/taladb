// Encrypted backup and restore for browser (OPFS) databases. v0.14.0 M4-A.
// PROVISIONAL until v0.14.0 is released.
//
// Every artifact byte is produced and checked by the engine (WASM) inside a
// worker. This module only moves bytes between the application and that
// worker, reports progress and honours AbortSignal. It never reads, writes or
// interprets the backup format itself.

/** Exactly one of `passphrase` or `key` (32 bytes of key material). */
export type BackupKeyOptions =
  | { passphrase: string; key?: undefined }
  | { key: Uint8Array; passphrase?: undefined };

/** Progress of a backup, verification or restore. */
export interface BackupProgress {
  stage: 'backup' | 'verify' | 'restore';
  /** Artifact bytes written (backup) or read (verify, restore) so far. */
  bytes: number;
  /** Artifact size, when known in advance (verify and restore of a Blob). */
  totalBytes: number | null;
  /** Backup only: tables and entries copied from the snapshot so far. */
  tablesDone?: number;
  tablesTotal?: number;
  entriesDone?: number;
}

export type BackupOptions = BackupKeyOptions & {
  /** PBKDF2-SHA256 iterations for a passphrase, 600,000 (default) to 2,000,000. */
  iterations?: number;
  signal?: AbortSignal;
  onProgress?: (progress: BackupProgress) => void;
  /**
   * Payload bytes per step, the unit of work between other database
   * operations (default 1 MiB). It bounds bytes, not time: a step can take
   * longer on a slow device or with large records.
   */
  stepBytes?: number;
};

/** What a backup's manifest records (authenticated). */
export interface BackupManifestInfo {
  /** TalaDB version that wrote the backup. */
  producer: string;
  storageSchema: number;
  /** Whether the source database was encrypted at rest. */
  sourceEncrypted: boolean;
  createdAt: Date;
}

/**
 * A completed, encrypted backup (`.tdbk`) in a browser. Returned only after
 * the final chunk was written (and, in OPFS, flushed). The application owns
 * it: upload it, offer it as a download, then call `remove()`. TalaDB never
 * deletes it on its own.
 *
 * - `kind: 'opfs'`: stored in the origin's private file system (OPFS) under
 *   `.taladb-backups/`; `file` is OPFS-backed and streamed from disk.
 * - `kind: 'memory'` (the IndexedDB fallback, in a browser without OPFS):
 *   `file` holds the artifact in memory, at most about 33 MiB (the
 *   fallback's 32 MiB database limit). Nothing is stored; `remove()` only
 *   lets it be garbage-collected once the application drops `file` too.
 */
export interface BackupArtifact {
  /** React Native and Node.js return a `NativeBackupArtifact` (`kind: 'native-file'`) instead. */
  readonly kind: 'opfs' | 'memory';
  /** Streamable (`file.stream()`). OPFS-backed for `'opfs'`; in memory for `'memory'`. */
  readonly file: File;
  /** File name, `<random>.tdbk`. */
  readonly name: string;
  readonly size: number;
  /** The backup's 16-byte id, hex. Authenticated inside the artifact. */
  readonly backupId: string;
  readonly tables: number;
  readonly entries: number;
  /** Delete the artifact from OPFS (`'opfs'`); release it (`'memory'`). */
  remove(): Promise<void>;
}

/** Where an artifact comes from: a Blob or File, or a stream (for example a download). */
export type BackupSource = Blob | ReadableStream<Uint8Array>;

interface ReadOptions {
  /** Most PBKDF2 iterations accepted (default and ceiling 2,000,000). */
  maxIterations?: number;
  /** Largest payload accepted, in bytes. Lowers the default ceiling only. */
  maxBytes?: number;
  signal?: AbortSignal;
  onProgress?: (progress: BackupProgress) => void;
}

export type VerifyBackupOptions = BackupKeyOptions & ReadOptions;

export type RestoreBackupOptions = BackupKeyOptions &
  ReadOptions & {
    /**
     * Encrypt the restored database under this passphrase, with a fresh
     * salt. Independent of the source's encryption and of the backup key.
     */
    destination?: { passphrase?: string };
    /**
     * Allow an encrypted source to become an unencrypted database. Off by
     * default: such a restore is refused before anything is created.
     */
    allowPlaintextDestination?: boolean;
  };

export interface VerifiedBackup {
  backupId: string;
  kdf: { kind: 'pbkdf2-sha256'; iterations: number } | { kind: 'raw-key' };
  manifest: BackupManifestInfo;
  tables: number;
  entries: number;
  payloadBytes: number;
  artifactBytes: number;
}

/**
 * A restored database. Its name was generated for this restore; open it with
 * `openDB(name, { passphrase })` (the destination passphrase, if any) when
 * the application decides to. Nothing switches over automatically, and the
 * database the backup came from is untouched.
 */
export interface RestoredBackup {
  readonly name: string;
  /**
   * Browser: where the database was created, OPFS or (in a browser without
   * OPFS) the IndexedDB fallback; `openDB(name)` in the same browser finds
   * it either way. Absent on React Native and Node.js.
   */
  readonly storage?: 'opfs' | 'indexeddb';
  readonly destinationEncrypted: boolean;
  readonly manifest: BackupManifestInfo;
}

/** What an artifact's header says. NOT authenticated: anyone can write a header. */
export interface BackupHeaderInfo {
  containerVersion: number;
  payloadFormat: number;
  chunkSize: number;
  kdf: { kind: 'pbkdf2-sha256'; iterations: number } | { kind: 'raw-key' };
  backupId: string;
  authenticated: false;
}

/** The subset of the worker proxy this module needs. */
export interface ToolPort {
  send<T = unknown>(op: string, args?: Record<string, unknown>, transfer?: Transferable[]): Promise<T>;
}

export interface ToolWorker {
  port: ToolPort;
  terminate(): void;
}

const MiB = 1024 * 1024;
/** Largest chunk handed to the worker at once: bounds transient copies. */
const MAX_PUSH = MiB;
const HEADER_LEN = 96;

export function unsupportedBackup(): Error {
  return new Error(
    'TalaDB encrypted backup and restore are not available here. They need a browser worker (OPFS, or the ' +
      'IndexedDB fallback within its limits), React Native, or Node.js with @taladb/node. Nothing was done.',
  );
}

function abortError(signal: AbortSignal): Error {
  const reason = signal.reason;
  if (reason instanceof Error) return reason;
  const e = new Error('TalaDB backup operation aborted');
  e.name = 'AbortError';
  return e;
}

/**
 * End a job after `error` and return what the caller should get: `error`, or,
 * when the worker could not remove the job's temporary files, an error that
 * also names them. A job that already ended in the worker has reported this in
 * `error` itself; a backup whose owning tab went away has not, and leaves its
 * encrypted partial file.
 *
 * An abort is reported as one only when the worker confirms that nothing is
 * left: not when another tab has taken the storage over. When the worker does
 * not answer at all, any error says that files may remain.
 */
async function endJob(
  port: ToolPort, op: 'backupCancel' | 'restoreCancel', jobId: string, error: unknown, signal: AbortSignal | undefined,
): Promise<unknown> {
  const ended = await port.send<{ cancelled?: boolean; leftover?: string | null } | null>(op, { jobId }).catch(() => null);
  const message = error instanceof Error ? error.message : String(error);
  if (ended?.leftover) return new Error(`${message}, but it ${ended.leftover}`);
  const aborted = signal?.aborted && (error === signal.reason || (error as { name?: string } | null)?.name === 'AbortError');
  if (ended?.cancelled || (ended && !aborted)) return error;
  return new Error(`${message}, but the storage worker did not confirm that its temporary files were removed; they may remain`);
}

/** Transfer a raw key copy instead of cloning it, so no second copy stays in this context. */
function keyTransfer(key: { rawKey?: Uint8Array }): Transferable[] {
  return key.rawKey ? [key.rawKey.buffer as ArrayBuffer] : [];
}

function keyArgs(options: BackupKeyOptions | undefined): { passphrase?: string; rawKey?: Uint8Array } {
  if (!options || typeof options !== 'object') throw new TypeError('backup options are required');
  const { passphrase, key } = options as { passphrase?: unknown; key?: unknown };
  if (passphrase !== undefined && key !== undefined) throw new TypeError('pass either passphrase or key, not both');
  if (passphrase !== undefined) {
    if (typeof passphrase !== 'string' || passphrase.length === 0) throw new TypeError('passphrase must be a nonempty string');
    return { passphrase };
  }
  if (key !== undefined) {
    if (!(key instanceof Uint8Array) || key.byteLength !== 32) throw new TypeError('key must be a Uint8Array of 32 bytes');
    // A copy: the caller's buffer is never transferred or detached.
    return { rawKey: key.slice() };
  }
  throw new TypeError('a backup passphrase or key is required');
}

function optionalInt(v: unknown, name: string, min: number, max: number): number | undefined {
  if (v === undefined) return undefined;
  if (typeof v !== 'number' || !Number.isSafeInteger(v) || v < min || v > max) {
    throw new TypeError(`${name} must be an integer from ${min} to ${max}`);
  }
  return v;
}

function manifestInfo(m: { producer: string; storageSchema: number; sourceEncrypted: boolean; createdAtMs: number }): BackupManifestInfo {
  return { producer: m.producer, storageSchema: m.storageSchema, sourceEncrypted: m.sourceEncrypted, createdAt: new Date(m.createdAtMs) };
}

async function backupDirectory(): Promise<FileSystemDirectoryHandle> {
  const root = await navigator.storage.getDirectory();
  return root.getDirectoryHandle('.taladb-backups');
}

/**
 * `db.backup()` for a browser database, over its worker. Once `closing()` is
 * true the backup ends, and removes its partial file, at its next step.
 */
export async function runBackup(port: ToolPort, options: BackupOptions, closing: () => boolean = () => false): Promise<BackupArtifact> {
  const key = keyArgs(options);
  const iterations = optionalInt(options.iterations, 'iterations', 600_000, 2_000_000);
  const stepBytes = optionalInt(options.stepBytes, 'stepBytes', 64 * 1024, 64 * MiB) ?? MiB;
  const { signal, onProgress } = options;
  if (signal?.aborted) throw abortError(signal);
  if (closing()) throw new Error('TalaDB database closed; the backup was not started');
  const begun = await port.send<{ jobId: string }>('backupBegin', { ...key, iterations }, keyTransfer(key));
  const jobId = begun.jobId;
  // IndexedDB fallback only: the artifact's pieces, in order.
  let parts: BlobPart[] = [];
  try {
    for (;;) {
      if (signal?.aborted) throw abortError(signal);
      if (closing()) throw new Error('TalaDB database closed; the backup was cancelled');
      const r = await port.send<{
        state: 'pending' | 'finished';
        progress?: { tablesTotal: number; tablesDone: number; entriesDone: number };
        artifactBytes: number;
        name?: string;
        backupId?: string;
        tables?: number;
        entries?: number;
        /** IndexedDB fallback: the artifact bytes this step wrote. */
        chunk?: Uint8Array<ArrayBuffer>;
        memory?: boolean;
      }>('backupStep', { jobId, maxBytes: stepBytes });
      if (r.chunk && r.chunk.byteLength > 0) parts.push(r.chunk);
      if (r.state === 'pending') {
        onProgress?.({
          stage: 'backup', bytes: r.artifactBytes, totalBytes: null,
          tablesDone: r.progress?.tablesDone, tablesTotal: r.progress?.tablesTotal, entriesDone: r.progress?.entriesDone,
        });
        continue;
      }
      const name = r.name as string;
      if (r.memory) {
        // IndexedDB fallback: the artifact was assembled here, step by step.
        let held: BlobPart[] | null = parts;
        const file = new File(held, name, { type: 'application/octet-stream' });
        held = null;
        parts = [];
        onProgress?.({ stage: 'backup', bytes: r.artifactBytes, totalBytes: r.artifactBytes, tablesDone: r.tables, tablesTotal: r.tables, entriesDone: r.entries });
        return {
          kind: 'memory', file, name, size: file.size, backupId: r.backupId as string,
          tables: r.tables as number, entries: r.entries as number,
          remove: async () => {},
        };
      }
      let file: File;
      try {
        file = await (await (await backupDirectory()).getFileHandle(name)).getFile();
      } catch (e) {
        // Complete, but it cannot be handed over: do not leave it orphaned.
        await (await backupDirectory()).removeEntry(name).catch(() => {});
        throw e;
      }
      onProgress?.({ stage: 'backup', bytes: r.artifactBytes, totalBytes: r.artifactBytes, tablesDone: r.tables, tablesTotal: r.tables, entriesDone: r.entries });
      return {
        kind: 'opfs', file, name, size: file.size, backupId: r.backupId as string,
        tables: r.tables as number, entries: r.entries as number,
        remove: async () => {
          try { await (await backupDirectory()).removeEntry(name); }
          catch (e) { if ((e as { name?: string })?.name !== 'NotFoundError') throw e; }
        },
      };
    }
  } catch (e) {
    // The job removes its own partial file; nothing incomplete is returned.
    throw await endJob(port, 'backupCancel', jobId, e, signal);
  }
}

/** Feed `source` to a tool job, chunk by chunk, awaiting each push. */
async function pump(port: ToolPort, op: 'verifyPush' | 'restorePush', jobId: string, source: BackupSource, stage: 'verify' | 'restore', options: ReadOptions): Promise<void> {
  const totalBytes = typeof Blob !== 'undefined' && source instanceof Blob ? source.size : null;
  const stream = typeof Blob !== 'undefined' && source instanceof Blob ? source.stream() : source;
  if (!stream || typeof (stream as ReadableStream).getReader !== 'function') throw new TypeError('source must be a Blob, File or ReadableStream');
  const reader = (stream as ReadableStream<Uint8Array>).getReader();
  const signal = options.signal;
  // A stalled source must not hold the worker, its lock and its staging after
  // an abort: the pending read is raced against the signal.
  const aborted = signal
    ? new Promise<never>((_, reject) => signal.addEventListener('abort', () => reject(abortError(signal)), { once: true }))
    : null;
  aborted?.catch(() => {});
  let bytes = 0;
  try {
    for (;;) {
      if (signal?.aborted) throw abortError(signal);
      const { value, done } = await (aborted ? Promise.race([reader.read(), aborted]) : reader.read());
      if (done) return;
      if (!(value instanceof Uint8Array)) throw new TypeError('the source stream must produce Uint8Array chunks');
      for (let at = 0; at < value.byteLength; at += MAX_PUSH) {
        // Copy into a buffer of its own and transfer it: the source's buffer is
        // never detached, and nothing is held twice for long.
        const part = value.slice(at, Math.min(at + MAX_PUSH, value.byteLength));
        await port.send(op, { jobId, chunk: part.buffer }, [part.buffer]);
        bytes += part.byteLength;
        options.onProgress?.({ stage, bytes, totalBytes });
      }
    }
  } finally {
    reader.cancel().catch(() => {});
  }
}

export async function runVerify(spawn: () => ToolWorker, source: BackupSource, options: VerifyBackupOptions): Promise<VerifiedBackup> {
  const key = keyArgs(options);
  const maxIterations = optionalInt(options.maxIterations, 'maxIterations', 1, 2_000_000);
  const maxBytes = optionalInt(options.maxBytes, 'maxBytes', 0, Number.MAX_SAFE_INTEGER);
  if (options.signal?.aborted) throw abortError(options.signal);
  const tool = spawn();
  try {
    const { jobId } = await tool.port.send<{ jobId: string }>('verifyBegin', { ...key, maxIterations, maxBytes }, keyTransfer(key));
    await pump(tool.port, 'verifyPush', jobId, source, 'verify', options);
    const r = await tool.port.send<Omit<VerifiedBackup, 'manifest'> & { manifest: Parameters<typeof manifestInfo>[0] }>('verifyFinish', { jobId });
    return {
      backupId: r.backupId, kdf: r.kdf, manifest: manifestInfo(r.manifest), tables: r.tables,
      entries: r.entries, payloadBytes: r.payloadBytes, artifactBytes: r.artifactBytes,
    };
  } finally {
    tool.terminate();
  }
}

export async function runRestore(spawn: () => ToolWorker, source: BackupSource, options: RestoreBackupOptions): Promise<RestoredBackup> {
  const key = keyArgs(options);
  const maxIterations = optionalInt(options.maxIterations, 'maxIterations', 1, 2_000_000);
  const maxBytes = optionalInt(options.maxBytes, 'maxBytes', 0, Number.MAX_SAFE_INTEGER);
  const destinationPassphrase = options.destination?.passphrase;
  if (destinationPassphrase !== undefined && (typeof destinationPassphrase !== 'string' || destinationPassphrase.length === 0)) {
    throw new TypeError('destination.passphrase must be a nonempty string');
  }
  if (options.signal?.aborted) throw abortError(options.signal);
  const tool = spawn();
  let jobId: string | null = null;
  try {
    ({ jobId } = await tool.port.send<{ jobId: string }>('restoreBegin', {
      ...key, maxIterations, maxBytes, destinationPassphrase,
      allowPlaintextDestination: options.allowPlaintextDestination === true,
      // Lets the IndexedDB fallback refuse an artifact over its limit before
      // any key derivation.
      sizeHint: typeof Blob !== 'undefined' && source instanceof Blob ? source.size : undefined,
    }, keyTransfer(key)));
    await pump(tool.port, 'restorePush', jobId, source, 'restore', options);
    if (options.signal?.aborted) throw abortError(options.signal);
    const r = await tool.port.send<{ name: string; destinationEncrypted: boolean; storage?: 'opfs' | 'indexeddb'; manifest: Parameters<typeof manifestInfo>[0] }>('restoreFinish', { jobId });
    return { name: r.name, destinationEncrypted: r.destinationEncrypted, storage: r.storage, manifest: manifestInfo(r.manifest) };
  } catch (e) {
    // Removes the job's staging and releases its lock before the worker goes.
    if (jobId !== null) throw await endJob(tool.port, 'restoreCancel', jobId, e, options.signal);
    throw e;
  } finally {
    tool.terminate();
  }
}

/** Reads the first 96 bytes. A stream source is consumed (and cancelled). */
export async function runInspect(spawn: () => ToolWorker, source: BackupSource): Promise<BackupHeaderInfo> {
  let header: Uint8Array;
  if (typeof Blob !== 'undefined' && source instanceof Blob) {
    header = new Uint8Array(await source.slice(0, HEADER_LEN).arrayBuffer());
  } else if (source && typeof (source as ReadableStream).getReader === 'function') {
    const reader = (source as ReadableStream<Uint8Array>).getReader();
    const parts: Uint8Array[] = [];
    let n = 0;
    try {
      while (n < HEADER_LEN) {
        const { value, done } = await reader.read();
        if (done) break;
        parts.push(value);
        n += value.byteLength;
      }
    } finally {
      reader.cancel().catch(() => {});
    }
    header = new Uint8Array(Math.min(n, HEADER_LEN));
    let at = 0;
    for (const p of parts) {
      const take = Math.min(p.byteLength, header.byteLength - at);
      header.set(p.subarray(0, take), at);
      at += take;
      if (at === header.byteLength) break;
    }
  } else {
    throw new TypeError('source must be a Blob, File or ReadableStream');
  }
  const tool = spawn();
  try {
    return await tool.port.send<BackupHeaderInfo>('inspectBackup', { header: header.buffer }, [header.buffer]);
  } finally {
    tool.terminate();
  }
}
