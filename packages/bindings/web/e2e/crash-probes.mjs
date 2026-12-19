// v0.14.0 M4-B.0 (RB-M4A-03): browser restore publication under REAL process
// termination. Test-only evidence tooling; not part of `run.mjs`.
//
//   node crash-probes.mjs <chrome|chromium|firefox|webkit> <out.json>
//        [--port N] [--profile DIR] [--large-mb 150] [--k2 10] [--cases K1,K2,...]
//
// Each kill case parks (or signals) the production restore worker at one
// point of `publish()` through fault-prelude.js (`?fault=pause-*|signal-*`),
// SIGKILLs every process of the browser launch, relaunches the SAME profile
// on the SAME origin (fixed port), and inspects OPFS from a page.
//
// Section `simulated` re-runs the existing in-browser fault injections
// (`?fault=` exceptions, worker termination): no process is killed there.
import { mkdir, rm, writeFile, readFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startServer, launchEngine, openHarness, sleep } from './crash-lib.mjs';

const argv = process.argv.slice(2);
const engine = argv[0];
const out = argv[1];
const opt = (k, d) => { const i = argv.indexOf(`--${k}`); return i >= 0 ? argv[i + 1] : d; };
const PORTS = { chrome: 47311, chromium: 47312, firefox: 47313, webkit: 47314 };
const port = Number(opt('port', PORTS[engine]));
const profile = opt('profile', join(tmpdir(), `taladb-m4b-crash-${engine}-${port}`));
const largeMb = Number(opt('large-mb', 150));
const k2Reps = Number(opt('k2', 10));
const only = opt('cases', null)?.split(',');
const want = (c) => !only || only.includes(c);
if (!PORTS[engine] || !out) { console.error('usage: crash-probes.mjs <chrome|chromium|firefox|webkit> <out.json> [...]'); process.exit(2); }

process.on('unhandledRejection', (e) => console.error(`[unhandled] ${String(e?.message ?? e).slice(0, 200)}`));

const DEST = 'dest pass';
const SMALL_N = 300, KEEP_N = 500, KEEP_ENC_N = 200;
const KEEPERS = ['taladb_keeper.redb', 'taladb_keeper-enc.redb', 'taladb_keeper-enc.redb.salt'];
const log = (...a) => console.log(`[${engine} ${new Date().toISOString().slice(11, 19)}]`, ...a);

const wasm = await readFile(new URL('../pkg/taladb_web_bg.wasm', import.meta.url));
const server = await startServer(port);
const report = {
  engine, origin: server.origin, port,
  profile: '<scratch>/' + profile.split('/').pop(),
  wasm_sha256: createHash('sha256').update(wasm).digest('hex'),
  host: `${process.platform} ${process.arch}`,
  started_at: new Date().toISOString(),
  method: {
    kill: 'SIGKILL to every process of the launch in one burst (descendants of the runner minus the e2e server; for WebKit also the Playwright WebKit XPC services started by this launch), then pkill -9 -f <unique profile dir> as a sweep',
    relaunch: 'same persistent profile directory, same origin (fixed port)',
    note: 'Process termination, not power loss: the OS page cache survives a SIGKILL, so these probes say nothing about durability against power failure',
  },
  setup: null, simulated: null, timing: null, cases: [], final: null,
};
const save = () => writeFile(out, JSON.stringify(report, null, 1));

let B = null;
async function launch() {
  B = await launchEngine(engine, profile, { serverPid: server.proc.pid });
  await openHarness(B.page, server.origin);
  report.version ??= B.version;
  report.user_agent ??= await B.page.evaluate('navigator.userAgent');
}
const ev = (fn, arg) => B.page.evaluate(fn, arg);
const busyWait = (ms) => { const end = process.hrtime.bigint() + BigInt(Math.round(ms * 1e6)); while (process.hrtime.bigint() < end); };

