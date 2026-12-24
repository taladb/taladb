/**
 * One DedicatedWorker owns each database under a Web Lock. Other tabs send
 * requests to that owner and receive its actual result. They never keep a
 * writable snapshot. Requests are not automatically retried: a timeout can
 * mean the owner committed but its response was lost.
 */
import { adaptiveConfigJson, storageCacheConfigJson } from './cache-config.js';

let wasmReady;
// The instance's exports, for the linear-memory size that backup tools report.
let wasmExports = null;
function loadWasm() {
  wasmReady ??= (async () => {
    const wasm = await import(/* @vite-ignore */ '../pkg/taladb_web.js');
    wasmExports = await wasm.default();
    return wasm;
  })().catch(e => {
    // Do not cache a failed load (for example a 404 after a deploy), so a
    // later takeover can try again.
    wasmReady = undefined;
    throw e;
  });
  return wasmReady;
}
let db = null;
let WorkerDB = null;
let activeDbName = null;
let activeConfigJson = null;
let encrypted = false;
let owner = false;
let epoch = null;
let ownerEpoch = null;
let channel = null;
let releaseLock = null;
let syncHandle = null;
let lockAbort = null;
let closed = false;
let takingOver = false;
let backend = null;
let immediate = true;
let flushMs = 500;
let dirty = false;
let flushTimer = null;
let storageError = null;
let passphrase = null;
// Takeover recovery (B-02): the last failed takeover, and its bounded retry.
let takeoverError = null;
let takeoverTimer = null;
let takeoverFailures = 0;
let takeoverGaveUp = false;
let takeoverRetryMs = 100;
const MAX_TAKEOVER_RETRIES = 5;
let queue = Promise.resolve();
let queued = 0;
let sequence = 0;
const clientId = `${Date.now()}-${Math.random()}`;
const pending = new Map();
const MAX_PENDING = 128;
const MAX_REQUEST_BYTES = 32 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES = 32 * 1024 * 1024;
// IndexedDB fallback backups (M4-C): the artifact of a snapshot within the
// 32 MiB limit, plus room for the container's per-chunk tags, header,
// manifest and trailer (about 0.03 %).
const MAX_IDB_ARTIFACT_BYTES = MAX_SNAPSHOT_BYTES + 1024 * 1024;
const mutations = new Set(['insert', 'insertMany', 'updateOne', 'updateMany', 'deleteOne', 'deleteMany',
  'createIndex', 'dropIndex', 'createCompoundIndex', 'dropCompoundIndex', 'createFtsIndex', 'dropFtsIndex',
  'createVectorIndex', 'dropVectorIndex', 'upgradeVectorIndex', 'setUserVersion']);

function enqueue(work) {
  if (queued >= MAX_PENDING) return Promise.reject(new Error('TalaDB request queue is full'));
  queued++;
  const result = queue.then(work);
  queue = result.catch(() => {}).finally(() => { queued--; });
  return result;
}
function rejectPending(message) {
  for (const p of pending.values()) { clearTimeout(p.timer); p.reject(new Error(message)); }
  pending.clear();
}
// redb latches its file after a failed write or flush: every later call fails
// with "Previous I/O error" until the database is closed and reopened. The
// engine's error text reaches JavaScript unchanged (core error.rs; the strings
// are pinned by core tests), so only these two storage failures match.
// Anchored: other errors can quote caller input (a field name, a filter, an
// _id), and that text must never be mistaken for a storage failure.
const STORAGE_IO_FAILURE = /^storage error: (?:Previous )?I\/O error/;
function isStorageIoFailure(error) {
  return STORAGE_IO_FAILURE.test(String(error?.message ?? error));
}
function announce() {
  channel?.postMessage({ type: 'taladb:owner', epoch, encrypted });
}
function remote(op, args) {
  if (!channel || closed) return Promise.reject(new Error('TalaDB storage owner is unavailable'));
  // This worker holds the lock but has not opened storage yet. No one else can
  // answer, so waiting would only stall the queued takeover behind the timeout.
  if (takingOver) return Promise.reject(new Error('TalaDB storage owner changed; request was not executed'));
  // This tab's takeover failed and no other tab has announced since: there is
  // no owner to send to, so fail at once with the real cause.
  if (takeoverError !== null) return Promise.reject(new Error(`TalaDB storage owner is unavailable; request was not executed. Takeover failed: ${takeoverError}`));
  if (pending.size >= MAX_PENDING) return Promise.reject(new Error('TalaDB remote request queue is full'));
  const id = ++sequence;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pending.delete(id);
      reject(new Error(op === 'hello'
        ? 'TalaDB storage owner did not answer the connection handshake'
        : 'TalaDB owner response timed out; mutation outcome is unknown. Do not blindly retry non-idempotent writes.'));
    }, 30000);
    const message = { type: 'taladb:request', client: clientId, id, epoch: ownerEpoch, op, args };
    // Only the handshake is ever re-sent; other requests (a backup key among
    // them) are not kept here once posted.
    pending.set(id, { resolve, reject, timer, op, message: op === 'hello' ? message : null });
    try { channel.postMessage(message); }
    catch (error) { pending.delete(id); clearTimeout(timer); reject(error); }
  });
}
function connectChannel() {
  if (typeof BroadcastChannel === 'undefined') return;
  channel = new BroadcastChannel(`taladb:${activeDbName}`);
  channel.onmessage = ({ data }) => {
    if (!data || typeof data !== 'object') return;
    if (data.type === 'taladb:owner' && !owner) {
      const changed = ownerEpoch && ownerEpoch !== data.epoch;
      ownerEpoch = data.epoch;
      takeoverError = null;
      // A tab that gave up its takeover rejoins the queue for the next one.
      if (takeoverGaveUp) { takeoverGaveUp = false; takeoverFailures = 0; requestTakeover(); }
      for (const [id, p] of pending) {
        if (p.op === 'hello') {
          // The handshake is read-only, so it is safe to send again. The owner
          // may have dropped it while it was still opening (B-01).
          p.message.epoch = data.epoch;
          channel.postMessage(p.message);
        } else if (changed) {
          pending.delete(id); clearTimeout(p.timer);
          p.reject(new Error('TalaDB storage owner changed; outstanding mutation outcomes are unknown'));
        }
      }
      return;
    }
    if (data.type === 'taladb:response' && data.client === clientId) {
      const p = pending.get(data.id);
      if (!p) return;
      // A handshake answered by an owner that has since been replaced: wait for
      // the answer to the copy sent to the current owner.
      if (p.op === 'hello' && data.result && ownerEpoch && data.result.epoch !== ownerEpoch) return;
      pending.delete(data.id); clearTimeout(p.timer);
      if (data.error) p.reject(new Error(data.error)); else p.resolve(data.result);
      return;
    }
    if (data.type !== 'taladb:request' || !owner || closed) return;
    const respond = result => channel?.postMessage({ type: 'taladb:response', client: data.client, id: data.id, ...result });
    // Encrypted stores intentionally remain single-tab; never return their data
    // through the unauthenticated same-origin BroadcastChannel.
    if (encrypted) { respond({ error: 'Encrypted TalaDB databases are single-tab' }); return; }
    enqueue(async () => {
      if (!owner || closed || (data.epoch && data.epoch !== epoch)) throw new Error('TalaDB storage owner changed; request was not executed');
      if (['init', 'close'].includes(data.op)) throw new Error('Remote lifecycle operation is not allowed');
      return executeOwned(data.op, data.args ?? {});
    }).then(result => respond({ result }), error => respond({ error: String(error.message ?? error) }));
  };
}

