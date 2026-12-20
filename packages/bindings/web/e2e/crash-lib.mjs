// Shared plumbing for the M4-B.0 browser crash and persistence probes
// (crash-probes.mjs, persistence-probe.mjs). Test-only evidence tooling.
//
// - One e2e server per runner, on a FIXED port: OPFS is per origin, and a
//   relaunch on another port is another origin with empty storage.
// - Engines: real Chrome (puppeteer-core, the e2e's own dependency) and the
//   Playwright builds of Chromium, Firefox and WebKit (playwright-core from
//   PLAYWRIGHT_CORE, not a repository dependency).
// - Kill = SIGKILL of every process this runner launched for the browser:
//   the descendants of this Node process except the e2e server, plus, for
//   WebKit, the XPC service processes of the Playwright WebKit build that
//   appeared after this launch (launchd parents them, not the browser).
//   Never by browser name.
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { existsSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

export const CHROME_PATH = process.env.CHROME_PATH ?? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const PW_CORE = process.env.PLAYWRIGHT_CORE ?? join(homedir(), '.claude/skills/gstack/node_modules/playwright-core');

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// --- server -------------------------------------------------------------------

export async function startServer(port) {
  const proc = spawn(process.execPath, [new URL('./server.mjs', import.meta.url).pathname], {
    env: { ...process.env, PORT: String(port), E2E_PROBE: '1' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  // Never leave the server (or a browser of ours) behind if the runner dies.
  process.on('exit', () => { try { proc.kill('SIGKILL'); } catch {} try { current?.kill(); } catch {} });
  const probes = [];
  const waiters = [];
  let buf = '';
  let origin = null;
  proc.stderr.on('data', (d) => process.stderr.write(`[server] ${d}`));
  const ready = new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error('server did not start in 30 s')), 30_000);
    proc.stdout.on('data', (d) => {
      buf += String(d);
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        const m = /e2e server on (http:\/\/\S+)/.exec(line);
        if (m) { origin = m[1]; clearTimeout(t); resolve(); }
        if (line.startsWith('PROBE ')) {
          const p = { ...JSON.parse(line.slice(6)), runnerAt: Date.now(), hr: process.hrtime.bigint() };
          probes.push(p);
          for (const w of waiters.splice(0)) w();
        }
      }
    });
    proc.on('exit', (c) => reject(new Error(`server exited ${c}`)));
  });
  await ready;
  return {
    proc,
    origin,
    probes,
    /** Resolve with the first probe after index `from` matching `pred`. */
    async waitProbe(pred, { from = 0, timeoutMs = 30 * 60_000 } = {}) {
      const deadline = Date.now() + timeoutMs;
      for (;;) {
        const hit = probes.slice(from).find(pred);
        if (hit) return hit;
        if (Date.now() > deadline) throw new Error('probe timeout');
        await new Promise((r) => { waiters.push(r); setTimeout(r, 1000); });
      }
    },
    kill() { proc.kill('SIGKILL'); },
  };
}

// --- processes ------------------------------------------------------------------

function psRows() {
  return execFileSync('ps', ['-Ao', 'pid=,ppid=,command=']).toString().trim().split('\n').map((l) => {
    const m = /^\s*(\d+)\s+(\d+)\s+(.*)$/.exec(l);
    return m ? { pid: +m[1], ppid: +m[2], cmd: m[3] } : null;
  }).filter(Boolean);
}
function subtree(rows, root) {
  const out = new Set([root]);
  for (let grew = true; grew;) {
    grew = false;
    for (const r of rows) if (out.has(r.ppid) && !out.has(r.pid)) { out.add(r.pid); grew = true; }
  }
  return out;
}
const WEBKIT_XPC = /ms-playwright\/webkit-\d+\//;
function webkitXpcPids(rows) {
  return new Set(rows.filter((r) => r.ppid === 1 && WEBKIT_XPC.test(r.cmd)).map((r) => r.pid));
}
/** Basename of the executable only: no paths in the evidence. */
const short = (cmd) => cmd.split(' ')[0].split('/').pop();