// --- setup (fresh profile) -------------------------------------------------------
await rm(profile, { recursive: true, force: true });
await mkdir(profile, { recursive: true });
await launch();
log('setup: keepers, small and large artifacts');
report.setup = await ev(async (cfg) => {
  const { openDB } = window.taladb;
  const ck = window.__ck;
  const k = await openDB('keeper');
  await k.collection('k').insertMany(Array.from({ length: cfg.KEEP_N }, (_, i) => ({ i, s: 'keep ' + i })));
  await k.close();
  const ke = await openDB('keeper-enc', { passphrase: 'keeper pass' });
  await ke.collection('k').insertMany(Array.from({ length: cfg.KEEP_ENC_N }, (_, i) => ({ i })));
  await ke.close();
  const s = await openDB('src-small');
  await s.collection('docs').insertMany(Array.from({ length: cfg.SMALL_N }, (_, i) => ({ i, pad: 'p'.repeat(200) + i })));
  const small = await s.backup({ key: ck.RAW_KEY });
  await s.close();
  const L = await openDB('src-large');
  const half = 24 * 1024;
  const n = Math.ceil((cfg.largeMb * 1024 * 1024) / (half * 2));
  const t0 = performance.now();
  for (let i = 0; i < n; i += 100) {
    const batch = [];
    for (let j = i; j < Math.min(n, i + 100); j++) {
      const r = crypto.getRandomValues(new Uint8Array(half));
      let hex = '';
      for (let b = 0; b < r.length; b++) hex += (r[b] < 16 ? '0' : '') + r[b].toString(16);
      batch.push({ i: j, blob: hex });
    }
    await L.collection('big').insertMany(batch);
  }
  const insertMs = performance.now() - t0;
  const large = await L.backup({ key: ck.RAW_KEY, stepBytes: 8 << 20 });
  await L.close();
  const largeDbSize = (await ck.file('taladb_src-large.redb')).size;
  await ck.remove('taladb_src-large.redb');
  return {
    small: { path: '.taladb-backups/' + small.name, size: small.size, docs: cfg.SMALL_N },
    large: { path: '.taladb-backups/' + large.name, size: large.size, docs: n, sourceDbBytes: largeDbSize, insertMs: Math.round(insertMs) },
    keepers: await ck.shas(cfg.KEEPERS),
  };
}, { KEEP_N, KEEP_ENC_N, SMALL_N, largeMb, KEEPERS });
const SMALL = report.setup.small.path, LARGE = report.setup.large.path, LARGE_N = report.setup.large.docs;
await save();

// --- (a) simulated failure injection: no process is killed ------------------------
log('simulated faults');
report.simulated = await ev(async (cfg) => {
  const ck = window.__ck;
  const results = {};
  const restoredRoot = async () => (await ck.tree()).filter(([p]) => /^taladb_restored-/.test(p)).map(([p]) => p);
  const staging = async () => (await ck.tree()).filter(([p]) => /^\.taladb-restore\/./.test(p)).map(([p]) => p);
  for (const [fault, dest] of [['staging-flush', null], ['salt-short-write', cfg.DEST], ['publish-db', null], ['publish-salt', cfg.DEST]]) {
    const pre = await restoredRoot(), preS = await staging();
    const err = await ck.rejection(ck.restore('?fault=' + fault, cfg.SMALL, { destinationPassphrase: dest }));
    const post = await restoredRoot(), postS = await staging();
    results[fault] = { err: err?.slice(0, 200) ?? null, newRootEntries: post.filter((p) => !pre.includes(p)), newStagingEntries: postS.filter((p) => !preS.includes(p)) };
  }
  {
    // A worker terminated mid-push (the browser keeps running).
    const pre = await restoredRoot(), preS = await staging();
    const size = (await ck.file(cfg.SMALL)).size;
    const r = await ck.restore('', cfg.SMALL, {}, { stopAt: Math.floor(size / 2), keep: true });
    r.worker.terminate();
    await new Promise((res) => setTimeout(res, 300));
    const post = await restoredRoot(), postS = await staging();
    results['worker-terminate-mid-push'] = { newRootEntries: post.filter((p) => !pre.includes(p)), newStagingEntries: postS.filter((p) => !preS.includes(p)) };
    // Test hygiene: remove this job's own leftover by name.
    for (const p of results['worker-terminate-mid-push'].newStagingEntries.filter((x) => /^\.taladb-restore\/[0-9a-z]{26}\/$/.test(x))) await ck.remove(p);
  }
  const backups = async () => (await ck.tree()).filter(([p]) => p.startsWith('.taladb-backups/') && !p.endsWith('/')).map(([p]) => p);
  for (const fault of ['backup-flush', 'backup-short-write', 'backup-publish']) {
    const pre = new Set(await backups());
    const w = ck.raw('?fault=' + fault);
    try {
      await w.call('init', { dbName: 'bk-fault-' + fault });
      await w.call('insertMany', { collection: 'f', docsJson: JSON.stringify(Array.from({ length: 300 }, (_, i) => ({ i, pad: 'z'.repeat(400) }))) });
      const { jobId } = await w.call('backupBegin', { rawKey: ck.RAW_KEY });
      let err = null, finished = false;
      for (;;) {
        try { const s = await w.call('backupStep', { jobId, maxBytes: 65536 }); if (s.state === 'finished') { finished = true; break; } }
        catch (e) { err = String(e.message); break; }
      }
      results[fault] = { err: err?.slice(0, 200) ?? null, finished, newArtifacts: (await backups()).filter((p) => !pre.has(p)) };
      await w.call('close');
    } finally { w.terminate(); }
  }
  return results;
}, { SMALL, DEST });
report.simulated_pass = Object.entries(report.simulated).every(([k, v]) => (k === 'worker-terminate-mid-push'
  ? v.newRootEntries.length === 0
  : v.err !== null && (v.newRootEntries ?? []).length === 0 && (v.newArtifacts ?? []).length === 0 && (v.newStagingEntries ?? []).length === 0));
