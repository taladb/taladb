# @taladb/web

Browser WASM bindings for TalaDB — persistent local-first storage via WASM + OPFS.

[![npm](https://img.shields.io/npm/v/@taladb/web)](https://www.npmjs.com/package/@taladb/web)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-orange.svg)](LICENSE)

> **Note:** Most users should install [`taladb`](https://www.npmjs.com/package/taladb) instead, which auto-selects this package when running in the browser.

## What it provides

- Rust core compiled to WebAssembly via `wasm-bindgen`
- Persistent storage using [OPFS](https://developer.mozilla.org/en-US/docs/Web/API/File_System_API/Origin_private_file_system) (`FileSystemSyncAccessHandle`) — runs on a DedicatedWorker so the main thread is never blocked
- In-memory fallback for environments without OPFS support
- Bundle size target: < 400 KB gzipped

## Browser support

| Browser | Storage |
|---------|---------|
| Chrome, Edge 109+ | OPFS |
| Safari 16.4+ | OPFS |
| Firefox 114+ | OPFS |
| Chrome, Edge 91–101 | IndexedDB snapshot (at most 32 MiB) |

These minimums come from the browser features TalaDB needs; not every version
was tested, and Edge was not tested at all. The [web guide](https://taladb.dev/guide/web#browser-support)
lists the tested versions.

Other versions cannot open a database: Chrome 102–107 have an earlier,
incompatible form of OPFS (108 is not supported either), and Firefox before 114 has no module workers. Older
engines lack WebAssembly SIMD, which the module needs to load.

On Android, encrypted backup and restore need Chrome 132 or later.

## Installation

```bash
pnpm add taladb @taladb/web
```

## Usage

Use through the unified [`taladb`](https://www.npmjs.com/package/taladb) package:

```ts
import { openDB } from 'taladb';

const db = await openDB('myapp.db');
const col = db.collection('notes');

await col.insert({ title: 'Hello', body: 'World' });
const notes = await col.find();
```

### Vite setup

```ts
// vite.config.ts
import { defineConfig } from 'vite';

export default defineConfig({
  optimizeDeps: {
    exclude: ['@taladb/web'],
  },
});
```

### Web Worker (OPFS)

TalaDB spawns a DedicatedWorker internally to own the OPFS file handle. No extra configuration is required — the worker script is bundled inside this package at `@taladb/web/worker/taladb.worker.js`.

## Direct usage (advanced)

If you need to use the WASM bindings directly:

```ts
import init, { TalaDBWasm } from '@taladb/web';

await init();

const db = TalaDBWasm.openInMemory();
const col = db.collection('items');
col.insert({ x: 1 });
```

## Building from source

```bash
# Install wasm-pack
cargo install wasm-pack

# Build
pnpm --filter @taladb/web build
```

## Full Documentation

**[https://taladb.dev/guide/web](https://taladb.dev/guide/web)**

## License

Apache 2.0 © [TalaDB](https://github.com/taladb)