// --- engines --------------------------------------------------------------------

let current = null;
export async function launchEngine(engine, profileDir, { serverPid }) {
  const before = webkitXpcPids(psRows());
  let page, close, version;
  if (engine === 'chrome') {
    const { default: puppeteer } = await import('puppeteer-core');
    const browser = await puppeteer.launch({
      executablePath: CHROME_PATH,
      headless: true,
      userDataDir: profileDir,
      args: ['--no-sandbox', '--disable-dev-shm-usage', '--enable-features=SharedArrayBuffer'],
      handleSIGINT: false, handleSIGTERM: false, handleSIGHUP: false,
      protocolTimeout: 60 * 60_000,
    });
    browser.on('disconnected', () => {});
    page = (await browser.pages())[0] ?? (await browser.newPage());
    version = await browser.version();
    close = () => browser.close();
  } else {
    const pw = createRequire(join(PW_CORE, 'package.json'))('playwright-core');
    const ctx = await pw[engine].launchPersistentContext(profileDir, { headless: true });
    ctx.on('close', () => {});
    page = ctx.pages()[0] ?? (await ctx.newPage());
    version = ctx.browser()?.version?.() ?? null;
    close = () => ctx.close();
  }
  page.on?.('pageerror', () => {});
  const self = current = {
    engine, page, version,
    async close() { await close(); },
    /** Everything this launch started, at this moment. */
    pids() {
      const rows = psRows();
      const mine = subtree(rows, process.pid);
      mine.delete(process.pid);
      for (const p of subtree(rows, serverPid)) mine.delete(p);
      for (const r of rows) if (mine.has(r.pid) && /^ps$|\/ps$/.test(r.cmd.split(' ')[0])) mine.delete(r.pid);
      if (engine === 'webkit') for (const p of webkitXpcPids(rows)) if (!before.has(p)) mine.add(p);
      return [...mine].map((pid) => ({ pid, exe: short(rows.find((r) => r.pid === pid)?.cmd ?? '?') }));
    },
    /** SIGKILL every process of this launch, as one burst. */
    kill(precomputed) {
      const list = precomputed ?? self.pids();
      const t0 = process.hrtime.bigint();
      for (const { pid } of list) { try { process.kill(pid, 'SIGKILL'); } catch {} }
      const burstUs = Number(process.hrtime.bigint() - t0) / 1000;
      // Sweep anything still carrying the unique profile directory.
      try { execFileSync('pkill', ['-9', '-f', profileDir]); } catch {}
      return { signal: 'SIGKILL', processes: list.length, exes: [...new Set(list.map((p) => p.exe))], burstUs, burstStartHr: t0 };
    },
    async waitGone(list, timeoutMs = 20_000) {
      const deadline = Date.now() + timeoutMs;
      for (;;) {
        const alive = new Set(psRows().map((r) => r.pid));
        const left = list.filter(({ pid }) => alive.has(pid));
        if (left.length === 0) return 0;
        if (Date.now() > deadline) return left.length;
        await sleep(100);
      }
    },
  };
  return self;
}

export async function openHarness(page, origin) {
  await page.goto(`${origin}/`, { timeout: 120_000 });
  // A polling loop, not waitForFunction: its signature differs between
  // puppeteer and Playwright.
  for (let i = 0; !(await page.evaluate('window.__ready === true')); i++) {
    if (i > 1200) throw new Error('harness page not ready in 120 s');
    await sleep(100);
  }
  await page.evaluate(PAGE_HELPERS);
}

export function profileExists(dir) { return existsSync(dir); }

