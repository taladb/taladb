// Phase 10 fault injection. Prepended (after the imports) to the production
// worker by server.mjs, only for test URLs. Each fault targets files by the
// names the backup and restore code gives them, so database I/O is untouched.
const __FAULT = __FAULT__;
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
    return move.call(this, dir, name, ...rest);
  };
}
