// v0.14.0 M4-C: adversarial artifacts and failure conditions through the
// Node.js binding. Evidence tooling, not a CI test (the disk-full case
// mounts a RAM disk on macOS).
//
//   node tests/security.mjs <out.json>
//
// Every refused case must: reject verify and restore, publish no database,
// leave no staging file, salt or partial artifact behind, and never echo the
// key or passphrase in its error.
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync, symlinkSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [outFile] = process.argv.slice(2);
const require = createRequire(import.meta.url);
const n = require('../index.js');
const RAW = Buffer.from(Array.from({ length: 32 }, (_, i) => (i * 7 + 3) & 255));
const PASS = 'node security passphrase';
const SECRETS = [PASS, RAW.toString('hex'), RAW.toString('base64')];
const work = mkdtempSync(join(tmpdir(), 'taladb-m4c-sec-'));

const db = n.TalaDbNode.open(join(work, 'src.redb'), null, null);
const c = db.collection('docs');
const rows = Array.from({ length: 3000 }, (_, i) => ({ i, pad: 'z'.repeat(120) }));
for (let i = 0; i < rows.length; i += 1000) c.insertMany(rows.slice(i, i + 1000));
const rawArt = await db.startBackup({ directory: work, rawKey: RAW }).result;
const passArt = await db.startBackup({ directory: work, passphrase: PASS }).result;
const encDb = n.TalaDbNode.open(join(work, 'enc.redb'), null, 'enc pass');
encDb.collection('docs').insert({ secret: true });
const encArt = await encDb.startBackup({ directory: work, rawKey: RAW }).result;
encDb.close();
db.close();
const raw = readFileSync(rawArt.path);
const pass = readFileSync(passArt.path);
const HEADER = 96;
const SEALED = 65536 + 16;
const chunks = Math.ceil((raw.length - HEADER) / SEALED);
if (chunks < 4) throw new Error(`need at least 4 chunks, have ${chunks}`);
const chunk = (b, i) => b.subarray(HEADER + i * SEALED, Math.min(b.length, HEADER + (i + 1) * SEALED));
const flip = (b, at, x = 1) => { const o = Buffer.from(b); o[at] ^= x; return o; };
const setU16 = (b, at, v) => { const o = Buffer.from(b); o.writeUInt16LE(v, at); return o; };
const setU32 = (b, at, v) => { const o = Buffer.from(b); o.writeUInt32LE(v, at); return o; };
const head = raw.subarray(0, HEADER);
const OTHER = Buffer.alloc(32, 0x5a);

const cases = [
  ['valid-raw', raw, { rawKey: RAW }, 'ok'],
  ['valid-pass', pass, { passphrase: PASS }, 'ok'],
  ['wrong-raw-key', raw, { rawKey: OTHER }, 'refuse'],
  ['wrong-passphrase', pass, { passphrase: 'not the passphrase' }, 'refuse'],
  ['wrong-key-type', raw, { passphrase: PASS }, 'refuse'],
  ['header-tamper(backup id)', flip(raw, 30), { rawKey: RAW }, 'refuse'],
  ['header-tamper(salt)', flip(raw, 45), { rawKey: RAW }, 'refuse'],
  ['header-tamper(key check)', flip(raw, 80), { rawKey: RAW }, 'refuse'],
  ['unsupported-container-version', setU16(raw, 4, 2), { rawKey: RAW }, 'refuse'],
  ['unknown-flags', setU16(raw, 6, 1), { rawKey: RAW }, 'refuse'],
  ['unknown-algorithm', setU16(raw, 12, 0x7f7f), { rawKey: RAW }, 'refuse'],
  ['unknown-payload-format', setU16(raw, 14, 9), { rawKey: RAW }, 'refuse'],
  ['other-chunk-size', setU32(raw, 16, 4096), { rawKey: RAW }, 'refuse'],
  ['oversized-header-length', setU32(raw, 8, 1 << 30), { rawKey: RAW }, 'refuse'],
  ['manifest-tamper(first chunk)', flip(raw, HEADER + 10), { rawKey: RAW }, 'refuse'],
  ['ciphertext-tamper(middle)', flip(raw, HEADER + 2 * SEALED + 100), { rawKey: RAW }, 'refuse'],
  ['tag-tamper(last byte)', flip(raw, raw.length - 1), { rawKey: RAW }, 'refuse'],
  ['missing-final-chunk', raw.subarray(0, HEADER + (chunks - 1) * SEALED), { rawKey: RAW }, 'refuse'],
  ['reordered-chunks', Buffer.concat([head, chunk(raw, 1), chunk(raw, 0), ...Array.from({ length: chunks - 2 }, (_, i) => chunk(raw, i + 2))]), { rawKey: RAW }, 'refuse'],
  ['duplicated-chunk', Buffer.concat([head, chunk(raw, 0), chunk(raw, 0), ...Array.from({ length: chunks - 1 }, (_, i) => chunk(raw, i + 1))]), { rawKey: RAW }, 'refuse'],
  ['chunk-from-another-backup', Buffer.concat([head, chunk(pass, 0), ...Array.from({ length: chunks - 1 }, (_, i) => chunk(raw, i + 1))]), { rawKey: RAW }, 'refuse'],
  ['truncated(mid-chunk)', raw.subarray(0, raw.length - 17), { rawKey: RAW }, 'refuse'],
  ['truncated-to-header', raw.subarray(0, HEADER), { rawKey: RAW }, 'refuse'],
  ['trailing-byte', Buffer.concat([raw, Buffer.from([0])]), { rawKey: RAW }, 'refuse'],
  ['trailing-chunk', Buffer.concat([raw, chunk(raw, 1)]), { rawKey: RAW }, 'refuse'],
  ['empty', Buffer.alloc(0), { rawKey: RAW }, 'refuse'],
  ['not-tdbk', Buffer.from('SQLite format 3\0'.padEnd(200, 'x')), { rawKey: RAW }, 'refuse'],
  ['kdf-iterations-excessive', setU32(pass, 20, 3_000_000), { passphrase: PASS }, 'refuse'],
  ['kdf-iterations-below-min', setU32(pass, 20, 1000), { passphrase: PASS }, 'refuse'],
  ['caller-maxIterations-below-artifact', pass, { passphrase: PASS, maxIterations: 100_000 }, 'refuse'],
  ['caller-maxBytes-below-payload', raw, { rawKey: RAW, maxBytes: 1024 }, 'refuse'],
];