function idbOpen() {
  return new Promise((resolve, reject) => {
    if (!self.indexedDB) { reject(new Error('IndexedDB is unavailable')); return; }
    const req = self.indexedDB.open('taladb', 1);
    let blocked = false;
    req.onupgradeneeded = () => {
      if (!req.result.objectStoreNames.contains('snapshots')) req.result.createObjectStore('snapshots');
    };
    req.onsuccess = () => {
      if (blocked) req.result.close();
      else resolve(req.result);
    };
    req.onerror = () => reject(req.error ?? new Error('IndexedDB open failed'));
    req.onblocked = () => {
      blocked = true;
      reject(new Error('IndexedDB open is blocked'));
    };
  });
}
async function idbLoadSnapshot(name) {
  const idb = await idbOpen();
  try {
    return await new Promise((resolve, reject) => {
      const tx = idb.transaction('snapshots', 'readonly');
      const req = tx.objectStore('snapshots').get(name);
      let value = null;
      req.onsuccess = () => { value = req.result ?? null; };
      tx.oncomplete = () => resolve(value);
      tx.onerror = tx.onabort = () => reject(tx.error ?? new Error('IndexedDB snapshot read failed'));
    });
  } finally { idb.close(); }
}
async function idbSaveSnapshot(name, bytes) {
  const idb = await idbOpen();
  try {
    await new Promise((resolve, reject) => {
      const tx = idb.transaction('snapshots', 'readwrite');
      tx.objectStore('snapshots').put(bytes, name);
      tx.oncomplete = resolve;
      tx.onerror = tx.onabort = () => reject(tx.error ?? new Error('IndexedDB snapshot write failed'));
    });
  } finally { idb.close(); }
}
async function flushSnapshot() {
  clearTimeout(flushTimer); flushTimer = null;
  if (!dirty || backend !== 'indexeddb') return;
  try {
    const bytes = db.exportSnapshot(MAX_SNAPSHOT_BYTES);
    if (bytes.byteLength > MAX_SNAPSHOT_BYTES) throw new Error('TalaDB IndexedDB fallback is limited to 32 MiB; use OPFS for larger databases');
    await idbSaveSnapshot(activeDbName, bytes);
    dirty = false; storageError = null;
  } catch (e) { storageError = String(e.message ?? e); throw e; }
}
function scheduleFlush() {
  // A fixed timer from the first dirty write cannot be postponed indefinitely.
  if (flushTimer !== null) return;
  flushTimer = setTimeout(() => {
    flushTimer = null;
    enqueue(flushSnapshot).catch(e => { storageError = String(e.message ?? e); });
  }, flushMs);
}
async function executeOwned(op, args) {
  if (!owner) throw new Error('TalaDB storage owner is unavailable');
  if (!db) {
    // A storage failure closed the database and the reopen failed (B-03).
    if (op === 'capabilities') return { storage: backend, durableWrites: immediate, maxSnapshotBytes: null,
      storageError, hnsw: true, owner: true };
    if (backend !== 'opfs' || storageError === null) throw new Error('TalaDB storage owner is unavailable');
    await reopenStorage().catch(e => {
      throw new Error(`TalaDB storage is unavailable after an I/O failure; reopening failed and the request was not executed: ${e.message ?? e}`);
    });
  }
  try {
    return await executeOwnedOpen(op, args);
  } catch (e) {
    if (backend !== 'opfs' || !isStorageIoFailure(e)) throw e;
    // The engine refuses all further I/O after this. Reopen at the last
    // durable state; the failed operation is reported, never replayed.
    const cause = String(e.message ?? e);
    storageError = cause;
    // Under eventual durability (OPFS commits without fsync until flush()),
    // the last durable state lacks every write acknowledged since the last
    // successful flush, in any tab; say so, since the database keeps running.
    const reopen = await reopenStorage().then(() => immediate
      ? 'The database was reopened at its last durable state.'
      : 'The database was reopened at its last durable state: with flush_every_write: false, every write acknowledged since the last successful flush() (from any tab) was discarded.',
      r => `Reopening the database failed: ${r.message ?? r}`);
    throw new Error(`TalaDB storage I/O failed; the operation's outcome is unknown and it was not retried. ${reopen} Cause: ${cause}`);
  }
}
// Close the failed handles, then open the same file again under the lock this
// worker still holds. Owner stays true throughout, so other tabs' requests
// queue here and are fenced by the new epoch instead of being dropped.
async function reopenStorage() {
  closeStorage();
  // Encrypted databases are single-tab, so only an encrypted init owner
  // reopens with its passphrase; a takeover owner opened with none.
  try { await openOwner(encrypted ? passphrase : null, { reopen: true }); }
  catch (e) { storageError = String(e.message ?? e); throw e; }
}
async function executeOwnedOpen(op, args) {
  if (op === 'hello') return { epoch, encrypted, config: activeConfigJson };
  if (op === 'capabilities') return { storage: backend, durableWrites: immediate,
    maxSnapshotBytes: backend === 'indexeddb' ? MAX_SNAPSHOT_BYTES : null, storageError,
    hnsw: true, owner: true };
  if (op === 'flush') { db.flush(); await flushSnapshot(); return null; }
  if (op === 'backupCancel') return discardBackup(args.jobId);
  if (op === 'backupStep') return stepBackup(args);
  if (storageError && immediate) throw new Error(`TalaDB persistence failed; reopen the database: ${storageError}`);
  if (op === 'backupBegin') return beginBackup(args);
  if (JSON.stringify(args).length > MAX_REQUEST_BYTES) throw new Error('TalaDB request exceeds 32 MiB; split the batch');
  const result = executeOp(op, args);
  if (mutations.has(op) || (op === 'vectorCommand' && ['create', 'beginBuild', 'stepBuild', 'cancelBuild'].includes(JSON.parse(args.requestJson).op))) {
    if (backend === 'indexeddb') {
      dirty = true;
      // The write is already applied in memory, so a later successful flush
      // persists it and a reopen discards it: report that, not a plain failure.
      if (immediate) await flushSnapshot().catch(e => { throw new Error(`TalaDB write was applied but not persisted; its outcome is unknown until flush() succeeds or the database is reopened: ${e.message ?? e}`); });
      else scheduleFlush();
    }
    channel?.postMessage('taladb:changed');
  }
  return result;
}
async function openOwner(passphrase, { reopen = false } = {}) {
  WorkerDB = (await loadWasm()).WorkerDB;
  const durability = JSON.parse(activeConfigJson ?? '{}').durability ?? {};
  const effectiveConfigJson = storageCacheConfigJson(adaptiveConfigJson(activeConfigJson, navigator.deviceMemory));
  immediate = durability.flush_every_write !== false;
  flushMs = durability.flush_ms ?? 500;
  if (!Number.isFinite(flushMs) || flushMs < 0) throw new Error('durability.flush_ms must be a nonnegative finite number');
  // Fall back only when the API is absent. Permission, quota, and handle
  // errors must not silently select a different (possibly empty) database.
  const root = await navigator.storage?.getDirectory?.();
  // A reopen after an I/O failure must find the existing file, never create
  // an empty database in its place.
  const file = root ? await root.getFileHandle(`taladb_${activeDbName}.redb`, { create: !reopen }) : null;
  if (file?.createSyncAccessHandle) syncHandle = await file.createSyncAccessHandle();
  if (syncHandle) {
    try {
      // A salt is created only with a brand-new (0-byte) database file. For an
      // existing file a missing salt is passed as null, and the engine refuses
      // the open: a new salt could never decrypt what is already there.
      const salt = encrypted ? await loadOrCreateSalt(root, `taladb_${activeDbName}.redb.salt`, syncHandle.getSize() === 0) : null;
      db = WorkerDB.openWithConfigAndOpfs(syncHandle, effectiveConfigJson, passphrase, salt);
      backend = 'opfs';
    } catch (e) { syncHandle.close(); syncHandle = null; throw e; }
  } else {
    if (encrypted) throw new Error('TalaDB encryption requires OPFS; the IndexedDB fallback cannot encrypt at rest');
    const bytes = await idbLoadSnapshot(activeDbName);
    if (bytes && bytes.byteLength > MAX_SNAPSHOT_BYTES) throw new Error('TalaDB IndexedDB snapshot exceeds 32 MiB');
    db = effectiveConfigJson ? WorkerDB.openWithConfigAndSnapshot(bytes, effectiveConfigJson) : WorkerDB.openWithSnapshot(bytes);
    backend = 'indexeddb';
  }
  db.setDurability(!immediate);
  owner = true; epoch = `${clientId}-${++sequence}`; ownerEpoch = epoch;
  storageError = null; dirty = false;
  // After a reopen, announce once the failed request's reply has been posted,
  // so a remote caller sees the I/O error rather than only an owner change.
  if (reopen) setTimeout(announce, 0); else announce();
}
function closeStorage() {
  // A backup job holds a read transaction on this database: end every job
  // first. Nothing is replayed after a reopen; a caller stepping an ended job
  // is told to start again.
  abandonBackups();
  // Rust must drop its database while the OPFS handle is still usable.
  db?.free(); db = null;
  syncHandle?.close(); syncHandle = null;
}
function disposeOwner() {
  owner = false;
  closeStorage();
}
// Canonical JSON with sorted object keys, so tabs whose configs differ only
// in key order are treated as the same configuration (B-14).
function canonicalConfig(json) {
  if (json === null || json === undefined) return null;
  try {
    return JSON.stringify(JSON.parse(json), (_, v) => (v && typeof v === 'object' && !Array.isArray(v)
      ? Object.fromEntries(Object.keys(v).sort().map(k => [k, v[k]])) : v));
  } catch { return json; }
}
// Wait for the ownership lock. When this tab gets it, the previous owner is
// gone and this tab opens storage. No speculative writes are replayed.
function requestTakeover() {
  if (closed) return;
  lockAbort = new AbortController();
  navigator.locks.request(`taladb:taladb_${activeDbName}.redb`, { signal: lockAbort.signal }, async () => {
    takingOver = true;
    rejectPending('TalaDB owner changed; outstanding mutation outcomes are unknown');
    if (closed) return;
    try { await enqueue(() => openOwner(null)); } finally { takingOver = false; }
    takeoverError = null; takeoverFailures = 0;
    const held = new Promise(r => { releaseLock = r; });
    if (closed) releaseLock();
    await held; disposeOwner();
  }).catch(e => {
    if (closed) return;
    // The lock is released, so another waiting tab can try. Report the cause
    // to callers at once, and retry with bounded backoff (B-02).
    takeoverError = String(e.message ?? e);
    if (takeoverFailures >= MAX_TAKEOVER_RETRIES) { takeoverGaveUp = true; return; }
    const delay = takeoverRetryMs * 2 ** takeoverFailures++;
    takeoverTimer = setTimeout(() => { takeoverTimer = null; requestTakeover(); }, delay);
  });
}
async function init(args) {
  if (activeDbName !== null) throw new Error('TalaDB worker is already initialized');
  if (typeof args.dbName !== 'string' || !args.dbName || /[/\\:]/.test(args.dbName)) {
    throw new Error('TalaDB browser database name must be nonempty and cannot contain /, backslash, or :');
  }
  if (!navigator.locks?.request) throw new Error('TalaDB persistent storage requires Web Locks for safe ownership');
  activeDbName = args.dbName; activeConfigJson = args.configJson ?? null;
  encrypted = typeof args.passphrase === 'string' && args.passphrase.length > 0;
  passphrase = args.passphrase ?? null;
  connectChannel();
  let acquired = false;
  await new Promise((resolve, reject) => {
    navigator.locks.request(`taladb:taladb_${activeDbName}.redb`, { ifAvailable: true }, async lock => {
      if (!lock) { resolve(); return; }
      try {
        await openOwner(passphrase);
        acquired = true;
        const held = new Promise(r => { releaseLock = r; });
        resolve(); await held;
      } catch (e) { reject(e); }
      finally { disposeOwner(); }
    }).catch(reject);
  });
  if (acquired) return null;
  if (encrypted) throw new Error('Encrypted TalaDB databases are single-tab');
  if (!channel) throw new Error('TalaDB multi-tab access requires BroadcastChannel');
  const hello = await remote('hello', {});
  ownerEpoch = hello.epoch;
  if (hello.encrypted) throw new Error('Encrypted TalaDB databases are single-tab');
  if (canonicalConfig(hello.config) !== canonicalConfig(activeConfigJson)) throw new Error('TalaDB tabs must use the same database configuration');
  requestTakeover();
  return null;
}
async function dispatch(op, args) {
  if (TOOL_OPS.has(op)) return runTool(op, args);
  if (op === 'init') {
    if (toolMode) throw new Error('This TalaDB worker runs backup tools; open the database in a new worker');
    return init(args);
  }
  if (closed || activeDbName === null) throw new Error('TalaDB database is closed or not initialized');
  if (op === 'isPrimary') return owner;
  if (op === 'close') {
    let failure;
    try { if (owner && db) { db.flush(); await flushSnapshot(); } }
    catch (e) { failure = e; }
    // End backup jobs and remove their partial files before replying: the
    // client terminates this worker as soon as close returns.
    await abandonBackups();
    closed = true; clearTimeout(flushTimer); clearTimeout(takeoverTimer); takeoverTimer = null; lockAbort?.abort();
    rejectPending('TalaDB database closed; outstanding mutation outcomes are unknown');
    channel?.close(); channel = null;
    if (releaseLock) { releaseLock(); releaseLock = null; }
    else disposeOwner();
    if (failure) throw failure;
    return null;
  }
  const result = await (owner ? executeOwned(op, args) : remote(op, args));
  return op === 'capabilities' ? { ...result, owner } : result;
}
self.onmessage = ({ data }) => {
  const { id, op, ...args } = data;
  enqueue(() => dispatch(op, args)).then(
    result => self.postMessage({ id, result: result ?? null }),
    error => self.postMessage({ id, error: String(error.message ?? error) }),
  );
};
// ---------------------------------------------------------------------------
// Backup, verification and restore (v0.14.0 M4-A)
//
// Every artifact byte is produced and checked by the WASM core; this code only
// moves bytes, holds locks, and creates, publishes and removes files that the
// job itself created. Nothing here deletes by name pattern or age.
// ---------------------------------------------------------------------------

