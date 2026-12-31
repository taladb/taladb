---
title: Encrypted backup and restore
description: Back up a TalaDB database in a browser, a React Native app or Node.js to an encrypted file, verify it, and restore it into a new database.
---

# Encrypted backup and restore

::: info New in 0.14.0
Backup and restore work in **browsers with OPFS**, in **browsers without OPFS** within the IndexedDB fallback's 32 MiB limit (see [Browsers without OPFS](#browsers-without-opfs-indexeddb-fallback)), in **React Native** (iOS and Android; see [React Native](#react-native)) and in **Node.js** (see [Node.js](#node-js)). The Swift and Kotlin packages have no backup API. The Rust crate's `backup` feature is provisional.
:::

TalaDB backs up a database into one encrypted, authenticated file (`.tdbk`): documents with their exact ids, every index, full-text statistics, the original vector embeddings and HNSW graphs (built or in the middle of a build). A restore reproduces all of it. Nothing is re-embedded or rebuilt.

The format is the same everywhere. A backup made in a browser restores in Node.js or on a phone, and the other way round. This was tested between Node.js, the Rust engine, Chrome, Chromium, Firefox and WebKit (OPFS and the IndexedDB fallback), the iOS simulator and the Android emulator. The restored database matched the original byte for byte in its stored content, and searches gave the same results. Backups made by Node.js were not restored on the simulator or emulator. Node.js writes them with the same engine code as the Rust backups that were.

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