await save();

// --- move timing, no kill ------------------------------------------------------------
log('timing passes');
report.timing = {};
for (const [label, path, dest, fault, collection, n] of [
  ['small-db', SMALL, null, 'signal-db-move', 'docs', SMALL_N],
  ['small-salt', SMALL, DEST, 'signal-salt-move', 'docs', SMALL_N],
  ['large-db', LARGE, null, 'signal-db-move', 'big', LARGE_N],
  ['large-db-2', LARGE, null, 'signal-db-move', 'big', LARGE_N],
]) {
  const from = server.probes.length;
  const t0 = Date.now();
  const r = await ev(async (a) => {
    const res = await window.__ck.restore('?fault=' + a.fault, a.path, { destinationPassphrase: a.dest });
    const count = await window.__ck.tryCount(res.name, a.dest ? { passphrase: a.dest } : null, a.collection);
    return { name: res.name, count };
  }, { path, dest, fault, collection });
  const kind = fault.includes('salt') ? 'salt' : 'db';
  const start = server.probes.slice(from).find((p) => p.point === `${kind}-move-start`);
  const end = server.probes.slice(from).find((p) => p.point === `${kind}-move-end`);
  report.timing[label] = { restoreWallMs: Date.now() - t0, movedBytes: start?.size, moveMs: end?.ms, signalToMoveStartMs: end && start ? end.startedAt - start.at : null, count: r.count, countOk: r.count.ok && r.count.count === n };
  if (label.startsWith('large')) await ev((name) => window.__ck.remove(`taladb_${name}.redb`), r.name);
  log(label, JSON.stringify(report.timing[label]));
  await save();
}

// --- kill cases ------------------------------------------------------------------------

/** Kill the launch at a probe point; relaunch; return the raw observations. */
async function killAt({ query, path, args, point, delayMs = 0 }) {
  const preTree = await ev(() => window.__ck.tree());
  const preStagingFiles = preTree.filter(([p, k]) => p.startsWith('.taladb-restore/') && k === 'file').map(([p]) => p);
  const preStaging = await ev((ps) => window.__ck.shas(ps), preStagingFiles);
  const pids = B.pids();
  const from = server.probes.length;
  await ev((a) => {
    window.__job = window.__ck.restore(a.query, a.path, a.args).then((r) => { window.__done = r; }, (e) => { window.__err = String(e); });
    return true;
  }, { query, path, args });
  const probe = await server.waitProbe((p) => p.point === point, { from });
  if (delayMs > 0) busyWait(delayMs);
  const kill = B.kill(pids);
  kill.fromProbeUs = Number(kill.burstStartHr - probe.hr) / 1000; delete kill.burstStartHr;
  kill.requestedDelayMs = delayMs;
  const left = await B.waitGone(pids);
  const stragglers = B.pids();
  if (stragglers.length) { B.kill(stragglers); await B.waitGone(stragglers); }
  kill.survivorsAfter20s = left;
  kill.stragglersKilled = stragglers.map((p) => p.exe);
  const probesBefore = server.probes.slice(from).map(({ point, name, size, sha256, ms }) => ({ point, name, size, sha256, ms }));
  await sleep(500);
  await launch();
  const tree = await ev(() => window.__ck.tree());
  const priorStagingNow = await ev((ps) => window.__ck.shas(ps), Object.keys(preStaging));
  const keepers = await ev((ps) => window.__ck.shas(ps), KEEPERS);
  const newEntries = tree.filter(([p]) => !preTree.some(([q]) => q === p));
  const goneEntries = preTree.filter(([p]) => !tree.some(([q]) => q === p)).map(([p]) => p);
  return {
    probe: { point: probe.point, name: probe.name, size: probe.size, sha256: probe.sha256 },
    probes: probesBefore,
    kill,
    afterRelaunch: { newEntries, goneEntries },
    priorStagingIntact: Object.keys(preStaging).every((p) => preStaging[p] === priorStagingNow[p]),
    priorStagingCount: Object.keys(preStaging).length,
    keepersIntact: KEEPERS.every((p) => keepers[p] === report.setup.keepers[p]),
  };
}