const BACKUP_DIR = '.taladb-backups';
const RESTORE_DIR = '.taladb-restore';
const BACKUP_IDLE_MS = 60_000;
const MAX_JOBS = 4;
const TOOL_OPS = new Set(['inspectBackup', 'verifyBegin', 'verifyPush', 'verifyFinish', 'verifyCancel',
  'restoreBegin', 'restorePush', 'restoreFinish', 'restoreCancel']);
const backupJobs = new Map();
let backupSweep = null;
let toolMode = false;

const CROCKFORD = '0123456789abcdefghjkmnpqrstvwxyz';
// 128 bits from the CSPRNG as 26 Crockford base32 characters.
function randomToken() {
  const bytes = new Uint8Array(17);
  self.crypto.getRandomValues(bytes.subarray(0, 16));
  let out = '', acc = 0, bits = 0;
  for (const b of bytes) {
    acc = (acc << 8) | b; bits += 8;
    while (bits >= 5 && out.length < 26) { bits -= 5; out += CROCKFORD[(acc >> bits) & 31]; }
    acc &= (1 << bits) - 1;
  }
  return out;
}
// True only when no file or directory of this name exists.
async function absent(dir, name) {
  try { await dir.getFileHandle(name); return false; }
  catch (e) {
    if (e?.name === 'TypeMismatchError') return false; // a directory holds the name
    if (e?.name !== 'NotFoundError') throw e;
    return true;
  }
}
// Overwrite this worker's copy of a raw key once WASM has taken its own
// (zeroizing) copy. Passphrase strings cannot be wiped in JavaScript.
function wipe(bytes) {
  if (bytes instanceof Uint8Array) bytes.fill(0);
}
// Remove a temporary entry this worker created. Null once it is gone;
// otherwise what to tell the caller, who believes it was removed: a restore's
// staging can hold the restored data, unencrypted without a destination
// passphrase, and any leftover counts against the origin's quota.
async function removeTemporary(dir, name, path, what) {
  try { await dir.removeEntry(name, { recursive: true }); }
  catch (e) {
    if (e?.name !== 'NotFoundError') return `could not remove its temporary files (${path}: ${e?.message ?? e}). ${what} Delete them; no published file was affected`;
  }
  return null;
}
const removePartial = (dir, partial) =>
  removeTemporary(dir, partial, `${BACKUP_DIR}/${partial}`, 'It is an incomplete, encrypted backup artifact.');
