// v0.14.0 M4-B.0 (RB-M4A-03): is a cross-directory OPFS FileSystemFileHandle
// .move() a rename (metadata only) or a copy, per engine? Test-only evidence.
//
//   node move-probe.mjs <chrome|chromium|firefox|webkit> <out.json> [--port N] [--profile DIR]
//
// Two independent signals:
// 1. Timing against size: 1, 64, 256 and 512 MiB files moved from a
//    subdirectory to the root and back, three times each. A copy scales with
//    size; a rename does not.
// 2. The backing store on disk: before and after each move, the browser's
//    own files inside the profile directory larger than half the probe file
//    are listed with their inode numbers. A rename keeps the same inode and
//    creates no second large file.
import { execFileSync } from 'node:child_process';
import { mkdir, rm, writeFile } from 'node:fs/promises';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';
import { startServer, launchEngine, openHarness } from './crash-lib.mjs';

const argv = process.argv.slice(2);
const engine = argv[0];
const out = argv[1];
const opt = (k, d) => { const i = argv.indexOf(`--${k}`); return i >= 0 ? argv[i + 1] : d; };
const PORTS = { chrome: 47611, chromium: 47612, firefox: 47613, webkit: 47614 };
const port = Number(opt('port', PORTS[engine]));
const profile = opt('profile', join(tmpdir(), `taladb-m4b-move-${engine}`));
const sizesMiB = (opt('sizes', '1,64,256,512')).split(',').map(Number);

// Where the engine keeps OPFS: inside the profile for Chrome, Chromium and
// Firefox. Playwright's WebKit keeps website data (OPFS included) outside
// --user-data-dir, in a per-origin directory shared by every Playwright
// WebKit profile on this account.
const STORES = [['<profile>', profile]];
if (engine === 'webkit') STORES.push(['<webkit-website-data>', join(homedir(), 'Library/WebKit/org.webkit.Playwright/WebsiteData')]);
const bigFiles = (minBytes) => STORES.flatMap(([label, dir]) => {
  let lines = '';
  try { lines = execFileSync('find', [dir, '-type', 'f', '-size', `+${Math.floor(minBytes / 1024)}k`, '-mmin', '-30', '-exec', 'stat', '-f', '%i %z %N', '{}', '+']).toString(); } catch {}
  return lines.trim().split('\n').filter(Boolean).map((l) => { const [ino, size, ...p] = l.split(' '); return { ino: +ino, size: +size, path: label + p.join(' ').slice(dir.length) }; });
});

await rm(profile, { recursive: true, force: true });
await mkdir(profile, { recursive: true });
const server = await startServer(port);
const B = await launchEngine(engine, profile, { serverPid: server.proc.pid });
await openHarness(B.page, server.origin);
const report = { engine, version: B.version, origin: server.origin, measured_at: new Date().toISOString(), rows: [] };

for (const mib of sizesMiB) {
  await B.page.evaluate(async (m) => {
    const root = await navigator.storage.getDirectory();
    await root.removeEntry('mv.bin').catch(() => {});
    await root.removeEntry('mvdir', { recursive: true }).catch(() => {});
    const dir = await root.getDirectoryHandle('mvdir', { create: true });
    const w = await (await dir.getFileHandle('mv.bin', { create: true })).createWritable();
    const chunk = crypto.getRandomValues(new Uint8Array(65536));
    const block = new Uint8Array(1 << 20);
    for (let i = 0; i < 16; i++) block.set(chunk, i * 65536);
    for (let i = 0; i < m; i++) await w.write(block);
    await w.close();
  }, mib);
  for (let rep = 0; rep < 3; rep++) {
    for (const dirn of ['subdir->root', 'root->subdir']) {
      const before = bigFiles(mib * 1024 * 1024 / 2);
      const ms = await B.page.evaluate(async (d) => {
        const root = await navigator.storage.getDirectory();
        const dir = await root.getDirectoryHandle('mvdir');
        const h = d === 'subdir->root' ? await dir.getFileHandle('mv.bin') : await root.getFileHandle('mv.bin');
        const t0 = performance.now();
        await h.move(d === 'subdir->root' ? root : dir, 'mv.bin');
        return performance.now() - t0;
      }, dirn);
      const after = bigFiles(mib * 1024 * 1024 / 2);
      const sameInode = before.length > 0 && after.length === before.length && after.every((a) => before.some((b) => b.ino === a.ino));
      const row = { mib, rep, direction: dirn, moveMs: +ms.toFixed(2), backingFilesBefore: before, backingFilesAfter: after, sameInode };
      report.rows.push(row);
      console.log(engine, mib, 'MiB', dirn, ms.toFixed(2), 'ms', 'inodes', before.map((b) => b.ino).join(','), '->', after.map((b) => b.ino).join(','));
    }
  }
}
report.summary = Object.fromEntries(sizesMiB.map((m) => {
  const rs = report.rows.filter((r) => r.mib === m);
  const ms = rs.map((r) => r.moveMs).sort((a, b) => a - b);
  return [`${m}MiB`, { medianMs: ms[ms.length >> 1], maxMs: ms.at(-1), backingFileFound: rs.every((r) => r.backingFilesBefore.length > 0), inodePreservedEveryMove: rs.every((r) => r.sameInode) }];
}));
await writeFile(out, JSON.stringify(report, null, 1));
console.log(JSON.stringify(report.summary));
await B.close();
server.kill();
process.exit(0);
