---
title: Encryption at Rest
description: Enable transparent AES-GCM-256 encryption at rest on Node.js, the browser (WASM + OPFS), and React Native.
---

# Encryption at Rest

TalaDB supports transparent AES-GCM-256 encryption on **all three runtimes** — Node.js, the browser (WASM + OPFS), and native React Native.

## Enabling encryption

On **Node.js and the browser**, pass a `passphrase` to `openDB`:

```ts
import { openDB } from 'taladb';

const db = await openDB('myapp.db', { passphrase: 'my-secret-password' });
```

In **React Native**, encryption is selected while installing the native JSI database (the passphrase goes in the config JSON, since the native handle is opened at `initialize` time):

```ts
await TalaDBModule.initialize('myapp.db', JSON.stringify({
  passphrase: userSuppliedPassphrase,
}))
const db = await openDB('myapp.db')
```

All reads and writes behave the same after opening. Keep the generated salt sidecar together with the database; losing either the passphrase or salt makes the data unrecoverable. (On Node.js/RN this is a `*.taladb-salt` file; in the browser it is a companion file in the same OPFS directory as the database.)

::: warning Browser encryption requires OPFS and is single-tab
Encryption in the browser depends on OPFS (available in all current browsers). If OPFS is unavailable, `openDB({ passphrase })` **fails closed** rather than falling back to the plaintext in-memory/IndexedDB path. Encrypted browser databases are also **single-tab**: the multi-tab fallback works by sharing a decrypted snapshot through IndexedDB, which would defeat encryption, so a second tab opening the same encrypted database is refused. Unencrypted databases keep full multi-tab support.
:::

Encryption must be selected when creating a database. Passing a passphrase for an existing plaintext database fails ("this database is not encrypted") rather than silently mixing plaintext and ciphertext. TalaDB has no built-in conversion: to encrypt existing data, read the documents from the plaintext database and insert them into a new database opened with a passphrase.

## How it works

- Your passphrase is never stored on disk
- A random salt is generated when a new database is created and stored in a sidecar file, readable only by its owner where the filesystem has Unix permissions (not on Windows, FAT or exFAT). On Node.js and React Native, the salt is written to a temporary file, synced, and renamed into place before any data is encrypted under it.
- Each stored value is encrypted with AES-GCM-256 using a unique random nonce
- Opening with the wrong passphrase fails before a database handle is returned

## Wrong passphrase, missing salt

If the passphrase is incorrect, TalaDB rejects the open operation. The error says "wrong passphrase, or the file was not encrypted with it" on every platform:

```ts
try {
  await openDB('myapp.db', { passphrase: 'wrong-password' }); // throws
} catch (err) {
  console.error('Wrong passphrase or corrupted database.');
}
```

If the salt sidecar of an existing database is missing, the open fails with "this database is encrypted but its salt file is missing". TalaDB never creates a replacement salt for a database that already exists, because a new salt derives a different key that cannot decrypt the existing data. Restore the original salt file and open again. A failed open, for any of these reasons, changes no stored data and never creates or replaces the salt file.

## Security tips

- **Never hard-code the passphrase.** Accept it from user input, the OS keychain, or a secrets manager.
- **Use a strong passphrase.** TalaDB uses PBKDF2-HMAC-SHA256 with 600,000 iterations to derive the encryption key, so a weak passphrase remains the main risk.
- **Losing the passphrase means losing the data.** There is no recovery path — TalaDB does not store or escrow the key.

## What is encrypted

| Data | Encrypted |
|------|-----------|
| Document content | ✅ Yes |
| Document IDs | No |
| Index keys | No |
| Full-text index terms | No |
| Collection and field names | No |
| Snapshots and exports | No |

Document content (all your fields and values) is fully encrypted. Document IDs and index entries are not — this is the trade-off that allows range queries and index scans to work without decrypting every record first.

What that means in practice:

- **An index key is the indexed value itself.** Every value of an indexed field is readable in the database file. Index only fields whose values may be stored in plaintext.
- **A full-text index stores each word** of the indexed field in plaintext.
- **Document IDs are ULIDs**, which contain their creation time.
- Collection names, field names of indexes, and the size of each stored value are visible.

## Backups, snapshots and exports

Encryption at rest protects the database file. It does not protect copies made from the opened database.

- **A snapshot of an encrypted database is plaintext.** `export_snapshot()` (Rust) reads through the decrypting layer, so the snapshot holds every document unencrypted and restores without a passphrase. Treat snapshots and anything exported from an open database (query results, JSON exports) as sensitive data, and encrypt them yourself if they leave the device.
- **To back up an encrypted database and keep it encrypted,** use [`db.backup()`](../guide/backup.md) (browsers, Node.js and React Native, from 0.14.0). It works while the database is open. All database content in the file is encrypted, index entries included, and any change to the file is detected. Only a short header (format, backup id, key settings) is readable. The backup has its own passphrase or key, separate from the database's.
- **You can also copy the files.** Close the database and copy the database file **together with its salt sidecar** (`*.taladb-salt` on Node.js and React Native). The copy opens only with the same passphrase. A copy without the salt cannot be decrypted. Like the database file itself, a copy leaves the entries marked "No" above readable, so do not upload it to storage you do not trust.
- **A database file has no checksum over the whole file.** Each encrypted value is authenticated together with its table and key, so a value that was altered, or moved to another place, is refused when it is read. Removed records, an older version of a record put back in its place, and an older copy of the whole file are not detected.

## Compaction

`compact()` works on encrypted databases and reclaims the space freed by deletes and updates. It moves stored pages without decrypting or re-encrypting any value, and does not touch the salt. (Before 0.13.4 it returned success without compacting.)
