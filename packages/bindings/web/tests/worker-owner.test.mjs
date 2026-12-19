import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { test } from 'node:test';
import assert from 'node:assert/strict';

// The production worker runs unchanged except for its WASM import. This fake
// engine/storage isolates ownership, async ordering, and acknowledgement logic.
const source = readFileSync(new URL('../worker/taladb.worker.js', import.meta.url), 'utf8')
  .replace("import { adaptiveConfigJson, storageCacheConfigJson } from './cache-config.js';", readFileSync(new URL('../worker/cache-config.js', import.meta.url), 'utf8').replaceAll('export function', 'function').replaceAll('export const', 'const'))
  // Only the module import is replaced, so the worker's own load caching runs.
  .replace("await import(/* @vite-ignore */ '../pkg/taladb_web.js')", 'await importWasm()');
class MockDB {
  constructor(snapshot) {
    Object.assign(this, snapshot ? JSON.parse(new TextDecoder().decode(snapshot)) : { docs: [], indexes: [], version: 0, generation: 0 });
  }
  static openWithSnapshot(bytes) { return new MockDB(bytes); }
  static openWithConfigAndSnapshot(bytes, config) { const db = new MockDB(bytes); db.config = JSON.parse(config); return db; }
  setDurability() {} flush() {} free() {}
  insert(_, json) {
    const doc = JSON.parse(json); doc._id ??= `id-${this.docs.length}`;
    if (this.docs.some(d => d._id === doc._id)) throw new Error('DuplicateId');
    this.docs.push(doc); this.generation++; return doc._id;
  }
  find() { return JSON.stringify(this.docs); }
  createIndex(_, field) { this.indexes.push(field); }
  listIndexes() { return JSON.stringify({ btree: this.indexes, fts: [], vector: [] }); }
  userVersion() { return this.version; }
  setUserVersion(v) { this.version = v; }
  writeGeneration() { return this.generation; }
  exportSnapshot() { return new TextEncoder().encode(JSON.stringify(this)); }
}
// Stands in for WorkerDB over OPFS, with redb's failure behaviour: a failed
// write or flush fails that call, then every later call fails with "Previous
// I/O error" until the database is closed and reopened (redb 4.2
// cached_file.rs). Messages are the engine's real Display text, thrown as
// strings as wasm-bindgen does. A commit lands only when write and flush both
// succeed, so a reopen sees the last durable state.
// Encryption follows the engine's contract (core `open_encrypted_backend`), with
// its real Display text: the stored bytes are classified before the salt is
// used, a missing salt for an existing file is refused, and nothing is written
// by a refused open. The "key" is the passphrase and salt, kept beside the bytes.
const EMPTY_DB = () => new TextEncoder().encode(JSON.stringify({ docs: [], indexes: [], version: 0, generation: 0 }));
class OpfsDB extends MockDB {
  static openWithConfigAndOpfs(handle, config, passphrase = null, salt = null) {
    if (handle.closed) throw new Error('InvalidStateError: handle is closed');
    handle.fs.opens++;
    handle.fs.lastSalt = salt;
    const file = handle.file, existing = file.bytes !== null;
    if (passphrase) {
      if (existing && !file.key) throw 'encryption error: this database is not encrypted; open it without a passphrase. No stored data was changed';
      if (salt === null) throw existing && file.key
        ? 'encryption error: this database is encrypted but its salt file is missing; the key cannot be derived without it. Restore the file. No stored data was changed'
        : 'encryption error: the encryption salt file is missing, and this database already exists (it holds no data).';
      const key = `${passphrase}|${[...salt].join(',')}`;
      if (file.key && file.key !== key) throw 'encryption error: wrong passphrase, or the file was not encrypted with it (aead::Error)';
      file.key = key;
    } else if (file.key) {
      throw 'encryption error: the database\'s schema version record cannot be read with the key it was opened with (none, or a different one)';
    }
    // redb writes its header on open, so an opened file is never 0 bytes again.
    file.bytes ??= EMPTY_DB();
    const db = new OpfsDB(file.bytes); db.handle = handle;
    if (config) db.config = JSON.parse(config);
    return db;
  }
  io(kind) {
    if (this.latched) throw 'storage error: Previous I/O error occurred. Please close and re-open the database.';
    const fault = this.handle.fs.fault;
    if (fault?.op === kind && fault.times > 0) {
      fault.times--; this.latched = true;
      throw `storage error: I/O error: opfs ${kind}: QuotaExceededError`;
    }
  }
  commit(apply) {
    if (this.latched) this.io('read');
    const next = Object.assign(Object.create(OpfsDB.prototype), structuredClone({ docs: this.docs, indexes: this.indexes, version: this.version, generation: this.generation }));
    const result = apply.call(next);
    this.io('write'); this.io('flush');
    this.handle.file.bytes = new TextEncoder().encode(JSON.stringify({ docs: next.docs, indexes: next.indexes, version: next.version, generation: next.generation }));
    Object.assign(this, { docs: next.docs, indexes: next.indexes, version: next.version, generation: next.generation });
    return result;
  }
  insert(c, json) { return this.commit(function () { return MockDB.prototype.insert.call(this, c, json); }); }
  createIndex(c, f) { return this.commit(function () { return MockDB.prototype.createIndex.call(this, c, f); }); }
  setUserVersion(v) { return this.commit(function () { return MockDB.prototype.setUserVersion.call(this, v); }); }
  find() { if (this.latched) this.io('read'); return super.find(); }
  flush() { this.io('flush'); }
  free() { this.handle.fs.frees++; }
  // Engine errors that quote caller input, with the engine's real Display text
  // (IndexNotFound and InvalidFilter; see core error.rs).
  dropIndex(c, f) { throw `index not found: ${c}::${f}`; }
  count(c, filterJson) { if (filterJson && filterJson !== 'null') throw `invalid filter: ${filterJson}`; return this.docs.length; }
}
function opfsFileSystem() {
  const fs = { files: new Map(), fault: null, opens: 0, frees: 0, handleError: null };
  fs.root = { async getFileHandle(name, { create } = {}) {
    if (!fs.files.has(name)) {
      // Browsers reject with a DOMException named NotFoundError.
      if (!create) throw Object.assign(new Error(`NotFoundError: ${name}`), { name: 'NotFoundError' });
      fs.files.set(name, { bytes: null, open: false });
    }
    const file = fs.files.get(name);
    return { async createSyncAccessHandle() {
      if (fs.handleError) throw new Error(fs.handleError);
      // OPFS allows one sync access handle per file.
      if (file.open) throw new Error('NoModificationAllowedError: the file already has an open access handle');
      file.open = true;
      const handle = { fs, file, closed: false, close() { if (!this.closed) { this.closed = true; file.open = false; } },
        getSize: () => file.bytes?.byteLength ?? 0,
        read(out, { at }) { const src = (file.bytes ?? new Uint8Array()).subarray(at, at + out.length); out.set(src); return src.length; },
        write(data, { at }) {
          const next = new Uint8Array(Math.max(file.bytes?.byteLength ?? 0, at + data.length));
          if (file.bytes) next.set(file.bytes); next.set(data, at); file.bytes = next; return data.length;
        },
        flush() { fs.flushes = (fs.flushes ?? 0) + 1; } };
      return handle;
    } };
  } };
  return fs;
}
function environment({ opfsError = false, readError = false, deviceMemory, opfs = null } = {}) {
  const channels = new Map(), locks = new Set(), waiting = new Map(), snapshots = new Map();
  let fail = false;
  class Channel {
    constructor(name) { this.name = name; const peers = channels.get(name) ?? new Set(); peers.add(this); channels.set(name, peers); }
    postMessage(data) { for (const p of channels.get(this.name) ?? []) if (p !== this) queueMicrotask(() => p.onmessage?.({ data })); }
    close() { channels.get(this.name)?.delete(this); this.onmessage = null; }
  }
  const navigator = { deviceMemory, locks: { async request(name, options, callback) {
    if (locks.has(name)) {
      if (options.ifAvailable) return callback(null);
      await new Promise((resolve, reject) => {
        const list = waiting.get(name) ?? []; list.push(resolve); waiting.set(name, list);
        // An aborted request leaves the queue, as with the real Web Locks API.
        options.signal?.addEventListener('abort', () => { list.splice(list.indexOf(resolve) >>> 0, 1); reject(new Error('aborted')); }, { once: true });
      });
      if (options.signal?.aborted) throw new Error('aborted');
    }
    locks.add(name);
    try { return await callback({ name }); }
    finally { locks.delete(name); waiting.get(name)?.shift()?.(); }
  } } };
  if (opfsError) navigator.storage = { getDirectory: async () => { throw new Error('OPFS denied'); } };
  if (opfs) navigator.storage = { getDirectory: async () => opfs.root };
  const indexedDB = { open() {
    const request = {};
    request.result = { close() {}, transaction(_, mode) {
      const tx = { objectStore() { return {
        get(name) { const req = {}; queueMicrotask(() => { if (readError) { tx.error = new Error('IDB read failed'); tx.onabort?.(); return; } req.result = snapshots.get(name); req.onsuccess?.(); queueMicrotask(() => tx.oncomplete?.()); }); return req; },
        put(bytes, name) { queueMicrotask(() => {
          // A worker killed mid-transaction: IDB never commits the put.
          if (fail === 'hang') return;
          if (fail) { tx.error = new Error('QuotaExceededError'); tx.onabort?.(); }
          else { snapshots.set(name, bytes); tx.oncomplete?.(); }
        }); },
      }; } };
      return tx;
    } };
    queueMicrotask(() => request.onsuccess?.()); return request;
  } };
  const workers = [];
  function worker() {
    const ctx = vm.createContext({ MockDB, navigator, self: { indexedDB, crypto: globalThis.crypto }, BroadcastChannel: Channel,
      AbortController, console, setTimeout, clearTimeout, Uint8Array });
    // Tests replace this to delay or fail the wasm load.
    ctx.importWasm = async () => ({ default: async () => {}, WorkerDB: opfs ? OpfsDB : MockDB });
    vm.runInContext(source, ctx);
    const run = code => vm.runInContext(code, ctx);
    const call = (op, args = {}) => { ctx.command = { op, args }; return run('((c) => enqueue(() => dispatch(c.op, c.args)))(command)'); };
    const w = { run, call }; workers.push(w); return w;
  }
  // Terminating a worker runs none of its code: no close(), no flush. The lock
  // and its BroadcastChannel go away with it.
  const terminate = async w => {
    w.terminated = true;
    w.run('channel.close(); channel = null; clearTimeout(flushTimer); closed = true; releaseLock?.()');
    await new Promise(r => setTimeout(r, 0));
  };
  return { worker, terminate, snapshots, waitingFor: name => (waiting.get(name) ?? []).length, lockHeld: name => locks.has(name), failWrites: (mode = true) => { fail = mode; }, allowWrites: () => { fail = false; }, async close() {
    for (const w of workers.reverse()) if (!w.terminated) await w.call('close').catch(() => {});
  } };
}
test('automatic cache hints reach the engine without changing multi-tab configuration identity', async () => {
  const e = environment({ deviceMemory: 8 });
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'memory-test' });
    assert.equal(a.run('db.config.vector_cache_memory_bytes'), 8 * 1024 ** 3);
    assert.equal(a.run('activeConfigJson'), null);
    await b.call('init', { dbName: 'memory-test' });
    assert.equal(await b.call('isPrimary'), false);
    await a.call('close');
    for (let i = 0; i < 100 && !b.run('owner'); i++) await new Promise(r => setTimeout(r, 1));
    assert.equal(b.run('owner'), true);
    assert.equal(b.run('db.config.vector_cache_memory_bytes'), 8 * 1024 ** 3);
  } finally { await e.close(); }
});