// The job's own error, and what it left behind (from removeTemporary), if anything.
function withLeftovers(error, leftover) {
  return leftover ? new Error(`${error?.message ?? error}, but it ${leftover}`) : error;
}
function unsupported(what) {
  return new Error(`TalaDB ${what} is not supported here: it needs OPFS (FileSystemSyncAccessHandle) in a browser build with backup support. Nothing was written, and no less secure fallback is used.`);
}

// --- Backup (owner) --------------------------------------------------------

async function beginBackup(args) {
  if (backend === 'indexeddb') return beginMemoryBackup(args);
  if (backend !== 'opfs' || !syncHandle) throw unsupported('backup of this database');
  if (typeof db.beginBackup !== 'function') throw unsupported('backup');
  if (backupJobs.size >= MAX_JOBS) throw new Error(`TalaDB runs at most ${MAX_JOBS} backups at once per database`);
  const root = await navigator.storage.getDirectory();
  const dir = await root.getDirectoryHandle(BACKUP_DIR, { create: true });
  const token = randomToken();
  const partial = `${token}.tdbk.partial`, name = `${token}.tdbk`;
  if (!(await absent(dir, partial)) || !(await absent(dir, name))) throw new Error('TalaDB backup name collision; nothing was written');
  const file = await dir.getFileHandle(partial, { create: true });
  let handle = null;
  let job;
  try {
    handle = await file.createSyncAccessHandle();
    // Synchronous: derives the key (PBKDF2 for a passphrase), then takes the
    // snapshot. The key is not kept here.
    job = db.beginBackup(handle, args.passphrase ?? null, args.rawKey ?? null, args.iterations ?? null);
  } catch (e) {
    handle?.close();
    throw withLeftovers(e, await removePartial(dir, partial));
  } finally {
    wipe(args.rawKey);
  }
  const jobId = randomToken();
  backupJobs.set(jobId, { job, handle, file, dir, partial, name, epoch, touched: Date.now() });
  backupSweep ??= setInterval(sweepBackups, 5_000);
  return { jobId, backupId: job.backupId() };
}

