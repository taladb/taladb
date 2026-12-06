---
title: Encrypted backup and restore (provisional)
description: Back up a browser TalaDB database to an encrypted file, verify it, and restore it into a new database.
---

# Encrypted backup and restore (provisional)

::: warning Provisional, not yet released
Backup and restore are part of the v0.14.0 work and are not in a published release. Names and signatures may change before v0.14.0. In this release they work in **browsers with OPFS**. React Native and Node.js reject the calls with a clear error and do nothing.
:::

TalaDB backs up a database into one encrypted, authenticated file (`.tdbk`): documents with their exact ids, every index, full-text statistics, the original vector embeddings and HNSW graphs (built or in the middle of a build). A restore reproduces all of it. Nothing is re-embedded or rebuilt.

What a backup is not:

- **Not synchronization.** A backup is a snapshot of one moment. Nothing is merged, tracked or replicated.
- **Not a replacement.** A restore always creates a **new** database under a name TalaDB generates. It never writes over, merges into or switches away from an existing database, including the one the backup came from.
- **Not automatic.** TalaDB never schedules, uploads or restores anything by itself.

## End to end

The whole flow: store documents and embeddings, back up with a passphrase, keep the file, verify it, restore it into a new database, and query the restored copy. A browser test (`packages/bindings/web/e2e/phase10-backup.mjs`) runs this flow through an upload and a streamed download.

```ts
import { openDB, restoreBackup, verifyBackup } from 'taladb'

// 1. Documents and their embeddings.
const db = await openDB('notes')
const notes = db.collection('notes')
await notes.createFtsIndex('text')
await notes.createVectorIndex('embedding', { dimensions: 384 })
await notes.insertMany(myNotes.map((n) => ({ text: n.text, embedding: n.embedding })))

// 2. An encrypted backup.
const artifact = await db.backup({ passphrase })

// 3. Keep it somewhere that is not this browser: download it (or upload it,
//    see "Cloud storage" below), then remove the OPFS copy.
const url = URL.createObjectURL(artifact.file)
Object.assign(document.createElement('a'), { href: url, download: artifact.name }).click()

// 4. Later, maybe on another device: verify the file the user picked.
const file = fileInput.files[0]
const info = await verifyBackup(file, { passphrase })

// 5. Restore it into a new database (the original, if any, is untouched).
const restored = await restoreBackup(file, { passphrase })

// 6. Open it when your application is ready to switch.
const copy = await openDB(restored.name)

// 7. Documents, vectors and hybrid search answer exactly as before.
const c = copy.collection('notes')
await c.find({ text: { $regex: 'invoice' } })
await c.findNearest('embedding', queryEmbedding, 10)
await c.hybridSearch({ textField: 'text', text: 'invoice' }, { vectorField: 'embedding', vector: queryEmbedding }, 10)

await artifact.remove()
```

## Back up

```ts
import { openDB } from 'taladb'

const db = await openDB('notes')
const artifact = await db.backup({
  passphrase: userBackupPassphrase, // or { key: 32-byte Uint8Array }
  onProgress: ({ bytes }) => render(bytes),
  signal: abortController.signal,
})

// artifact.file is a File backed by the browser's private storage (OPFS):
// stream it, upload it, or offer it as a download. Then remove it.
await upload(artifact.file)
await artifact.remove()
```

- The database stays usable during the backup. Reads and writes from any tab interleave with it. The backup contains what was committed when it **started**.
- The returned artifact is complete: TalaDB returns it only after the final chunk was written and flushed. A failed or cancelled backup leaves nothing behind.
- The artifact is yours. It lives in OPFS under `.taladb-backups/` until you call `artifact.remove()`. TalaDB never deletes it, and it counts against your origin's storage quota.
- Any tab can start a backup. It runs in the tab that owns the database. If that tab closes mid-backup, the backup fails and must be started again. Nothing resumes on its own.

## Verify

```ts
import { verifyBackup } from 'taladb'

const info = await verifyBackup(file, { passphrase })
// info.backupId, info.tables, info.entries, info.manifest.createdAt …
```