const rootState = async (name) => ev(async (n) => {
  const ck = window.__ck;
  const tree = await ck.tree();
  const db = tree.find(([p]) => p === `taladb_${n}.redb`);
  const salt = tree.find(([p]) => p === `taladb_${n}.redb.salt`);
  return {
    db: db ? { size: db[2], sha256: await ck.sha(db[0]) } : null,
    salt: salt ? { size: salt[2], sha256: await ck.sha(salt[0]) } : null,
    otherRestoredRoot: tree.filter(([p]) => /^taladb_restored-/.test(p) && !p.startsWith(`taladb_${n}.`)).length,
  };
}, name);
const stagingOf = (raw) => {
  const dirs = raw.afterRelaunch.newEntries.filter(([p, k]) => k === 'dir' && /^\.taladb-restore\/[0-9a-z]{26}\/$/.test(p)).map(([p]) => p);
  return dirs.map((d) => ({ dir: d, files: raw.afterRelaunch.newEntries.filter(([p, k]) => k === 'file' && p.startsWith(d)).map(([p, , s]) => [p.slice(d.length), s]) }));
};
const stagingSha = async (dir, file) => ev((p) => window.__ck.sha(p), dir + file);

async function record(c) {
  c.pass = c.checks.every((x) => x.ok);
  report.cases.push(c);
  log(c.id, c.pass ? 'PASS' : 'FAIL', c.outcome ?? '', JSON.stringify(c.checks.filter((x) => !x.ok)));
  await save();
}
const check = (c, ok, what, detail) => c.checks.push({ ok: !!ok, what, ...(detail === undefined ? {} : { detail }) });
async function runCase(id, fn) {
  if (!want(id.split('#')[0])) return;
  log('case', id);
  const c = { id, checks: [], at: new Date().toISOString() };
  try { await fn(c); } catch (e) {
    c.error = String(e?.stack ?? e).slice(0, 600);
    check(c, false, 'case ran to completion', c.error);
    // Make sure a browser is up for the next case.
    try { await ev(() => 1); } catch { try { const p = B.pids(); B.kill(p); await B.waitGone(p); } catch {} await launch(); }
  }
  await record(c);
}

// K1/K1e: parked just before the database move.
for (const [id, dest] of [['K1', null], ['K1e', DEST]]) {
  await runCase(id, async (c) => {
    c.killPoint = 'before database publication (parked just before stagingDb.move)';
    c.destination = dest ? 'encrypted' : 'plaintext';
    const raw = await killAt({ query: '?fault=pause-before-db-move', path: SMALL, args: { destinationPassphrase: dest }, point: 'before-db-move' });
    Object.assign(c, raw);
    const name = raw.probe.name.replace(/^taladb_/, '').replace(/\.redb$/, '');
    const root = await rootState(name);
    const st = stagingOf(raw);
    c.onDisk = { root, staging: st };
    check(c, !root.db && !root.salt, 'nothing at the generated root names');
    check(c, raw.afterRelaunch.newEntries.every(([p]) => !/^taladb_restored-/.test(p)), 'no new taladb_restored-* entry at all');
    check(c, st.length === 1, 'one staging directory left for manual recovery', st);
    if (st.length === 1) {
      check(c, (await stagingSha(st[0].dir, 'db.redb')) === raw.probe.sha256, 'staging db.redb byte-identical to the pre-kill staging file');
      if (dest) check(c, st[0].files.some(([f, s]) => f === 'db.redb.salt' && s === 16), 'staging salt kept (16 bytes)');
    }
    check(c, raw.priorStagingIntact, `prior staging leftovers intact (${raw.priorStagingCount} files)`);
    check(c, raw.keepersIntact, 'pre-existing databases byte-identical');
    c.outcome = 'not published';
  });
}

