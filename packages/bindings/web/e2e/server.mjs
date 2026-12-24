// Static server for the TalaDB browser e2e harness + a webhook receiver.
//
// Path mapping mimics what a bundler does for the client's
// `new URL('@taladb/web/pkg/taladb_web.js', import.meta.url)` resolution:
// that yields /taladb/@taladb/web/pkg/... relative to the served client module,
// so any path containing `@taladb/web/{pkg,worker}/` is routed to the workspace.
import { createServer } from 'node:http';
import { createHash } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { mkdir, readFile, stat, writeFile } from 'node:fs/promises';
import { extname, join } from 'node:path';

const HERE = new URL('.', import.meta.url).pathname;
/** Repository root — this file lives at packages/bindings/web/e2e/. */
const REPO = new URL('../../../../', import.meta.url).pathname;
/** 0 asks the OS for a free port — a leftover server must not break a run. */
const PORT = Number(process.env.PORT ?? 0);

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.wasm': 'application/wasm',
  '.json': 'application/json',
  '.map': 'application/json',
};

/** @type {{method:string,body:any,at:number,seq:number}[]} */
let events = [];
let seq = 0;
/** Webhook receiver behaviour, driven by /ctl/mode. */
let mode = { status: 200, failFirst: 0, delayMs: 0 };
let failCount = 0;
/** Evaluation bridge state, per tab. */
const bridge = {};
/** Phase 10 object store: key -> bytes. */
const objects = new Map();

function json(res, code, obj) {
  const body = JSON.stringify(obj);
  res.writeHead(code, {
    'content-type': 'application/json',
    'content-length': Buffer.byteLength(body),
  });
  res.end(body);
}

