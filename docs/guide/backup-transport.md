---
title: Backup transport
description: Upload and download encrypted TalaDB backups through presigned URLs issued by your own backend.
---

# Backup transport

::: info New in 0.14.0
`taladb/backup` uploads and downloads the files that `db.backup()` makes, in browsers and Node.js. On React Native it gives you only the interface: you write the transport with a native upload module (see [Platforms](#platforms)). Making, checking and restoring a backup is described in [Encrypted backup and restore](./backup.md).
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

// 1. Create the encrypted backup locally.
const backup = await db.backup({ passphrase: backupPassphrase })

// 2. Upload it under a new, opaque name.
const key = createBackupObjectKey({ prefix: `users/${userId}/`, backupId: backup.backupId })
await transport.upload(key, backup.file) // in a browser; for Node.js and React Native see "Platforms"

// 3. Later, on any device: list, then download into a file.
const [latest] = await transport.list({ prefix: `users/${userId}/` })
const download = await transport.download(latest.key, { expectedSize: latest.size })
await download.body.pipeTo(writableFileStream)

// 4. Verify and restore into a NEW database.
await verifyBackup(file, { passphrase: backupPassphrase })
const restored = await restoreBackup(file, { passphrase: backupPassphrase /* , new database options */ })
```

The backup is encrypted and authenticated on the device before upload. The storage provider, your backend and anyone holding a download URL see only ciphertext. A download is never restored automatically. Restore always creates a new database under a newly generated name. Natively it publishes with a step the operating system refuses for an existing name (a hard link, or on Android `renameat2` with `RENAME_NOREPLACE`); in browsers, which have no such primitive, it relies on a 128-bit random name and TalaDB's cooperative lock (see [the backup guide](./backup.md#how-the-new-name-is-published)).

## Your backend issues the URLs

The transport never signs requests and never holds cloud credentials. For each attempt it calls your callbacks, and your backend:

1. checks that the user may write or read that key (for example, that it is under `users/{their id}/`);
2. returns a presigned `PUT` or `GET` URL that expires soon (minutes, not days), plus any headers the signature covers.

S3, Cloudflare R2, DigitalOcean Spaces, Google Cloud Storage and MinIO can all issue presigned URLs. TalaDB has not tested all of them: see [Provider coverage](#provider-coverage). Do the signing on the server with your provider's SDK. Never ship cloud credentials in a browser or mobile app. Sign for the bucket's own regional endpoint: the transport refuses redirects, and a store may redirect a request sent to the wrong region.

### A presigned URL is a temporary password

Anyone who has a presigned URL can use it until it expires, without signing in. It is not a single-use link: it works as often as its holder likes in that time. Treat it like a password:

- **Keep it short-lived.** Minutes, but long enough for a slow upload to *start*. The transport asks for a fresh URL on every attempt.
- **Give it one key and one method.** Sign with an identity that can only read and write objects under your backup prefix, in one bucket. Do not let it delete or list.
- **Sign `If-None-Match: *` for uploads**, and return it in `headers`. The transport sends that header by default, but only a signature forces everyone else to. Without it, whoever holds the URL can leave the header out and replace a backup that is already there. This protects you only if the store honours the header for uploads (see [the table below](#never-overwriting-a-backup)). Google Cloud Storage documents it only for reads: there, also sign `x-goog-if-generation-match: 0`.
- **Use HTTPS.** The transport refuses plain HTTP, except to a host you list in `insecureHttpHosts`. List only local test servers there.
- **Keep it out of logs.** The transport never puts a URL in an error. Your own code, your backend's request log, a proxy, a crash reporter or a browser extension still can. If you must log a request, drop the query string: the signature is in it.

Until it expires, a download URL that got out lets its holder download the encrypted file. An upload URL lets them store something else under that key, and replace what is there unless the store enforces a create-only condition that you signed. If the bucket keeps old versions (object versioning), the replaced backup can still be recovered. Neither URL lets them read the backup, but whoever downloads the file can keep a copy and [guess at a weak passphrase](./backup.md#keys-and-recovery) for as long as they like.

`list` must also go through your backend, because presigned URLs cannot list a bucket. Deleting old backups (retention) is your backend's job. The transport has no `delete`.

## Keys and passphrases

The transport never sees a key or passphrase. You choose how the backup is encrypted:

- **Passphrase.** The user remembers it, or you derive it. Losing it makes every backup unreadable, and no one can recover it.
- **Raw 32-byte key.** For example, one held in the platform keystore (Keychain, Android Keystore) or by your backend for the user. Store it apart from the backups: a key kept next to the files it protects protects nothing.

## Platforms

| Runtime | Upload | Download |
|---|---|---|
| Browser | a `Blob`: for an OPFS file, `await fileHandle.getFile()`. The browser streams it from disk | `download.body.pipeTo(await fileHandle.createWritable())` |
| Node 20 or later | `await fs.openAsBlob(path)` | `await pipeline(Readable.fromWeb(download.body), fs.createWriteStream(path, { flags: 'wx' }))`. For cleaning up after a failure, see [the full recipe](./backup.md#cloud-storage-on-node-js) |
| Node 18 | `{ size, stream: () => Readable.toWeb(fs.createReadStream(path)) }` | as above |
| React Native | your own transport, implementing the `BackupTransport` interface with a native upload module that reads from a file path | the same |

A plain path string, a one-shot `ReadableStream` and an in-memory buffer are refused as upload sources. A path is not a request body. A one-shot stream cannot be retried. A buffer would hold the whole backup in memory.

### Node.js: use `taladb/backup/node`

Node's built-in `fetch` (undici, in Node 22 and 24) keeps every byte of a streamed upload in memory until the connection closes. Uploading a 1 GiB backup held about 1 GiB. On Node, pass the small `node:http`-based `fetch` from `taladb/backup/node` instead. It streams uploads and downloads in about 35 MiB:

```ts
import { createPresignedHttpTransport } from 'taladb/backup'
import { createNodeHttpFetch } from 'taladb/backup/node'

const transport = createPresignedHttpTransport({ /* callbacks */ fetch: createNodeHttpFetch() })
```

Write downloads to disk with `stream.pipeline(Readable.fromWeb(download.body), fs.createWriteStream(path, { flags: 'wx' }))`; `wx` refuses to overwrite an existing file. Avoid `Writable.toWeb(...)`: its queue counts chunks, not bytes, and it buffered most of a 1 GiB download when the disk was slower than the network. Browsers need none of this, with one caveat. In Chromium, a `Blob` upload and an OPFS `createWritable()` download both stayed flat at 1 GiB. In Firefox, uploads stayed flat, but a 1 GiB download into OPFS raised the browser's memory by roughly 0.7 to 1.3 GiB while it ran. A plain `fetch()` piped into the same file did the same without TalaDB involved, so it comes from Firefox's own fetch-to-file path. WebKit's memory was not measured. If large Firefox downloads matter to you, test them on your target devices.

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

Some stores send the CORS headers only with successful answers. DigitalOcean Spaces left them out of every `403` we saw. The page then cannot read the reason, and an expired URL looks like a lost connection: `network`. If that happens in your app, let your backend check how old the URL was.

The transport sends no cookies and no referrer, and it never follows a redirect. It drops a `Blob`'s own MIME type, so no `Content-Type` is sent unless your backend returns one. When a request fails (a CORS check, or an answer such as `403`, `404` or `412`), browsers can show the full request URL, signature included, in the developer console. A page cannot prevent that. Another reason to keep URLs short-lived.

## Never overwriting a backup

Each backup gets its own key. `createBackupObjectKey` uses the backup's id, or 128 random bits from `crypto.getRandomValues`. On Node 18, and on React Native without a `crypto` polyfill, pass `backupId`. The key contains no database, collection or document names. Keep your `prefix` free of sensitive values too, because object keys appear in provider logs.

A unique name does not by itself make an object immutable. By default the transport sends `If-None-Match: *`, which asks the provider to refuse a `PUT` to a key that already exists. Your backend may return that header itself, but only with the value `*`. If it returns another `If-None-Match` value or an `If-Match`, either of which could let the provider replace an existing object, the upload is refused before anything is sent.

| Provider | `If-None-Match: *` |
|---|---|
| MinIO | Tested by TalaDB: enforced |
| DigitalOcean Spaces | Tested by TalaDB: enforced. DigitalOcean's API reference lists the header for reads, not for uploads, so check it on your own bucket. See [what was tested](#what-was-tested-on-digitalocean-spaces) |
| Amazon S3, Cloudflare R2 | Documented by the provider; not tested by TalaDB |
| Others | Unknown. Google Cloud Storage documents `If-None-Match` only for reads, and its own `x-goog-if-generation-match: 0` for uploads, which your backend can return in `headers` beside `If-None-Match: *`. TalaDB has not tested it |

`conditionalCreate: false` drops the header and passes your backend's headers through unchanged. **This weakens the guarantee:** a retry, or a key reused by mistake, can then replace an existing backup. Use it only for a provider that rejects the header, and prefer object versioning or object lock on that bucket. On Amazon S3, neither of them stops a new object from taking the key, but both keep the earlier version, so it can be recovered. That is the hard guarantee in either mode.

## Retries, failures and cancellation

- Each attempt asks your backend for a fresh URL, so an expired URL is replaced. A `401` or `403` gets exactly one fresh URL. If that is refused too, the error is `expired`, `unauthorized` or `forbidden`, with no further retries.
- Network failures and `408`, `425`, `429`, `500`, `502`, `503` and `504` are retried, 3 attempts in total by default, with jittered exponential backoff. `Retry-After` is respected up to `retry.maxDelayMs`.
- Pass an `AbortSignal` to stop at any point, including during a backoff wait or while one of your callbacks is still running. The error code is then `aborted`.
- There are no built-in timeouts: a stalled server waits for as long as the connection stays open. Pass `AbortSignal.timeout(ms)`, or a signal you abort when progress stops, sized for your largest backup.
- A failed upload never touches your local backup file or your database. It cannot replace an earlier backup either, as long as each backup has its own key or the store enforces the create-only condition (see [Never overwriting a backup](#never-overwriting-a-backup)). Local reads and writes are unaffected by the transport at all.

**A lost response.** An upload can reach the provider while its response is lost. The retry then finds the key taken (`412`). The transport does not assume that the existing object is this backup. It asks your `stat` callback for the object's size and SHA-256. If both match the artifact (pass its `sha256` to `upload`), the upload resolves with `outcome: 'reconciled'`. If the size or hash differs, a different object holds the key, and the upload fails with `already-exists` (`error.upload` is `'not-stored'`). If the transport cannot tell, because there is no `stat`, no hash or another key in the answer, it fails with `outcome-unknown` (`'unknown'`). The same is true when a retry cannot even be made after an attempt that may have landed.

Any `5xx` answer counts as "may have landed", `503` included: a proxy or gateway can fail or shed load after the store has kept the whole object. Only a `4xx` (the request was refused before processing) or a connection that never opened counts as "not stored".

A store can also refuse an upload (an expired URL, a taken key) before it has read the whole file, and close the connection. Sometimes that answer is lost on the way. The error is then `network` with `upload: 'unknown'` instead of the real reason. A certificate your system does not trust is reported the same way.

**Where `stat` can get the SHA-256.** Some stores report a SHA-256 for an object, some do not. The DigitalOcean Spaces bucket we tested did not, so TalaDB answered `outcome-unknown`, as it should: the upload was stored, but `stat` had no hash to confirm it with. The steps under "To settle an unknown outcome" below settle such a case. To let the transport confirm it by itself on such a store, keep the hash as object metadata:

1. Your app computes the artifact's SHA-256, passes it to `upload` as `sha256`, and sends it to your backend when it asks for the upload URL. The transport does not hand it to `getUploadUrl`, so your callback must add it. The backend returns it as `x-amz-meta-sha256` in the upload's `headers`, **covered by the signature**.
2. `stat` asks the store for the object (`HEAD`) and returns its `key`, its `size`, and that metadata value as `sha256`.

`sha256` must be 64 hex digits. Convert a checksum that the store gives you in base64. If there is no value, leave the field out: `null`, or any other form, makes the upload fail with an `invalid-response` error that has no `error.upload`. Treat that as an unknown outcome too, because the upload may have been stored.

With signed metadata in place, a lost response on Spaces ended as `reconciled` (a separate test, with a 1 MiB object).

Know what this proves. The metadata is what the uploader *said* the hash was. The store did not compute it and did not compare it with the bytes. A match means that the object under this key came from an upload that declared this hash, and has the right size. It does not prove that the stored bytes have that hash. Use it only if all of this is true:

- Your backend decides who may write each key, and signs the metadata header. That stops the holder of a URL from changing the declared hash. It does not stop them from storing *other bytes* under it, so the URL and its headers must stay secret.
- The key belongs to this one backup, `If-None-Match: *` is signed, the store enforces it, and nobody else can write to the key.
- `stat` runs in your backend and reads both the size and the metadata from the stored object. It must not return a hash that your backend remembered from the upload request: that would confirm any object of the same size.

Even then, `reconciled` is not a verified backup. Verify it with your key before you restore it, and before you delete the only other copy.

**To settle an unknown outcome:**

1. Keep the local backup file.
2. Download the object under that key into a new file. `not-found` means it was not stored: upload again. If that says `already-exists`, the first upload arrived late: repeat this step. Any other error, `forbidden` included (see [Limits](#limits)), settles nothing: try again later, or upload under a new key.
3. Verify the download with your key. If the `backupId` that `verifyBackup` returns is the `backupId` of your local backup, the upload succeeded. If it is another id, or verification fails, the stored object is not a good copy of this backup: upload again under a new key. `createBackupObjectKey` always gives the same key for the same `backupId`, so for a new key leave `backupId` out, or pass another unique id.

Transfer failures are `BackupTransportError`s, with a `code`, the last HTTP `status` and the number of `attempts`. For uploads they also have `upload`: `'not-stored'` or `'unknown'`. The one exception is a malformed answer from `stat`, described above: treat a missing `upload` as `'unknown'`. Error messages never contain URLs, query strings, header values or response bodies, so they are safe to log. Argument mistakes (a path string as the source, a malformed key) are `TypeError`s. An error thrown by your own callback (or by your artifact source) is passed through unchanged, unless an earlier attempt may have stored the object. In that case the transport raises its own `outcome-unknown` error, which names the stage that failed and the error's name, and does **not** nest your error, because your error may quote a presigned URL. The transport's errors nest only its own errors, plus your `AbortSignal`'s `reason`, which is a value you chose. TalaDB does not sanitize errors that your own code throws or logs: keep presigned URLs out of them.

## Limits

- One request per backup. Multipart upload is not supported, so a backup larger than your provider's single-request limit cannot be uploaded. Amazon S3 documents 5 GB for a single `PUT`, which is the transport's default `maxUploadBytes`. Check your provider's limit and set `maxUploadBytes` to match.
- A missing object is `not-found` only if the store says `404`. Amazon S3 documents a `403` instead when the identity that signed the URL may not list the bucket. The error is then `forbidden`.
- `maxDownloadBytes` (default 5 GiB) caps downloads. A download is also checked against `expectedSize` (pass the size from `list`) and against `Content-Length`. One that ends early or runs long errors with `truncated` or `oversized`. A download that fails part-way is not resumed: discard the partial file and download again.
- A successful upload or download is not proof of a good backup. It says that the bytes were sent, not that they are your backup. Only `verifyBackup` or `restoreBackup` with your key proves that, and both refuse a file that was cut short, changed or extended.
- The transport computes no checksum of its own, and it ignores the store's `ETag`. An `ETag` is not a content hash you can rely on: what it contains depends on the provider, the encryption and the way the object was uploaded. Pass `sha256` if you have one.
- Do not take an `x-amz-checksum-sha256` header as proof that the stored bytes are right. A store can accept the header and ignore it: the Spaces bucket we tested stored an upload whose checksum was wrong on purpose, and returned no SHA-256 for the uploads we checked.

## Provider coverage

| Provider | Status | Tested with |
|---|---|---|
| MinIO | **Tested locally**, over HTTP and HTTPS | Node.js with artifacts up to 1.03 GiB; desktop browsers (Firefox over HTTPS, Chrome, Safari and WebKit over HTTP). Client and server on one computer, with a private test certificate for HTTPS |
| DigitalOcean Spaces | **Tested over real HTTPS**, with one bucket | Node.js and Chrome on macOS with artifacts of about 1 GiB; Firefox, Safari, WebKit and Chrome on one Android phone with 136 MiB. Details below |
| Amazon S3 | **Not run** | — |
| Cloudflare R2 | **Not run** | — |
| Google Cloud Storage and others | **Not run** | — |

"S3-compatible" does not mean identical. A result for one provider says nothing certain about another. What this guide says about untested providers, especially about conditional writes, CORS and error responses, comes from their documentation. Test your own provider, with your own CORS rule, before you rely on it.

### What was tested on DigitalOcean Spaces

In December 2026, with one bucket in the SGP1 region, Node.js 22.23.4 on macOS (x64), and normal certificate checks:

- **Full workflow**, with Node's built-in `fetch` and with `taladb/backup/node`: back up, upload, list, download, verify, restore into a new database, reopen, compare. The source was a database of 2,000 documents, once unencrypted and once encrypted. Each artifact was 891,560 bytes. All documents and the vector query results were the same after the restore, and the index and text queries found the same number of documents.
- **Failures**, with `taladb/backup/node` and an artifact of 3,853,251 bytes: expired, altered and misused URLs, cut and stalled transfers, cancellation, and damaged, shortened or extended files. None of them produced a false success or a restored database.
- **Large transfers from Node.js.** A backup of 1,029 MiB (256,000 documents) went up in 4.5 minutes and came back in 68 seconds on a home connection. `taladb/backup/node` needed at most 92 MiB of memory for that. Node's built-in `fetch` kept the whole upload in memory (1,034 MiB). The download was identical, and the database restored from it had the same documents. After a cut at half of the upload, nothing was stored, and a retry sent the whole file. A half-finished download was refused by `verifyBackup()`.
- **Straight from a browser**, with the bucket's own CORS rule and an artifact of 136 MiB: Chrome 159, Firefox 159, Safari 27 and Playwright's WebKit on macOS, Chrome 159 on one Android phone, and Safari on one iPhone with iOS 27. Chrome on macOS also moved 1,029 MiB in both directions. Backup, upload, download, restore and comparison passed, and so did cancelled uploads and downloads. When the connection was cut during a restore, no database appeared (Chrome, Firefox and WebKit).
- **Refused URLs in a browser.** The bucket sent no CORS header with its `403` answers. The browser then hides the answer from the page, so an expired or wrong URL ended as `network` (`upload: 'unknown'`) and not as `expired` or `forbidden`. Nothing was stored. See [Browser CORS](#browser-cors).
- **Create-only uploads.** The bucket enforced `If-None-Match: *`. In 20 rounds of two simultaneous uploads to one new key, exactly one was stored each time, and the other got `already-exists`. With the header signed, a request that left it out (`400`), changed it (`403`) or sent it for an existing object (`412`) did not replace anything. **With the header not signed, a request that left it out replaced the object.**
- **Checksums.** The bucket accepted a correct and a deliberately wrong `x-amz-checksum-sha256` alike, and returned no SHA-256 in the answers to `PUT` or `HEAD`.
- **Lost responses.** One planned check failed here. After a lost response, `stat` had no SHA-256 from the store to report, so the upload ended as `outcome-unknown` instead of `reconciled`. In another test of the same failure, downloading the object and verifying it settled the outcome. In a separate test, [signed metadata](#retries-failures-and-cancellation) let the transport end as `reconciled`.

This is what one bucket did at that time, not a promise by DigitalOcean or by TalaDB. Not run on any real provider: Safari on an iPad, and transfers above about 1 GiB.