// K3: database published, salt not yet.
await runCase('K3', async (c) => {
  c.killPoint = 'after database publication, before salt publication (parked just before stagingSalt.move)';
  c.destination = 'encrypted';
  const raw = await killAt({ query: '?fault=pause-before-salt-move', path: SMALL, args: { destinationPassphrase: DEST }, point: 'before-salt-move' });
  Object.assign(c, raw);
  const name = raw.probe.name.replace(/^taladb_/, '').replace(/\.redb\.salt$/, '');
  const dbMoved = raw.probes.find((p) => p.point === 'db-moved');
  const root = await rootState(name);
  const st = stagingOf(raw);
  c.onDisk = { root, staging: st };
  check(c, root.db && root.db.sha256 === dbMoved?.sha256, 'the published database is the complete staged file (size and hash)');
  check(c, !root.salt, 'no salt at the root');
  check(c, st.length === 1 && st[0].files.some(([f, s]) => f === 'db.redb.salt' && s === 16) && !st[0].files.some(([f]) => f === 'db.redb'), 'the salt is still in staging; the database is not');
  const probes = await ev(async (a) => {
    const ck = window.__ck;
    const dbPath = `taladb_${a.name}.redb`, saltPath = dbPath + '.salt';
    const out = {};
    const sha0 = await ck.sha(dbPath);
    out.withPassphrase = await ck.tryCount(a.name, { passphrase: a.DEST }, 'docs');
    out.saltCreatedByAttempt = (await ck.tree()).some(([p]) => p === saltPath);
    out.withoutPassphrase = await ck.tryCount(a.name, null, 'docs');
    out.dbUnchangedAfterRefusals = (await ck.sha(dbPath)) === sha0;
    // A mismatched salt at the root: refused, and the file is untouched.
    await ck.writeFile(saltPath, crypto.getRandomValues(new Uint8Array(16)));
    out.wrongSalt = await ck.tryCount(a.name, { passphrase: a.DEST }, 'docs');
    out.dbUnchangedAfterWrongSalt = (await ck.sha(dbPath)) === sha0;
    // A truncated salt.
    await ck.writeFile(saltPath, new Uint8Array(8));
    out.shortSalt = await ck.tryCount(a.name, { passphrase: a.DEST }, 'docs');
    out.dbUnchangedAfterShortSalt = (await ck.sha(dbPath)) === sha0;
    // Manual recovery: the staged salt, moved by hand.
    const staged = await (await ck.file(a.stagingDir + 'db.redb.salt')).arrayBuffer();
    await ck.writeFile(saltPath, new Uint8Array(staged));
    out.recovered = await ck.tryCount(a.name, { passphrase: a.DEST }, 'docs');
    return out;
  }, { name, DEST, stagingDir: st[0]?.dir });
  c.openProbes = probes;
  check(c, !probes.withPassphrase.ok, 'encrypted database without its salt is refused by openDB(name, {passphrase})', probes.withPassphrase.error);
  check(c, !probes.saltCreatedByAttempt, 'the refused open did not create a salt');
  check(c, !probes.withoutPassphrase.ok, 'and refused without a passphrase', probes.withoutPassphrase.error);
  // Byte-level identity is recorded, not required: redb's own open/close
  // rewrites header and allocator state before TalaDB refuses (finding F-1 in
  // the README). What is required is that no refusal loses data.
  c.byteIdentityAfterRefusals = { noSalt: probes.dbUnchangedAfterRefusals, wrongSalt: probes.dbUnchangedAfterWrongSalt, shortSalt: probes.dbUnchangedAfterShortSalt };
  check(c, !probes.wrongSalt.ok, 'a mismatched salt is refused', probes.wrongSalt.error);
  check(c, !probes.shortSalt.ok, 'a truncated salt is refused', probes.shortSalt.error);
  check(c, probes.recovered.ok && probes.recovered.count === SMALL_N, 'after all those refusals, manual recovery with the staged salt opens it with every document (no refusal lost data)', probes.recovered);
  check(c, raw.priorStagingIntact, `prior staging leftovers intact (${raw.priorStagingCount} files)`);
  check(c, raw.keepersIntact, 'pre-existing databases byte-identical');
  c.outcome = 'database published, salt not (fails closed; recoverable by hand)';
});