// IndexedDB fallback (M4-C): the database is in memory, so the backup is
// too. Each step's artifact bytes go back with the step's reply and the
// caller assembles them; this worker keeps at most one step's output. The
// artifact is capped at MAX_IDB_ARTIFACT_BYTES, the fallback's own limit.
async function beginMemoryBackup(args) {
  if (typeof db.beginBackupToMemory !== 'function') throw unsupported('backup of an IndexedDB-fallback database (this build has none)');
  if (backupJobs.size >= MAX_JOBS) throw new Error(`TalaDB runs at most ${MAX_JOBS} backups at once per database`);
  let job;
  try {
    job = db.beginBackupToMemory(args.passphrase ?? null, args.rawKey ?? null, args.iterations ?? null, MAX_IDB_ARTIFACT_BYTES);
  } finally {
    wipe(args.rawKey);
  }
  const jobId = randomToken();
  backupJobs.set(jobId, { job, memory: true, name: `${randomToken()}.tdbk`, epoch, touched: Date.now() });
  backupSweep ??= setInterval(sweepBackups, 5_000);
  return { jobId, backupId: job.backupId() };
}

function liveBackup(jobId) {
  const j = backupJobs.get(jobId);
  // A job belongs to the owner that began it, at that epoch. After a takeover
  // or a reopen its id means nothing: refuse it, never resume it.
  if (!j || j.epoch !== epoch) throw new Error('TalaDB backup job is unknown or has ended (the storage owner may have changed); start a new backup');
  return j;
}

async function stepBackup(args) {
  const j = liveBackup(args.jobId);
  j.touched = Date.now();
  let r;
  try {
    r = JSON.parse(j.job.step(args.maxBytes ?? 0));
  } catch (e) {
    throw withLeftovers(e, (await discardBackup(args.jobId)).leftover);
  }
  if (j.memory) {
    // Pending or finished, the bytes this step wrote go with its reply.
    const chunk = j.job.takeOutput();
    if (r.state !== 'finished') return { ...r, chunk };
    backupJobs.delete(args.jobId);
    j.job.free();
    stopSweepIfIdle();
    return { ...r, chunk, name: j.name, memory: true };
  }
  if (r.state !== 'finished') return r;
  // Finished: the core wrote the final chunk and flushed the handle (RB-M2-04).
  // Only now does the artifact get its final name.
  backupJobs.delete(args.jobId);
  j.job.free();
  try {
    j.handle.close();
    if (!(await absent(j.dir, j.name))) throw new Error('TalaDB backup name collision');
    await j.file.move(j.dir, j.name);
  } catch (e) {
    throw withLeftovers(new Error(`TalaDB backup could not be completed; no artifact was produced: ${e.message ?? e}`),
      await removePartial(j.dir, j.partial));
  }
  stopSweepIfIdle();
  return { ...r, name: j.name, directory: BACKUP_DIR };
}

// Cancel a job and remove its own partial file. Idempotent. `leftover` says
// what could not be removed, for the caller to report.
async function discardBackup(jobId) {
  const j = backupJobs.get(jobId);
  // Ended by `endUnasked`: its caller learns here what became of the file.
  if (!j) return (await endedJobs.get(jobId)) ?? { cancelled: false, leftover: null };
  backupJobs.delete(jobId);
  try { j.job.cancel(); j.job.free(); } catch {}
  let leftover = null;
  // An in-memory (IndexedDB fallback) job has no file to close or remove.
  if (!j.memory) {
    try { j.handle.close(); } catch {}
    leftover = await removePartial(j.dir, j.partial);
  }
  stopSweepIfIdle();
  return { cancelled: true, leftover };
}

// Jobs that ended without their caller asking, and how, for its later cancel.
const endedJobs = new Map();
function endUnasked(jobId) {
  const ended = discardBackup(jobId);
  endedJobs.set(jobId, ended);
  // Callers that are gone never ask: keep only the latest few.
  if (endedJobs.size > 32) endedJobs.delete(endedJobs.keys().next().value);
  return ended;
}

// The database is closing or reopening: end every job before it is freed.
// The jobs end synchronously (their read transactions are released at
// once); the returned promise settles when their partial files are removed.
function abandonBackups() {
  return Promise.all([...backupJobs.keys()].map((jobId) => endUnasked(jobId)));
}
function sweepBackups() {
  const now = Date.now();
  for (const [jobId, j] of backupJobs) {
    // An abandoned job (its tab closed, its caller stopped stepping) must not
    // hold a read transaction indefinitely.
    // Checked again when the queued discard runs: a step queued meanwhile
    // keeps the job alive.
    if (now - j.touched > BACKUP_IDLE_MS) {
      enqueue(() => (backupJobs.get(jobId) && Date.now() - backupJobs.get(jobId).touched > BACKUP_IDLE_MS ? endUnasked(jobId) : null)).catch(() => {});
    }
  }
}
function stopSweepIfIdle() {
  if (backupJobs.size === 0 && backupSweep !== null) { clearInterval(backupSweep); backupSweep = null; }
}

