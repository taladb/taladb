#!/usr/bin/env node
// Smoke test for an *installed* @taladb/node package.
//
// Run it from a clean consumer project outside the repository, after
// `npm install /path/to/taladb-node-<version>.tgz`:
//
//   cp scripts/node-package-smoke.mjs "$CONSUMER/" && cd "$CONSUMER" && node node-package-smoke.mjs
//
// It fails unless `@taladb/node` resolves inside the consumer's node_modules
// and the native binary it loads is the one this platform needs, from that
// package. A `.node` file left in the repository cannot make it pass, which is
// how a missing platform binary (v0.13.4 M4, X-01) went unnoticed.
//
// Exercises: load, CRUD, indexed query, close and reopen, eventual durability
// with flush, an encrypted database (reopen, wrong passphrase refused), and
// (v0.14.0) an encrypted backup through to a restored database.

import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

// The napi-rs file suffix for each platform @taladb/node publishes.
const SUFFIX = {
  'darwin-arm64': 'darwin-arm64',
  'darwin-x64': 'darwin-x64',
  'linux-x64': 'linux-x64-gnu',
  'linux-arm64': 'linux-arm64-gnu',
  'win32-x64': 'win32-x64-msvc',
}

const consumer = fs.realpathSync(process.cwd())
const require = createRequire(path.join(consumer, 'noop.js'))
const key = `${process.platform}-${process.arch}`
const suffix = SUFFIX[key]
assert.ok(suffix, `@taladb/node does not publish ${key}`)

const entry = fs.realpathSync(require.resolve('@taladb/node'))
const pkgDir = path.dirname(entry)
const expectedPkgDir = fs.realpathSync(path.join(consumer, 'node_modules', '@taladb', 'node'))
assert.equal(pkgDir, expectedPkgDir, `@taladb/node must resolve inside the consumer project, got ${entry}`)
const pkg = JSON.parse(fs.readFileSync(path.join(pkgDir, 'package.json'), 'utf8'))
const binary = path.join(pkgDir, `taladb-node.${suffix}.node`)
assert.ok(fs.existsSync(binary), `the package has no ${path.basename(binary)}`)

const { TalaDbNode, startVerifyBackup, startRestoreBackup, inspectBackupFile, removeBackupFile } = require('@taladb/node')
const loaded = Object.keys(require.cache).filter((p) => p.endsWith('.node'))
assert.deepEqual(loaded.map((p) => fs.realpathSync(p)), [binary], `loaded ${loaded.join(', ')}`)

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'taladb-pkg-smoke-'))
const checks = []
const check = async (name, fn) => {
  await fn()
  checks.push(name)
}
try {
  const file = path.join(dir, 'smoke.db')
  await check('crud-and-indexed-query', () => {
    const db = TalaDbNode.open(file)
    const c = db.collection('books')
    c.createIndex('year')
    c.insertMany([
      { title: 'Noli', year: 1887 },
      { title: 'Fili', year: 1891 },
      { title: 'Ibong Adarna', year: 1600 },
    ])
    assert.equal(c.updateOne({ title: 'Fili' }, { $set: { read: true } }), true)
    assert.equal(c.deleteOne({ title: 'Ibong Adarna' }), true)
    assert.deepEqual(c.find({ year: 1891 }).map((d) => d.title), ['Fili'])
    assert.equal(c.count({ year: { $gte: 1800 } }), 2)
    db.close()
  })
  await check('close-and-reopen', () => {
    const db = TalaDbNode.open(file)
    const c = db.collection('books')
    assert.equal(c.count({}), 2)
    assert.equal(c.findOne({ title: 'Fili' }).read, true)
    db.close()
  })
  await check('eventual-durability-flush-close', () => {
    const f = path.join(dir, 'eventual.db')
    const db = TalaDbNode.open(f, JSON.stringify({ durability: { flush_every_write: false } }))
    db.collection('log').insert({ n: 1 })
    db.flush()
    db.collection('log').insert({ n: 2 })
    db.close()
    const again = TalaDbNode.open(f)
    assert.equal(again.collection('log').count({}), 2)
    again.close()
  })
  await check('encryption', () => {
    const f = path.join(dir, 'secure.db')
    // Synthetic test value, not a credential.
    const pass = 'synthetic-package-smoke-passphrase'
    const db = TalaDbNode.open(f, null, pass)
    db.collection('secret').insert({ s: 'hidden' })
    db.close()
    assert.ok(fs.existsSync(`${f}.taladb-salt`), 'an encrypted database has a salt file')
    assert.throws(() => TalaDbNode.open(f, null, 'wrong-passphrase'))
    const again = TalaDbNode.open(f, null, pass)
    assert.equal(again.collection('secret').findOne({}).s, 'hidden')
    again.close()
  })
  await check('backup-verify-restore', async () => {
    // Synthetic test values, not credentials.
    const key = Buffer.alloc(32, 7)
    const db = TalaDbNode.open(file)
    const art = await db.startBackup({ directory: dir, rawKey: key }).result
    db.close()
    assert.ok(fs.existsSync(art.path) && fs.statSync(art.path).size === art.size)
    assert.equal((await inspectBackupFile(art.path)).authenticated, false)
    assert.equal((await startVerifyBackup({ source: art.path, rawKey: key }).result).backupId, art.backupId)
    await assert.rejects(startVerifyBackup({ source: art.path, rawKey: Buffer.alloc(32, 8) }).result)
    const restored = await startRestoreBackup({ source: art.path, directory: dir, rawKey: key, destinationPassphrase: 'synthetic-restore-passphrase' }).result
    const back = TalaDbNode.open(restored.path, null, 'synthetic-restore-passphrase')
    assert.equal(back.collection('books').count({}), 2)
    back.close()
    assert.equal(await removeBackupFile(art.path), true)
  })
} finally {
  fs.rmSync(dir, { recursive: true, force: true })
}

console.log(
  JSON.stringify({
    ok: true,
    platform: key,
    node: process.version,
    package: `${pkg.name}@${pkg.version}`,
    binary: path.basename(binary),
    checks,
  }),
)