async function readBody(req) {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  if (chunks.length === 0) return null;
  const text = Buffer.concat(chunks).toString('utf8');
  try {
    return JSON.parse(text);
  } catch {
    return { _raw: text };
  }
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url, `http://${req.headers.host}`);
  const path = url.pathname;

  // --- webhook receiver -----------------------------------------------------
  if (path === '/hook' || path.startsWith('/hook/')) {
    const body = await readBody(req);
    if (mode.delayMs) await new Promise((r) => setTimeout(r, mode.delayMs));
    if (mode.failFirst > failCount) {
      failCount++;
      events.push({ method: req.method, body, at: Date.now(), seq: seq++, rejected: 500 });
      return json(res, 500, { error: 'injected' });
    }
    if (mode.status !== 200) {
      events.push({ method: req.method, body, at: Date.now(), seq: seq++, rejected: mode.status });
      return json(res, mode.status, { error: 'injected' });
    }
    events.push({ method: req.method, body, at: Date.now(), seq: seq++ });
    return json(res, 200, { ok: true });
  }

  // --- control --------------------------------------------------------------
  if (path === '/ctl/log') return json(res, 200, events);
  if (path === '/ctl/reset') {
    events = [];
    seq = 0;
    failCount = 0;
    mode = { status: 200, failFirst: 0, delayMs: 0 };
    return json(res, 200, { ok: true });
  }
  if (path === '/ctl/mode') {
    const body = (await readBody(req)) ?? {};
    mode = { status: 200, failFirst: 0, delayMs: 0, ...body };
    failCount = 0;
    return json(res, 200, mode);
  }

  // --- evaluation bridge (E2E_BRIDGE=1) --------------------------------------
  // For browsers no automation library drives, such as real Safari: a tab
  // opened on /bridge/<tab> long-polls for function sources, evaluates them
  // and posts the results. The Node side (bridge.mjs) offers page.evaluate on
  // top. Off unless E2E_BRIDGE is set.
  if (process.env.E2E_BRIDGE && path.startsWith('/bridge/')) {
    const tab = url.searchParams.get('tab') ?? '';
    if (path === '/bridge/page.html') {
      const html = (await readFile(join(HERE, 'index.html'), 'utf8')).replace('</body>', `<script type="module">
        const tab = ${JSON.stringify(tab)};
        await new Promise((r) => { const t = setInterval(() => { if (window.__ready) { clearInterval(t); r(); } }, 20); });
        fetch('/bridge/hello?tab=' + tab, { method: 'POST' });
        for (;;) {
          const res = await fetch('/bridge/next?tab=' + tab);
          if (res.status !== 200) continue;
          const cmd = await res.json();
          // A tab opened from outside has no history, so WebKit lets it close
          // itself: the owner really goes away. Elsewhere, leave the page.
          if (cmd.close) { window.close(); setTimeout(() => { location.href = 'about:blank'; }, 500); break; }
          let out;
          try {
            const fn = cmd.raw ? (0, eval)(cmd.src) : (0, eval)('(' + cmd.src + ')');
            const value = typeof fn === 'function' ? await fn(cmd.arg) : fn;
            out = { seq: cmd.seq, ok: true, value: value === undefined ? null : value };
          } catch (e) { out = { seq: cmd.seq, ok: false, error: String(e?.message ?? e) + ' | ' + String(e?.stack ?? '') }; }
          await fetch('/bridge/result?tab=' + tab, { method: 'POST', body: JSON.stringify(out) });
        }
      </script></body>`);
      res.writeHead(200, { 'content-type': MIME['.html'], 'cross-origin-opener-policy': 'same-origin', 'cross-origin-embedder-policy': 'require-corp', 'cache-control': 'no-store' });
      return res.end(html);
    }
    const t = (bridge[tab] ??= { queue: [], waiters: [], results: new Map(), resultWaiters: new Map(), hello: false, helloWaiters: [] });
    if (path === '/bridge/hello') { t.hello = true; t.helloWaiters.splice(0).forEach((w) => w()); return json(res, 200, {}); }
    if (path === '/bridge/wait-hello') { if (t.hello) return json(res, 200, {}); return t.helloWaiters.push(() => json(res, 200, {})); }
    if (path === '/bridge/next') {
      if (t.queue.length) return json(res, 200, t.queue.shift());
      const timer = setTimeout(() => { t.waiters = t.waiters.filter((w) => w !== send); res.writeHead(204).end(); }, 25_000);
      const send = (cmd) => { clearTimeout(timer); json(res, 200, cmd); };
      return t.waiters.push(send);
    }
    if (path === '/bridge/eval') {
      const cmd = await readBody(req);
      const w = t.waiters.shift();
      if (w) w(cmd); else t.queue.push(cmd);
      if (cmd.close) return json(res, 200, {});
      const done = (r) => json(res, 200, r);
      if (t.results.has(cmd.seq)) return done(t.results.get(cmd.seq));
      return t.resultWaiters.set(cmd.seq, done);
    }
    if (path === '/bridge/result') {
      const r = await readBody(req);
      const w = t.resultWaiters.get(r.seq);
      if (w) { t.resultWaiters.delete(r.seq); w(r); } else t.results.set(r.seq, r);
      return json(res, 200, {});
    }
  }

  // --- backup e2e (phase 10) -------------------------------------------------
  // A minimal object store with S3's conditional create, for the transport
  // round trip: PUT honours `If-None-Match: *` (412 if the key exists), GET
  // returns the bytes with Content-Length. Same origin, so no CORS.
  if (path.startsWith('/objects/')) {
    const key = decodeURIComponent(path.slice('/objects/'.length));
    if (req.method === 'PUT') {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      if (req.headers['if-none-match'] === '*' && objects.has(key)) return json(res, 412, { error: 'exists' });
      const bytes = Buffer.concat(chunks);
      objects.set(key, bytes);
      res.writeHead(200);
      return res.end();
    }
    if (req.method === 'GET') {
      const bytes = objects.get(key);
      if (!bytes) return json(res, 404, { error: 'missing' });
      res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': bytes.length });
      return res.end(bytes);
    }
  }
  // Crash probes (crash-probes.mjs): a fault-prelude pause point reports
  // itself here, and the line on stdout lets the runner kill the browser at
  // once. The worker waits for this response before it goes on (or hangs).
  if (path === '/probe' && process.env.E2E_PROBE) {
    // A probe can be cut off by the kill it announces: never crash on that.
    let body;
    try { body = await readBody(req); } catch { return undefined; }
    console.log(`PROBE ${JSON.stringify({ ...body, serverAt: Date.now() })}`);
    return json(res, 200, { ok: true });
  }
  if (path === '/ctl/objects') {
    return json(res, 200, [...objects].map(([key, b]) => ({ key, size: b.length, sha256: createHash('sha256').update(b).digest('hex') })));
  }
  // Native fixtures in, browser artifacts out (cross-platform portability).
  if (path.startsWith('/fixtures/') && process.env.E2E_FIXTURES) {
    const name = path.slice('/fixtures/'.length);
    if (!/^[A-Za-z0-9._-]+$/.test(name)) return json(res, 400, { error: 'name' });
    if (req.method === 'POST') {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      await mkdir(process.env.E2E_FIXTURES, { recursive: true });
      await writeFile(join(process.env.E2E_FIXTURES, name), Buffer.concat(chunks));
      return json(res, 200, { ok: true });
    }
    // Streamed, never read whole: fixtures can be large (memory measurements).
    const file = join(process.env.E2E_FIXTURES, name);
    let size;
    try { size = (await stat(file)).size; } catch { return json(res, 404, { error: 'missing' }); }
    res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': size, 'cross-origin-resource-policy': 'same-origin' });
    return createReadStream(file).pipe(res);
  }
  // Fault injection for phase 10: the production worker, unchanged, with a
  // test prelude in front (`?fault=…`) and/or the restore's generated name
  // pinned (`?forceName=…`) to force a collision. Served only to tests.
  // M4-C: a page opened with `?idb=1` gets workers without OPFS sync access
  // handles, as in a browser that has none: the IndexedDB fallback. Matched on
  // the worker request's Referer (the page), so one origin serves both kinds
  // of page; every worker response is no-store.
  const idbPage = /[?&]idb=1(?:&|$)/.test(req.headers.referer ?? '');
  // Likewise a page opened with `?workerFault=…` gets that fault in every
  // worker, so a fault can be tested through the public client.
  const fault = url.searchParams.get('fault') ?? /[?&]workerFault=([a-z-]+)(?:&|$)/.exec(req.headers.referer ?? '')?.[1] ?? '';
  if (path.endsWith('@taladb/web/worker/taladb.worker.js') && (fault || url.searchParams.has('forceName') || idbPage)) {
    let src = await readFile(join(REPO, 'packages/bindings/web/worker/taladb.worker.js'), 'utf8');
    const forced = url.searchParams.get('forceName');
    if (forced) {
      if (!/^[a-z0-9-]+$/.test(forced)) return json(res, 400, { error: 'forceName' });
      const line = 'const name = `restored-${randomToken()}`;';
      if (!src.includes(line)) return json(res, 500, { error: 'worker changed: forced-name hook not found' });
      // Both restore paths (OPFS and, since M4-C, the IndexedDB fallback).
      src = src.replaceAll(line, `const name = ${JSON.stringify(forced)};`);
    }
    const prelude = (await readFile(join(HERE, 'fault-prelude.js'), 'utf8'))
      .replace('__FAULT__', JSON.stringify(fault))
      .replace('__NO_OPFS__', JSON.stringify(idbPage || fault === 'no-opfs'));
    // After the worker's last import. Refuse to serve rather than inject a
    // prelude that never runs (a fault test would then pass vacuously).
    const lastImport = [...src.matchAll(/^import [^\n]*;$/gm)].pop();
    if (!lastImport) return json(res, 500, { error: 'worker changed: no import line for the fault prelude' });
    const importEnd = lastImport.index + lastImport[0].length;
    src = src.slice(0, importEnd + 1) + prelude + src.slice(importEnd + 1);
    res.writeHead(200, {
      'content-type': MIME['.js'],
      'cross-origin-opener-policy': 'same-origin',
      'cross-origin-embedder-policy': 'require-corp',
      'cross-origin-resource-policy': 'same-origin',
      'cache-control': 'no-store',
    });
    return res.end(src);
  }

  // --- static ---------------------------------------------------------------
  let file = null;
  if (path === '/' || path === '/index.html') file = join(HERE, 'index.html');
  else if (path === '/harness.js') file = join(HERE, 'harness.js');
  else if (path.includes('@taladb/web/pkg/')) {
    file = join(REPO, 'packages/bindings/web/pkg', path.split('@taladb/web/pkg/')[1]);
  } else if (path.includes('@taladb/web/worker/')) {
    file = join(REPO, 'packages/bindings/web/worker', path.split('@taladb/web/worker/')[1]);
  } else if (path.startsWith('/taladb/')) {
    file = join(REPO, 'packages/clients/taladb/dist', path.slice('/taladb/'.length));
  }

  if (!file) {
    res.writeHead(404);
    return res.end('not found');
  }

  try {
    const buf = await readFile(file);
    res.writeHead(200, {
      'content-type': MIME[extname(file)] ?? 'application/octet-stream',
      // Cross-origin isolation, matching what the docs tell users to configure.
      'cross-origin-opener-policy': 'same-origin',
      'cross-origin-embedder-policy': 'require-corp',
      'cross-origin-resource-policy': 'same-origin',
      'cache-control': 'no-store',
    });
    res.end(buf);
  } catch (e) {
    res.writeHead(404);
    res.end(`not found: ${file} (${e.message})`);
  }
});

// A bridged evaluation can run longer than Node's default 300 s request timeout.
if (process.env.E2E_BRIDGE) server.requestTimeout = 0;

server.listen(PORT, '127.0.0.1', () => {
  console.log(`e2e server on http://127.0.0.1:${server.address().port}`);
});