test('IDB fallback elects one owner and secondary requests receive authoritative results', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    assert.equal(await a.call('isPrimary'), true); assert.equal(await b.call('isPrimary'), false);
    assert.equal(b.run('db'), null);
    assert.equal((await b.call('capabilities')).owner, false);
    await a.call('insert', { collection: 'docs', docJson: '{"_id":"fixed"}' });
    await assert.rejects(b.call('insert', { collection: 'docs', docJson: '{"_id":"fixed"}' }), /DuplicateId/);
    assert.equal(JSON.parse(await b.call('find', { collection: 'docs' })).length, 1);
    await b.call('createIndex', { collection: 'docs', field: 'title' });
    await b.call('setUserVersion', { version: 3 });
    await b.call('flush');
    assert.deepEqual(JSON.parse(await a.call('listIndexes', { collection: 'docs' })).btree, ['title']);
    assert.equal(await a.call('userVersion'), 3);
  } finally { await e.close(); }
});
test('a quota abort rejects both a durable write and explicit flush', async () => {
  const e = environment();
  try {
    const w = e.worker(); await w.call('init', { dbName: 'test' });
    e.failWrites();
    await assert.rejects(w.call('insert', { collection: 'docs', docJson: '{}' }), /QuotaExceeded/);
    await assert.rejects(w.call('flush'), /QuotaExceeded/);
    assert.equal(w.run('dirty'), true);
    await assert.rejects(w.call('find', { collection: 'docs' }), /persistence failed/);
  } finally { await e.close(); }
});
test('owner failover reloads committed DDL and data without replaying writes', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"once"}' });
    await b.call('createIndex', { collection: 'docs', field: 'title' });
    const before = await b.call('writeGeneration', { collection: 'docs' });
    await a.call('close');
    for (let i = 0; i < 100 && !b.run('owner'); i++) await new Promise(r => setTimeout(r, 1));
    assert.equal(b.run('owner'), true);
    assert.notEqual(await b.call('writeGeneration', { collection: 'docs' }), before);
    assert.equal(JSON.parse(await b.call('find', { collection: 'docs' })).length, 1);
    assert.deepEqual(JSON.parse(await b.call('listIndexes', { collection: 'docs' })).btree, ['title']);
  } finally { await e.close(); }
});
test('the queue orders async persistence before later reads', async () => {
  const e = environment();
  try {
    const w = e.worker(); await w.call('init', { dbName: 'test' });
    w.run(`globalThis.releaseSave = null; idbSaveSnapshot = () => new Promise(r => { releaseSave = r; });`);
    const insert = w.call('insert', { collection: 'docs', docJson: '{}' });
    await new Promise(r => setTimeout(r, 0));
    let readDone = false;
    const read = w.call('find', { collection: 'docs' }).then(v => { readDone = true; return v; });
    await new Promise(r => setTimeout(r, 0)); assert.equal(readDone, false);
    w.run('releaseSave()'); await insert;
    assert.equal(JSON.parse(await read).length, 1);
  } finally { await e.close(); }
});