// --- Tools: verify, inspect, restore (a worker of their own) ----------------

const tools = new Map();
async function runTool(op, args) {
  if (activeDbName !== null) throw new Error('Backup tools run in their own TalaDB worker, not a database worker');
  toolMode = true;
  if (op === 'inspectBackup') {
    const wasm = await loadWasm();
    if (!wasm.inspectBackupHeader) throw unsupported('backup inspection');
    return JSON.parse(wasm.inspectBackupHeader(new Uint8Array(args.header)));
  }
  if (op === 'verifyBegin') return verifyBegin(args);
  if (op === 'restoreBegin') return restoreBegin(args);
  const t = tools.get(args.jobId);
  if (!t) {
    // A push or finish that failed ended the job, and its own error has said
    // what could not be removed.
    if (op === 'verifyCancel' || op === 'restoreCancel') return { cancelled: false, leftover: null };
    throw new Error('TalaDB backup tool job is unknown or has ended');
  }
  t.touched = Date.now();
  if (op === 'verifyPush' || op === 'restorePush') {
    try { return { accepted: t.job.push(new Uint8Array(args.chunk)) ?? null }; }
    catch (e) { throw withLeftovers(e, await t.dispose()); }
  }
  if (op === 'verifyFinish') {
    try { return { ...JSON.parse(t.job.finish()), diagnostics: diagnostics() }; } finally { await t.dispose(); }
  }
  if (op === 'restoreFinish') return restoreFinish(t);
  if (op === 'verifyCancel' || op === 'restoreCancel') return { cancelled: true, leftover: (await t.dispose()) ?? null };
  throw new Error(`Unknown TalaDB backup tool operation: ${op}`);
}

async function verifyBegin(args) {
  const wasm = await loadWasm();
  if (!wasm.VerifyJob) throw unsupported('backup verification');
  if (tools.size >= MAX_JOBS) throw new Error('Too many TalaDB backup tool jobs in this worker');
  let job;
  try { job = new wasm.VerifyJob(args.passphrase ?? null, args.rawKey ?? null, args.maxIterations ?? null, args.maxBytes ?? null); }
  finally { wipe(args.rawKey); }
  const jobId = randomToken();
  tools.set(jobId, { job, touched: Date.now(), async dispose() { tools.delete(jobId); try { job.cancel(); job.free(); } catch {} } });
  return { jobId };
}

// Hold the cooperative Web Lock that every TalaDB worker since v0.11.0 takes
// before it opens or creates `taladb_<name>.redb`. Resolves to its release
// function, or null when another context holds it.
function holdLock(name) {
  return new Promise((resolve, reject) => {
    navigator.locks.request(name, { ifAvailable: true }, lock => {
      if (!lock) { resolve(null); return undefined; }
      return new Promise(release => resolve(release));
    }).catch(reject);
  });
}

async function writeNewFile(dir, name, bytes) {
  const fh = await dir.getFileHandle(name, { create: true });
  const h = await fh.createSyncAccessHandle();
  try {
    if (h.getSize() !== 0) throw new Error('TalaDB restore staging is not empty');
    if (h.write(bytes, { at: 0 }) !== bytes.byteLength) throw new Error('Incomplete TalaDB restore write');
    h.flush();
  } finally { h.close(); }
  return fh;
}

// Whether this context can open OPFS databases: the condition under which
// openOwner() uses OPFS instead of the IndexedDB fallback, so a restore
// lands where openDB() will look for it.
function opfsSyncAvailable() {
  return typeof navigator.storage?.getDirectory === 'function'
    && typeof FileSystemFileHandle !== 'undefined'
    && typeof FileSystemFileHandle.prototype.createSyncAccessHandle === 'function';
}

// Add a restored snapshot under a new key. `add`, unlike `put`, refuses a key
// that exists, inside the transaction: an existing database is never
// replaced. Committed with strict durability where the browser supports it.
async function idbAddSnapshot(name, bytes) {
  const idb = await idbOpen();
  try {
    await new Promise((resolve, reject) => {
      let tx;
      try { tx = idb.transaction('snapshots', 'readwrite', { durability: 'strict' }); }
      catch { tx = idb.transaction('snapshots', 'readwrite'); }
      const req = tx.objectStore('snapshots').add(bytes, name);
      // The request error aborts the transaction; report it from onabort.
      req.onerror = (e) => { e.preventDefault?.(); tx.abort(); };
      tx.oncomplete = resolve;
      tx.onerror = tx.onabort = () => {
        const error = req.error ?? tx.error;
        reject(error?.name === 'ConstraintError'
          ? new Error('TalaDB restore refused: the generated database name already exists; nothing was replaced')
          : new Error(`TalaDB restore could not be stored in IndexedDB; nothing was published: ${error?.name ?? ''} ${error?.message ?? 'transaction aborted'}`));
      };
    });
  } finally { idb.close(); }
}

