// Node binding: encrypted databases (v0.13.4 M2). Run with
// `node --test tests/` after `pnpm build`.
//
// - compact() on an encrypted database used to return without compacting
//   (E-03). It now reclaims space through the same native call as a plaintext
//   database, and the data, the salt and the passphrase check are unchanged.
// - A failed open changes nothing: wrong passphrase, no passphrase, and a
//   missing salt are refused, and a missing salt is never replaced (E-01/E-02).

import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const require = createRequire(import.meta.url)
const { TalaDbNode } = require('..')

// Synthetic test value, not a credential.
const PASS = 'synthetic-node-test-passphrase'

function tempDb(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'taladb-enc-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const file = path.join(dir, 'secure.db')
  return { file, salt: `${file}.taladb-salt` }
}

function seed(file) {
  const db = TalaDbNode.open(file, null, PASS)
  const c = db.collection('secret')
  for (let i = 0; i < 300; i++) c.insert({ n: i, s: `top-secret-${i}`, pad: 'x'.repeat(400) })
  c.deleteMany({ n: { $gte: 5 } })
  db.close()
}

const survivors = (db) =>
  db.collection('secret').find({}).map((d) => d.s).sort()

test('compact() reclaims space on an encrypted database and keeps its data', (t) => {
  const { file, salt } = tempDb(t)
  seed(file)
  const saltBytes = fs.readFileSync(salt)
  const size = fs.statSync(file).size

  const db = TalaDbNode.open(file, null, PASS)
  db.compact()
  db.close()

  assert.ok(fs.statSync(file).size < size, `file shrank: ${size} -> ${fs.statSync(file).size}`)
  assert.deepEqual(fs.readFileSync(salt), saltBytes, 'the salt is untouched')
  assert.ok(!fs.readFileSync(file).includes('top-secret'), 'still no plaintext on disk')
  const reopened = TalaDbNode.open(file, null, PASS)
  assert.deepEqual(survivors(reopened), ['top-secret-0', 'top-secret-1', 'top-secret-2', 'top-secret-3', 'top-secret-4'])
  reopened.close()
})

test('failed opens are refused, keep the salt, and the right passphrase still opens', (t) => {
  const { file, salt } = tempDb(t)
  seed(file)
  const saltBytes = fs.readFileSync(salt)

  assert.throws(() => TalaDbNode.open(file, null, 'synthetic-wrong-input'), (e) =>
    /wrong passphrase, or the file was not encrypted with it/.test(e.message) &&
    !e.message.includes('synthetic-wrong-input'))
  assert.throws(() => TalaDbNode.open(file, null, null), /cannot be read with the key it was opened with/)

  fs.rmSync(salt)
  assert.throws(() => TalaDbNode.open(file, null, PASS), /salt file `secure\.db\.taladb-salt` is missing/)
  assert.equal(fs.existsSync(salt), false, 'a missing salt is never replaced')

  fs.writeFileSync(salt, saltBytes)
  const db = TalaDbNode.open(file, null, PASS)
  assert.equal(survivors(db).length, 5)
  db.close()
})