test('storage read failures never open an empty replacement database', async () => {
  for (const options of [{ opfsError: true }, { readError: true }]) {
    const e = environment(options);
    try {
      const w = e.worker();
      await assert.rejects(w.call('init', { dbName: 'test' }), /OPFS denied|IDB read failed/);
      assert.equal(w.run('db'), null);
    } finally { await e.close(); }
  }
});
test('OPFS mutations do not export or persist full snapshots', async () => {
  const e = environment();
  try {
    const w = e.worker();
    w.run(`navigator.storage = { getDirectory: async () => ({ getFileHandle: async () => ({ createSyncAccessHandle: async () => ({ close() {} }) }) }) };
      MockDB.openWithConfigAndOpfs = () => new MockDB();`);
    await w.call('init', { dbName: 'test' });
    w.run(`db.exportSnapshot = () => { throw new Error('unexpected export'); };`);
    await w.call('insert', { collection: 'docs', docJson: '{}' });
    await w.call('flush');
    assert.equal((await w.call('capabilities')).storage, 'opfs');
  } finally { await e.close(); }
});

const settle = p => p.then(v => ({ ok: v }), e => ({ error: String(e.message ?? e) }));
const within = (p, ms) => Promise.race([p, new Promise(r => setTimeout(() => r({ timedOut: true }), ms))]);
async function untilOwner(w) {
  for (let i = 0; i < 200 && !w.run('owner'); i++) await new Promise(r => setTimeout(r, 1));
  return w.run('owner');
}

test('requests queued during takeover fail fast instead of stalling the new owner', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"acked"}' });
    // The owner stops answering, then dies while B has one request in flight
    // and another queued behind it.
    a.run('channel.onmessage = null');
    const inFlight = settle(b.call('insert', { collection: 'docs', docJson: '{"_id":"lost-reply"}' }));
    const queued = settle(b.call('insert', { collection: 'docs', docJson: '{"_id":"queued"}' }));
    await new Promise(r => setTimeout(r, 5));
    await e.terminate(a);
    const first = await within(inFlight, 1000), second = await within(queued, 1000);
    assert.match(first.error ?? '', /outcome(s)? (is|are) unknown/, 'an interrupted request stays explicitly unknown');
    assert.ok(!second.timedOut, 'a queued request must not wait out the 30 s RPC timeout');
    assert.match(second.error ?? '', /not executed/, 'a request never sent is a definite failure');
    assert.equal(await untilOwner(b), true);
    const ids = JSON.parse(await b.call('find', { collection: 'docs' })).map(d => d._id);
    assert.deepEqual(ids, ['acked'], 'nothing is replayed and the acknowledged write survives');
  } finally { await e.close(); }
});