In a browser, backup and restore work wherever TalaDB does (see [Browser support](./web.md#browser-support)), with one exception: **on Android they need Chrome 132 or later.** Older versions there (seen in 124) do not allow the file move that gives a finished backup or restored database its name. The whole workflow was tested in version 162. The call fails with "The request is not allowed by the user agent", and nothing is published. The database itself works in those versions.

In TypeScript, `db.backup()` returns one type for all platforms. Check `artifact.kind` once and the rest type-checks: it is `'native-file'` on Node.js and React Native (use `artifact.path`, or pass the artifact itself), and `'opfs'` or `'memory'` in a browser (use `artifact.file`).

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
- **The database stays usable** during a backup, which contains what was committed when it started. Closing the database (or reloading the app) ends a running backup at its next step after the close; its partial file is removed. A backup that finishes while the close is still running completes normally.
- **Restore creates a new database** named `restored-` plus 26 random characters, in the database directory, through a staging file that receives its final name in one step the operating system refuses if the name exists: a hard link on iOS, and on Android (which forbids apps to create hard links) `renameat2` with `RENAME_NOREPLACE`. Nothing is ever replaced.
- **Device backup.** On iOS a restored database and its salt are excluded from iCloud and device backup from the moment their staging files are created, before any data is written, like every database `initialize` opens. If the exclusion cannot be set, the restore fails and removes its staging files. On Android, databases live in `noBackupFilesDir`, which is never backed up.
- **Android 11 (API 30) or later** is required for backup and restore: older releases do not let apps use that no-replace rename safely, so TalaDB refuses there, before deriving a key or creating any file, rather than risk replacing a file. On a supported release, a `directory` you choose on a filesystem without that rename is refused too, but later, with the same timing as [on Node.js](#node-js) (see **Filesystems** there). Verify and inspect work on every supported release, and the rest of TalaDB still supports API 24.
- **Interruptions.** A reload cancels a running restore and removes its staging files. If the app is killed while the restore is still loading, only its staging file `restored-….restoring-…` remains and no database is published. If it is killed during publication, after the database got its name but before its salt did, an encrypted `restored-…` exists without its salt (it cannot be opened, and nothing is created for it), and the salt remains under its staging name `restored-….restoring-….taladb-salt`. If it is killed after publication, a complete `restored-…` exists whose name the app was never given. See [Recovery](#recovery).
- **Background jobs share the job limit.** A backup, verify or restore occupies one of the native background job slots that `callAsync` queries also use (4 to 16, by core count) for as long as it runs. On a device with few cores, several long jobs at once can make other background queries fail with "too many background jobs in flight" until one ends.
- **Keys.** A raw `key` crosses the bridge as a hex string. JavaScript strings cannot be erased, so keep keys in the platform keystore and hand them over only for the call. TalaDB wipes its own native copies after use.
- **Background.** TalaDB does not schedule work in the background or keep a job alive when the system suspends your app. A backup or restore interrupted that way fails or must be started again; nothing resumes on its own.

### Cloud storage on React Native

`taladb/backup` defines the `BackupTransport` contract; its reference presigned transport streams `Blob`s and web streams, which React Native's networking cannot do for files. On React Native, implement the contract with a native file upload in your app: a short module that uploads a file to a presigned URL with `If-None-Match: *` (NSURLSession `uploadTask(fromFile:)` on iOS, OkHttp `File.asRequestBody()` on Android) and downloads to a file, refusing redirects. Map a 412 to `already-exists`, and a connection that fails after the request was sent to `outcome-unknown`: the object may or may not be stored. TalaDB adds no networking dependency; never import `taladb/backup/node` in a React Native app.

## Node.js

On Node.js the same functions work on **files**. The native engine (`@taladb/node`) reads and writes every byte on a thread of its own per job, never on the event loop, and never in the libuv thread pool. That covers key derivation, encryption, reading the database, verification, restore and publication. Only paths, options and small results cross into JavaScript. Nothing is loaded into a `Buffer`, and nothing is base64-encoded.

```ts
import { openDB, restoreBackup, verifyBackup, inspectBackup, removeBackupFile } from 'taladb'

const db = await openDB('./data/notes.db')

// A backup is a file in a directory you choose (it must exist).
const ac = new AbortController()
const artifact = await db.backup({
  passphrase,
  directory: './backups',
  onProgress: (p) => console.log(p.bytes),
  signal: ac.signal,                 // ac.abort() cancels the backup
})
// artifact.kind === 'native-file'; artifact.path, artifact.size, artifact.backupId

await inspectBackup(artifact)                   // the header only, NOT authenticated
await verifyBackup(artifact, { passphrase })    // authenticates every byte, writes nothing

// Restore into a new database in ./restores (also an existing directory).
const restored = await restoreBackup(
  { path: './backups/downloaded.tdbk' },
  { passphrase, directory: './restores', destination: { passphrase: dbPassphrase } },
)
const copy = await openDB(restored.path, { passphrase: dbPassphrase })

await removeBackupFile(artifact)   // only a TDBK file (or the start of one) is ever removed
```

- **Paths.** `directory` is required for `backup()` and `restoreBackup()`. A relative path is resolved against `process.cwd()` when the call starts, and a path containing `..` is refused. A source is `{ path }`: an artifact, or a file you downloaded. Blobs and streams are browser-only, so write a download to a file first.
- **Files.** A backup is written as `<backup id>.tdbk.partial`, created exclusively (owner-only permissions on Linux and macOS; on Windows the file inherits the directory's access rules). Once the last chunk is written and synced, it gets its final name `<backup id>.tdbk`, which is refused if that name exists. A restore creates `restored-` plus 26 random characters through a staging file, and publishes it the same way. Neither ever replaces an existing file. On Windows, no other process can delete, rename or replace these temporary files while the job runs. That protection ends a moment before the job removes them, because it must close a file first: a file that another program puts under the same name in that moment would be removed. On every platform, a file that another program puts under the new database's name while a restore finishes could be reported as the restored database. Other programs can still read, write and link the files if the directory's access rules let them. Use a directory that only your application, and programs you trust, can write to. If another program (such as a virus scanner) still holds one open when the job must remove it, the removal can fail. A failed or cancelled job then names the file in its error, and a finished restore lists it in `leftovers`. A finished backup does not report it: a `.tdbk.partial` next to a `.tdbk` with the same id is a second name for the same file, and can be deleted.
- **Filesystems.** Publication uses a hard link, so `directory` must be on a filesystem that has them. FAT, exFAT and some network and FUSE mounts do not. A backup or restore into one is refused, nothing is published, and the empty file made for the check is removed: TalaDB never falls back to a rename that could replace a file. The check needs a file in that directory, so the refusal is not immediate:
  - A **backup** is refused after key derivation, before anything from the database is written.
  - A **restore** is refused later: after the backup file was opened, the key derived and checked, and the beginning of the file read and authenticated, but before any restored data is written. A wrong key is therefore reported before an unsupported filesystem.
  - The message can be the operating system's own (such as "Operation not supported"). Reading is not restricted: `verifyBackup` works with a file on any filesystem.
- **Power loss.** `artifact.directorySynced` is `false` when syncing the directory entry failed, and always on Windows, which has no such sync. The artifact's content is synced either way, but its new name may not survive a power loss soon after the call returns. The same holds for a database restored on Windows. On macOS and Linux the field is also `true` where the system does not allow syncing the directory (the filesystem does not support it, or the directory is not readable). Before you delete the original, check that the file is still there after a restart, or keep another copy.
- **Progress and cancellation.** `onProgress` is polled every 100 ms. Aborting the `signal` stops the job at its next step (1 MiB of payload by default), removes what it created and rejects with an `AbortError` (or with the signal's `reason`, if that is an `Error`). Any other outcome stands, however late or often you abort: a job that finished resolves, one that had already failed for another reason rejects with that error, and one that could not remove its files rejects with an error naming them (see [Recovery](#recovery)). Key derivation (PBKDF2, about 0.3–1 s) cannot be interrupted: a cancel during it takes effect as soon as it ends, and nothing is left behind.
- **The database stays usable** during a backup, which contains what was committed when its snapshot was taken (right after key derivation). Closing the database ends a running backup at its first step after `close()` returns and removes its partial file. A backup that finishes while `close()` is still flushing the database completes normally.
- **Concurrency.** At most 16 backup, verify and restore jobs run at once in a process. The 17th call fails at once, instead of being queued. The limit counts jobs, not memory. With a 269 MB database, 16 restores running at once used about 700 MiB in total, roughly 40 MiB for each one after the first; smaller databases needed less. A backup can also fill the source database's page cache, which is up to 1 GiB by default here (see [Storage cache](./web.md#storage-cache)).
- **Worker threads and exit.** Jobs work in worker threads too. If a worker ends while its jobs run, they are cancelled and remove what they created. If the process exits (`process.exit()`, a signal, a crash) while a job runs, the job simply stops: a `*.tdbk.partial` or restore staging file can remain (see [Recovery](#recovery)). Otherwise a running job keeps the process alive until it ends, like a pending `fs` call.
- **Encrypted databases.** Backing up an encrypted database works as usual. A restore of its backup refuses an unencrypted destination unless you pass `allowPlaintextDestination: true`. `destination.passphrase` encrypts the new database under a fresh salt (`<name>.taladb-salt`, next to it). The database file and its salt are published one after the other, not as one atomic step: see [Recovery](#recovery).

### Cloud storage on Node.js

Upload the artifact file with `fs.openAsBlob` (Node.js 20 or later) and `createNodeHttpFetch` from `taladb/backup/node`. Node.js's built-in `fetch` keeps an uploaded body in memory until the connection closes. Download into a **new** file, and remove that file if the download fails:

```ts
import { openAsBlob } from 'node:fs'
import { open } from 'node:fs/promises'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { createPresignedHttpTransport } from 'taladb/backup'
import { createNodeHttpFetch } from 'taladb/backup/node'

const transport = createPresignedHttpTransport({ /* your URL callbacks */ fetch: createNodeHttpFetch() })
await transport.upload(key, await openAsBlob(artifact.path))

const path = './restores/incoming.tdbk'
// 'wx' fails if the file exists. Keep this line outside the `try`: the cleanup
// below must only ever remove a file that this download created.
const file = await open(path, 'wx', 0o600)
try {
  const { body } = await transport.download(key, { expectedSize })
  await pipeline(Readable.fromWeb(body), file.createWriteStream())
} catch (e) {
  await file.close().catch(() => {})                 // still open if the download never started
  await removeBackupFile({ path }).catch(() => {})   // removes only TDBK content
  throw e
}
await verifyBackup({ path }, { passphrase })
```

Neither direction holds the artifact in memory: both stream from and to the file. A connection that drops, or a body shorter or longer than its declared size, fails the download. Verification is what proves the file is a complete backup made with your key. If it fails, or if the server sent something that is not a backup, the file stays where it is, and the next download to the same name is refused: delete it yourself, or use a new name for each download. The same happens if the process stops during a download. Download into a directory that only your application, and programs you trust, can write to: if another program replaces the file during the download, the cleanup could remove that program's backup. For what has been tested, see [Provider coverage](./backup-transport.md#provider-coverage).

## Browsers without OPFS (IndexedDB fallback)

A browser without OPFS sync access handles keeps each TalaDB database in memory, and stores it in IndexedDB as one snapshot of at most 32 MiB. In practice these are older Chromium versions (Chrome 91–101). A browser that has OPFS but refuses to use it, such as a Firefox private window, does not fall back: `openDB` fails (see [Browser support](./web.md#browser-support)). Backup and restore work there too, within the same limit:

- `db.backup()` returns an artifact with `kind: 'memory'`. Its `file` holds the backup in memory (at most about 33 MiB) and is never stored by TalaDB. Upload it or download it right away. `remove()` only lets it be garbage-collected once you also drop `file`.
- `restoreBackup()` restores into IndexedDB whenever this browser would open databases there, and returns `storage: 'indexeddb'`. `openDB(restored.name)` in the same browser finds the database either way. The new database becomes visible in one IndexedDB transaction, after the backup was authenticated, validated and migrated. If the tab closes or the browser is killed before that commit, nothing is published. The transaction refuses a name that exists, so nothing is replaced.
- **Refused here:** a backup or restore over the limit (a `Blob` or `File` larger than 33 MiB is refused before any key derivation; a stream is refused as soon as its content passes the limit), and an encrypted destination (`destination.passphrase`): the fallback cannot encrypt a database at rest. An encrypted source restores only with `allowPlaintextDestination: true`.
- **Memory and time.** The whole database is in memory already. A backup also holds the artifact. A restore holds the restored database and its snapshot until IndexedDB has stored it. We measured a database just below the limit on a desktop, in Chromium 100, which uses the fallback by itself, and in current Chrome, Firefox and WebKit, which a test setting forced into it. After building the database, the worker's WebAssembly memory was about seven times the snapshot size (227–253 MiB); a backup added nothing to it, and it was not measured during a restore. The whole browser grew by about 0.5–1.2 GB at the peak. A backup usually took about 1 s and a restore 1.3–2.7 s. Do not use the fallback for large databases.
- **Snapshot versus durability.** A backup holds what was committed in memory when its snapshot was taken. With `durability: { flush_every_write: false }`, that can include writes not yet persisted to IndexedDB.
- **Several tabs.** A tab that does not own the database backs up through the tab that does; each step's bytes reach it through a `BroadcastChannel`, so every other tab open on that database briefly receives a copy too. Back up from one tab at a time when several are open.

## Keys and recovery

- **A lost passphrase or key cannot be recovered.** Nobody, TalaDB included, can decrypt the backup without it. Keep the key where the user can find it again (a password manager, a platform keystore through your backend), not only in the browser that made the backup.
- A passphrase is stretched with PBKDF2-SHA256 at 600,000 iterations. A raw 32-byte key (`{ key }`) skips the stretching.
- **Anyone who gets a copy of the file can guess its passphrase offline**, on their own hardware, for as long as they like: nothing limits the attempts, and you would not know. PBKDF2 makes each guess more expensive. It cannot make up for a weak passphrase: a short, common or reused one can still be found. Use a long random passphrase (a password manager's, or six or more randomly chosen words), or a random 32-byte `key`. Changing a passphrase later does not protect copies already made with the old one.
- `verifyBackup` and `restoreBackup` refuse a file that asks for more than 2,000,000 iterations, and you can lower that with `maxIterations`.

- **An older backup is still a valid one.** Verification proves that a file is complete and was made with your key. It cannot tell you that a newer backup exists, so a storage provider, or anyone who can change your storage, could hand you an old one. Compare `manifest.createdAt` from `verifyBackup`, or keep the id of the latest backup somewhere else.
- **Field encryption keys are not in a backup.** This applies only to Rust applications that use `Collection::with_field_encryption`. Those values are copied as they are stored, still encrypted, and neither the field key nor the list of encrypted fields is part of the file. Keep both yourself: without the key, those fields cannot be read after a restore, even if you have the backup's passphrase.

## Cloud storage

Use [`taladb/backup`](./backup-transport.md) to upload and download artifacts through presigned URLs that your backend issues. Your application owns the credentials and the bucket.

```ts
const key = createBackupObjectKey({ prefix: `users/${userId}/`, backupId: artifact.backupId })
await transport.upload(key, artifact.file, { sha256 })
const { body } = await transport.download(key)
await restoreBackup(body, { passphrase })
```

Tested with MinIO on one computer, over HTTP and HTTPS. Tested with DigitalOcean Spaces over HTTPS, but only from Node.js and with artifacts up to 3.9 MB. Amazon S3, Cloudflare R2 and other cloud providers are not tested by TalaDB, and neither are browser uploads to any real provider. See [Provider coverage](./backup-transport.md#provider-coverage).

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
- **IndexedDB fallback: a `restored-…` database your app never recorded** comes from a restore whose tab closed right after it was stored. Open it with `openDB('restored-…')`, or delete it from the IndexedDB database `taladb`, object store `snapshots`, key `restored-…`.
- **Node.js: `<id>.tdbk.partial`** in a backup directory is a backup whose process ended mid-way. It is incomplete: remove it with `removeBackupFile`. If `<id>.tdbk` exists beside it, the backup completed and the partial name is only a second name for the same file: removing it changes nothing.
- **Node.js: `restored-….restoring-…` files** in a restore directory are staging files of a restore whose process ended. When no restore is running, remove them. A `restored-…` database you never recorded, or an encrypted one whose salt is missing, is handled as described for React Native below. The file names and the steps are the same.
- **React Native: `restored-….restoring-…` files** in the database directory are staging files of interrupted restores. When no restore is running, remove them.
- **React Native: a `restored-…` database your app never recorded** comes from a restore interrupted after publication. Open it with `TalaDBModule.initialize('restored-…')`, or delete it **together with** its `.taladb-salt` file. An encrypted one whose `restored-….taladb-salt` is missing cannot be opened: its salt is the staging file `restored-….restoring-….taladb-salt`; give it the name `restored-….taladb-salt` to complete the restore, or delete both. On iOS, a restore that published the database but could not confirm its exclusion from device backup fails with the path of that database: open it (which applies the policy) or delete it.
- **Browser: an error that says the job "could not remove its temporary files"** comes from a backup or restore that failed or was cancelled and then could not delete its own `.taladb-backups/….tdbk.partial` file or `.taladb-restore/…` directory in OPFS. The error names it, and is reported even when you aborted the job, instead of an `AbortError`. A restore's directory can hold the restored data, unencrypted unless the restore had `destination.passphrase`, and it counts against your origin's quota: delete it when no backup or restore is running. No published file was affected. An aborted job whose worker or owning tab disappeared before it could answer says instead that its files "may remain": look for them the same way.
- **Node.js and React Native: an error that says the job "could not remove its temporary files"** comes from a backup or restore that failed or was cancelled and then could not delete its own `*.tdbk.partial` or `restored-….restoring-…` files (for example, the directory became read-only). The error names them (with "may remain" where it could not check), and is reported even when you aborted the job, instead of an `AbortError`. A restore's staging file holds the restored data, unencrypted unless the restore had `destination.passphrase`: delete the named files once the cause is fixed (`removeBackupFile` for a `.tdbk.partial`). A `restored-…` name without `.restoring-` is a database whose publication could not be undone (it has no salt and cannot be opened): delete it too, unless another program created that file. No published backup or database was affected. A restore that did publish its database reports its own error instead, which says so.
- **A `.taladb-backups/*.tdbk` your app never received** is a complete backup whose result was lost (for example, the owning tab closed just as it finished). Verify it like any artifact, or remove it.
- Never pair a salt file with a database file merely because their names match.