Verification reads the whole file. It authenticates every chunk with the key, checks that nothing is missing or extra and that the structure is valid, and writes nothing. It does **not** prove that every document is meaningful: a file made with your key by buggy or hostile code can still hold bad data. Restore keeps the engine's own checks, which fail safely.

`inspectBackup(file)` reads only the header (format, key kind, backup id). It is **not authenticated**: anyone can write any header.

## Restore

```ts
import { openDB, restoreBackup } from 'taladb'

const restored = await restoreBackup(file, {
  passphrase,                                  // the backup's key
  destination: { passphrase: newDbPassphrase }, // optional: encrypt the new database
})
// Your application decides when to switch:
const copy = await openDB(restored.name, { passphrase: newDbPassphrase })
```

- `restored.name` is new (`restored-` followed by 26 random characters). Store it if you want to open the database again later.
- The source can be a `Blob`, a `File` or a `ReadableStream` (for example a download). It is streamed, never loaded whole.
- **Encryption at rest is independent of the backup key.** `destination.passphrase` encrypts the new database with a fresh salt. If the backup came from an encrypted database, restoring it without encryption is refused unless you pass `allowPlaintextDestination: true`.
- A failed, cancelled or interrupted restore never produces an openable database. If the tab closes mid-restore, the partial data stays in OPFS under `.taladb-restore/` (see [Recovery](#recovery)).

## Keys and recovery

- **A lost passphrase or key cannot be recovered.** Nobody, TalaDB included, can decrypt the backup without it. Keep the key where the user can find it again (a password manager, a platform keystore through your backend), not only in the browser that made the backup.
- A passphrase is stretched with PBKDF2-SHA256 at 600,000 iterations. Prefer long passphrases. A raw 32-byte key (`{ key }`) skips the stretching.
- `verifyBackup` and `restoreBackup` refuse a file that asks for more than 2,000,000 iterations, and you can lower that with `maxIterations`.

## Cloud storage

Use [`taladb/backup`](./backup-transport.md) to upload and download artifacts through presigned URLs that your backend issues. Your application owns the credentials and the bucket.

```ts
const key = createBackupObjectKey({ prefix: `users/${userId}/`, backupId: artifact.backupId })
await transport.upload(key, artifact.file, { sha256 })
const { body } = await transport.download(key)
await restoreBackup(body, { passphrase })
```

Tested providers: a local HTTP server and MinIO only. Amazon S3, Cloudflare R2 and other providers are not yet tested by TalaDB.

## Browser storage limits

- Backups, restores and databases share the origin's OPFS quota. A backup needs room for the artifact; a restore needs room for a second database. When the quota runs out, the operation fails and leaves nothing published.
- Browsers may **evict** an origin's storage under pressure unless it is persistent (`navigator.storage.persist()`). A backup kept only in OPFS is not a safe backup: upload it or download it.
- MEASURED-LATER: Firefox memory guidance for large downloads and restores (RB-M3-08).

## Storage cache

`storage_cache_bytes` sets the storage engine's page cache for one database, fixed when it opens:

```ts
await openDB('notes', { config: { storage_cache_bytes: 64 * 1024 * 1024 } })
```

MEASURED-LATER: the browser default and its trade-off, from the M4-A cache measurements.

## Recovery

These cases need a manual step, because TalaDB never deletes files by name pattern or age:

- **`.taladb-restore/`** in OPFS holds only interrupted restores. When no restore is running in any tab of your origin, you can remove the whole directory.
- **A `taladb_restored-….redb` your app never recorded** comes from a restore that was interrupted after its database was published. Open it with `openDB('restored-…')`, or remove it **together with** its `.salt` file. An encrypted one whose `.salt` is missing cannot be opened; its salt may still be in `.taladb-restore/`.
- **`.taladb-backups/*.tdbk.partial`** is a backup whose tab closed mid-way. It is incomplete; remove it.
- Never pair a salt file with a database file merely because their names match.
