---
title: Encrypted backup and restore (provisional)
description: Back up a TalaDB database in a browser or a React Native app to an encrypted file, verify it, and restore it into a new database.
---

# Encrypted backup and restore (provisional)

::: warning Provisional, not yet released
Backup and restore are part of the v0.14.0 work and are not in a published release. Names and signatures may change before v0.14.0. They work in **browsers with OPFS** and in **React Native** (iOS and Android; see [React Native](#react-native)). Node.js rejects the calls with a clear error and does nothing.
:::

TalaDB backs up a database into one encrypted, authenticated file (`.tdbk`): documents with their exact ids, every index, full-text statistics, the original vector embeddings and HNSW graphs (built or in the middle of a build). A restore reproduces all of it. Nothing is re-embedded or rebuilt.

What a backup is not:

- **Not synchronization.** A backup is a snapshot of one moment. Nothing is merged, tracked or replicated.
- **Not a replacement.** A restore always creates a **new** database under a name TalaDB generates. It never chooses or reuses an existing database's name, never merges into a database, and never switches your application to the new one. The database the backup came from is untouched.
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

- The database stays usable during the backup. Reads and writes from any tab interleave with it, one bounded step at a time (`stepBytes`, default 1 MiB). A step is bounded in bytes, not time. Measured on a desktop, a 1 MiB step took up to about 300 ms, and a single large record makes its step at least that record's size. The backup contains what was committed when it **started**.
- A **passphrase** is stretched (PBKDF2, 600,000 iterations) in the worker that owns the database. For that moment (0.5–1.3 s measured on a desktop; longer on slow devices), every tab's database requests wait. A raw `key` avoids it.
- `db.compact()` fails while a backup holds its snapshot.
- The returned artifact is complete: TalaDB returns it only after the final chunk was written and flushed. A backup that fails or is cancelled removes its own partial file. One interrupted by a crash or a closed tab can leave a `.tdbk.partial` file (see [Recovery](#recovery)); it is never returned as an artifact.
- The artifact is yours. It lives in OPFS under `.taladb-backups/` until you call `artifact.remove()`. TalaDB never deletes it, and it counts against your origin's storage quota.
- Any tab can start a backup. It runs in the tab that owns the database. If that tab closes mid-backup, the backup fails and must be started again. Nothing resumes on its own.
- When a tab that does not own the database starts a backup, its key travels to the owner over a `BroadcastChannel`, which any script in your origin can listen to. Your origin is the trust boundary here, as it is for the database itself.

## Verify

```ts
import { verifyBackup } from 'taladb'

const info = await verifyBackup(file, { passphrase })
// info.backupId, info.tables, info.entries, info.manifest.createdAt …
```

Verification reads the whole file. It authenticates every chunk with the key, checks that nothing is missing or extra and that the structure is valid, and writes nothing. It does **not** prove that every document is meaningful: a file made with your key by buggy or hostile code can still hold bad data. Restore keeps the engine's own checks, which fail safely.

`inspectBackup(file)` reads only the header (format, key kind, backup id). It is **not authenticated**: anyone can write any header. Given a stream, it consumes it.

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
- A failed or cancelled restore publishes nothing. The data is staged in a private directory (`.taladb-restore/`) and is given its new name, with one `move()`, only once it is complete and flushed. A crash before that move leaves only staging files; a crash just after it can leave a complete database whose name was never returned (see [Recovery](#recovery)). Browsers do not specify whether a `move()` across directories is atomic if the browser is killed during it; see [How the new name is published](#how-the-new-name-is-published) for what TalaDB has tested.

### How the new name is published

OPFS has no "create only if absent" operation, and its `move()` replaces an existing file in every browser. TalaDB therefore publishes under a name it generated from 128 random bits. It holds the same Web Lock that every TalaDB worker since v0.11.0 takes before opening that name, and checks that the name is free both before staging and immediately before publishing. Under that cooperative scheme, nothing can take the name in between. The guarantee does not extend to code that ignores TalaDB's lock: an older TalaDB bundle, or unrelated code in your origin. Such code could, in principle, create a file under the not-yet-disclosed random name in the moment between the last check and the move. TalaDB does not claim file-system-level exclusive creation.

What happens if the browser itself is killed mid-restore was tested by terminating the browser process at each step (before the database move, during it, between the database and salt moves, and after publication) in Chrome and in the Playwright builds of Chromium, Firefox and WebKit. A partial database never appeared under a published name, an encrypted database whose salt had not been published was refused rather than opened, and other databases were untouched. In every engine `move()` behaved as a rename: it took a few milliseconds whatever the file size and kept the same file. This is test evidence, not a guarantee: browsers do not specify that `move()` survives a crash atomically, and power loss was not tested.

## React Native

On iOS and Android the same functions work on **files in the app's private storage**. The native engine reads and writes every byte on its own background threads; only paths, options and small results cross the JavaScript bridge. Nothing is loaded into JavaScript memory and nothing is base64-encoded.

```ts
import { TalaDBModule } from '@taladb/react-native'
import { openDB, restoreBackup, verifyBackup, removeBackupFile } from 'taladb'

await TalaDBModule.initialize('notes.db')   // also installs the backup entry
const db = await openDB('notes.db')

// A backup is a file, not a Blob.
const artifact = await db.backup({ passphrase, onProgress: (p) => render(p.bytes) })
// artifact.kind === 'native-file'; artifact.path, artifact.size, artifact.backupId

// Upload it with a native file upload (see "Cloud storage on React Native"),
// then delete the local copy.
await artifact.remove()

// Later, perhaps on a new device, before any database is open:
await TalaDBModule.installBackupTools()
const file = { path: downloadedPath }            // a .tdbk your app downloaded
await verifyBackup(file, { passphrase })
const restored = await restoreBackup(file, { passphrase, destination: { passphrase: dbPassphrase } })
await removeBackupFile(file)   // only a TDBK file (or an incomplete one) is ever removed

// Open it when your app decides to switch.
await TalaDBModule.initialize(restored.name, JSON.stringify({ passphrase: dbPassphrase }))
```

- **Where files live.** Backups are written to `.taladb-backups/` next to your databases: iOS `Application Support/.taladb-backups` (excluded from iCloud and device backup, protected until first unlock), Android `noBackupFilesDir/.taladb-backups` (app-internal storage). `directory` chooses another app-private directory. Shared storage and document-provider URIs are not supported: copy a file into app storage first.
- **A native path is not a fetch body.** `artifact.path` is a file path. React Native's `fetch` cannot stream a file, and reading it into JavaScript would hold it all in memory. Upload with a native file upload instead.
- **Off the UI and JavaScript threads.** Key derivation, encryption, file I/O and the restore run on a native job thread. The JavaScript thread only polls progress.
- **The database stays usable** during a backup, which contains what was committed when it started. Closing the database (or reloading the app) ends a running backup; its partial file is removed.
- **Restore creates a new database** named `restored-` plus 26 random characters, in the database directory, through a staging file that receives its final name in one step the operating system refuses if the name exists: a hard link on iOS, and on Android (which forbids apps to create hard links) `renameat2` with `RENAME_NOREPLACE`. Nothing is ever replaced.
- **Device backup.** On iOS a restored database and its salt are excluded from iCloud and device backup from the moment their staging files are created, before any data is written, like every database `initialize` opens. If the exclusion cannot be set, the restore fails and removes its staging files. On Android, databases live in `noBackupFilesDir`, which is never backed up.
- **Android 11 (API 30) or later** is required for backup and restore: older releases do not let apps use that no-replace rename safely, so TalaDB refuses there, before deriving a key or creating any file, rather than risk replacing a file. Verify and inspect work on every supported release, and the rest of TalaDB still supports API 24.
- **Interruptions.** A reload cancels a running restore and removes its staging files. If the app is killed while the restore is still loading, only its staging file `restored-….restoring-…` remains and no database is published. If it is killed during publication, after the database got its name but before its salt did, an encrypted `restored-…` exists without its salt (it cannot be opened, and nothing is created for it), and the salt remains under its staging name `restored-….restoring-….taladb-salt`. If it is killed after publication, a complete `restored-…` exists whose name the app was never given. See [Recovery](#recovery).
- **Background jobs share the job limit.** A backup, verify or restore occupies one of the native background job slots that `callAsync` queries also use (4 to 16, by core count) for as long as it runs. On a device with few cores, several long jobs at once can make other background queries fail with "too many background jobs in flight" until one ends.
- **Keys.** A raw `key` crosses the bridge as a hex string. JavaScript strings cannot be erased, so keep keys in the platform keystore and hand them over only for the call. TalaDB wipes its own native copies after use.
- **Background.** TalaDB does not schedule work in the background or keep a job alive when the system suspends your app. A backup or restore interrupted that way fails or must be started again; nothing resumes on its own.

### Cloud storage on React Native

`taladb/backup` defines the `BackupTransport` contract; its reference presigned transport streams `Blob`s and web streams, which React Native's networking cannot do for files. On React Native, implement the contract with a native file upload in your app: a short module that uploads a file to a presigned URL with `If-None-Match: *` (NSURLSession `uploadTask(fromFile:)` on iOS, OkHttp `File.asRequestBody()` on Android) and downloads to a file, refusing redirects. Map a 412 to `already-exists`, and a connection that fails after the request was sent to `outcome-unknown`: the object may or may not be stored. TalaDB adds no networking dependency; never import `taladb/backup/node` in a React Native app.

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
- **Large files.** A restore streams the file. In the browsers measured, the restore engine itself used about 40 MB for a 1.2 GB backup; the browser's own memory use can still grow (see Firefox below), so this is a measurement, not a constant-memory guarantee. Restores are slow: a 1.2 GB backup took 5–12 minutes in desktop browsers, so show progress (`onProgress`).
- **Firefox and large downloads.** In Firefox, downloading a large file raises the browser's memory use by up to roughly the file's size while the download runs, whichever way you consume it. TalaDB does not claim constant-memory restores in Firefox. The measured lowest-memory approach is to download in a worker into an OPFS file, then restore from that file. On memory-constrained devices, keep backups to a few hundred MB. Chromium-based browsers stayed bounded in the same test.

## Storage cache

`storage_cache_bytes` sets the storage engine's page cache for one database, fixed when it opens:

```ts
await openDB('notes', { config: { storage_cache_bytes: 64 * 1024 * 1024 } })
```

In the browser it defaults to **128 MiB** (see [Storage cache](./web.md#storage-cache)). That bounds the memory a backup adds to about 128 MiB, where the engine's own 1 GiB ceiling could add up to 1 GiB on a large database.

## Recovery

These cases need a manual step, because TalaDB never deletes files by name pattern or age:

- **`.taladb-restore/`** in OPFS holds only interrupted restores. When no restore is running in any tab of your origin, you can remove the whole directory.
- **A `taladb_restored-….redb` your app never recorded** comes from a restore that was interrupted after its database was published. Open it with `openDB('restored-…')`, or remove it **together with** its `.salt` file. An encrypted one whose `.salt` is missing cannot be opened; its salt may still be in `.taladb-restore/`.
- **`.taladb-backups/*.tdbk.partial`** is a backup whose tab closed mid-way (or, on React Native, whose app was killed). It is incomplete; remove it (`removeBackupFile` on React Native).
- **React Native: `restored-….restoring-…` files** in the database directory are staging files of interrupted restores. When no restore is running, remove them.
- **React Native: a `restored-…` database your app never recorded** comes from a restore interrupted after publication. Open it with `TalaDBModule.initialize('restored-…')`, or delete it **together with** its `.taladb-salt` file. An encrypted one whose `restored-….taladb-salt` is missing cannot be opened: its salt is the staging file `restored-….restoring-….taladb-salt`; give it the name `restored-….taladb-salt` to complete the restore, or delete both. On iOS, a restore that published the database but could not confirm its exclusion from device backup fails with the path of that database: open it (which applies the policy) or delete it.
- **A `.taladb-backups/*.tdbk` your app never received** is a complete backup whose result was lost (for example, the owning tab closed just as it finished). Verify it like any artifact, or remove it.
- Never pair a salt file with a database file merely because their names match.
