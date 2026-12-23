// Encrypted backup and restore for Node.js. v0.14.0 M4-C.
// PROVISIONAL until v0.14.0 is released.
//
// The native engine (@taladb/node) reads and writes every artifact byte
// itself, on a thread of its own per job, from and to files. This module
// passes only paths, options and small results across N-API: no artifact
// bytes, no base64, no Buffer of the file. Key derivation, encryption,
// verification, restore and publication never run on the event loop. It
// polls job status for progress and forwards AbortSignal as a cancel.
//
// The file layer is the same one React Native uses (core
// `taladb::backup::files`), so artifacts and restored databases follow the
// same rules on both. Upload an artifact with
// `fs.openAsBlob(artifact.path)` and `taladb/backup` (see the guide), never
// by reading it into memory.

import type {
  BackupHeaderInfo,
  BackupKeyOptions,
  BackupManifestInfo,
  BackupProgress,
  VerifiedBackup,
  VerifyBackupOptions,
} from './browser-backup';
import type {
  NativeBackupArtifact,
  NativeBackupFile,
  NativeBackupOptions,
  NativeRestoreBackupOptions,
  NativeRestoredBackup,
} from './native-backup';

interface NodeJobStatus {
  stage: 'backup' | 'verify' | 'restore';
  bytes: number;
  totalBytes: number | null;
  tablesDone: number;
  tablesTotal: number;
  entriesDone: number;
}

interface NodeJob {
  status(): NodeJobStatus;
  cancel(): void;
}

interface NodeStarted {
  job: NodeJob;
  result: Promise<any>;
}

/** The part of `@taladb/node`'s module a backup uses (0.14.0 and later). */
export interface NodeBackupModule {
  startVerifyBackup?(options: Record<string, unknown>): NodeStarted;
  startRestoreBackup?(options: Record<string, unknown>): NodeStarted;
  inspectBackupFile?(source: string): Promise<any>;
  removeBackupFile?(path: string): Promise<boolean>;
}

/** The part of an open `TalaDbNode` a backup uses. */
export interface NodeBackupHost {
  startBackup?(options: Record<string, unknown>): NodeStarted;
}

