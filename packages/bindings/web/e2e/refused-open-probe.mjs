// v0.14.0 M4-B.0 finding F-1: does an open that TalaDB refuses change the
// database file's bytes? Test-only evidence tooling.
//
//   node refused-open-probe.mjs <chrome|chromium|firefox|webkit> [port] > out.json
//
// Restores the same small backup twice (encrypted and plaintext destination),
// then opens each in ways TalaDB refuses (salt missing, no passphrase, wrong
// salt, wrong passphrase, passphrase on a plaintext database), and diffs the
// file bytes around every attempt. A final correct open counts the documents.
import { rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { startServer, launchEngine, openHarness } from './crash-lib.mjs';
const engine = process.argv[2] ?? 'chromium';
const profile = join(tmpdir(), `taladb-m4b-refused-${engine}`);
await rm(profile, { recursive: true, force: true });
const server = await startServer(Number(process.argv[3] ?? 47331));
const B = await launchEngine(engine, profile, { serverPid: server.proc.pid });
await openHarness(B.page, server.origin);
const out = await B.page.evaluate(async () => {
  const ck = window.__ck;
  const { openDB } = window.taladb;
  const s = await openDB('src');
  await s.collection('docs').insertMany(Array.from({ length: 300 }, (_, i) => ({ i, pad: 'p'.repeat(200) + i })));
  const art = await s.backup({ key: ck.RAW_KEY });
  await s.close();
  const path = '.taladb-backups/' + art.name;
  const bytes = async (p) => new Uint8Array(await (await ck.file(p)).arrayBuffer());
  const diff = (a, b) => { const d = []; for (let i = 0; i < Math.max(a.length, b.length); i++) if (a[i] !== b[i]) d.push(i); return { sizeBefore: a.length, sizeAfter: b.length, changedBytes: d.length, ranges: d.length ? [d[0], d.at(-1)] : null, pages: [...new Set(d.map((x) => Math.floor(x / 4096)))].slice(0, 20) }; };
  const res = {};
  // Encrypted restore; then take the salt away.
  const r = await ck.restore('', path, { destinationPassphrase: 'dp' });
  const dbp = `taladb_${r.name}.redb`, sp = dbp + '.salt';
  const salt = await bytes(sp);
  await ck.remove(sp);
  let prev = await bytes(dbp);
  const step = async (label, fn) => { const e = await fn(); const now = await bytes(dbp); res[label] = { result: e, diff: diff(prev, now) }; prev = now; };
  await step('enc-noSalt-withPass', () => ck.tryCount(r.name, { passphrase: 'dp' }, 'docs'));
  await step('enc-noSalt-noPass', () => ck.tryCount(r.name, null, 'docs'));
  await step('enc-noSalt-noPass-again', () => ck.tryCount(r.name, null, 'docs'));
  await ck.writeFile(sp, crypto.getRandomValues(new Uint8Array(16)));
  await step('enc-wrongSalt', () => ck.tryCount(r.name, { passphrase: 'dp' }, 'docs'));
  await ck.writeFile(sp, salt);
  await step('enc-rightSalt-wrongPass', () => ck.tryCount(r.name, { passphrase: 'nope' }, 'docs'));
  await step('enc-rightSalt-noPass', () => ck.tryCount(r.name, null, 'docs'));
  await step('enc-rightSalt-rightPass', () => ck.tryCount(r.name, { passphrase: 'dp' }, 'docs'));
  await step('enc-rightSalt-rightPass-again', () => ck.tryCount(r.name, { passphrase: 'dp' }, 'docs'));
  // Plaintext restore opened as encrypted.
  const p = await ck.restore('', path, {});
  const pdb = `taladb_${p.name}.redb`;
  let pprev = await bytes(pdb);
  const pstep = async (label, fn) => { const e = await fn(); const now = await bytes(pdb); res[label] = { result: e, diff: diff(pprev, now), saltCreated: (await ck.tree()).some(([x]) => x === pdb + '.salt') }; pprev = now; };
  await pstep('plain-withPass', () => ck.tryCount(p.name, { passphrase: 'x' }, 'docs'));
  await pstep('plain-noPass', () => ck.tryCount(p.name, null, 'docs'));
  await pstep('plain-noPass-again', () => ck.tryCount(p.name, null, 'docs'));
  return res;
});
console.log(JSON.stringify(out, null, 1));
await B.close();
server.kill();
process.exit(0);
