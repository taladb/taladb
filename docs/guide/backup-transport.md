---
title: Backup transport (provisional)
description: Upload and download encrypted TalaDB backups through presigned URLs issued by your own backend.
---

# Backup transport (provisional)

::: warning Provisional, not yet released
`taladb/backup` is part of the v0.14.0 backup work and is not in a published release. Its API may change before v0.14.0. The browser bindings it moves files for (`db.backup()`, `verifyBackup()`, `restoreBackup()`) are described in [Encrypted backup and restore](./backup.md); React Native and Node.js bindings are not available yet. Every example below that calls those bindings is marked **(provisional)**.
:::

`taladb/backup` moves a finished, encrypted backup file between a device and storage that **your** application controls. It is optional and has no dependencies. Importing it never loads the database engine.

What it is not:

- **Not a hosted service.** TalaDB runs no servers and stores nothing for you.
- **Not synchronization.** A backup is a whole-database snapshot. Nothing is merged, tracked or replicated.
- **Not automatic.** TalaDB never uploads, schedules, prunes or restores anything by itself. Your application decides when.

## The flow

```ts
import { createBackupObjectKey, createPresignedHttpTransport } from 'taladb/backup'

const transport = createPresignedHttpTransport({
  // Your backend authenticates the user and returns short-lived URLs.
  getUploadUrl: (key, { size }) => api.post('/backups/upload-url', { key, size }),
  getDownloadUrl: (key) => api.post('/backups/download-url', { key }),
  list: ({ prefix }) => api.get('/backups', { prefix }),
  stat: (key) => api.get(`/backups/${encodeURIComponent(key)}`), // optional, see "Retries"
})

// 1. Create the encrypted backup locally (provisional).
const backup = await db.backup({ passphrase: backupPassphrase })

// 2. Upload it under a new, opaque name.
const key = createBackupObjectKey({ prefix: `users/${userId}/`, backupId: backup.id })
await transport.upload(key, backup.file)

// 3. Later, on any device: list, then download into a file.
const [latest] = await transport.list({ prefix: `users/${userId}/` })
const download = await transport.download(latest.key, { expectedSize: latest.size })
await download.body.pipeTo(writableFileStream)

// 4. Verify and restore into a NEW database (provisional).
await verifyBackup(file, { passphrase: backupPassphrase })
const restored = await restoreBackup(file, { passphrase: backupPassphrase /* , new database options */ })
```

The backup is encrypted and authenticated on the device before upload. The storage provider, your backend and anyone holding a download URL see only ciphertext. A download is never restored automatically. Restore always creates a new database under a newly generated name. Natively it publishes with a step the operating system refuses for an existing name (a hard link, or on Android `renameat2` with `RENAME_NOREPLACE`); in browsers, which have no such primitive, it relies on a 128-bit random name and TalaDB's cooperative lock (see [the backup guide](./backup.md#how-the-new-name-is-published)).

## Your backend issues the URLs

The transport never signs requests and never holds cloud credentials. For each attempt it calls your callbacks, and your backend:

1. checks that the user may write or read that key (for example, that it is under `users/{their id}/`);
2. returns a presigned `PUT` or `GET` URL that expires soon (minutes, not days), plus any headers the signature covers.

S3, Cloudflare R2, Google Cloud Storage and MinIO can all issue presigned URLs. Do the signing on the server with your provider's SDK. Never ship cloud credentials in a browser or mobile app.

`list` must also go through your backend, because presigned URLs cannot list a bucket. Deleting old backups (retention) is your backend's job. The transport has no `delete`.

## Keys and passphrases

The transport never sees a key or passphrase. You choose how the backup is encrypted:

- **Passphrase.** The user remembers it, or you derive it. Losing it makes every backup unreadable, and no one can recover it.
- **Raw 32-byte key.** For example, one held in the platform keystore (Keychain, Android Keystore) or by your backend for the user. Store it apart from the backups: a key kept next to the files it protects protects nothing.

## Platforms