const results = [];
const leaks = (msg) => SECRETS.some((s) => msg.includes(s));
for (const [label, bytes, key, expect] of cases) {
  const dir = mkdtempSync(join(work, 'case-'));
  const file = join(dir, 'in.tdbk');
  writeFileSync(file, bytes);
  const before = readdirSync(dir).sort().join(',');
  const t0 = performance.now();
  const v = await n.startVerifyBackup({ source: file, ...key }).result.then(() => 'ok', (e) => `refused: ${e.message}`);
  const verifyMs = Math.round(performance.now() - t0);
  const r = await n.startRestoreBackup({ source: file, directory: dir, ...key, allowPlaintextDestination: true }).result.then((x) => `ok ${x.name}`, (e) => `refused: ${e.message}`);
  const after = readdirSync(dir).sort().join(',');
  const outcome = expect === 'ok' ? v === 'ok' && r.startsWith('ok') : v.startsWith('refused') && r.startsWith('refused') && after === before;
  results.push({ label, expect, verify: v.slice(0, 160), restore: r.slice(0, 160), verifyMs, nothingLeft: after === before || expect === 'ok', leaksSecret: leaks(v) || leaks(r), pass: outcome && !leaks(v) && !leaks(r) });
}

// An encrypted source does not become a plaintext database unless asked.
{
  const dir = mkdtempSync(join(work, 'enc-'));
  const r = await n.startRestoreBackup({ source: encArt.path, directory: dir, rawKey: RAW }).result.then(() => 'ok', (e) => `refused: ${e.message}`);
  results.push({ label: 'encrypted-source-plaintext-destination', expect: 'refuse', restore: r.slice(0, 160), nothingLeft: readdirSync(dir).length === 0, pass: r.startsWith('refused') && readdirSync(dir).length === 0 });
}

// A symbolic link as the source is read through (the application chose the
// path); removeBackupFile never follows one.
{
  const dir = mkdtempSync(join(work, 'link-'));
  symlinkSync(rawArt.path, join(dir, 'link.tdbk'));
  const v = await n.startVerifyBackup({ source: join(dir, 'link.tdbk'), rawKey: RAW }).result.then(() => 'ok', (e) => e.message);
  const rm = await n.removeBackupFile(join(dir, 'link.tdbk')).then(() => 'removed', (e) => `refused: ${e.message}`);
  results.push({ label: 'symlink-source-read-but-never-removed', verify: v, remove: rm, pass: v === 'ok' && rm.startsWith('refused') });
}

// Disk full (macOS RAM disk of 4 MiB): backup and restore fail cleanly.
if (process.platform === 'darwin') {
  let dev = null;
  try {
    dev = execFileSync('hdiutil', ['attach', '-nomount', 'ram://8192'], { encoding: 'utf8' }).trim();
    execFileSync('diskutil', ['erasevolume', 'HFS+', 'M4CFULL', dev], { stdio: 'ignore' });
    const vol = '/Volumes/M4CFULL';
    const big = n.TalaDbNode.open(join(work, 'big.redb'), null, null);
    const bc = big.collection('docs');
    const pad = 'q'.repeat(2000);
    for (let i = 0; i < 5000; i += 500) bc.insertMany(Array.from({ length: 500 }, (_, j) => ({ i: i + j, pad })));
    const b = await big.startBackup({ directory: vol, rawKey: RAW }).result.then(() => 'ok', (e) => `refused: ${e.message}`);
    const bigArt = await big.startBackup({ directory: work, rawKey: RAW }).result;
    big.close();
    const left1 = readdirSync(vol).filter((f) => !f.startsWith('.'));
    const r = await n.startRestoreBackup({ source: bigArt.path, directory: vol, rawKey: RAW }).result.then(() => 'ok', (e) => `refused: ${e.message}`);
    const left2 = readdirSync(vol).filter((f) => !f.startsWith('.'));
    results.push({ label: 'disk-full(4 MiB volume)', backup: b.slice(0, 160), restore: r.slice(0, 160), leftAfterBackup: left1, leftAfterRestore: left2, pass: b.startsWith('refused') && r.startsWith('refused') && left1.length === 0 && left2.length === 0 });
  } catch (e) {
    results.push({ label: 'disk-full(4 MiB volume)', pass: false, error: String(e.message ?? e) });
  } finally {
    try { execFileSync('hdiutil', ['detach', dev ?? '', '-force'], { stdio: 'ignore' }); } catch {}
  }
}

rmSync(work, { recursive: true, force: true });
const failed = results.filter((r) => !r.pass);
writeFileSync(outFile, JSON.stringify({ chunks, artifactBytes: raw.length, results }, null, 1));
for (const r of results) console.log(r.pass ? 'ok  ' : 'FAIL', r.label, r.pass ? '' : JSON.stringify(r));
console.log(`${results.length - failed.length}/${results.length} pass`);
process.exit(failed.length === 0 ? 0 : 1);
