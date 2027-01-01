// Phase 10 fault injection. Prepended (after the imports) to the production
// worker by server.mjs, only for test URLs. Each fault targets files by the
// names the backup and restore code gives them, so database I/O is untouched.
const __FAULT = __FAULT__;
// M4-C: no OPFS sync access handles (removed at the end of this block, after
// the wrappers below are installed), so the worker uses the IndexedDB fallback.
const __NO_OPFS = __NO_OPFS__;
{
  const names = new WeakMap();
  const create = FileSystemFileHandle.prototype.createSyncAccessHandle;
  FileSystemFileHandle.prototype.createSyncAccessHandle = async function (...a) {
    const h = await create.apply(this, a);
    names.set(h, this.name);
    return h;
  };
  const isArtifact = (h) => /\.tdbk\.partial$/.test(names.get(h) ?? '');
  const isStagingDb = (h) => names.get(h) === 'db.redb';
  const isStagingSalt = (h) => names.get(h) === 'db.redb.salt';
  const flush = FileSystemSyncAccessHandle.prototype.flush;
  FileSystemSyncAccessHandle.prototype.flush = function () {
    if ((__FAULT === 'backup-flush' && isArtifact(this)) || (__FAULT === 'staging-flush' && isStagingDb(this))) {
      throw new DOMException('injected flush failure', 'InvalidStateError');
    }
    return flush.call(this);
  };
  const write = FileSystemSyncAccessHandle.prototype.write;
  FileSystemSyncAccessHandle.prototype.write = function (buf, opts) {
    if (__FAULT === 'backup-short-write' && isArtifact(this) && (opts?.at ?? 0) > 0) return Math.max(0, buf.byteLength - 1);
    if (__FAULT === 'salt-short-write' && isStagingSalt(this)) return buf.byteLength - 3;
    return write.call(this, buf, opts);
  };
  const move = FileSystemFileHandle.prototype.move;
  FileSystemFileHandle.prototype.move = function (dir, name, ...rest) {
    if (__FAULT === 'publish-db' && /^taladb_restored-.*\.redb$/.test(name ?? '')) return Promise.reject(new DOMException('injected move failure', 'QuotaExceededError'));
    if (__FAULT === 'publish-salt' && /^taladb_restored-.*\.redb\.salt$/.test(name ?? '')) return Promise.reject(new DOMException('injected move failure', 'QuotaExceededError'));
    if (__FAULT === 'backup-publish' && /\.tdbk$/.test(name ?? '')) return Promise.reject(new DOMException('injected move failure', 'QuotaExceededError'));
    const isDb = /^taladb_restored-.*\.redb$/.test(name ?? '');
    const isSalt = /^taladb_restored-.*\.redb\.salt$/.test(name ?? '');
    if (__CRASH && (isDb || isSalt)) return __crashMove(this, dir, name, rest, isDb ? 'db' : 'salt');
    return move.call(this, dir, name, ...rest);
  };

  // --- Crash probes (crash-probes.mjs, RB-M4A-03) ---------------------------
  // `pause-*` points report to /probe and then never continue, so the test
  // can kill the browser process while the worker is parked there.
  // `signal-*` points report, wait for the reply, then run the real move and
  // report its duration: the test kills the browser at a delay after the
  // report, during or around the move.
  const __CRASH = /^(pause|signal)-/.test(__FAULT);
  const __probe = (o) => fetch('/probe', { method: 'POST', body: JSON.stringify({ ...o, fault: __FAULT, at: performance.now() }) }).then((r) => r.text()).catch(() => {});
  const __hang = () => new Promise(() => {});
  const __shaHex = async (file) => [...new Uint8Array(await crypto.subtle.digest('SHA-256', await file.arrayBuffer()))].map((b) => b.toString(16).padStart(2, '0')).join('');
  let __published = false;
  async function __crashMove(handle, dir, name, rest, kind) {
    const file = await handle.getFile();
    const info = { name, kind, size: file.size, sha256: await __shaHex(file) };
    if (__FAULT === `pause-before-${kind}-move`) { await __probe({ point: `before-${kind}-move`, ...info }); return __hang(); }
    if (__FAULT === `signal-${kind}-move`) {
      await __probe({ point: `${kind}-move-start`, ...info });
      const t0 = performance.now();
      const r = await move.call(handle, dir, name, ...rest);
      __probe({ point: `${kind}-move-end`, name, ms: performance.now() - t0, startedAt: t0 });
      return r;
    }
    const t0 = performance.now();
    const r = await move.call(handle, dir, name, ...rest);
    __published = true;
    // Records what was moved (size and hash before the move) for the test.
    await __probe({ point: `${kind}-moved`, ...info, ms: performance.now() - t0 });
    return r;
  }
  // After both moves, the job removes its own staging directory and then
  // returns the identity: pause at either point.
  const removeEntry = FileSystemDirectoryHandle.prototype.removeEntry;
  FileSystemDirectoryHandle.prototype.removeEntry = function (name, ...rest) {
    // RB-M5AF-01: a job's own temporary files cannot be removed.
    if (__FAULT === 'cleanup' && (this.name === '.taladb-restore' || /\.tdbk\.partial$/.test(name))) {
      return Promise.reject(new DOMException('injected removal failure', 'NoModificationAllowedError'));
    }
    if (__FAULT === 'pause-after-publish' && __published && this.name === '.taladb-restore') {
      return __probe({ point: 'after-publish-before-cleanup', token: name }).then(__hang);
    }
    return removeEntry.call(this, name, ...rest);
  };
  if (__FAULT === 'pause-before-return') {
    const post = self.postMessage.bind(self);
    self.postMessage = (data, ...rest) => {
      if (typeof data?.result?.name === 'string' && data.result.name.startsWith('restored-')) {
        __probe({ point: 'before-return', name: data.result.name, destinationEncrypted: data.result.destinationEncrypted });
        return undefined;
      }
      return post(data, ...rest);
    };
  }

  // --- IndexedDB fallback restore (M4-C) ---------------------------------
  // `idbAddSnapshot` is the worker's publication step (a function
  // declaration, so its binding can be replaced here). `pause-before-idb-add`
  // reports and never publishes; `signal-idb-add` reports, publishes, and
  // reports again, so the runner can kill the browser around the commit.
  // `idb-add-abort` aborts the publishing transaction (a quota failure or an
  // eviction looks the same to the worker: an aborted transaction).
  if (__FAULT === 'pause-before-idb-add' || __FAULT === 'signal-idb-add') {
    const real = idbAddSnapshot;
    idbAddSnapshot = async (name, bytes) => {
      if (__FAULT === 'pause-before-idb-add') { await __probe({ point: 'before-idb-add', name, size: bytes.byteLength }); return __hang(); }
      await __probe({ point: 'idb-add-start', name, size: bytes.byteLength });
      const t0 = performance.now();
      await real(name, bytes);
      __probe({ point: 'idb-add-end', name, ms: performance.now() - t0 });
    };
  }
  if (__FAULT === 'idb-add-abort') {
    const add = IDBObjectStore.prototype.add;
    IDBObjectStore.prototype.add = function (value, key) {
      const req = add.call(this, value, key);
      if (typeof key === 'string' && key.startsWith('restored-')) this.transaction.abort();
      return req;
    };
  }
  if (__NO_OPFS) delete FileSystemFileHandle.prototype.createSyncAccessHandle;
}
