import path from 'node:path'
import { defineConfig } from 'tsup'

export default defineConfig([
  // -------------------------------------------------------------------------
  // `taladb/backup` — the backup transport (v0.14.0, provisional). One neutral
  // build for every runtime: it imports nothing, so it can never pull in the
  // engine, js-yaml or a Node built-in. `pnpm pack` checks rely on that; keep
  // it import-free.
  // -------------------------------------------------------------------------
  {
    entry: { backup: 'src/backup/index.ts' },
    format: ['esm', 'cjs'],
    dts: true,
    outDir: 'dist',
    platform: 'neutral',
    target: 'es2020',
  },
  // `taladb/backup/node` — Node only: a node:http fetch for large uploads
  // (Node's built-in fetch retains streamed request bodies). Never imported by
  // `taladb/backup` itself, so browser and React Native bundles never see it.
  {
    entry: { 'backup-node': 'src/backup/node.ts' },
    format: ['esm', 'cjs'],
    dts: true,
    outDir: 'dist',
    platform: 'node',
    target: 'node18',
  },

  // -------------------------------------------------------------------------
  // Node.js build — CJS + ESM with full config loader (js-yaml included)
  // -------------------------------------------------------------------------
  {
    entry: ['src/index.ts'],
    format: ['esm', 'cjs'],
    dts: true,
    outDir: 'dist',
    external: ['@taladb/web', '@taladb/node', '@taladb/react-native'],
    esbuildOptions(options, context) {
      if (context.format === 'cjs') {
        // import.meta.url is only used in browser code paths — safe to silence.
        options.logOverride = { 'empty-import-meta': 'silent' }
      }
    },
  },

  // -------------------------------------------------------------------------
  // Browser build — ESM only, js-yaml and Node.js fs/path imports eliminated
  //
  // An esbuild plugin redirects `./config` imports to `./config.browser.ts`,
  // a stub with a no-op loadConfig and no dynamic imports. This keeps js-yaml
  // and node:* specifiers out of the browser bundle entirely.
  // Bundlers (Vite, webpack) use this file via the `browser` export condition.
  // -------------------------------------------------------------------------
  {
    entry: { 'index.browser': 'src/index.ts' },
    format: ['esm'],
    outDir: 'dist',
    external: ['@taladb/web', '@taladb/react-native'],
    // @taladb/node is stubbed inline (see plugin below) so webpack never sees
    // the specifier. noExternal overrides tsup's automatic externalization.
    noExternal: ['@taladb/node'],
    esbuildPlugins: [
      {
        name: 'browser-config-stub',
        setup(build) {
          // Redirect any import of the config module to the browser stub.
          const stub = path.resolve(__dirname, 'src/config.browser.ts')
          build.onResolve({ filter: /\/config(\.ts)?$/ }, (args) => {
            if (args.importer.includes('index.ts') || args.importer.includes('index.browser.ts')) {
              return { path: stub }
            }
          })

          // Stub @taladb/node so web bundlers never see the specifier.
          // createNodeDB (which uses it) is dead code in the browser —
          // detectPlatform() → 'browser' — but webpack resolves every
          // import() specifier statically, even unreachable ones, and would
          // otherwise chase the native .node binary (or fail to resolve the
          // package in apps that rightly don't install it). Same treatment as
          // the React Native build below.
          const nodeStub = path.resolve(__dirname, 'src/stubs/node.ts')
          build.onResolve({ filter: /^@taladb\/node$/ }, () => ({ path: nodeStub }))
        },
      },
    ],
  },

  // -------------------------------------------------------------------------
  // React Native build — ESM only, Metro bundler uses this via the
  // `react-native` export condition. All platform adapters are external so
  // Metro never tries to bundle @taladb/web or @taladb/node.
  //
  // `import.meta.url` appears in createBrowserDB / createInMemoryBrowserDB
  // which are dead code on React Native (detectPlatform() never returns
  // 'browser' there). We replace it at build time so Metro/Hermes never
  // sees the unsupported import.meta syntax.
  // -------------------------------------------------------------------------
  {
    entry: { 'index.react-native': 'src/index.react-native.ts' },
    format: ['esm'],
    outDir: 'dist',
    // @taladb/react-native is provided by the RN runtime — keep it external.
    // @taladb/node is stubbed inline (see plugin below) so Metro never sees
    // the specifier. noExternal overrides tsup's automatic peer-dep externalization.
    external: ['@taladb/react-native'],
    noExternal: ['@taladb/node'],
    esbuildOptions(options) {
      // createBrowserDB / createInMemoryBrowserDB use import.meta.url — they
      // are dead code on React Native but must not contain unsupported syntax.
      options.define = {
        ...options.define,
        'import.meta.url': '"react-native://unreachable"',
      }
    },
    esbuildPlugins: [
      {
        name: 'react-native-stubs',
        setup(build) {
          // Stub ./config → browser no-op (avoids js-yaml / node:* imports)
          const configStub = path.resolve(__dirname, 'src/config.browser.ts')
          build.onResolve({ filter: /\/config(\.ts)?$/ }, (args) => {
            if (args.importer.includes('index.react-native.ts') || args.importer.includes('index.ts')) {
              return { path: configStub }
            }
          })

          // Stub @taladb/node so Metro never sees the specifier.
          // createNodeDB (which uses it) is dead code on React Native —
          // detectPlatform() → 'react-native' — but Metro resolves every
          // import() specifier statically, even unreachable ones.
          // Using a real file path guarantees esbuild bundles the stub inline
          // regardless of tsup's automatic workspace-package externalization.
          const nodeStub = path.resolve(__dirname, 'src/stubs/node.ts')
          build.onResolve({ filter: /^@taladb\/node$/ }, () => ({ path: nodeStub }))
        },
      },
    ],
  },
])
