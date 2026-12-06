// The Node side of the evaluation bridge (server.mjs, E2E_BRIDGE=1): a
// `browser` whose pages are real browser tabs opened by the OS, offering
// just what the phase modules use (evaluate, close). For browsers that no
// automation library drives, such as Safari. Results must be JSON.
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { request } from 'node:http';
import { ORIGIN } from './lib.mjs';

let tabs = 0;
export function bridgeBrowser({ app = 'Safari' } = {}) {
  return {
    async newPage() {
      // Unguessable: the bridge evaluates whatever is posted for a tab id, and
      // any local page could post to 127.0.0.1.
      const tab = `t${randomUUID()}-${++tabs}`;
      let seq = 0;
      // node:http, not fetch: fetch gives up after 300 s without response
      // headers, and one evaluation (many key derivations) can take longer.
      const post = (path, body) => new Promise((resolve, reject) => {
        const req = request(`${ORIGIN}/bridge/${path}?tab=${tab}`, { method: 'POST' }, (res) => {
          let data = '';
          res.setEncoding('utf8');
          res.on('data', (c) => { data += c; });
          res.on('end', () => { try { resolve(JSON.parse(data)); } catch (e) { reject(e); } });
        });
        req.on('error', reject);
        req.end(JSON.stringify(body));
      });
      const page = {
        on() {},
        async goto() {
          execFile('open', ['-a', app, `${ORIGIN}/bridge/page.html?tab=${tab}`]);
          await post('wait-hello', {});
        },
        async waitForFunction() {},
        async evaluate(fn, arg) {
          const raw = typeof fn !== 'function';
          const r = await post('eval', { seq: ++seq, raw, src: raw ? String(fn) : fn.toString(), arg: arg ?? null });
          if (!r.ok) throw new Error(r.error);
          return r.value;
        },
        async close() { await post('eval', { seq: ++seq, close: true }); },
      };
      return page;
    },
  };
}