| Runtime | Upload | Download |
|---|---|---|
| Browser | a `Blob`: for an OPFS file, `await fileHandle.getFile()`. The browser streams it from disk | `download.body.pipeTo(await fileHandle.createWritable())` |
| Node 20 or later | `await fs.openAsBlob(path)` | `await pipeline(Readable.fromWeb(download.body), fs.createWriteStream(path))` |
| Node 18 | `{ size, stream: () => Readable.toWeb(fs.createReadStream(path)) }` | as above |
| React Native | your own transport, implementing the `BackupTransport` interface with a native upload module that reads from a file path | the same |

A plain path string, a one-shot `ReadableStream` and an in-memory buffer are refused as upload sources. A path is not a request body. A one-shot stream cannot be retried. A buffer would hold the whole backup in memory.

### Node.js: use `taladb/backup/node`

Node's built-in `fetch` (undici, in Node 22 and 24) keeps every byte of a streamed upload in memory until the connection closes. Uploading a 1 GiB backup held about 1 GiB. On Node, pass the small `node:http`-based `fetch` from `taladb/backup/node` instead. It streams uploads and downloads in about 35 MiB:

```ts
import { createPresignedHttpTransport } from 'taladb/backup'
import { createNodeHttpFetch } from 'taladb/backup/node'

const transport = createPresignedHttpTransport({ /* callbacks */, fetch: createNodeHttpFetch() })
```

Write downloads to disk with `stream.pipeline(Readable.fromWeb(download.body), fs.createWriteStream(path))`. Avoid `Writable.toWeb(...)`: its queue counts chunks, not bytes, and it buffered most of a 1 GiB download when the disk was slower than the network. Browsers need none of this, with one caveat. In Chromium, a `Blob` upload and an OPFS `createWritable()` download both stayed flat at 1 GiB. In Firefox, uploads stayed flat, but a 1 GiB download into OPFS raised the browser's memory by roughly 0.7 to 1.3 GiB while it ran. A plain `fetch()` piped into the same file did the same without TalaDB involved, so it comes from Firefox's own fetch-to-file path. WebKit's memory was not measured. If large Firefox downloads matter to you, test them on your target devices.

## Browser CORS

Uploading from a browser straight to a bucket needs a CORS rule on that bucket. Allow your origin, the `PUT` and `GET` methods, and every header you send: `If-None-Match`, `Content-Type` if your backend signs it, and any `x-amz-meta-*` or checksum headers. For example, on S3:

```json
[{
  "AllowedOrigins": ["https://app.example.com"],
  "AllowedMethods": ["PUT", "GET"],
  "AllowedHeaders": ["if-none-match", "content-type"],
  "ExposeHeaders": ["content-encoding"],
  "MaxAgeSeconds": 3000
}]
```

Exposing `Content-Encoding` matters only if objects are ever served compressed (for example a GCS object stored with gzip encoding). Without it, the browser hides the header, and the transport checks the compressed `Content-Length` against the decompressed bytes. The download then fails as `truncated` or `oversized`. It fails safe, but it fails.

The transport sends no cookies and no referrer, and it never follows a redirect. It drops a `Blob`'s own MIME type, so no `Content-Type` is sent unless your backend returns one. When a CORS check fails, browsers print the full request URL, signature included, to the developer console. Another reason to keep URLs short-lived.

## Never overwriting a backup

Each backup gets its own key. `createBackupObjectKey` uses the backup's id, or 128 random bits from `crypto.getRandomValues`. On Node 18, and on React Native without a `crypto` polyfill, pass `backupId`. The key contains no database, collection or document names. Keep your `prefix` free of sensitive values too, because object keys appear in provider logs.

A unique name does not by itself make an object immutable. By default the transport sends `If-None-Match: *`, which asks the provider to refuse a `PUT` to a key that already exists. Your backend may return that header itself, but only with the value `*`. If it returns another `If-None-Match` value or an `If-Match`, either of which could let the provider replace an existing object, the upload is refused before anything is sent.