// Restore for a browser without OPFS sync access handles (M4-C): into a fresh
// in-memory database, then, once authenticated, validated and migrated, its
// snapshot is added to IndexedDB under a new generated name in one
// transaction. Nothing is visible before that transaction commits, so a tab
// that closes or crashes first leaves nothing. Limited like the fallback
// itself: 32 MiB of payload, and no encryption at rest.
async function idbRestoreBegin(args) {
  if (!self.indexedDB) throw unsupported('restore (this browser has neither OPFS nor IndexedDB)');
  const wasm = await loadWasm();
  if (typeof wasm.RestoreJob?.inMemory !== 'function') throw unsupported('restore into the IndexedDB fallback (this build has none)');
  if (tools.size >= MAX_JOBS) throw new Error('Too many TalaDB backup tool jobs in this worker');
  if (args.destinationPassphrase !== undefined && args.destinationPassphrase !== null) {
    wipe(args.rawKey);
    throw new Error('TalaDB restore refused: this browser has no OPFS, and the IndexedDB fallback cannot encrypt a database at rest, so an encrypted destination (destination.passphrase) is not available here. Nothing was written.');
  }
  if (typeof args.sizeHint === 'number' && args.sizeHint > MAX_IDB_ARTIFACT_BYTES) {
    wipe(args.rawKey);
    throw new Error(`TalaDB restore refused: this browser has no OPFS, and the IndexedDB fallback restores backups of at most ${MAX_IDB_ARTIFACT_BYTES} bytes (this one has ${args.sizeHint}). Nothing was written.`);
  }
  const name = `restored-${randomToken()}`;
  // The cooperative lock every worker takes before opening this name, where
  // the browser has Web Locks; `add` refuses an existing key regardless.
  const release = navigator.locks?.request ? await holdLock(`taladb:taladb_${name}.redb`) : () => {};
  if (!release) { wipe(args.rawKey); throw new Error('TalaDB restore refused: the generated database name is in use; nothing was written'); }
  let job = null;
  try {
    const maxBytes = Math.min(args.maxBytes ?? MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_BYTES);
    job = wasm.RestoreJob.inMemory(args.passphrase ?? null, args.rawKey ?? null, args.allowPlaintextDestination === true,
      args.maxIterations ?? null, maxBytes);
  } catch (e) {
    release();
    throw e;
  } finally {
    wipe(args.rawKey);
  }
  const jobId = randomToken();
  const t = {
    job, touched: Date.now(),
    async dispose() {
      tools.delete(jobId);
      try { job?.cancel(); job?.free(); } catch {}
      job = null;
      release();
    },
    async publish() {
      // Authenticate the final chunk and trailer, validate, migrate; the
      // restored database comes back as the fallback's snapshot form.
      const bytes = job.finishToSnapshot(MAX_SNAPSHOT_BYTES);
      const result = JSON.parse(job.manifest());
      job.free(); job = null;
      await idbAddSnapshot(name, bytes);
      return { name, destinationEncrypted: false, storage: 'indexeddb', ...result, diagnostics: diagnostics() };
    },
  };
  tools.set(jobId, t);
  return { jobId };
}

// Restore lifecycle: V014_M4A_RESTORE_SAFETY_REPORT.md §1.2. A new, generated
// database name only; never an existing or caller-chosen one.
async function restoreBegin(args) {
  if (!opfsSyncAvailable()) return idbRestoreBegin(args);
  if (!navigator.locks?.request) throw unsupported('restore');
  const wasm = await loadWasm();
  if (!wasm.RestoreJob) throw unsupported('restore');
  if (tools.size >= MAX_JOBS) throw new Error('Too many TalaDB backup tool jobs in this worker');
  const destinationPassphrase = args.destinationPassphrase ?? null;
  if (destinationPassphrase !== null && (typeof destinationPassphrase !== 'string' || destinationPassphrase.length === 0)) {
    throw new Error('TalaDB destination passphrase must be a nonempty string');
  }
  // 1. Identity.
  const name = `restored-${randomToken()}`;
  const dbFile = `taladb_${name}.redb`, saltFile = `${dbFile}.salt`;
  const root = await navigator.storage.getDirectory();
  // 2. Lock, then both root names must be free. Refuse, never retry onto them.
  const release = await holdLock(`taladb:${dbFile}`);
  if (!release) throw new Error('TalaDB restore refused: the generated database name is in use; nothing was written');
  let stagingRoot = null, jobDir = null, handle = null, job = null;
  const token = randomToken();
  const removeStaging = async () => {
    try { job?.cancel(); job?.free(); } catch {}
    job = null;
    try { handle?.close(); } catch {}
    handle = null;
    const leftover = jobDir ? await removeTemporary(stagingRoot, token, `${RESTORE_DIR}/${token}`,
      'It can hold the restored data, unencrypted unless the restore had a destination passphrase.') : null;
    jobDir = null;
    return leftover;
  };
  try {
    if (!(await absent(root, dbFile)) || !(await absent(root, saltFile))) {
      throw new Error('TalaDB restore refused: the generated database name already exists; nothing was touched');
    }
    // 3. Private staging: no openDB name of any version reaches a subdirectory.
    stagingRoot = await root.getDirectoryHandle(RESTORE_DIR, { create: true });
    if (!(await absent(stagingRoot, token))) throw new Error('TalaDB restore staging collision');
    jobDir = await stagingRoot.getDirectoryHandle(token, { create: true });
    // A fresh salt, written and flushed before the first database write.
    let salt = null, saltHandle = null;
    if (destinationPassphrase !== null) {
      salt = new Uint8Array(16);
      self.crypto.getRandomValues(salt);
      saltHandle = await writeNewFile(jobDir, 'db.redb.salt', salt);
    }
    const dbHandle = await jobDir.getFileHandle('db.redb', { create: true });
    handle = await dbHandle.createSyncAccessHandle();
    // 4. The core authenticates and loads. The constructor checks the key's
    // form; the header, the key itself and every chunk are checked as the
    // artifact is pushed, before anything but the empty staging exists.
    try {
      job = new wasm.RestoreJob(handle, salt, destinationPassphrase, args.passphrase ?? null, args.rawKey ?? null,
        args.allowPlaintextDestination === true, args.maxIterations ?? null, args.maxBytes ?? null);
    } finally { wipe(args.rawKey); }
    const jobId = randomToken();
    const t = {
      job, touched: Date.now(),
      async dispose() {
        tools.delete(jobId);
        const leftover = await removeStaging();
        release();
        return leftover;
      },
      async publish() {
        // 5. Validate (authenticate the final chunk, trailer, versions,
        // structure), migrate, flush; 6. close staging.
        const result = JSON.parse(job.finish());
        job.free(); job = null;
        handle.close(); handle = null;
        // 7. Publish under the same lock: check again, database first, then salt.
        if (!(await absent(root, dbFile)) || !(await absent(root, saltFile))) {
          throw new Error('TalaDB restore refused: the generated database name appeared during restore; nothing was replaced');
        }
        try {
          await dbHandle.move(root, dbFile);
        } catch (e) {
          if (await absent(root, dbFile)) throw e;
          // Ambiguous: keep everything for manual recovery.
          jobDir = null;
          throw new Error(`TalaDB restore publication failed; staging was kept in ${RESTORE_DIR}/${token}: ${e.message ?? e}`);
        }
        if (saltHandle) {
          try {
            await saltHandle.move(root, saltFile);
          } catch (e) {
            if (!(await absent(root, saltFile))) {
              // Ambiguous: the salt may have landed. Keep both entries and the
              // staging for manual recovery; never leave a lone salt behind.
              jobDir = null;
              throw new Error(`TalaDB restore publication failed after the database was placed; nothing was removed (${dbFile}, ${saltFile}, ${RESTORE_DIR}/${token}): ${e.message ?? e}`);
            }
            // The salt did not move: remove the database this job placed a
            // moment ago, under the lock. If that fails, keep staging (it holds
            // the only copy of the salt).
            try { await root.removeEntry(dbFile); }
            catch {
              jobDir = null;
              throw new Error(`TalaDB restore publication failed, and the database it had placed could not be removed; without its salt it cannot be opened (${dbFile}, ${RESTORE_DIR}/${token}): ${e.message ?? e}`);
            }
            throw e;
          }
        }
        await stagingRoot.removeEntry(token, { recursive: true }).catch(() => {});
        jobDir = null;
        // 8. Only now is the identity returned.
        return { name, destinationEncrypted: saltHandle !== null, storage: 'opfs', ...result, diagnostics: diagnostics() };
      },
    };
    tools.set(jobId, t);
    return { jobId };
  } catch (e) {
    const leftover = await removeStaging();
    release();
    throw withLeftovers(e, leftover);
  }
}