function outdated(): Error {
  return new Error(
    'TalaDB backup needs @taladb/node 0.14.0 or later with backup support; the installed native module has none. Nothing was done.',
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
 * Whether `e` is the engine's own cancellation error: the job stopped because
 * it was cancelled, published nothing and removed what it created. Only that
 * becomes an `AbortError`. Every other error is the job's real outcome, and an
 * abort does not replace it: temporary files it could not remove, a restore
 * that published its database and then failed, or a failure that came before
 * the abort. The whole message is compared, so a path or another error that
 * contains the words does not match. Matches `CANCELLED_MESSAGE` in the Rust
 * core, alone or behind the prefixes of an engine error (`InvalidOperation: `
 * from Node.js only).
 */
function wasCancelled(e: Error): boolean {
  return /^(InvalidOperation: )?(invalid operation: )?backup job was cancelled$/.test(e.message);
}

/**
 * An error made in another realm (Jest runs the client in a `vm` context, the
 * native module outside it) is not `instanceof` this one's `Error`.
 */
function asError(e: unknown): Error {
  if (e instanceof Error || Object.prototype.toString.call(e) === '[object Error]') return e as Error;
  return new Error(String(e));
}

/**
 * The key, as the native call takes it. A raw key is copied into a buffer
 * that is overwritten as soon as the native side has taken its own
 * (zeroizing) copy, which happens before `start` returns. JavaScript strings
 * cannot be erased: prefer a raw key held in a secret store.
 */
function withKey<T>(options: BackupKeyOptions | undefined, start: (key: { passphrase?: string; rawKey?: Uint8Array }) => T): T {
  if (!options || typeof options !== 'object') throw new TypeError('backup options are required');
  const { passphrase, key } = options as { passphrase?: unknown; key?: unknown };
  if (passphrase !== undefined && key !== undefined) throw new TypeError('pass either passphrase or key, not both');
  if (passphrase !== undefined) {
    if (typeof passphrase !== 'string' || passphrase.length === 0) throw new TypeError('passphrase must be a nonempty string');
    return start({ passphrase });
  }
  if (key !== undefined) {
    if (!(key instanceof Uint8Array) || key.byteLength !== 32) throw new TypeError('key must be a Uint8Array of 32 bytes');
    const B = (globalThis as { Buffer?: { from(a: Uint8Array): Uint8Array } }).Buffer;
    const copy = B ? B.from(key) : key.slice();
    try {
      return start({ rawKey: copy });
    } finally {
      copy.fill(0);
    }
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

/** A nonempty path. Relative paths are resolved natively against `process.cwd()`. */
function pathArg(v: unknown, name: string): string {
  if (typeof v !== 'string' || v.length === 0 || v.includes('\0')) {
    throw new TypeError(`${name} must be a nonempty path string`);
  }
  return v;
}

function sourcePath(source: unknown): string {
  const path = (source as { path?: unknown } | null)?.path;
  if (typeof path !== 'string' || path.length === 0) {
    throw new TypeError(
      'On Node.js a backup source is a file: pass { path } (a NativeBackupArtifact, or a file you downloaded). ' +
        'Blobs and streams are browser-only; write a download to a file first.',
    );
  }
  return pathArg(path, 'source path');
}

function directoryArg(v: unknown, what: string): string {
  if (v === undefined) {
    throw new TypeError(`On Node.js, ${what} needs a directory: pass { directory } (an existing directory). Nothing was done.`);
  }
  return pathArg(v, 'directory');
}

function manifestInfo(m: { producer: string; storageSchema: number; sourceEncrypted: boolean; createdAtMs: number }): BackupManifestInfo {
  return { producer: m.producer, storageSchema: m.storageSchema, sourceEncrypted: m.sourceEncrypted, createdAt: new Date(m.createdAtMs) };
}

function progressOf(s: NodeJobStatus): BackupProgress {
  const p: BackupProgress = { stage: s.stage, bytes: s.bytes, totalBytes: s.totalBytes };
  if (s.stage === 'backup') {
    p.tablesDone = s.tablesDone;
    p.tablesTotal = s.tablesTotal;
    p.entriesDone = s.entriesDone;
  }
  return p;
}

const POLL_MS = 100;

/**
 * Run one native job: report progress by polling its status and turn an
 * abort into a native cancel. The job stops at its next step (key derivation
 * cannot be interrupted), removes what it created, and the result rejects with
 * an `AbortError`. A job that ended any other way keeps its own result or error
 * (see `wasCancelled`), however late or often the signal is aborted.
 */
async function runJob<T>(
  options: { signal?: AbortSignal; onProgress?: (p: BackupProgress) => void },
  start: () => NodeStarted,
  finish: (raw: any) => T,
): Promise<T> {
  const { signal, onProgress } = options;
  if (signal?.aborted) throw abortError(signal);
  const { job, result } = start();
  let timer: ReturnType<typeof setTimeout> | undefined;
  let done = false;
  const poll = () => {
    if (done) return;
    try {
      onProgress?.(progressOf(job.status()));
    } catch {
      // Progress is advisory (a throwing callback included); the job's own
      // result reports failures.
    }
    timer = setTimeout(poll, POLL_MS);
    // The job's own promise keeps the process alive, not the progress timer.
    (timer as { unref?: () => void }).unref?.();
  };
  if (onProgress) {
    timer = setTimeout(poll, POLL_MS);
    (timer as { unref?: () => void }).unref?.();
  }
  const onAbort = () => job.cancel();
  signal?.addEventListener('abort', onAbort, { once: true });
  try {
    return finish(await result);
  } catch (e) {
    const error = asError(e);
    if (signal?.aborted && wasCancelled(error)) throw abortError(signal);
    throw error;
  } finally {
    done = true;
    if (timer !== undefined) clearTimeout(timer);
    signal?.removeEventListener('abort', onAbort);
  }
}

/** `db.backup()` on Node.js. */
export async function runNodeBackup(
  db: NodeBackupHost,
  module: NodeBackupModule,
  options: NativeBackupOptions,
  isClosed: () => boolean,
): Promise<NativeBackupArtifact> {
  if (isClosed()) throw new Error('TalaDB database is closed');
  if (typeof db.startBackup !== 'function') throw outdated();
  const directory = directoryArg(options?.directory, 'a backup');
  const iterations = optionalInt(options.iterations, 'iterations', 600_000, 2_000_000);
  const stepBytes = optionalInt(options.stepBytes, 'stepBytes', 1, 64 * 1024 * 1024);
  return runJob(
    options,
    // Not through any queue: reads and writes go on while the backup runs,
    // and it captures what was committed when its snapshot was taken.
    () => withKey(options, (key) => db.startBackup!({ ...key, directory, iterations, stepBytes })),
    (r) => {
      const path = r.path as string;
      return {
        kind: 'native-file',
        path,
        name: r.name as string,
        directory: r.directory as string,
        size: r.size as number,
        backupId: r.backupId as string,
        tables: r.tables as number,
        entries: r.entries as number,
        directorySynced: r.directorySynced as boolean,
        remove: () => runNodeRemoveBackupFile(module, { path }),
      };
    },
  );
}

/** `verifyBackup()` on Node.js. */
export async function runNodeVerify(module: NodeBackupModule, source: NativeBackupFile, options: VerifyBackupOptions): Promise<VerifiedBackup> {
  if (typeof module.startVerifyBackup !== 'function') throw outdated();
  const request = {
    source: sourcePath(source),
    maxIterations: optionalInt(options?.maxIterations, 'maxIterations', 1, 2_000_000),
    maxBytes: optionalInt(options?.maxBytes, 'maxBytes', 1, Number.MAX_SAFE_INTEGER),
  };
  return runJob(
    options,
    () => withKey(options, (key) => module.startVerifyBackup!({ ...key, ...request })),
    (r) => ({
      backupId: r.backupId,
      kdf: r.kdf,
      manifest: manifestInfo(r.manifest),
      tables: r.tables,
      entries: r.entries,
      payloadBytes: r.payloadBytes,
      artifactBytes: r.artifactBytes,
    }),
  );
}

/** `restoreBackup()` on Node.js. Always a new database; never a replacement. */
export async function runNodeRestore(
  module: NodeBackupModule,
  source: NativeBackupFile,
  options: NativeRestoreBackupOptions,
): Promise<NativeRestoredBackup> {
  if (typeof module.startRestoreBackup !== 'function') throw outdated();
  const destination = options?.destination?.passphrase;
  if (destination !== undefined && (typeof destination !== 'string' || destination.length === 0)) {
    throw new TypeError('destination.passphrase must be a nonempty string');
  }
  if (options?.allowPlaintextDestination !== undefined && typeof options.allowPlaintextDestination !== 'boolean') {
    throw new TypeError('allowPlaintextDestination must be a boolean');
  }
  const request = {
    source: sourcePath(source),
    directory: directoryArg(options?.directory, 'a restore'),
    destinationPassphrase: destination,
    allowPlaintextDestination: options.allowPlaintextDestination,
    maxIterations: optionalInt(options.maxIterations, 'maxIterations', 1, 2_000_000),
    maxBytes: optionalInt(options.maxBytes, 'maxBytes', 1, Number.MAX_SAFE_INTEGER),
  };
  return runJob(
    options,
    () => withKey(options, (key) => module.startRestoreBackup!({ ...key, ...request })),
    (r) => ({
      name: r.name,
      path: r.path,
      destinationEncrypted: r.destinationEncrypted,
      manifest: manifestInfo(r.manifest),
      leftovers: r.leftovers ?? [],
    }),
  );
}

/** `inspectBackup()` on Node.js: the unauthenticated header only. */
export async function runNodeInspect(module: NodeBackupModule, source: NativeBackupFile): Promise<BackupHeaderInfo> {
  if (typeof module.inspectBackupFile !== 'function') throw outdated();
  const r = await module.inspectBackupFile(sourcePath(source)).catch((e: unknown) => {
    throw asError(e);
  });
  return {
    containerVersion: r.containerVersion,
    payloadFormat: r.payloadFormat,
    chunkSize: r.chunkSize,
    kdf: r.kdf,
    backupId: r.backupId,
    authenticated: false,
  };
}

/**
 * Node.js: delete a backup file. Only a regular file named `*.tdbk` or
 * `*.tdbk.partial` whose content is a TDBK artifact or the beginning of one
 * is removed. Resolves `false` if it was already gone.
 */
export async function runNodeRemoveBackupFile(module: NodeBackupModule, file: NativeBackupFile): Promise<boolean> {
  if (typeof module.removeBackupFile !== 'function') throw outdated();
  const path = sourcePath(file);
  return module.removeBackupFile(path).catch((e: unknown) => {
    throw asError(e);
  });
}