test('a request carrying a previous owner epoch is rejected without executing', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    const stale = b.run('ownerEpoch');
    await e.terminate(a);
    assert.equal(await untilOwner(b), true);
    const c = e.worker(); await c.call('init', { dbName: 'test' });
    c.run(`ownerEpoch = ${JSON.stringify(stale)}`);
    await assert.rejects(c.call('insert', { collection: 'docs', docJson: '{"_id":"stale"}' }), /not executed/);
    assert.equal(JSON.parse(await b.call('find', { collection: 'docs' })).length, 0);
  } finally { await e.close(); }
});

test('a durable write whose persistence failed reports an unknown outcome', async () => {
  const e = environment();
  try {
    const w = e.worker(); await w.call('init', { dbName: 'test' });
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    e.failWrites();
    const failed = await settle(w.call('insert', { collection: 'docs', docJson: '{"_id":"applied-in-memory"}' }));
    assert.match(failed.error, /QuotaExceeded/, 'the storage error is preserved');
    // The write is already applied in memory, so a later successful barrier
    // persists it. Callers must therefore not read this as a definite failure.
    assert.match(failed.error, /outcome is unknown/);
    e.allowWrites();
    await w.call('flush');
    await w.call('close');
    const r = e.worker(); await r.call('init', { dbName: 'test' });
    assert.deepEqual(JSON.parse(await r.call('find', { collection: 'docs' })).map(d => d._id), ['committed', 'applied-in-memory']);
  } finally { await e.close(); }
});

test('eventual IDB writes: flush is the barrier and background failures are observable', async () => {
  const e = environment();
  try {
    const config = JSON.stringify({ durability: { flush_every_write: false, flush_ms: 5 } });
    const w = e.worker(); await w.call('init', { dbName: 'test', configJson: config });
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"flushed"}' });
    await w.call('flush');
    e.failWrites();
    // Eventual writes are acknowledged before persistence and are not blocked
    // by a failed background flush; the failure is reported, not hidden.
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"unflushed"}' });
    for (let i = 0; i < 100 && !(await w.call('capabilities')).storageError; i++) await new Promise(r => setTimeout(r, 2));
    const caps = await w.call('capabilities');
    assert.equal(caps.durableWrites, false);
    assert.match(caps.storageError ?? '', /QuotaExceeded/);
    await assert.rejects(w.call('flush'), /QuotaExceeded/);
    assert.equal(JSON.parse(await w.call('find', { collection: 'docs' })).length, 2);
    // The worker dies before any successful flush: the unflushed write is lost,
    // the flushed one is not, and the snapshot is never replaced with empty data.
    await e.terminate(w); e.allowWrites();
    const r = e.worker(); await r.call('init', { dbName: 'test', configJson: config });
    assert.deepEqual(JSON.parse(await r.call('find', { collection: 'docs' })).map(d => d._id), ['flushed']);
  } finally { await e.close(); }
});

test('an interrupted or oversized snapshot flush keeps the previous committed snapshot', async () => {
  const e = environment();
  try {
    const w = e.worker(); await w.call('init', { dbName: 'test' });
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    const before = e.snapshots.get('test');
    // The size limit is enforced on export; nothing is written.
    w.run('const realExport = db.exportSnapshot.bind(db); db.exportSnapshot = () => new Uint8Array(MAX_SNAPSHOT_BYTES + 1);');
    await assert.rejects(w.call('insert', { collection: 'docs', docJson: '{"_id":"too-big"}' }), /32 MiB/);
    assert.equal(e.snapshots.get('test'), before);
    // The IDB transaction never completes because the worker is killed mid-flush.
    w.run('db.exportSnapshot = realExport');
    e.failWrites('hang');
    const pending = settle(w.call('flush'));
    await new Promise(r => setTimeout(r, 5));
    await e.terminate(w); e.allowWrites();
    const r = e.worker(); await r.call('init', { dbName: 'test' });
    assert.deepEqual(JSON.parse(await r.call('find', { collection: 'docs' })).map(d => d._id), ['committed']);
    void pending;
  } finally { await e.close(); }
});

// ---------------------------------------------------------------------------
// v0.13.4 M1 — B-01: a tab that opens while the owner is still opening.
// ---------------------------------------------------------------------------

const sleep = ms => new Promise(r => setTimeout(r, ms));
// Stand-in for the wasm fetch and compile at the start of openOwner.
const slowWasm = (w, ms) => w.run(`{ const load = importWasm; importWasm = () => new Promise(r => setTimeout(r, ${ms})).then(load); }`);
// Record which requests reach a worker, and optionally drop them.
const tapRequests = w => w.run(`globalThis.seen = []; globalThis.drop = false; { const handler = channel.onmessage;
  channel.onmessage = ev => { if (ev.data?.type === 'taladb:request') seen.push(ev.data.op); if (!(drop && ev.data?.type === 'taladb:request')) handler(ev); }; }`);

test('B-01: a tab that opens while the owner is still opening joins it once it is ready', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    slowWasm(a, 200);
    const aInit = settle(a.call('init', { dbName: 'test' }));
    await sleep(20);
    const started = Date.now();
    const bInit = settle(b.call('init', { dbName: 'test' }));
    await sleep(20);
    assert.equal(a.run('owner'), false, 'A is still opening');
    assert.equal(b.run('pending.size'), 1, 'B has sent its handshake before A is ready');
    const result = await within(bInit, 2000);
    assert.ok(!result.timedOut, 'B must not wait for the 30 s RPC timeout');
    assert.deepEqual(result, { ok: null });
    assert.ok(Date.now() - started < 1000, `B joined in ${Date.now() - started} ms`);
    assert.deepEqual(await aInit, { ok: null });
    assert.equal(await a.call('isPrimary'), true); assert.equal(await b.call('isPrimary'), false);
    assert.equal(b.run('ownerEpoch'), a.run('epoch'));
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"via-b"}' });
    assert.deepEqual(JSON.parse(await a.call('find', { collection: 'docs' })).map(d => d._id), ['via-b']);
  } finally { await e.close(); }
});

