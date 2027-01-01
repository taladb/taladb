// v0.14.0 M4-C: TDBK portability to and from Node.js. Evidence tooling, not a
// CI test (it needs fixture artifacts from other platforms).
//
//   node tests/portability.mjs <data-dir> <backup_portability binary> <out.jsonl>
//
// <data-dir> holds the M4-B fixtures (native-plain.db, native-enc.db + salt,
// native-*.tdbk) and rn/*.tdbk (iOS, Android and Chrome artifacts of those
// sources). "Equal" means the SHA-256 of export_snapshot matches the source:
// the complete key/value content (documents, every index, the HNSW graph, the
// staged build, field-encrypted values, _audit, the user version). Search
// results are compared too (the example's `queries`).
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, writeFileSync, appendFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [dataDir, tool, outFile] = process.argv.slice(2);
if (!outFile) { console.error('usage: portability.mjs <data-dir> <backup_portability> <out.jsonl>'); process.exit(2); }
const require = createRequire(import.meta.url);
const n = require('../index.js');
const RAW = Buffer.from(Array.from({ length: 32 }, (_, i) => (i * 7 + 3) & 255));
const SRC_PASS = 'native source pass';
const work = mkdtempSync(join(tmpdir(), 'taladb-m4c-port-'));
const outDir = join(dataDir, 'out');
mkdirSync(outDir, { recursive: true });
writeFileSync(outFile, '');

const run = (...args) => JSON.parse(execFileSync(tool, args, { encoding: 'utf8' }).trim().split('\n').pop());
const digestDb = (db, pass = '-') => run('digest', db, pass).snapshot_sha256;
const digestArtifact = (art, key = 'raw') => run('artifact-digest', art, key);
const queries = (db, pass = '-') => { const q = run('queries', db, pass); delete q.phase; return JSON.stringify(q); };

const sources = {
  plain: { db: join(dataDir, 'native-plain.db'), pass: '-' },
  enc: { db: join(dataDir, 'native-enc.db'), pass: SRC_PASS },
};
for (const s of Object.values(sources)) {
  s.digest = digestDb(s.db, s.pass);
  s.queries = queries(s.db, s.pass);
}
let failures = 0;
const record = (o) => {
  if (!o.ok) failures++;
  appendFileSync(outFile, JSON.stringify(o) + '\n');
  console.log(o.ok ? 'ok  ' : 'FAIL', o.direction, o.case, o.ok ? '' : JSON.stringify(o));
};

/** A Node restore of `art`, then the restored database's digest and queries. */
async function nodeRestore(art, key, encSource, destPass) {
  const dir = mkdtempSync(join(work, 'r-'));
  const r = await n.startRestoreBackup({
    source: art, directory: dir, ...key,
    ...(destPass ? { destinationPassphrase: destPass } : { allowPlaintextDestination: encSource }),
  }).result;
  const pass = destPass ?? '-';
  return { r, digest: digestDb(r.path, pass), queries: queries(r.path, pass) };
}

// --- Native and other platforms -> Node ------------------------------------
const inbound = [
  ['native', 'native-plain.tdbk', 'plain'],
  ['native', 'native-enc.tdbk', 'enc'],
  ...readdirSync(join(dataDir, 'rn')).filter((f) => f.endsWith('.tdbk')).map((f) => [
    f.startsWith('chrome-') ? 'browser-opfs(chrome)' : f.startsWith('ios-') ? 'rn-ios(sim)' : 'rn-android(emu)',
    join('rn', f),
    f.includes('-enc') ? 'enc' : 'plain',
  ]),
];
for (const [from, file, kind] of inbound) {
  const src = sources[kind];
  for (const destPass of [null, 'node dest pass']) {
    const got = await nodeRestore(join(dataDir, file), { rawKey: RAW }, kind === 'enc', destPass);
    record({
      direction: `${from} -> node`, case: `${file} -> ${destPass ? 'encrypted' : 'plaintext'} destination`,
      ok: got.digest === src.digest && got.queries === src.queries,
      digest: got.digest, expected: src.digest, queriesEqual: got.queries === src.queries,
      producer: got.r.manifest.producer, sourceEncrypted: got.r.manifest.sourceEncrypted,
    });
  }
}

// --- Node -> native (and artifacts for the browser and devices) --------------
for (const [kind, src] of Object.entries(sources)) {
  // Back up a copy: opening rewrites redb bookkeeping, and the fixture stays as it was.
  const dir = mkdtempSync(join(work, 'b-'));
  const db = join(dir, 'src.db');
  copyFileSync(src.db, db);
  if (kind === 'enc') copyFileSync(`${src.db}.taladb-salt`, `${db}.taladb-salt`);
  const h = n.TalaDbNode.open(db, null, kind === 'enc' ? SRC_PASS : null);
  for (const [keyName, key, spec] of [['raw', { rawKey: RAW }, 'raw'], ['pass', { passphrase: 'node backup pass' }, 'pass:node backup pass']]) {
    const art = await h.startBackup({ directory: dir, ...key }).result;
    const name = `node-${kind}-${keyName}.tdbk`;
    copyFileSync(art.path, join(outDir, name));
    const d = digestArtifact(art.path, spec);
    let checked = null;
    if (keyName === 'raw') checked = run('check', art.path, src.db, src.pass, '-');
    record({
      direction: 'node -> native', case: name,
      ok: d.snapshot_sha256 === src.digest && d.source_encrypted === (kind === 'enc') && (checked === null || (checked.equal && checked.field_decrypts)),
      digest: d.snapshot_sha256, expected: src.digest, producer: d.producer, fieldDecrypts: checked?.field_decrypts ?? null,
    });
  }
  h.close();
}
console.log(failures === 0 ? 'ALL EQUAL' : `${failures} FAILED`);
process.exit(failures === 0 ? 0 : 1);