// K4: kill at the salt move signal.
for (const [i, delayMs] of [0, 2, 4, 6, 8, 10, 15, 25].entries()) {
  await runCase(`K4#${i + 1}`, async (c) => {
    c.killPoint = `during salt publication (SIGKILL ${delayMs} ms after the salt move signal)`;
    c.destination = 'encrypted';
    const raw = await killAt({ query: '?fault=signal-salt-move', path: SMALL, args: { destinationPassphrase: DEST }, point: 'salt-move-start', delayMs });
    Object.assign(c, raw);
    const name = raw.probe.name.replace(/^taladb_/, '').replace(/\.redb\.salt$/, '');
    const dbMoved = raw.probes.find((p) => p.point === 'db-moved');
    const root = await rootState(name);
    const st = stagingOf(raw);
    c.onDisk = { root, staging: st };
    const stagedSalt = st[0]?.files.find(([f]) => f === 'db.redb.salt');
    const rootSaltOk = root.salt && root.salt.size === 16 && root.salt.sha256 === raw.probe.sha256;
    c.outcome = root.salt && stagedSalt ? 'salt in both places' : root.salt ? 'salt published' : stagedSalt ? 'salt not published' : 'salt in neither place';
    c.moveEndSeen = raw.probes.some((p) => p.point === 'salt-move-end');
    check(c, root.db && root.db.sha256 === dbMoved?.sha256, 'the database at the root is the complete staged file');
    check(c, c.outcome !== 'salt in neither place', 'the salt exists somewhere (no loss)');
    check(c, !root.salt || rootSaltOk, 'a root salt, when present, is complete and correct');
    const opened = await ev((a) => window.__ck.tryCount(a.name, { passphrase: a.DEST }, 'docs'), { name, DEST });
    c.open = opened;
    if (root.salt) check(c, opened.ok && opened.count === SMALL_N, 'published: reopens with every document', opened);
    else check(c, !opened.ok, 'salt missing at the root: openDB refuses', opened.error);
    check(c, raw.priorStagingIntact, `prior staging leftovers intact (${raw.priorStagingCount} files)`);
    check(c, raw.keepersIntact, 'pre-existing databases byte-identical');
  });
}

// K5: everything published; the page never learns the identity.
for (const [id, fault, point, label] of [
  ['K5a', 'pause-after-publish', 'after-publish-before-cleanup', 'after database and salt publication, before staging cleanup and before the identity is returned'],
  ['K5b', 'pause-before-return', 'before-return', 'after publication and staging cleanup, before the identity reaches the page (reply withheld)'],
]) {
  await runCase(id, async (c) => {
    c.killPoint = label;
    c.destination = 'encrypted';
    const raw = await killAt({ query: '?fault=' + fault, path: SMALL, args: { destinationPassphrase: DEST }, point });
    Object.assign(c, raw);
    const dbMoved = raw.probes.find((p) => p.point === 'db-moved');
    const saltMoved = raw.probes.find((p) => p.point === 'salt-moved');
    const name = dbMoved.name.replace(/^taladb_/, '').replace(/\.redb$/, '');
    const root = await rootState(name);
    const st = stagingOf(raw);
    c.onDisk = { root, staging: st };
    check(c, root.db?.sha256 === dbMoved.sha256 && root.salt?.sha256 === saltMoved?.sha256, 'database and salt both published, complete');
    if (id === 'K5a') check(c, st.length === 1 && st[0].files.length === 0, 'the job staging directory is left, empty');
    else check(c, st.length === 0, 'staging already cleaned up');
    const opened = await ev((a) => window.__ck.tryCount(a.name, { passphrase: a.DEST }, 'docs'), { name, DEST });
    c.open = opened;
    check(c, opened.ok && opened.count === SMALL_N, 'the database reopens with every document', opened);
    check(c, raw.priorStagingIntact, `prior staging leftovers intact (${raw.priorStagingCount} files)`);
    check(c, raw.keepersIntact, 'pre-existing databases byte-identical');
    c.outcome = 'complete but unannounced: the caller never received the generated name; it is found only by listing OPFS';
  });
}