/** Page-side helpers. Every evaluate takes at most one argument (Playwright). */
export const PAGE_HELPERS = String.raw`
window.__ck = {
  RAW_KEY: new Uint8Array(32).map((_, i) => (i * 7 + 3) & 255),
  async hex(buf) { return [...new Uint8Array(await crypto.subtle.digest('SHA-256', buf))].map((b) => b.toString(16).padStart(2, '0')).join(''); },
  async root() { return navigator.storage.getDirectory(); },
  async tree(dir, prefix = '') {
    dir ??= await navigator.storage.getDirectory();
    const out = [];
    for await (const [name, h] of dir.entries()) {
      const p = prefix + name;
      if (h.kind === 'directory') { out.push([p + '/', 'dir', 0]); out.push(...(await window.__ck.tree(h, p + '/'))); }
      else out.push([p, 'file', (await h.getFile()).size]);
    }
    return out.sort((a, b) => (a[0] < b[0] ? -1 : 1));
  },
  async handle(path) {
    let dir = await navigator.storage.getDirectory();
    const parts = path.split('/');
    for (const p of parts.slice(0, -1)) dir = await dir.getDirectoryHandle(p);
    return dir.getFileHandle(parts.at(-1));
  },
  async file(path) { return (await window.__ck.handle(path)).getFile(); },
  async sha(path) {
    try { return await window.__ck.hex(await (await window.__ck.file(path)).arrayBuffer()); }
    catch (e) { return 'ERR ' + (e?.name ?? e); }
  },
  async shas(paths) { const o = {}; for (const p of paths) o[p] = await window.__ck.sha(p); return o; },
  async writeFile(path, bytes) {
    let dir = await navigator.storage.getDirectory();
    const parts = path.split('/');
    for (const p of parts.slice(0, -1)) dir = await dir.getDirectoryHandle(p, { create: true });
    const w = await (await dir.getFileHandle(parts.at(-1), { create: true })).createWritable();
    await w.write(bytes); await w.close();
  },
  async remove(path) {
    let dir = await navigator.storage.getDirectory();
    const parts = path.replace(/\/$/, '').split('/');
    for (const p of parts.slice(0, -1)) dir = await dir.getDirectoryHandle(p);
    await dir.removeEntry(parts.at(-1), { recursive: true });
  },
  raw(query = '') {
    const w = new Worker('/taladb/@taladb/web/worker/taladb.worker.js' + query, { type: 'module' });
    let id = 0;
    const pending = new Map();
    w.onmessage = ({ data }) => {
      const p = pending.get(data.id);
      if (!p) return;
      pending.delete(data.id);
      if (data.error !== undefined) p.rej(new Error(data.error)); else p.res(data.result);
    };
    return {
      call(op, args = {}, transfer = []) {
        return new Promise((res, rej) => { const i = ++id; pending.set(i, { res, rej }); w.postMessage({ id: i, op, ...args }, transfer); });
      },
      terminate() { w.terminate(); },
    };
  },
  /** Restore an OPFS artifact through a raw (optionally fault) worker. */
  async restore(query, artifactPath, args, { stopAt = null, keep = false } = {}) {
    const blob = await window.__ck.file(artifactPath);
    const t = window.__ck.raw(query);
    try {
      const { jobId } = await t.call('restoreBegin', { rawKey: window.__ck.RAW_KEY, ...args });
      const end = stopAt ?? blob.size;
      for (let at = 0; at < end; at += 1 << 20) {
        const buf = await blob.slice(at, Math.min(at + (1 << 20), end)).arrayBuffer();
        await t.call('restorePush', { jobId, chunk: buf }, [buf]);
      }
      if (stopAt !== null) return { jobId, stopped: true, worker: t };
      return await t.call('restoreFinish', { jobId });
    } finally { if (!keep) t.terminate(); }
  },
  async rejection(p) { try { await p; return null; } catch (e) { return String(e?.message ?? e); } },
  async count(name, opts, collection) {
    const db = await window.taladb.openDB(name, opts ?? undefined);
    try { return await db.collection(collection).count(); } finally { await db.close(); }
  },
  async tryCount(name, opts, collection) {
    try { return { ok: true, count: await window.__ck.count(name, opts, collection) }; }
    catch (e) { return { ok: false, error: String(e?.message ?? e).slice(0, 300) }; }
  },
};
`;
