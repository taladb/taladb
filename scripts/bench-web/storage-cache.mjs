#!/usr/bin/env node
// v0.14.0 M4-A (RB-04): browser storage-cache matrix in headless Chrome.
//
//   node scripts/bench-web/storage-cache.mjs --dataset medium --caches default,16,32,64,128 \
//     --reps 3 --iters 50 --backup --profile <dir> --out <file.json>
//
// Each run is a fresh browser launch on a reused profile (the dataset is built
// into OPFS once, by the first run), so peak RSS is per run. Caches interleave
// within each repetition. Needs packages/bindings/web/pkg (release build).
import { createServer } from 'node:http'
import { readFile, writeFile, mkdir } from 'node:fs/promises'
import { spawn, execFileSync } from 'node:child_process'
import { extname, join, resolve, sep, dirname } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const args = process.argv.slice(2)
const opt = (n, d) => { const i = args.indexOf(n); return i < 0 ? d : args[i + 1] }
const dataset = opt('--dataset', 'small')
const caches = opt('--caches', 'default,16,32,64,128').split(',')
const reps = Number(opt('--reps', '3'))
const iters = Number(opt('--iters', '50'))
const backup = args.includes('--backup')
const profile = resolve(opt('--profile', join(root, 'target', 'storage-cache-profile')))
const out = opt('--out', `storage-cache-${dataset}.json`)
const chrome = process.env.CHROME_BIN ?? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
const MIME = { '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.wasm': 'application/wasm' }

let settle = null
const server = createServer(async (req, res) => {
  res.setHeader('Cross-Origin-Opener-Policy', 'same-origin')
  res.setHeader('Cross-Origin-Embedder-Policy', 'require-corp')
  if (req.method === 'POST' && req.url.startsWith('/__bench/')) {
    let body = ''
    for await (const c of req) body += c
    res.writeHead(204).end()
    const kind = req.url.slice(9), p = JSON.parse(body || '{}')
    if (kind === 'progress') process.stderr.write(`  ${p.msg}\n`)
    else settle?.(kind, p)
    return
  }
  const path = resolve(root, `.${decodeURIComponent(req.url.split('?')[0])}`)
  if (!path.startsWith(root + sep)) return void res.writeHead(403).end()
  try { const d = await readFile(path); res.writeHead(200, { 'content-type': MIME[extname(path)] ?? 'application/octet-stream' }); res.end(d) }
  catch { res.writeHead(404).end() }
})
await new Promise((r) => server.listen(0, '127.0.0.1', r))
const port = server.address().port
await mkdir(profile, { recursive: true })

const treeRss = (pid) => {
  const rows = execFileSync('ps', ['-Ao', 'pid=,ppid=,rss=']).toString().trim().split('\n').map((l) => l.trim().split(/\s+/).map(Number))
  const kids = new Set([pid])
  for (let grew = true; grew;) { grew = false; for (const [p, pp] of rows) if (kids.has(pp) && !kids.has(p)) { kids.add(p); grew = true } }
  return rows.filter(([p]) => kids.has(p)).reduce((s, [, , r]) => s + r, 0) * 1024
}

async function once(cache) {
  const url = `http://127.0.0.1:${port}/scripts/bench-web/storage-cache.html?dataset=${dataset}&cache=${cache}&iters=${iters}&backup=${backup ? 1 : 0}`
  const proc = spawn(chrome, ['--headless=new', '--disable-gpu', '--no-first-run', '--no-default-browser-check', '--disable-extensions', `--user-data-dir=${profile}`, url], { stdio: 'ignore' })
  let peak = 0
  const sampler = setInterval(() => { try { peak = Math.max(peak, treeRss(proc.pid)) } catch {} }, 250)
  try {
    const [kind, payload] = await new Promise((res, rej) => {
      settle = (k, p) => res([k, p])
      proc.once('exit', (c) => rej(new Error(`Chrome exited ${c}`)))
      setTimeout(() => rej(new Error('timeout')), 60 * 60 * 1000)
    })
    if (kind === 'error') throw new Error(payload.error)
    return { ...payload, browser_tree_peak_rss_bytes: peak }
  } finally {
    clearInterval(sampler)
    proc.kill('SIGTERM')
    await new Promise((r) => proc.once('exit', r))
  }
}

const runs = []
for (let rep = 1; rep <= reps; rep++) {
  for (const cache of caches) {
    process.stderr.write(`rep ${rep} cache ${cache}\n`)
    const r = await once(cache)
    runs.push({ rep, cache, ...r })
    await writeFile(out, JSON.stringify({ dataset, iters, backup, runs }, null, 1))
  }
}
server.closeAllConnections?.()
server.close()
process.exit(0)