// K6: several jobs, one parked, one worker-terminated, one failing, one
// cancelled, one completing; then the process is killed.
await runCase('K6', async (c) => {
  c.killPoint = 'job A parked before database move while jobs B..E run, then SIGKILL';
  const preTree = await ev(() => window.__ck.tree());
  const preStagingDirs = preTree.filter(([p, k]) => k === 'dir' && /^\.taladb-restore\/[0-9a-z]{26}\/$/.test(p)).map(([p]) => p);
  const pids = B.pids();
  const from = server.probes.length;
  await ev((a) => { window.__jobA = window.__ck.restore('?fault=pause-before-db-move', a.SMALL, { destinationPassphrase: a.DEST }); return true; }, { SMALL, DEST });
  const pa = await server.waitProbe((p) => p.point === 'before-db-move', { from });
  const mid = await ev(async (a) => {
    const ck = window.__ck;
    const dirs = async () => (await ck.tree()).filter(([p, k]) => k === 'dir' && /^\.taladb-restore\/[0-9a-z]{26}\/$/.test(p)).map(([p]) => p);
    const before = await dirs();
    const A = before.filter((d) => !a.preStagingDirs.includes(d));
    // B: worker terminated mid-push.
    const size = (await ck.file(a.SMALL)).size;
    const b = await ck.restore('', a.SMALL, {}, { stopAt: Math.floor(size / 2), keep: true });
    const afterB = await dirs();
    const Bdir = afterB.filter((d) => !before.includes(d));
    b.worker.terminate();
    await new Promise((r) => setTimeout(r, 300));
    // C: tampered artifact, fails and cleans up its own staging.
    const blob = new Uint8Array(await (await ck.file(a.SMALL)).arrayBuffer());
    blob[Math.floor(blob.length / 2)] ^= 1;
    await ck.writeFile('tampered.tdbk', blob);
    const cErr = await ck.rejection(ck.restore('', 'tampered.tdbk', {}));
    // D: completes.
    const d = await ck.restore('', a.SMALL, {});
    // E: cancelled mid-push.
    const e = await ck.restore('', a.SMALL, {}, { stopAt: Math.floor(size / 2), keep: true });
    await e.worker.call('restoreCancel', { jobId: e.jobId });
    e.worker.terminate();
    const after = await dirs();
    const shas = await ck.shas([...A, ...Bdir].flatMap((x) => [x + 'db.redb']).concat(A.map((x) => x + 'db.redb.salt')));
    return { A, Bdir, cErr, dName: d.name, after, shas };
  }, { SMALL, DEST, preStagingDirs });
  c.beforeKill = mid;
  check(c, mid.A.length === 1 && mid.Bdir.length === 1, 'jobs A and B have staging directories', { A: mid.A, B: mid.Bdir });
  check(c, mid.cErr !== null, 'job C (tampered) fails', mid.cErr?.slice(0, 120));
  check(c, mid.after.includes(mid.A[0]) && mid.after.includes(mid.Bdir[0]), 'C, D and E finishing (failure, success, cancel) leave A and B in place');
  check(c, mid.after.filter((d) => !preStagingDirs.includes(d)).length === 2, 'and leave no staging of their own', mid.after);
  const kill = B.kill(pids);
  kill.fromProbeUs = Number(kill.burstStartHr - pa.hr) / 1000; delete kill.burstStartHr;
  await B.waitGone(pids);
  const s = B.pids(); if (s.length) { B.kill(s); await B.waitGone(s); }
  c.kill = kill;
  await sleep(500);
  await launch();
  const post = await ev(async (a) => {
    const ck = window.__ck;
    const shas = await ck.shas(Object.keys(a.shas));
    // A further restore after the relaunch must not sweep anyone's staging.
    const f = await ck.restore('', a.SMALL, {});
    const shasAfterF = await ck.shas(Object.keys(a.shas));
    const dCount = await ck.tryCount(a.dName, null, 'docs');
    const fCount = await ck.tryCount(f.name, null, 'docs');
    await ck.remove('tampered.tdbk');
    return { shas, shasAfterF, dCount, fCount, tree: (await ck.tree()).filter(([p]) => p.startsWith('.taladb-restore/')) };
  }, { shas: mid.shas, SMALL, dName: mid.dName });
  c.afterRelaunch = post;
  check(c, Object.keys(mid.shas).every((p) => post.shas[p] === mid.shas[p]), 'after SIGKILL + relaunch, A and B staging files are byte-identical');
  check(c, Object.keys(mid.shas).every((p) => post.shasAfterF[p] === mid.shas[p]), 'and still identical after another restore in the new session');
  check(c, post.dCount.ok && post.dCount.count === SMALL_N && post.fCount.ok && post.fCount.count === SMALL_N, 'completed jobs D and F reopen with every document');
  const keepers = await ev((ps) => window.__ck.shas(ps), KEEPERS);
  check(c, KEEPERS.every((p) => keepers[p] === report.setup.keepers[p]), 'pre-existing databases byte-identical');
  c.outcome = 'cleanup is per job';
});

