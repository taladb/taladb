// Encrypted backup and restore for React Native (iOS, Android). v0.14.0 M4-B.
// PROVISIONAL until v0.14.0 is released.
//
// The native engine reads and writes every artifact byte itself, on its own
// job threads, from and to files in the app's private storage. This module
// passes only file paths, options and small JSON results across JSI: no
// artifact bytes, no base64, nothing loaded into JavaScript memory. It polls
// job status for progress and forwards AbortSignal as a cancel.
//
// A native artifact is a file path, not a Blob and not a fetch body. Upload
// it with a native file-upload capability (see the guide's React Native
// transport recipe), never by reading it into JavaScript.

import type {
  BackupKeyOptions,
  BackupManifestInfo,
  BackupOptions,
  BackupProgress,
  BackupHeaderInfo,
  RestoreBackupOptions,
  RestoredBackup,
  VerifiedBackup,
  VerifyBackupOptions,
} from './browser-backup';

/** A backup artifact as a file in the app's private storage. */
export interface NativeBackupFile {
  /** Absolute path of a `.tdbk` file. */
  readonly path: string;
}

/**
 * A completed, encrypted backup (`.tdbk`) written by the native engine, on
 * iOS under `Application Support/.taladb-backups/` and on Android under
 * `noBackupFilesDir/.taladb-backups/` (both excluded from the platform's own
 * device backup). Returned only after the final chunk was written, the file
 * synced and its final name linked. The application owns it: upload it with a
 * native file upload, then call `remove()`. TalaDB never deletes it on its own.
 */
export interface NativeBackupArtifact extends NativeBackupFile {
  readonly kind: 'native-file';
  /** File name, `<backup id>.tdbk`. */
  readonly name: string;
  readonly directory: string;
  readonly size: number;
  /** The backup's 16-byte id, hex. Authenticated inside the artifact. */
  readonly backupId: string;
  readonly tables: number;
  readonly entries: number;
  /**
   * Whether the directory entry was synced. `false` only means the name may
   * not survive a power loss (always `false` on Windows, which has no
   * directory sync); the file itself was synced. Absent from older native
   * modules.
   */
  readonly directorySynced?: boolean;
  /** Delete the file. Resolves `false` if it was already gone. */
  remove(): Promise<boolean>;
}

/**
 * Where a backup is written. React Native: default the backup directory.
 * Node.js: required; an existing directory (a relative path is resolved
 * against `process.cwd()`).
 */
export type NativeBackupOptions = BackupOptions & { directory?: string };

/**
 * Where a restore publishes. React Native: default the database directory.
 * Node.js: required; an existing directory.
 */
export type NativeRestoreBackupOptions = RestoreBackupOptions & { directory?: string };

/**
 * A database restored on React Native. Open it with
 * `TalaDBModule.initialize(restored.name, config)` (with the destination
 * passphrase in the config, if any) when the application decides to.
 */
export interface NativeRestoredBackup extends RestoredBackup {
  /** Absolute path of the new database file. */
  readonly path: string;
  /**
   * Staging names that could not be removed after publication: second names
   * for the published files, safe to delete. Usually empty.
   */
  readonly leftovers: string[];
}

/** `global.__TalaDBTools__`, installed by `@taladb/react-native`. */
interface ToolsHost {
  callAsync(op: string, args: unknown[]): Promise<any>;
  call(op: string, args: unknown[]): any;
  readonly databaseDirectory: string;
  readonly backupDirectory: string;
}

/** The part of `global.__TalaDB__` a backup uses. */
export interface NativeBackupHost {
  callAsync?(op: string, args: unknown[]): Promise<any>;
}

