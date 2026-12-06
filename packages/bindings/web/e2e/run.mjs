import { createHash } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import { startServer, launch, newTab, createRunner, summarize } from './lib.mjs';

// The suite loads `pkg/`, which `wasm-pack build` writes and git does not
// track. Refuse to run against a missing or mismatched build, and print what
// was loaded, so a pass is always a pass of the WASM built from this tree. A
// committed pkg/ from 0.11.4 was what CI built against until v0.13.4 (M4, X-08).
{
  const web = new URL('../', import.meta.url);
  const pkgJson = new URL('pkg/package.json', web);
  const wasm = new URL('pkg/taladb_web_bg.wasm', web);
  if (!existsSync(pkgJson) || !existsSync(wasm)) {
    console.error('No WASM build in packages/bindings/web/pkg. Run `pnpm --filter @taladb/web build` first.');
    process.exit(2);
  }
  const built = JSON.parse(readFileSync(pkgJson, 'utf8')).version;
  const crate = /^version\s*=\s*"([^"]+)"/m.exec(readFileSync(new URL('../../../Cargo.toml', web), 'utf8'))?.[1];
  if (built !== crate) {
    console.error(`pkg/ was built from TalaDB ${built}, but this tree is ${crate}. Rebuild: pnpm --filter @taladb/web build`);
    process.exit(2);
  }
  const sha = createHash('sha256').update(readFileSync(wasm)).digest('hex');
  console.log(`WASM under test: taladb_web_bg.wasm ${built} sha256 ${sha}`);
}

const only = process.argv.slice(2);
const want = (p) => only.length === 0 || only.includes(p);

const server = await startServer();
let launched;
try {
  launched = await launch();
} catch (error) {
  server.kill();
  throw error;
}
const { browser, dispose } = launched;
const all = [];
let fatal = false;

try {
  if (want('1')) {
    console.log('\n── Phase 1: happy path ──────────────────────────────────');
    const { run } = await import('./phase1-happy.mjs');
    const r = createRunner('happy');
    const page = await newTab(browser, { label: 'A' });
    await run(page, r);
    all.push(...r.results);
    await page.close();
  }

  if (want('2')) {
    console.log('\n── Phase 2: edge cases ──────────────────────────────────');
    const { run } = await import('./phase2-edge.mjs');
    const r = createRunner('edge');
    const page = await newTab(browser, { label: 'A' });
    await run(page, r, browser);
    all.push(...r.results);
    await page.close();
  }

  if (want('3')) {
    console.log('\n── Phase 3: multi-tab ───────────────────────────────────');
    const { run } = await import('./phase3-multitab.mjs');
    const r = createRunner('multitab');
    await run(browser, r);
    all.push(...r.results);
  }

  if (want('4')) {
    console.log('\n── Phase 4: change webhook ──────────────────────────────');
    const { run } = await import('./phase4-webhook.mjs');
    const r = createRunner('webhook');
    await run(browser, r);
    all.push(...r.results);
  }

  if (want('5')) {
    console.log('\n── Phase 5: performance ─────────────────────────────────');
    const { run } = await import('./phase5-perf.mjs');
    const r = createRunner('perf');
    const page = await newTab(browser, { label: 'P' });
    await run(page, r);
    all.push(...r.results);
    await page.close();
  }

  if (want('6')) {
    console.log('\n── Phase 6: vector database ─────────────────────────────');
    const { run } = await import('./phase6-vector.mjs');
    const r = createRunner('vector');
    const page = await newTab(browser, { label: 'V' });
    await run(page, r, browser);
    all.push(...r.results);
    await page.close();
  }

  if (want('7')) {
    console.log('\n── Phase 7: document database ───────────────────────────');
    const { run } = await import('./phase7-document.mjs');
    const r = createRunner('document');
    const page = await newTab(browser, { label: 'D' });
    await run(page, r);
    all.push(...r.results);
    await page.close();
  }

  if (want('9')) {
    const { run } = await import('./phase9-ann.mjs');
    const r = createRunner('ann');
    const page = await newTab(browser, { label: 'ANN' });
    await run(page, r, browser);
    all.push(...r.results);
    await page.close();
  }

  if (want('8')) {
    console.log('\n── Phase 8: mixed collections ───────────────────────────');
    const { run } = await import('./phase8-mixed.mjs');
    const r = createRunner('mixed');
    const page = await newTab(browser, { label: 'M' });
    await run(page, r, browser);
    all.push(...r.results);
    await page.close();
  }
  if (want('10')) {
    console.log('\n── Phase 10: encrypted backup and restore ───────────────');
    const { run } = await import('./phase10-backup.mjs');
    const r = createRunner('backup');
    await run(browser, r);
    all.push(...r.results);
  }
} catch (error) {
  fatal = true;
  console.error('Browser harness failed:', error);
} finally {
  const failures = summarize(all);
  await dispose();
  server.kill();
  process.exit(fatal || failures || all.length === 0 ? 1 : 0);
}