test('B-01: several tabs opening at once all join a single owner', async () => {
  const e = environment();
  try {
    const tabs = [e.worker(), e.worker(), e.worker(), e.worker()];
    slowWasm(tabs[0], 100);
    const inits = [];
    for (const t of tabs) { inits.push(settle(t.call('init', { dbName: 'test' }))); await sleep(5); }
    const results = await within(Promise.all(inits), 2000);
    assert.ok(!results.timedOut, 'every tab opens without the 30 s timeout');
    assert.deepEqual(results, tabs.map(() => ({ ok: null })));
    const primaries = await Promise.all(tabs.map(t => t.call('isPrimary')));
    assert.deepEqual(primaries, [true, false, false, false]);
    for (const [i, t] of tabs.entries()) await t.call('insert', { collection: 'docs', docJson: `{"_id":"t${i}"}` });
    assert.equal(JSON.parse(await tabs[3].call('find', { collection: 'docs' })).length, 4);
  } finally { await e.close(); }
});

test('B-01: an owner change while the handshake is pending re-sends it to the new owner', async () => {
  const e = environment();
  try {
    const a = e.worker(), d = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await d.call('init', { dbName: 'test' });
    await d.call('insert', { collection: 'docs', docJson: '{"_id":"acked"}' });
    // A stops answering, so B's handshake stays pending through A's
    // announcement and then A's death; D takes over and announces.
    tapRequests(a); a.run('drop = true');
    const bInit = settle(b.call('init', { dbName: 'test' }));
    await sleep(5);
    a.run('announce()');
    await sleep(5);
    assert.equal(b.run('ownerEpoch'), a.run('epoch'), 'B saw A announce');
    assert.equal(b.run('pending.size'), 1);
    await e.terminate(a);
    assert.equal(await untilOwner(d), true);
    const result = await within(bInit, 2000);
    assert.deepEqual(result, { ok: null }, 'the read-only handshake is re-sent, not failed');
    assert.equal(b.run('ownerEpoch'), d.run('epoch'), 'B uses the new owner epoch, never the stale one');
    assert.deepEqual(JSON.parse(await b.call('find', { collection: 'docs' })).map(x => x._id), ['acked']);
  } finally { await e.close(); }
});

test('B-01: closing a tab whose open is pending releases its lock request, timers and channel', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    slowWasm(a, 100);
    const aInit = a.call('init', { dbName: 'test' });
    await sleep(10);
    const bInit = settle(b.call('init', { dbName: 'test' }));
    const bClose = settle(b.call('close'));
    assert.deepEqual(await within(bInit, 2000), { ok: null });
    assert.deepEqual(await within(bClose, 2000), { ok: null });
    await aInit;
    assert.equal(b.run('pending.size'), 0);
    assert.equal(b.run('channel'), null);
    assert.equal(e.waitingFor('taladb:taladb_test.redb'), 0, 'no ownership request left behind');
    // A tab terminated while its handshake is pending leaves nothing behind.
    const c = e.worker();
    slowWasm(c, 0);
    tapRequests(a); a.run('drop = true');
    const cInit = settle(c.call('init', { dbName: 'test' }));
    await sleep(5);
    await e.terminate(c);
    a.run('drop = false');
    assert.equal(await a.call('isPrimary'), true);
    assert.equal(e.waitingFor('taladb:taladb_test.redb'), 0);
    // A real terminated worker has no timers left; clear the mock's.
    c.run("rejectPending('terminated')");
    void cInit;
  } finally { await e.close(); }
});

test('B-01: an owner announcement never re-sends a mutation whose outcome is unknown', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    tapRequests(a); a.run('drop = true');
    const insert = settle(b.call('insert', { collection: 'docs', docJson: '{"_id":"once"}' }));
    await sleep(5);
    a.run('drop = false');
    a.run('announce()'); await sleep(5);
    a.run('announce()'); await sleep(5);
    assert.deepEqual(JSON.parse(a.run('JSON.stringify(seen)')), ['insert'], 'the insert was sent exactly once');
    assert.equal(JSON.parse(await a.call('find', { collection: 'docs' })).length, 0, 'and never executed');
    // Without an answer it stays pending until the 30 s timeout reports an
    // unknown outcome; end it the same way without waiting.
    assert.equal(b.run('pending.size'), 1);
    b.run("rejectPending('test teardown: outcome unknown')");
    assert.match((await insert).error, /outcome unknown/);
  } finally { await e.close(); }
});

// ---------------------------------------------------------------------------
// v0.13.4 M1 — B-02: a failed takeover must not orphan the surviving tab.
// ---------------------------------------------------------------------------

const failingWasm = (w, times) => w.run(`globalThis.wasmLoads = 0; { const load = importWasm; let left = ${times};
  importWasm = () => { wasmLoads++; return left-- > 0 ? Promise.reject(new Error('wasm fetch 404')) : load(); }; }`);

test('B-02: a takeover that fails once reports the cause at once and then recovers', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"acked"}' });
    // B never owned storage, so it never loaded wasm; that load now fails once.
    failingWasm(b, 1);
    b.run('takeoverRetryMs = 50');
    await a.call('close');
    await sleep(10);
    assert.equal(b.run('owner'), false);
    const call = await within(settle(b.call('find', { collection: 'docs' })), 1000);
    assert.ok(!call.timedOut, 'calls fail fast instead of waiting 30 s');
    assert.match(call.error, /wasm fetch 404/, 'the real takeover failure is reported');
    assert.match(call.error, /not executed/);
    assert.equal(await untilOwner(b), true, 'a later takeover succeeds');
    assert.equal(b.run('wasmLoads'), 2, 'a failed wasm load is not cached');
    assert.deepEqual(JSON.parse(await b.call('find', { collection: 'docs' })).map(x => x._id), ['acked']);
    assert.equal(b.run('takeoverError'), null);
  } finally { await e.close(); }
});