function tools(): ToolsHost {
  const g = globalThis as { __TalaDBTools__?: ToolsHost; __TalaDBToolsError__?: unknown };
  const t = g.__TalaDBTools__;
  if (!t) {
    const e = new Error(
      'TalaDB backup is not available: call TalaDBModule.installBackupTools() (or TalaDBModule.initialize()) ' +
        'from @taladb/react-native first, with a native module that includes backup support. Nothing was done.',
    );
    if (g.__TalaDBToolsError__ !== undefined) (e as Error & { cause?: unknown }).cause = g.__TalaDBToolsError__;
    throw e;
  }
  return t;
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

/** The native layer rejects with a string; give callers an Error. */
function asError(e: unknown): Error {
  return e instanceof Error ? e : new Error(String(e));
}

const HEX = '0123456789abcdef';

/**
 * The key, as the native call takes it. A raw key crosses JSI as a hex
 * string: JavaScript strings cannot be erased, so prefer a key the app keeps
 * in the platform keystore and hands over only for the call.
 */
function keyArgs(options: BackupKeyOptions | undefined): { passphrase?: string; rawKeyHex?: string } {
  if (!options || typeof options !== 'object') throw new TypeError('backup options are required');
  const { passphrase, key } = options as { passphrase?: unknown; key?: unknown };
  if (passphrase !== undefined && key !== undefined) throw new TypeError('pass either passphrase or key, not both');
  if (passphrase !== undefined) {
    if (typeof passphrase !== 'string' || passphrase.length === 0) throw new TypeError('passphrase must be a nonempty string');
    return { passphrase };
  }
  if (key !== undefined) {
    if (!(key instanceof Uint8Array) || key.byteLength !== 32) throw new TypeError('key must be a Uint8Array of 32 bytes');
    let hex = '';
    for (const b of key) hex += HEX[b >> 4] + HEX[b & 15];
    return { rawKeyHex: hex };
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

function optionalDirectory(v: unknown, fallback: () => string): string {
  if (v === undefined) return fallback();
  if (typeof v !== 'string' || !v.startsWith('/')) throw new TypeError('directory must be an absolute path');
  return v;
}

function sourcePath(source: unknown): string {
  const path = (source as { path?: unknown } | null)?.path;
  if (typeof path !== 'string' || !path.startsWith('/')) {
    throw new TypeError(
      'On React Native a backup source is a native file: pass { path } with an absolute path ' +
        '(a NativeBackupArtifact, or a file your app downloaded). Blobs and streams are browser-only.',
    );
  }
  return path;
}

function manifestInfo(m: { producer: string; storageSchema: number; sourceEncrypted: boolean; createdAtMs: number }): BackupManifestInfo {
  return { producer: m.producer, storageSchema: m.storageSchema, sourceEncrypted: m.sourceEncrypted, createdAt: new Date(m.createdAtMs) };
}

let sequence = 0;

/** A job id the native layer accepts: 1–64 of [A-Za-z0-9_-]. Unique while live. */
function newJobId(): string {
  sequence = (sequence + 1) % 0x7fffffff;
  return `rn-${Date.now().toString(36)}-${sequence.toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

interface Status {
  state: 'running' | 'unknown';
  stage?: string;
  bytes?: number;
  totalBytes?: number | null;
  tablesDone?: number;
  tablesTotal?: number;
  entriesDone?: number;
}

function progressOf(stage: BackupProgress['stage'], s: Status): BackupProgress {
  const p: BackupProgress = { stage, bytes: s.bytes ?? 0, totalBytes: s.totalBytes ?? null };
  if (stage === 'backup') {
    p.tablesDone = s.tablesDone;
    p.tablesTotal = s.tablesTotal;
    p.entriesDone = s.entriesDone;
  }
  return p;
}

const POLL_MS = 100;

/**
 * Run one native job: start it, report progress by polling its status, and
 * turn an abort into a native cancel. The cancel is honoured within one step;
 * the job then removes everything it created, and the result rejects with an
 * `AbortError`. A job that ended any other way keeps its own result or error
 * (see `wasCancelled`), however late or often the signal is aborted.
 */
async function runJob<T>(
  t: ToolsHost,
  stage: BackupProgress['stage'],
  options: { signal?: AbortSignal; onProgress?: (p: BackupProgress) => void },
  start: (jobId: string) => Promise<T>,
): Promise<T> {
  const { signal, onProgress } = options;
  if (signal?.aborted) throw abortError(signal);
  const jobId = newJobId();
  const running = start(jobId);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let done = false;
  const poll = () => {
    if (done) return;
    try {
      const s = t.call('toolJobStatus', [jobId]) as Status;
      if (s.state === 'running') onProgress?.(progressOf(stage, s));
    } catch {
      // Progress is advisory; the job's own result reports failures.
    }
    timer = setTimeout(poll, POLL_MS);
  };
  if (onProgress) timer = setTimeout(poll, POLL_MS);
  const onAbort = () => {
    try {
      t.call('toolJobCancel', [jobId]);
    } catch {
      // The job ended meanwhile; its result stands.
    }
  };
  signal?.addEventListener('abort', onAbort, { once: true });
  try {
    return await running;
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

/** `db.backup()` on React Native. */
export async function runNativeBackup(
  native: NativeBackupHost,
  options: NativeBackupOptions,
  isClosed: () => boolean,
): Promise<NativeBackupArtifact> {
  if (isClosed()) throw new Error('TalaDB database is closed');
  if (typeof native.callAsync !== 'function') {
    throw new Error('backup requires a newer @taladb/react-native binary; rebuild the native module');
  }
  const t = tools();
  const key = keyArgs(options);
  const request = {
    ...key,
    directory: optionalDirectory(options.directory, () => t.backupDirectory),
    iterations: optionalInt(options.iterations, 'iterations', 600_000, 2_000_000),
    stepBytes: optionalInt(options.stepBytes, 'stepBytes', 1, 64 * 1024 * 1024),
  };
  const r = await runJob(t, 'backup', options, (jobId) =>
    // Not through the database's ordered queue: reads and writes go on
    // while the backup runs, and it captures the moment it started.
    native.callAsync!('backupToFile', [{ ...request, jobId }]),
  );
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
    directorySynced: typeof r.directorySynced === 'boolean' ? r.directorySynced : undefined,
    remove: async () => t.call('removeBackupArtifact', [{ path }]) as boolean,
  };
}

/** `verifyBackup()` on React Native. */
export async function runNativeVerify(source: NativeBackupFile, options: VerifyBackupOptions): Promise<VerifiedBackup> {
  const t = tools();
  const request = {
    ...keyArgs(options),
    source: sourcePath(source),
    maxIterations: optionalInt(options.maxIterations, 'maxIterations', 1, 2_000_000),
    maxBytes: optionalInt(options.maxBytes, 'maxBytes', 1, Number.MAX_SAFE_INTEGER),
  };
  const r = await runJob(t, 'verify', options, (jobId) => t.callAsync('verifyBackup', [{ ...request, jobId }]));
  return {
    backupId: r.backupId,
    kdf: r.kdf,
    manifest: manifestInfo(r.manifest),
    tables: r.tables,
    entries: r.entries,
    payloadBytes: r.payloadBytes,
    artifactBytes: r.artifactBytes,
  };
}

/** `restoreBackup()` on React Native. Always a new database; never a replacement. */
export async function runNativeRestore(source: NativeBackupFile, options: NativeRestoreBackupOptions): Promise<NativeRestoredBackup> {
  const t = tools();
  const destination = options.destination?.passphrase;
  if (destination !== undefined && (typeof destination !== 'string' || destination.length === 0)) {
    throw new TypeError('destination.passphrase must be a nonempty string');
  }
  if (options.allowPlaintextDestination !== undefined && typeof options.allowPlaintextDestination !== 'boolean') {
    throw new TypeError('allowPlaintextDestination must be a boolean');
  }
  const request = {
    ...keyArgs(options),
    source: sourcePath(source),
    directory: optionalDirectory(options.directory, () => t.databaseDirectory),
    destination: destination === undefined ? undefined : { passphrase: destination },
    allowPlaintextDestination: options.allowPlaintextDestination,
    maxIterations: optionalInt(options.maxIterations, 'maxIterations', 1, 2_000_000),
    maxBytes: optionalInt(options.maxBytes, 'maxBytes', 1, Number.MAX_SAFE_INTEGER),
  };
  const r = await runJob(t, 'restore', options, (jobId) => t.callAsync('restoreBackup', [{ ...request, jobId }]));
  return {
    name: r.name,
    path: r.path,
    destinationEncrypted: r.destinationEncrypted,
    manifest: manifestInfo(r.manifest),
    leftovers: r.leftovers ?? [],
  };
}

/** `inspectBackup()` on React Native: the unauthenticated header only. */
export async function runNativeInspect(source: NativeBackupFile): Promise<BackupHeaderInfo> {
  const t = tools();
  const r = await t.callAsync('inspectBackup', [{ source: sourcePath(source) }]).catch((e: unknown) => {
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
 * React Native: delete a backup file, such as a downloaded artifact once it
 * was restored. Only a regular file named `*.tdbk` or `*.tdbk.partial`
 * whose content is a TDBK artifact or the beginning of one is removed, so
 * this cannot delete a database or an unrelated file. Resolves `false` if it
 * was already gone.
 */
export async function runNativeRemoveBackupFile(file: NativeBackupFile): Promise<boolean> {
  const t = tools();
  try {
    return t.call('removeBackupArtifact', [{ path: sourcePath(file) }]) as boolean;
  } catch (e) {
    throw asError(e);
  }
}