| Provider | `If-None-Match: *` |
|---|---|
| MinIO | Tested by TalaDB |
| Amazon S3, Cloudflare R2 | Documented by the provider; not tested by TalaDB |
| Others | Unknown. Google Cloud Storage documents its own `x-goog-if-generation-match: 0`, which your backend can return in `headers` beside `If-None-Match: *`. TalaDB has not tested it |

`conditionalCreate: false` drops the header and passes your backend's headers through unchanged. **This weakens the guarantee:** a retry, or a key reused by mistake, can then replace an existing backup. Use it only for a provider that rejects the header, and prefer object versioning or object lock on that bucket. Object versioning or object lock is the hard guarantee in either mode.

## Retries, failures and cancellation

- Each attempt asks your backend for a fresh URL, so an expired URL is replaced. A `401` or `403` gets exactly one fresh URL. If that is refused too, the error is `expired`, `unauthorized` or `forbidden`, with no further retries.
- Network failures and `408`, `425`, `429`, `500`, `502`, `503` and `504` are retried, 3 attempts in total by default, with jittered exponential backoff. `Retry-After` is respected up to `retry.maxDelayMs`.
- Pass an `AbortSignal` to stop at any point, including during a backoff wait or while one of your callbacks is still running. The error code is then `aborted`.
- There are no built-in timeouts: a stalled server waits for as long as the connection stays open. Pass `AbortSignal.timeout(ms)`, or a signal you abort when progress stops, sized for your largest backup.
- A failed upload never deletes or replaces anything: not your local backup file, not earlier backups, not your database. Local reads and writes are unaffected by the transport at all.

**A lost response.** An upload can reach the provider while its response is lost. The retry then finds the key taken (`412`). The transport does not assume that the existing object is this backup. It asks your `stat` callback for the object's size and SHA-256. If both match the artifact (pass its `sha256` to `upload`), the upload resolves with `outcome: 'reconciled'`. If the size or hash differs, a different object holds the key, and the upload fails with `already-exists` (`error.upload` is `'not-stored'`). If the transport cannot tell, because there is no `stat`, no hash or another key in the answer, it fails with `outcome-unknown` (`'unknown'`). The same is true when a retry cannot even be made after an attempt that may have landed.

Any `5xx` answer counts as "may have landed", `503` included: a proxy or gateway can fail or shed load after the store has kept the whole object. Only a `4xx` (the request was refused before processing) or a connection that never opened counts as "not stored". To settle an unknown outcome, download that object and verify it with your key: the verified backup id tells you whether it is this backup.

Transfer failures are `BackupTransportError`s, with a `code`, the last HTTP `status` and the number of `attempts`. For uploads they also have `upload`: `'not-stored'` or `'unknown'`. Error messages never contain URLs, query strings, header values or response bodies, so they are safe to log. Argument mistakes (a path string as the source, a malformed key) are `TypeError`s. An error thrown by your own callback (or by your artifact source) is passed through unchanged, unless an earlier attempt may have stored the object. In that case the transport raises its own `outcome-unknown` error, which names the stage that failed and the error's name, and does **not** nest your error, because your error may quote a presigned URL. The transport's errors nest only its own errors, plus your `AbortSignal`'s `reason`, which is a value you chose. TalaDB does not sanitize errors that your own code throws or logs: keep presigned URLs out of them.

## Limits

- One request per backup. Multipart upload is not supported, so a backup larger than your provider's single-request limit cannot be uploaded. Amazon S3 documents 5 GB for a single `PUT`, which is the transport's default `maxUploadBytes`. Check your provider's limit and set `maxUploadBytes` to match.
- `maxDownloadBytes` (default 5 GiB) caps downloads. A download is also checked against `expectedSize` (pass the size from `list`) and against `Content-Length`. One that ends early or runs long errors with `truncated` or `oversized`. A download that fails part-way is not resumed: discard the partial file and download again.
- Arriving intact is not authenticity. Only backup verification proves the file is a backup made with your key.

## Provider coverage

The transport is tested against a local HTTP server and against MinIO. It has not been validated against Amazon S3, Cloudflare R2 or Google Cloud Storage. Their behaviour, especially around conditional writes, CORS and error responses, is taken from their documentation.