test('B-02: a permanent takeover failure stops after bounded retries and can rejoin a new owner', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    failingWasm(b, Infinity);
    b.run('takeoverRetryMs = 1');
    await a.call('close');
    await sleep(200);
    const attempts = b.run('wasmLoads');
    assert.equal(attempts, b.run('MAX_TAKEOVER_RETRIES') + 1, 'one attempt plus the bounded retries');
    await sleep(100);
    assert.equal(b.run('wasmLoads'), attempts, 'no further attempts: not a busy loop');
    assert.equal(b.run('takeoverTimer'), null);
    await assert.rejects(b.call('insert', { collection: 'docs', docJson: '{}' }), /not executed.*wasm fetch 404/);
    assert.equal(e.lockHeld('taladb:taladb_test.redb'), false);
    // Another tab opens and becomes owner: B becomes its client again and
    // re-joins the queue for the next takeover.
    const c = e.worker(); await c.call('init', { dbName: 'test' });
    assert.equal(await c.call('isPrimary'), true);
    await sleep(5);
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"via-b"}' });
    assert.deepEqual(JSON.parse(await c.call('find', { collection: 'docs' })).map(x => x._id), ['via-b']);
    assert.equal(e.waitingFor('taladb:taladb_test.redb'), 1, 'B waits for the next takeover again');
  } finally { await e.close(); }
});

test('B-02: closing during takeover recovery cancels the retry and leaks no lock request', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    failingWasm(b, Infinity);
    b.run('takeoverRetryMs = 50');
    await a.call('close');
    await sleep(10);
    assert.notEqual(b.run('takeoverTimer'), null, 'a retry is scheduled');
    const loads = b.run('wasmLoads');
    await b.call('close');
    assert.equal(b.run('takeoverTimer'), null);
    await sleep(150);
    assert.equal(b.run('wasmLoads'), loads, 'no retry after close');
    assert.equal(e.lockHeld('taladb:taladb_test.redb'), false);
    assert.equal(e.waitingFor('taladb:taladb_test.redb'), 0);
    assert.equal(b.run('pending.size'), 0);
  } finally { await e.close(); }
});

// ---------------------------------------------------------------------------
// v0.13.4 M1 — B-03: an OPFS I/O failure must not disable the owner.
// ---------------------------------------------------------------------------

async function opfsOwner(fs, configJson) {
  const e = environment({ opfs: fs });
  const w = e.worker(); await w.call('init', { dbName: 'test', configJson });
  assert.equal((await w.call('capabilities')).storage, 'opfs');
  return { e, w };
}
for (const op of ['write', 'flush']) {
  test(`B-03: a one-time OPFS ${op} failure is reported, then the owner reopens and keeps working`, async () => {
    const fs = opfsFileSystem();
    const { e, w } = await opfsOwner(fs);
    try {
      await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
      const epoch = w.run('epoch');
      fs.fault = { op, times: 1 };
      const failed = await settle(w.call('insert', { collection: 'docs', docJson: '{"_id":"failed"}' }));
      assert.match(failed.error, new RegExp(`I/O error: opfs ${op}`), 'the storage error is reported');
      assert.match(failed.error, /outcome is unknown and it was not retried/);
      assert.equal(w.run('owner'), true, 'ownership is kept: the lock was never released');
      assert.notEqual(w.run('epoch'), epoch, 'the reopened database has a new epoch');
      assert.deepEqual(JSON.parse(await w.call('find', { collection: 'docs' })).map(x => x._id), ['committed']);
      await w.call('insert', { collection: 'docs', docJson: '{"_id":"after"}' });
      assert.deepEqual(JSON.parse(await w.call('find', { collection: 'docs' })).map(x => x._id), ['committed', 'after'],
        'committed data survives and the failed insert is not replayed');
      assert.equal((await w.call('capabilities')).storageError, null);
      assert.equal(fs.opens, 2); assert.equal(fs.frees, 1, 'the failed handle was freed before reopening');
    } finally { await e.close(); }
  });
}

// v0.13.4 M5: under eventual durability the reopened state lacks every write
// acknowledged since the last flush. The database keeps running, so the error
// must say so; under immediate durability nothing acknowledged is lost.
for (const eventual of [true, false]) {
  test(`B-03: the reopen error ${eventual ? 'says' : 'does not say'} that unflushed writes were discarded (${eventual ? 'eventual' : 'immediate'} durability)`, async () => {
    const fs = opfsFileSystem();
    const { e, w } = await opfsOwner(fs, eventual ? JSON.stringify({ durability: { flush_every_write: false } }) : undefined);
    try {
      await w.call('insert', { collection: 'docs', docJson: '{"_id":"acked"}' });
      fs.fault = { op: 'write', times: 1 };
      const failed = await w.call('insert', { collection: 'docs', docJson: '{"_id":"failed"}' }).then(() => null, (x) => String(x.message ?? x));
      assert.match(failed, /outcome is unknown and it was not retried\. The database was reopened at its last durable state/);
      const discarded = /every write acknowledged since the last successful flush\(\) \(from any tab\) was discarded/;
      if (eventual) assert.match(failed, discarded); else assert.doesNotMatch(failed, discarded);
    } finally { await e.close(); }
  });
}

test('B-03: an explicit flush failure is reported and recovered the same way', async () => {
  const fs = opfsFileSystem();
  const { e, w } = await opfsOwner(fs, JSON.stringify({ durability: { flush_every_write: false } }));
  try {
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    fs.fault = { op: 'flush', times: 1 };
    await assert.rejects(w.call('flush'), /I\/O error: opfs flush/);
    assert.deepEqual(JSON.parse(await w.call('find', { collection: 'docs' })).map(x => x._id), ['committed']);
  } finally { await e.close(); }
});