// WASM linear memory never shrinks, so its size is this worker's high-water
// mark. Diagnostic only.
function diagnostics() {
  return { wasmMemoryBytes: wasmExports?.memory?.buffer?.byteLength ?? null };
}

async function restoreFinish(t) {
  let result;
  try { result = await t.publish(); }
  catch (e) { throw withLeftovers(e, await t.dispose()); }
  await t.dispose();
  return result;
}

function executeOp(op, args) {
  switch (op) {
    case 'insert': {
      const result = db.insert(args.collection, args.docJson);
      return result;
    }

    case 'insertMany': {
      const result = db.insertMany(args.collection, args.docsJson);
      return result;
    }

    case 'find':
      return db.find(args.collection, args.filterJson ?? 'null');

    case 'findOne':
      return db.findOne(args.collection, args.filterJson ?? 'null');

    case 'updateOne': {
      const result = db.updateOne(args.collection, args.filterJson, args.updateJson);
      return result;
    }

    case 'updateMany': {
      const result = db.updateMany(args.collection, args.filterJson, args.updateJson);
      return result;
    }

    case 'deleteOne': {
      const result = db.deleteOne(args.collection, args.filterJson);
      return result;
    }

    case 'deleteMany': {
      const result = db.deleteMany(args.collection, args.filterJson);
      return result;
    }

    case 'count':
      return db.count(args.collection, args.filterJson ?? 'null');

    // Cheap change-detection for subscribe(): one integer, no query.
    case 'writeGeneration': return `${epoch}:${db.writeGeneration(args.collection)}`;

    case 'aggregate':
      return db.aggregate(args.collection, args.pipelineJson ?? '[]');

    case 'createIndex':
      db.createIndex(args.collection, args.field);
      return null;

    case 'dropIndex':
      db.dropIndex(args.collection, args.field);
      return null;

    case 'createCompoundIndex':
      db.createCompoundIndex(args.collection, args.fieldsJson);
      return null;

    case 'dropCompoundIndex':
      db.dropCompoundIndex(args.collection, args.fieldsJson);
      return null;

    case 'createFtsIndex':
      db.createFtsIndex(args.collection, args.field);
      return null;

    case 'dropFtsIndex':
      db.dropFtsIndex(args.collection, args.field);
      return null;

    case 'listIndexes':
      return db.listIndexes(args.collection);

    case 'createVectorIndex':
      db.createVectorIndex(
        args.collection,
        args.field,
        args.dimensions,
        args.metric ?? null,
        args.indexType ?? null,
        args.hnswM ?? null,
        args.hnswEfConstruction ?? null,
      );
      return null;

    case 'dropVectorIndex':
      db.dropVectorIndex(args.collection, args.field);
      return null;

    case 'upgradeVectorIndex':
      db.upgradeVectorIndex(args.collection, args.field);
      return null;

    case 'vectorCommand':
      return db.vectorCommand(args.collection, args.requestJson);

    case 'findNearest':
      return db.findNearest(
        args.collection,
        args.field,
        args.queryJson,
        args.topK,
        args.filterJson ?? 'null',
      );

    case 'searchText':
      return db.searchText(
        args.collection,
        args.field,
        args.query,
        args.topK,
        args.filterJson ?? 'null',
        args.optionsJson ?? 'null',
      );

    case 'hybridSearch':
      return db.hybridSearch(
        args.collection,
        args.textField,
        args.text,
        args.vectorField,
        args.vectorJson,
        args.topK,
        args.filterJson ?? 'null',
        args.optionsJson ?? 'null',
      );

    case 'listCollections':
      return db.listCollections();

    case 'compact': db.compact(); return null;
    case 'userVersion': return db.userVersion();
    case 'setUserVersion': db.setUserVersion(args.version); return null;
    default: throw new Error(`Unknown TalaDB operation: ${op}`);
  }
}

// Read the salt sidecar. Create one only when `fresh` (the database file is
// new); otherwise a missing or empty sidecar returns null and the engine
// reports it, so a lost salt is never silently replaced.
async function loadOrCreateSalt(root, saltFileName, fresh) {
  let fh;
  try { fh = await root.getFileHandle(saltFileName, { create: fresh }); }
  catch (e) { if (!fresh && e?.name === 'NotFoundError') return null; throw e; }
  const h = await fh.createSyncAccessHandle();
  try {
    const size = h.getSize();
    if (size === 16) {
      const salt = new Uint8Array(16);
      if (h.read(salt, { at: 0 }) !== 16) throw new Error('Incomplete TalaDB salt read');
      return salt;
    }
    if (size === 0 && !fresh) return null;
    if (size === 0) {
      const salt = new Uint8Array(16);
      self.crypto.getRandomValues(salt);
      if (h.write(salt, { at: 0 }) !== 16) throw new Error('Incomplete TalaDB salt write');
      h.flush();
      return salt;
    }
    throw new Error(`invalid TalaDB salt file (${size} bytes, expected 16)`);
  } finally {
    h.close();
  }
}
