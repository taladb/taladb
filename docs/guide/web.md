---
title: Web Guide — Browser / WASM
description: Use TalaDB in the browser with WebAssembly and OPFS persistent storage. Works with Vite, Next.js, and any modern bundler.
---

# Web (Browser / WASM)

Run a full vector and document database in the browser tab. Store and query
application data, then pair TalaDB with an on-device embedding model
(transformers.js, ONNX Runtime Web) to add
[semantic search](/api/vector-search), [BM25 full-text](/api/search), and
[hybrid RAG retrieval](/api/search#hybrid-search) with no server, no API key,
and no data leaving the user's machine.

TalaDB runs in the browser as a WebAssembly module compiled from the same Rust
core used on every other platform. Data is persisted to the
[Origin Private File System](https://developer.mozilla.org/en-US/docs/Web/API/File_System_API/Origin_private_file_system)
(OPFS) — a fast, private storage area built into modern browsers.

## Browser support

| Feature | Chrome | Firefox | Safari |
|---|---|---|---|
| WASM + SIMD (required to load) | 91+ | 89+ | 16.4+ |
| OPFS (fastest persistence) | 109+ | 114+ | 16.4+ |
| IndexedDB fallback (persistence without OPFS) | 91–101 | – | – |

These minimums come from the browser features TalaDB needs. They do not mean
that every version was tested. What was tested:

| Browser | Minimum | Oldest tested | Newest tested |
|---|---|---|---|
| Chrome (OPFS) | 109 | 109 | 159 |
| Edge (OPFS) | 109 | Not tested | Not tested |
| Firefox (OPFS) | 114 | 114 | 162 |
| Safari (OPFS) | 16.4 | 18.2, in an iOS simulator | 27 |
| Chrome (IndexedDB fallback) | 91 | 100 | 100 |
| Chrome on Android, backup and restore | 132 | 162, in an emulator | 162, in an emulator |

Edge uses the same engine as Chrome, so its minimums are Chrome's. The oldest
versions had a short test (write, reopen, back up, restore), the newest ones the full
browser suite.

The module is built with WebAssembly SIMD (`+simd128`), which the vector
scoring loops rely on — without it the browser runs them scalar and vector
search is roughly twice as slow. A WASM module using SIMD does not instantiate
at all on an engine that lacks it, so SIMD support, not OPFS, sets the floor in
every row above. Safari gained it in 16.4; Chrome in 91 and Firefox in 89, both
of which predate their OPFS support.

**Chrome 102–108 (and browsers built on them) cannot open a database.** Versions
102–107 have an early form of the OPFS access handle whose methods are
asynchronous, and 108 is not supported either. `openDB` fails with an error, and
works again once the browser is updated. **Firefox 89–113 cannot either**:
TalaDB runs in a module worker, which Firefox supports from 114.

On browsers without OPFS, TalaDB automatically falls back to an
IndexedDB-backed in-memory database. Data still persists across page reloads.
By default each write is acknowledged only after its snapshot is written to
IndexedDB. With `flush_every_write: false`, snapshots are written on a short
timer (`flush_ms`, default 500 ms) so bulk inserts stay fast. Encrypted
backup and restore work on the fallback within its 32 MiB limit, without an
encrypted destination (see [Browsers without OPFS](./backup.md#browsers-without-opfs-indexeddb-fallback)).

The fallback is used only when the browser has no OPFS API. When the API is
there but the browser refuses to store data in it, `openDB` fails with the
browser's error instead of switching to IndexedDB, because a different backend
would silently open a different (empty) database. We have seen this in WebKit
sessions without persistent storage, such as an automated browser's temporary
profile ("The operation failed for an unknown transient reason") and in Firefox
private windows ("Security error when calling GetDirectory").

### When a browser gains OPFS

TalaDB picks the backend each time it opens a database, and never moves data
from one to the other. A database made in the IndexedDB fallback therefore
**looks empty after the browser is updated to a version with OPFS** (for
example, Chrome 101 to a current version): `openDB` creates a new, empty OPFS
database with the same name. Nothing is lost. The old data stays in the
IndexedDB database `taladb`, object store `snapshots`, under the database's name.

- `(await db.storageInfo()).storage` says which backend is in use: `'opfs'` or
  `'indexeddb'`. If your users may have used the fallback, record it, and check
  for an old snapshot when it changes to `'opfs'`.
- The simplest safe path is a backup made while the fallback is still in use
  (`db.backup()`), restored with `restoreBackup()` after the update.
- After the update, copy the documents out of the old snapshot, before your app
  writes to the new database:

```ts
import init, { TalaDBWasm } from '@taladb/web'
import { openDB } from 'taladb'

const idb = await new Promise<IDBDatabase>((resolve, reject) => {
  const req = indexedDB.open('taladb', 1)
  // TalaDB's own layout. Without this, a browser that never used the fallback
  // would get an empty database that the fallback cannot use later.
  req.onupgradeneeded = () => req.result.createObjectStore('snapshots')
  req.onsuccess = () => resolve(req.result)
  req.onerror = () => reject(req.error)
})
const snapshot = await new Promise<Uint8Array | undefined>((resolve, reject) => {
  const req = idb.transaction('snapshots').objectStore('snapshots').get('notes.db')
  req.onsuccess = () => resolve(req.result)
  req.onerror = () => reject(req.error)
})
idb.close()

if (snapshot) {
  await init()
  const old = TalaDBWasm.openWithSnapshot(snapshot)
  const db = await openDB('notes.db')
  // Once per collection. Document ids are kept. Create your indexes again.
  await db.collection('notes').insertMany(old.collection('notes').find(null))
}
```

One `insertMany` accepts at most 32 MiB, so split a large collection into
batches. `Bytes` values, which only a backup from another platform can contain,
do not survive this copy: use a backup for those. Compare the document counts
before you delete the old snapshot. The IndexedDB
database `taladb` holds the snapshots of all your fallback databases, so delete
only the one key, not the whole database.


## Storage cache

The storage engine keeps recently read pages in a cache. In the browser it is **128 MiB** per database unless you set it:

```ts
const db = await openDB('notes', { config: { storage_cache_bytes: 256 * 1024 * 1024 } })
```

It is fixed when the database opens, from 1 MiB to 1 GiB. It is separate from `vector_cache_bytes`, which holds decoded vectors and graph nodes.

What the size trades, measured on a desktop:

- **Up to about 300 MB of data**, 128 MiB read about as fast as the engine's own 1 GiB ceiling for exact vector search and BM25, but with about 300 MB, HNSW and hybrid search were roughly 8–20% slower in WebKit and Firefox (approximate: one computer under varying load, busiest runs left out). Smaller caches mainly slow down exact vector search, which reads every vector. With 10,000 vectors of 768 dimensions, exact search was as fast with 64 MiB as with 128 MiB; with 32 MiB it was about 2.6× slower in Chrome, WebKit and Safari and 11× in Firefox.
- **With 20,000 such vectors**, 64 MiB made exact search about 4× slower than 128 MiB in Chrome and WebKit, and roughly 10–25× in Firefox. In these two tests, a cache of about 2.2 times the raw vector size (count × dimensions × 4 bytes) was enough, and one of about 1.1 times was not. HNSW and hybrid search usually slowed down less, but still by up to about 3× in some runs with 32 or 64 MiB.
- **Much larger databases** read big scans from storage more often. On a 2 GB database, an exact vector search over 100,000 768-dimension vectors took about 0.4 s with 128 MiB and 0.1 s with 1 GiB. If you search such databases exactly and the device has the memory, raise `storage_cache_bytes`. HNSW search reads far fewer vectors per query; it was not measured at that size.
- **Memory.** The cache is a ceiling that fills as pages are read. A backup reads the whole database, so with a 1 GiB ceiling it can add up to 1 GiB of memory inside the browser's 4 GiB WebAssembly address space. With 128 MiB it adds about 128 MiB.

On Node.js and React Native, the default stays the engine's 1 GiB ceiling.

## Installation

```bash
pnpm add taladb @taladb/web
```

## Vite setup

Add two things to `vite.config.ts`:

1. Exclude `taladb` and `@taladb/web` from dependency pre-bundling
2. Set the COOP/COEP headers required for the OPFS Worker context

```ts
// vite.config.ts
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

export default defineConfig({
  plugins: [react()],
  optimizeDeps: {
    exclude: ['taladb', '@taladb/web'],
  },
  server: {
    headers: {
      'Cross-Origin-Opener-Policy': 'same-origin',
      'Cross-Origin-Embedder-Policy': 'credentialless',
    },
  },
})
```

## Next.js setup

Turbopack — the default for `next dev` and `next build` since Next 16 — needs no
configuration at all from **0.11.1** onward. Install, mount the provider on the
client, and you are done. The rest of this section is the things that are easy
to get wrong, in the order they bite.

### The provider is client-only, and so is everything under it

`TalaDBProvider` opens the database in an effect, and effects do not run on the
server. It renders its `fallback` during SSR, which means **nothing beneath it
appears in the server-rendered HTML**, and there is no `dehydrate` /
`HydrationBoundary` equivalent to prefetch through.

So do not wrap `app/layout.tsx`, and do not wrap a page whose content has to be
indexed. Mount it around the smallest subtree that reads from TalaDB:

```tsx
// app/providers/taladb.tsx
'use client'

import { TalaDBProvider } from '@taladb/react'

export function LocalData({ children }: { children: React.ReactNode }) {
  return (
    <TalaDBProvider name="myapp.db" collections={{ books: {} }} fallback={null}>
      {children}
    </TalaDBProvider>
  )
}
```

To keep a page server-rendered *and* leave a local copy behind, render the
server's data as HTML and hydrate it into TalaDB from a client component that
renders `null`. The page stays indexable; the collection ends up warm.

### Content-Security-Policy

The engine is WebAssembly running inside a Worker, so a CSP needs both of these
or the database never opens:

```
script-src 'self' 'wasm-unsafe-eval';
worker-src 'self' blob:;
```

### Webpack, if you opt out of Turbopack

`next dev --webpack` / `next build --webpack` needs help that Turbopack does not.
Webpack only follows the inline `new Worker(new URL(…, import.meta.url))` form,
and the browser build spawns its worker from a variable — so it copies the worker
out verbatim without ever bundling the worker's own
`import('../pkg/taladb_web.js')`. At runtime that relative URL resolves to
`/_next/static/pkg/taladb_web.js`, which nothing has emitted. The symptom is a
white screen on a cold start.

Emit both files there:

```ts
// next.config.ts
webpack(config, { isServer }) {
  if (isServer) return config

  config.experiments = { ...config.experiments, asyncWebAssembly: true }
  config.module.rules.push({
    test: /\.wasm$/,
    type: 'asset/resource',
    generator: { filename: 'static/wasm/[name][ext]' },
  })

  const path = require('path')
  const fs = require('fs')
  const pkgDir = path.dirname(require.resolve('@taladb/web/pkg/taladb_web.js'))

  config.plugins.push({
    apply(compiler) {
      const { Compilation, sources } = compiler.webpack
      compiler.hooks.thisCompilation.tap('EmitTaladbPkg', (compilation) => {
        compilation.hooks.processAssets.tap(
          { name: 'EmitTaladbPkg', stage: Compilation.PROCESS_ASSETS_STAGE_ADDITIONAL },
          () => {
            for (const file of ['taladb_web.js', 'taladb_web_bg.wasm']) {
              if (compilation.getAsset(`static/pkg/${file}`)) continue
              compilation.emitAsset(
                `static/pkg/${file}`,
                new sources.RawSource(fs.readFileSync(path.join(pkgDir, file))),
              )
            }
          },
        )
      })
    },
  })

  return config
}
```

### `transpilePackages`

Not required, but harmless and occasionally useful if another tool in your chain
chokes on the published ESM:

```ts
transpilePackages: ['taladb', '@taladb/web', '@taladb/react']
```

### Weight

The engine is roughly **570 kB gzipped** of WebAssembly, fetched when the
database first opens. That is a real cost on a landing page, and a JS-only
bundle budget will not see it. On a page where TalaDB is not needed for the
first paint, mount the provider after the page is interactive:

```tsx
const [ready, setReady] = useState(false)
useEffect(() => {
  const id = requestIdleCallback(() => setReady(true), { timeout: 5000 })
  return () => cancelIdleCallback(id)
}, [])
if (!ready) return null
```

### React StrictMode

Safe from **0.11.1**. Handles are shared and reference-counted per database
name, so StrictMode's double-mount opens one instance rather than two. On
0.11.0 and earlier it opened two, the second lost the OPFS lock, fell back to an
IndexedDB snapshot, and silently dropped its writes — if you are pinned there,
set `reactStrictMode: false`.

### Linking a local checkout

Two settings, and Next requires them to agree — it warns and then silently
prefers `outputFileTracingRoot`, so changing only one looks applied but is not:

```ts
outputFileTracingRoot: path.join(__dirname, '../..'),
turbopack: { root: path.join(__dirname, '../..') },
```

Both must be an ancestor of the linked checkout, or Turbopack reports
`Can't resolve 'taladb'`. Note also that `link:` brings the checkout's own
`node_modules` along — a second copy of `@types/react` there will clash with
yours. A `pnpm pack` tarball installed by `file:` avoids both problems.

## Quick start

```ts
import { openDB } from 'taladb'

const db = await openDB('myapp.db')
const users = db.collection('users')

await users.insert({ name: 'Alice', age: 30 })
const all = await users.find()
```

`openDB` detects the browser automatically, opens a persistent OPFS database
named `myapp.db`, and returns a collection API identical to Node.js and React
Native.

## Defining your schema

TalaDB is schemaless, but TypeScript generics let you describe the shape of each
collection:

```ts
interface User {
  _id?: string
  name: string
  email: string
  age: number
  role: 'user' | 'admin'
  createdAt: number
}
```

## Basic CRUD

```ts
const users = db.collection<User>('users')

// Create indexes at startup — idempotent, safe to call on every open
await users.createIndex('email')
await users.createIndex('age')

// Insert — returns the generated ULID string
const id = await users.insert({
  name: 'Alice',
  email: 'alice@example.com',
  age: 30,
  role: 'user',
  createdAt: Date.now(),
})

// Insert many
await users.insertMany([
  { name: 'Bob',   email: 'bob@example.com',   age: 25, role: 'user',  createdAt: Date.now() },
  { name: 'Carol', email: 'carol@example.com', age: 35, role: 'admin', createdAt: Date.now() },
])

// Find all
const everyone = await users.find()

// Find with filter — uses index automatically
const adults = await users.find({ age: { $gte: 18 } })

// Find one
const alice = await users.findOne({ email: 'alice@example.com' })

// Count
const adminCount = await users.count({ role: 'admin' })

// Update
await users.updateOne({ email: 'alice@example.com' }, { $set: { age: 31 } })
await users.updateMany({ role: 'user' }, { $set: { verified: true } })

// Delete
await users.deleteOne({ email: 'alice@example.com' })
await users.deleteMany({ role: 'banned' })
```

## Queries

```ts
// Range
const thirties = await users.find({ age: { $gte: 30, $lte: 39 } })

// OR — uses IndexOr plan when both fields are indexed
const staff = await users.find({
  $or: [{ role: 'admin' }, { role: 'moderator' }],
})

// Membership test
const team = await users.find({ role: { $in: ['admin', 'moderator', 'editor'] } })

// Compound AND
const activeAdults = await users.find({
  $and: [{ age: { $gte: 18 } }, { role: { $ne: 'banned' } }],
})
```

## Full-text & hybrid search

Create an FTS index on a string field, then rank by relevance with `searchText`
(BM25), gate booleanly with `$contains`, or combine keyword + vector ranking
with `hybridSearch`:

```ts
const posts = db.collection<Post>('posts')

// Create once at startup — idempotent
await posts.createFtsIndex('body')

// Ranked keyword search (best matches first)
const hits = await posts.searchText('body', 'embedded rust database', 5)

// Boolean filter (every token must appear)
const all = await posts.find({ body: { $contains: 'taladb' } })
```

Pair an FTS index with a vector index and use
[`hybridSearch`](/api/search#hybrid-search) for RAG retrieval that runs entirely
in the browser. See the [Search reference](/api/search).

## Inspecting indexes

```ts
const { btree, fts, vector } = await users.listIndexes()
// btree: ['email', 'age']
// fts:   []
// vector: []
```

## Live queries in React

`subscribe` fires the callback immediately with the current results, then again
after any write that could affect the result set. Call the returned function to
unsubscribe.

```tsx
import { useEffect, useState } from 'react'
import { openDB, type Collection, type Document } from 'taladb'

function useLiveQuery<T extends Document>(col: Collection<T>, filter = {}) {
  const [docs, setDocs] = useState<T[]>([])

  useEffect(() => {
    const unsub = col.subscribe(filter, setDocs)
    return unsub
  }, [])

  return docs
}

// Usage
const admins = useLiveQuery(db.collection<User>('users'), { role: 'admin' })
```

## Vector search

Store and search embeddings from an on-device model — no cloud API, no data
leaving the browser.

```ts
import { pipeline } from '@huggingface/transformers'

// Model is downloaded and cached on first use (~25 MB for MiniLM)
const embedder = await pipeline('feature-extraction', 'Xenova/all-MiniLM-L6-v2')

async function embed(text: string): Promise<number[]> {
  const out = await embedder(text, { pooling: 'mean', normalize: true })
  return Array.from(out.data) as number[]
}
```

```ts
interface Article {
  _id?: string
  title: string
  body: string
  category: string
  embedding: number[]
}

const articles = db.collection<Article>('articles')

// Create once at startup — idempotent
await articles.createVectorIndex('embedding', { dimensions: 384 })

// Insert with embedding
await articles.insert({
  title: 'Getting started',
  body: '...',
  category: 'guide',
  embedding: await embed('Getting started'),
})

// Semantic search
const queryVec = await embed('how do I begin')
const results = await articles.findNearest('embedding', queryVec, 5)

results.forEach(({ document, score }) => {
  console.log(`${score.toFixed(3)}  ${document.title}`)
})

// Filtered vector search: filter first, then rank — one call, no extra round-trips
const filtered = await articles.findNearest('embedding', queryVec, 5, {
  category: 'guide',
})
```

### Similarity metrics

| Metric | Best for | Score range |
|---|---|---|
| `cosine` (default) | Text embeddings, normalised vectors | [-1, 1] |
| `dot` | Embeddings where magnitude matters | Unbounded |
| `euclidean` | Spatial / coordinate data | (0, 1] |

## Multi-tab behaviour

TalaDB uses the [Web Locks API](https://developer.mozilla.org/en-US/docs/Web/API/Web_Locks_API)
to coordinate database access across tabs sharing the same origin.

One DedicatedWorker owns the database under an exclusive Web Lock. Other tabs
send **all reads and writes**, index changes, version changes, and flushes to
that worker over BroadcastChannel. They keep no in-memory database replica.
An awaited operation returns the owner's result, including duplicate-ID and
persistence errors. Reads issued after an awaited write see that write.

When the owner closes, a waiting worker acquires the lock and opens committed
storage. Requests carry an owner epoch. Outstanding requests can reject with an
unknown outcome if the owner disappears after committing but before replying;
the worker does not replay them. Applications should reconcile by document ID
before retrying non-idempotent writes (see [Retrying writes safely](#retrying-writes-safely)).

Tabs may open at the same time, for example when the browser restores a
session. A tab that starts while the owner is still opening waits for it and
joins once it is ready. If a surviving tab fails to take over (for example its
Wasm file cannot be loaded after a deploy), its calls fail at once with the
cause and `request was not executed`. The tab retries the takeover a few times
with increasing delays, and becomes a client again when another tab becomes
the owner.

If an OPFS write or flush fails (for example `QuotaExceededError`), the
operation rejects with the storage error and `outcome is unknown`. The owner
then reopens the file under the lock it already holds, at the last durable
state, and later operations work again. The failed operation is not retried.
Writes acknowledged under `flush_every_write: false` but not yet flushed can be
lost at that point, as on a crash. If the file cannot be reopened, every call
reports the failure and `storageInfo().storageError` shows it; the owner never
creates an empty database in its place.

OPFS writes update the file directly; they do not export the database to IDB.
When OPFS APIs are absent, the single owner uses a **32 MiB limited snapshot
backend in IndexedDB**. Default durability acknowledges writes only after the
IDB transaction completes. With `flush_every_write: false`, writes are eventual;
`await db.flush()` is the durability barrier. Quota, read, and flush errors are
reported. An OPFS permission or file-open failure rejects opening the database
rather than selecting a different store.

Failure outcomes are reported as one of three kinds:

- **Not executed** — `request was not executed` (for example, a request issued
  while this tab is taking over ownership). Safe to retry.
- **Unknown** — `outcome is unknown`: the owner disappeared before replying, an
  OPFS write or flush failed, or a default-durability IndexedDB write was
  applied in memory but its snapshot failed. In the IndexedDB case a later
  successful `flush()` persists such a write and reopening discards it; until
  then further operations are rejected. Reconcile by document ID before
  retrying.
- **Eventual** — with `flush_every_write: false` a write is acknowledged before
  it is durable. A failed background snapshot appears in
  `storageInfo().storageError` and is thrown by `flush()`. On OPFS, batched
  writes are made durable only by `flush()` or `close()`; writes not yet
  flushed can be lost if the tab or worker ends first.

Web Locks are required for persistent browser access. Additional tabs require
BroadcastChannel and identical database configurations (the same settings; key
order does not matter). Encrypted databases
remain single-tab. Database names must be nonempty and cannot contain `/`, `\`,
or `:`. Close all tabs using an older worker before upgrading: the old snapshot
protocol is not compatible with owner RPC.

### Ownership and storage status

```ts
const status = await db.storageInfo?.()
// { storage: 'opfs' | 'indexeddb', durableWrites, maxSnapshotBytes,
//   storageError, hnsw: true, owner }
const ownsStorage = await db.isPrimary?.()
```

`isPrimary()` reports which tab currently owns storage; every tab receives
authoritative query results. Ownership may change immediately after this check,
so it is not an application-level lock for an outbox drainer or a scheduled job.
Use a separate Web Lock for exclusive application work. Database migrations
provided to `openDB` already use a separate lock to serialize migration runners.

### Retrying writes safely

TalaDB never retries a write by itself, because a write whose outcome is
unknown may already have committed. Retrying it blindly can apply it twice:

- An `insert` without an `_id` gets a new generated ID each time, so a retry
  after an unknown outcome can store the same document twice.
- An update such as `$inc` adds again on every retry.

To make a retry safe, give documents a stable `_id` chosen by the application,
for example an ID created once with the data and kept with it. Retrying such an
insert either succeeds or fails with a duplicate-ID error, which tells you the
first attempt committed. For updates, read the document first and decide
whether the change is already there. Only `request was not executed` errors are
safe to retry as they are.

## Storage persistence and eviction

OPFS and IndexedDB are browser-managed storage. TalaDB writes there durably,
but the browser decides how long the data stays:

- **Crash recovery is not eviction protection.** A closed tab, a crashed
  worker or a power loss leaves the database at its last durable write; the
  next open recovers it. Eviction is different: the browser deletes the
  origin's whole storage, and the database is gone, with nothing to recover.
- **Browsers evict best-effort storage.** Under storage pressure the browser
  may delete an origin's data without notice. Safari also deletes
  script-written storage after seven days of browser use without the user
  interacting with the site.
  Users can clear site data at any time.
- **Persistent storage is a request.** `navigator.storage.persist()` asks the
  browser to exempt the origin from eviction. Browsers may refuse, or grant it
  only for installed or frequently used sites, and it does not stop the user
  from clearing data. TalaDB does not call it; call it from your page (it is
  not available in workers) and check `navigator.storage.persisted()`.
- **Keep a copy of data you cannot lose.** Sync it to a server, or export it
  (for example with `find()` per collection) to a file the user keeps. The
  browser is the only copy of any data you do not back up.

## Change webhook

Report every committed write to a backend over HTTP:

```ts
import { openDB } from 'taladb'

const db = await openDB('myapp.db', {
  webhook: {
    enabled: true,
    endpoint: 'https://api.example.com/taladb',
    headers: { Authorization: `Bearer ${myToken}` },
    exclude_fields: ['embedding'],  // omit large vector fields from payloads
  },
})

// Every write now fires an HTTP request after the commit
const users = db.collection('users')
await users.insert({ name: 'Alice', role: 'admin' })   // → POST
```

`POST` on insert, `PUT` on update, `DELETE` on delete. Requests are dispatched
after the commit with 3 retries and exponential backoff (200 / 400 / 800 ms) on
5xx and network errors. Writes are never blocked.

::: warning Tab lifetime
Delivery is **best effort**. Closing the tab can lose queued events; a lost
response can cause a retry. Retries carry a stable `event_id` and
`Idempotency-Key` so the receiver can deduplicate them.

Drain the queue at a moment you control:

```ts
window.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'hidden') void db.flushWebhook?.(2_000)
})

db.webhookStats?.()   // { pending, delivered, failed, dropped }
```

`db.close()` drains automatically.
:::

Per-op endpoint overrides are supported:

```ts
const db = await openDB('myapp.db', {
  webhook: {
    enabled: true,
    endpoint: 'https://api.example.com/events',
    insert_endpoint: 'https://api.example.com/events/insert',
    update_endpoint: 'https://api.example.com/events/update',
    delete_endpoint: 'https://api.example.com/events/delete',
  },
})
```

See the [Change Webhook reference](/api/webhook) for the full config reference,
payload shapes, and delivery semantics.

## Migrations

Run schema changes at open time — each migration runs once, in order,
atomically:

```ts
const db = await openDB('myapp.db', {
  migrations: [
    {
      version: 1,
      description: 'Add email index',
      up: async (db) => {
        await db.collection('users').createIndex('email')
      },
    },
    {
      version: 2,
      description: 'Backfill role field',
      up: async (db) => {
        const users = db.collection('users')
        for (const user of await users.find({})) {
          if (!user.role) {
            await users.updateOne({ _id: user._id }, { $set: { role: 'user' } })
          }
        }
      },
    },
  ],
})
```

## Exporting a snapshot

::: warning Not available through `openDB()`
Snapshot export lives on the raw `@taladb/web` WASM handle, not on the database
object `openDB()` returns, and the Node binding does not expose it at all. The
raw handle is an **in-memory** database (`TalaDBWasm.openInMemory()` or
`TalaDBWasm.openWithSnapshot(bytes)`); it cannot open the OPFS or IndexedDB
database that `openDB()` uses. To back up that database, read its collections
and save the documents (see [Storage persistence and eviction](#storage-persistence-and-eviction)).
:::

```ts
import init, { TalaDBWasm } from '@taladb/web'

await init()
const raw = TalaDBWasm.openInMemory()
// ... write data through raw.collection(name) ...

// Export the whole database to a Uint8Array
const bytes = raw.exportSnapshot()

// Save as a file download
const blob = new Blob([bytes], { type: 'application/octet-stream' })
const url  = URL.createObjectURL(blob)
const a    = Object.assign(document.createElement('a'), { href: url, download: 'myapp.taladb' })
a.click()
```

## Closing the database

```ts
await db.close()
```

Calling `close()` flushes any pending IDB snapshot, releases the Web Lock, and
allows another tab to acquire the OPFS file as the new primary. A backup that is
still running is cancelled first; `close()` waits up to five seconds for it.

## Current limitations

- **Vector build scheduling** — persistent HNSW indexes work in browsers and
  Web Workers without native threads. Use `rebuildVectorIndex()` for a batched,
  cancellable build so each batch yields to the browser event loop. A direct
  synchronous Wasm rebuild can still block the current thread on a large index.

- **Snapshot size** — `exportSnapshot` and the IndexedDB fallback path
  serialise the entire database to a `Uint8Array` in Wasm memory. The
  IndexedDB fallback is limited to 32 MiB. With default durability, a write
  that would make the snapshot larger is reported with an unknown outcome, and
  later operations are rejected until the database is reopened, which reloads
  the last saved snapshot. OPFS-backed storage (the
  default when OPFS is available) is not affected — it writes directly to the
  file with no in-memory copy.

- **OPFS file growth before `flush()`** — with `flush_every_write: false`,
  commits are not made durable until `flush()` or `close()`, and the storage
  engine does not reuse freed space until then, so the OPFS file can grow
  during a long burst of unflushed writes. Call `flush()` periodically.