test('B-03: a permanent storage failure stays observable and never yields an empty database', async () => {
  const fs = opfsFileSystem();
  const { e, w } = await opfsOwner(fs);
  try {
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    fs.fault = { op: 'write', times: Infinity };
    for (let i = 0; i < 3; i++) {
      await assert.rejects(w.call('insert', { collection: 'docs', docJson: `{"_id":"x${i}"}` }), /I\/O error: opfs write/);
    }
    // The file disappears and the handle cannot be reopened: every call says so.
    fs.files.delete('taladb_test.redb');
    await assert.rejects(w.call('insert', { collection: 'docs', docJson: '{"_id":"gone"}' }), /Reopening the database failed: NotFoundError/);
    await assert.rejects(w.call('find', { collection: 'docs' }), /reopening failed and the request was not executed: NotFoundError/);
    assert.equal(fs.files.has('taladb_test.redb'), false, 'no empty replacement file was created');
    const caps = await w.call('capabilities');
    assert.match(caps.storageError, /NotFoundError/);
    assert.equal(w.run('owner'), true); assert.equal(w.run('db'), null);
    assert.equal(e.lockHeld('taladb:taladb_test.redb'), true, 'ownership stays exclusive');
  } finally { await e.close(); }
});

test('B-03: recovery fences other tabs by epoch and keeps a single open handle', async () => {
  const fs = opfsFileSystem();
  const e = environment({ opfs: fs });
  try {
    const a = e.worker(), b = e.worker();
    await a.call('init', { dbName: 'test' }); await b.call('init', { dbName: 'test' });
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    const stale = b.run('ownerEpoch');
    fs.fault = { op: 'write', times: 1 };
    await assert.rejects(b.call('insert', { collection: 'docs', docJson: '{"_id":"failed"}' }), /outcome is unknown/);
    await sleep(5);
    assert.notEqual(b.run('ownerEpoch'), stale, 'B learned the new epoch from the announcement');
    await b.call('insert', { collection: 'docs', docJson: '{"_id":"after"}' });
    // A request still carrying the pre-failure epoch is refused unexecuted.
    b.run(`ownerEpoch = ${JSON.stringify(stale)}`);
    await assert.rejects(b.call('insert', { collection: 'docs', docJson: '{"_id":"stale"}' }), /not executed/);
    assert.deepEqual(JSON.parse(await a.call('find', { collection: 'docs' })).map(x => x._id), ['committed', 'after']);
    assert.equal([...fs.files.values()].filter(f => f.open).length, 1);
  } finally { await e.close(); }
});

test('B-03: ordinary engine errors do not reopen the database', async () => {
  const fs = opfsFileSystem();
  const { e, w } = await opfsOwner(fs);
  try {
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"dup"}' });
    const epoch = w.run('epoch');
    await assert.rejects(w.call('insert', { collection: 'docs', docJson: '{"_id":"dup"}' }), /^Error: DuplicateId$/);
    assert.equal(w.run('epoch'), epoch);
    assert.equal(fs.opens, 1);
  } finally { await e.close(); }
});

test('M1-F: an engine error quoting caller text that looks like a storage failure does not reopen', async () => {
  const fs = opfsFileSystem();
  const { e, w } = await opfsOwner(fs);
  try {
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    const epoch = w.run('epoch');
    await assert.rejects(w.call('dropIndex', { collection: 'docs', field: 'storage error: I/O error' }),
      /^index not found: docs::storage error: I\/O error$/);
    await assert.rejects(w.call('count', { collection: 'docs', filterJson: '{"x":{"$bad":"storage error: Previous I/O error"}}' }),
      /^invalid filter: /);
    assert.equal(w.run('epoch'), epoch, 'no reopen, no owner change');
    assert.equal(fs.opens, 1); assert.equal(fs.frees, 0);
    assert.equal((await w.call('capabilities')).storageError, null);
    // A genuine storage failure is still recognised and recovered.
    fs.fault = { op: 'write', times: 1 };
    await assert.rejects(w.call('insert', { collection: 'docs', docJson: '{"_id":"failed"}' }), /outcome is unknown/);
    assert.equal(fs.opens, 2);
  } finally { await e.close(); }
});

// ---------------------------------------------------------------------------
// v0.13.4 M2 — E-02: the browser salt is created only with a new database, a
// lost one is reported and never replaced, and encryption errors are not
// storage failures.
// ---------------------------------------------------------------------------

const SALT = 'taladb_test.redb.salt', DB_FILE = 'taladb_test.redb', PASS = 'synthetic-test-passphrase';
async function encryptedOpen(fs, passphrase = PASS) {
  const e = environment({ opfs: fs });
  const w = e.worker();
  const opened = await settle(w.call('init', { dbName: 'test', passphrase }));
  return { e, w, opened };
}
const snapshotOf = fs => ({ db: fs.files.get(DB_FILE)?.bytes?.slice(), key: fs.files.get(DB_FILE)?.key,
  salt: fs.files.get(SALT)?.bytes?.slice() ?? null });

test('E-02: a new encrypted database creates its salt, and a reopen uses the same one', async () => {
  const fs = opfsFileSystem();
  let { e, w, opened } = await encryptedOpen(fs);
  try {
    assert.equal(opened.error, undefined);
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"secret"}' });
    const salt = fs.files.get(SALT).bytes.slice();
    assert.equal(salt.length, 16);
    assert.deepEqual([...fs.lastSalt], [...salt], 'the engine received the stored salt');
    await w.call('close');
    ({ e, w, opened } = await encryptedOpen(fs));
    assert.equal(opened.error, undefined);
    assert.deepEqual([...fs.files.get(SALT).bytes], [...salt], 'the salt is never regenerated');
    assert.deepEqual(JSON.parse(await w.call('find', { collection: 'docs' })).map(x => x._id), ['secret']);
  } finally { await e.close(); }
});