// K2: kill around the large database move.
{
  const t = report.timing['large-db']?.moveMs ?? 0;
  const base = [0, 1, 2, 3, 4, 5, 6, 8, 10, 12, 15, 20, 30, 50, 0, 2, 4, 7, 100];
  let delays = base.slice(0, k2Reps);
  if (t > 5) delays = [0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.1].map((f) => Math.round(f * t)).concat(base).slice(0, Math.max(k2Reps, 7));
  report.k2_delays_ms = delays;
  for (const [i, delayMs] of delays.entries()) {
    await runCase(`K2#${i + 1}`, async (c) => {
      c.killPoint = `during database publication (SIGKILL ${delayMs} ms after the move-start signal; ${largeMb} MB target)`;
      c.destination = 'plaintext';
      const raw = await killAt({ query: '?fault=signal-db-move', path: LARGE, args: {}, point: 'db-move-start', delayMs });
      Object.assign(c, raw);
      const name = raw.probe.name.replace(/^taladb_/, '').replace(/\.redb$/, '');
      const root = await rootState(name);
      const st = stagingOf(raw);
      const stagedDb = st[0]?.files.find(([f]) => f === 'db.redb');
      const stagedSha = stagedDb ? await stagingSha(st[0].dir, 'db.redb') : null;
      c.onDisk = { root: { db: root.db, salt: root.salt }, staging: st, stagedDbSha256: stagedSha };
      c.moveEndSeen = raw.probes.some((p) => p.point === 'db-move-end');
      c.outcome = root.db && stagedDb ? 'both' : root.db ? 'published' : stagedDb ? 'not published' : 'neither';
      check(c, c.outcome === 'published' || c.outcome === 'not published', 'exactly one copy exists (published xor still staged)', c.outcome);
      check(c, !root.db || (root.db.size === raw.probe.size && root.db.sha256 === raw.probe.sha256), 'a root database, when present, is the complete staged file (no partial target)', root.db);
      check(c, !stagedDb || stagedSha === raw.probe.sha256, 'a staged database, when present, is intact');
      if (root.db) {
        const opened = await ev((a) => window.__ck.tryCount(a.name, null, 'big'), { name });
        c.open = opened;
        check(c, opened.ok && opened.count === LARGE_N, 'published: reopens with every document', opened);
      }
      check(c, raw.priorStagingIntact, `prior staging leftovers intact (${raw.priorStagingCount} files)`);
      check(c, raw.keepersIntact, 'pre-existing databases byte-identical');
      // Test hygiene (disk): remove this rep's own outputs by exact name.
      await ev(async (a) => {
        if (a.db) await window.__ck.remove(`taladb_${a.name}.redb`).catch(() => {});
        if (a.dir) await window.__ck.remove(a.dir).catch(() => {});
      }, { name, db: !!root.db, dir: st[0]?.dir ?? null });
    });
  }
}

// --- final --------------------------------------------------------------------------
report.final = await ev(async (a) => {
  const ck = window.__ck;
  return {
    keeper: await ck.tryCount('keeper', null, 'k'),
    keeperEnc: await ck.tryCount('keeper-enc', { passphrase: 'keeper pass' }, 'k'),
    tree: await ck.tree(),
  };
}, {});
report.final.keeperOk = report.final.keeper.ok && report.final.keeper.count === KEEP_N && report.final.keeperEnc.ok && report.final.keeperEnc.count === KEEP_ENC_N;
report.finished_at = new Date().toISOString();
report.summary = {
  cases: report.cases.length,
  passed: report.cases.filter((c) => c.pass).length,
  simulated_pass: report.simulated_pass,
  keepers_reopen: report.final.keeperOk,
  k2_outcomes: report.cases.filter((c) => c.id.startsWith('K2')).reduce((m, c) => ({ ...m, [c.outcome ?? 'error']: (m[c.outcome ?? 'error'] ?? 0) + 1 }), {}),
  k4_outcomes: report.cases.filter((c) => c.id.startsWith('K4')).reduce((m, c) => ({ ...m, [c.outcome ?? 'error']: (m[c.outcome ?? 'error'] ?? 0) + 1 }), {}),
};
await save();
log('summary', JSON.stringify(report.summary));
await B.close().catch(() => {});
server.kill();
process.exit(0);