for (const [what, lose] of [
  ['a deleted salt file', fs => fs.files.delete(SALT)],
  ['an empty salt file', fs => { fs.files.get(SALT).bytes = new Uint8Array(); }],
]) {
  test(`E-02: ${what} on an existing encrypted database is refused and never replaced`, async () => {
    const fs = opfsFileSystem();
    const created = await encryptedOpen(fs);
    await created.w.call('insert', { collection: 'docs', docJson: '{"_id":"secret"}' });
    await created.w.call('close');
    const salt = fs.files.get(SALT).bytes.slice();
    lose(fs);
    const before = snapshotOf(fs);
    const { e, opened } = await encryptedOpen(fs);
    try {
      assert.match(opened.error, /salt file is missing; the key cannot be derived/);
      assert.equal(fs.lastSalt, null, 'no salt was invented for existing ciphertext');
      assert.deepEqual(snapshotOf(fs), before, 'the database and the salt sidecar are unchanged');
      assert.equal(e.lockHeld(`taladb:${DB_FILE}`), false, 'the failed open released ownership');
    } finally { await e.close(); }
    // Restoring the original salt opens the data again.
    fs.files.set(SALT, { bytes: salt, open: false });
    const restored = await encryptedOpen(fs);
    try {
      assert.equal(restored.opened.error, undefined);
      assert.deepEqual(JSON.parse(await restored.w.call('find', { collection: 'docs' })).map(x => x._id), ['secret']);
    } finally { await restored.e.close(); }
  });
}

test('E-02: a plaintext database opened with a passphrase is refused and leaves no salt behind', async () => {
  const fs = opfsFileSystem();
  const plain = await opfsOwner(fs);
  await plain.w.call('insert', { collection: 'docs', docJson: '{"_id":"plain"}' });
  await plain.w.call('close');
  const before = snapshotOf(fs);
  const { e, opened } = await encryptedOpen(fs);
  try {
    assert.match(opened.error, /this database is not encrypted; open it without a passphrase/);
    assert.equal(fs.files.has(SALT), false, 'no stray salt sidecar');
    assert.deepEqual(snapshotOf(fs), before);
  } finally { await e.close(); }
});

test('E-02: a wrong passphrase fails explicitly, changes nothing, and a correct open follows', async () => {
  const fs = opfsFileSystem();
  const created = await encryptedOpen(fs);
  await created.w.call('insert', { collection: 'docs', docJson: '{"_id":"secret"}' });
  await created.w.call('close');
  const before = snapshotOf(fs);
  const wrong = await encryptedOpen(fs, 'wrong-passphrase');
  try {
    assert.match(wrong.opened.error, /wrong passphrase, or the file was not encrypted with it/);
    assert.doesNotMatch(wrong.opened.error, /wrong-passphrase/, 'the passphrase is not echoed');
    assert.deepEqual(snapshotOf(fs), before, 'database bytes, key and salt are unchanged');
  } finally { await wrong.e.close(); }
  // Without a passphrase: refused, not opened as an empty plaintext database.
  const none = await encryptedOpen(fs, null);
  try {
    assert.match(none.opened.error, /cannot be read with the key it was opened with/);
    assert.deepEqual(snapshotOf(fs), before);
  } finally { await none.e.close(); }
  const right = await encryptedOpen(fs);
  try {
    assert.equal(right.opened.error, undefined);
    assert.deepEqual(JSON.parse(await right.w.call('find', { collection: 'docs' })).map(x => x._id), ['secret']);
  } finally { await right.e.close(); }
});

test('E-02: an encryption error during an operation is not treated as a storage failure', async () => {
  const fs = opfsFileSystem();
  const { e, w } = await encryptedOpen(fs);
  try {
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"secret"}' });
    const epoch = w.run('epoch');
    // e.g. a damaged record whose authentication tag no longer verifies.
    w.run("db.find = () => { throw 'encryption error: aead::Error'; }");
    await assert.rejects(w.call('find', { collection: 'docs' }), /^encryption error: aead::Error$/);
    assert.equal(w.run('epoch'), epoch, 'no reopen, no owner change');
    assert.equal(fs.opens, 1); assert.equal(fs.frees, 0);
    assert.equal((await w.call('capabilities')).storageError, null);
  } finally { await e.close(); }
});

test('E-02: recovery from an I/O failure never creates a salt for the existing file', async () => {
  const fs = opfsFileSystem();
  const { e, w } = await encryptedOpen(fs);
  try {
    await w.call('insert', { collection: 'docs', docJson: '{"_id":"committed"}' });
    fs.files.delete(SALT);
    fs.fault = { op: 'write', times: 1 };
    const failed = await settle(w.call('insert', { collection: 'docs', docJson: '{"_id":"failed"}' }));
    assert.match(failed.error, /outcome is unknown/);
    assert.match(failed.error, /Reopening the database failed: .*salt file is missing/);
    assert.equal(fs.files.has(SALT), false, 'no replacement salt');
    assert.equal(fs.lastSalt, null);
    assert.equal(w.run('db'), null, 'no database is open under a wrong key');
    assert.equal(e.lockHeld(`taladb:${DB_FILE}`), true, 'ownership stays exclusive');
  } finally { await e.close(); }
});

// ---------------------------------------------------------------------------
// v0.13.4 M1 — B-14: equivalent configurations in a different key order.
// ---------------------------------------------------------------------------

test('B-14: tabs accept the same configuration in a different key order, and still refuse a different one', async () => {
  const e = environment();
  try {
    const a = e.worker(), b = e.worker(), c = e.worker();
    await a.call('init', { dbName: 'test', configJson: '{"durability":{"flush_every_write":true,"flush_ms":5},"vector_cache_memory_bytes":1024}' });
    await b.call('init', { dbName: 'test', configJson: '{"vector_cache_memory_bytes":1024,"durability":{"flush_ms":5,"flush_every_write":true}}' });
    assert.equal(await b.call('isPrimary'), false);
    await assert.rejects(c.call('init', { dbName: 'test', configJson: '{"vector_cache_memory_bytes":2048,"durability":{"flush_ms":5,"flush_every_write":true}}' }),
      /same database configuration/);
  } finally { await e.close(); }
});
