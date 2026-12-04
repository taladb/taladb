# Changelog

## 0.13.4 — Unreleased

A reliability release, with no new features and no format change. It makes storage and browser recovery more robust (several tabs opening at once, a failed owner takeover, OPFS write errors, and index metadata that one collection could read from or change for another), saves the encryption salt durably before anything is encrypted with it, makes `compact()` work on encrypted databases, lets waiting writers take turns again, reports a failure to save batched writes from `close()` (Rust, Node.js, C FFI and React Native), refuses malformed native arguments instead of guessing, and ships `@taladb/node` for all five advertised platforms. The release process now checks every package and asset before anything is published, and publishes exactly the npm tarballs it checked.

### Fixes

- **Browser: a tab that opens while another tab is still opening no longer hangs.** When several tabs opened at once, for example when the browser restored a session, every tab after the first waited 30 seconds and then failed with "TalaDB owner response timed out; mutation outcome is unknown". The connection handshake is read-only, so a waiting tab now sends it again when the owner announces itself, and joins as soon as the owner is ready. If the owner changes during the handshake, it is sent to the new owner. Mutations are still never re-sent.
- **Browser: a failed takeover no longer leaves the tab unusable.** When the owner tab closed and the surviving tab could not open storage (for example because its Wasm file could not be loaded after a deploy), every later call waited 30 seconds and failed with a timeout, until the page was reloaded. Calls now fail at once with the cause and "request was not executed". A failed Wasm load is no longer cached, and the tab retries the takeover up to five times with increasing delays (0.1 s to 1.6 s). It stops retrying after that, and joins the queue again when another tab becomes the owner. Closing the database cancels a pending retry.
- **Browser: an OPFS write or flush error no longer disables the database until reload.** After one failed write or flush (for example `QuotaExceededError`), the storage engine refused every later operation in every tab. The failed operation is now reported with the storage error and "outcome is unknown", and the owner reopens the file under the lock it already holds, at the last durable state. Later operations work again, and other tabs continue with the reopened database. With `flush_every_write: false`, the last durable state is the last successful `flush()`: writes acknowledged after it, from any tab, are not in the reopened database, and the error says they were discarded. The failed operation is not retried. If the file cannot be reopened, every call reports why and `storageInfo().storageError` shows it; an empty database is never created in its place. Other errors, such as a duplicate ID, do not reopen the database, including errors that quote caller input resembling a storage error (for example `dropIndex` with a field named `storage error: I/O error`).
- **Browser: an OPFS write that writes fewer bytes than requested is an error.** The byte count returned by the OPFS write call was ignored. A short or invalid count is now an I/O error, as it already was for reads.
- **Browser: tabs with the same configuration in a different key order can share a database.** The configuration was compared as text, so `{"a":1,"b":2}` and `{"b":2,"a":1}` were refused as different. Configurations are now compared with their keys sorted. Different settings are still refused.
- **Table names are no longer held for the life of the process.** Every table name was kept in a process-wide set of at most 4096 names. Each HNSW build creates a new graph table name, so after about 4,000 rebuilds (`rebuild_hnsw_indexes`, `rebuildVectorIndexes`, recreating vector indexes, or staged builds) every database in the process failed to create any table: "exceeded 4096 interned table names". Restoring a snapshot with thousands of tables did the same in one call. Table names are now used only for the operation that needs them; the limit is gone. Table names and the storage format are unchanged.
- **Index metadata no longer leaks between a collection and one whose name adds a trailing `:`.** Collection `b` read the index definitions of collection `b:` as its own. A vector index on `b:` made valid writes to `b` fail with a dimension mismatch, `listIndexes` on `b` listed `b:`'s indexes, and `rebuild_hnsw_indexes` failed. Each collection now reads only its own definitions. Collection names ending in `:` stay valid, and stored keys are unchanged. Because 0.13.3 also kept index data for those borrowed definitions under the other collection's name, creating an index now rebuilds its tables from scratch instead of adding to any that exist, so leftover entries from 0.13.3 never appear in results.
- **An index operation never acts on another collection's index.** Index keys are `"{collection}::{field}"`, so collection `b` with a field named `:x` and collection `b:` with field `x` share a key, for every index kind; so do compound fields `["x:", "y"]` and `["x", ":y"]` of one collection. Calls on `b` could reach `b:`'s index: `dropIndex(':x')` (and the text, compound and vector equivalents) deleted it, and `b:` could then count or find 0 documents for a matching filter until the database was reopened; creating an index on the shared key returned success without creating anything; and rebuilding, searching or checking the status of `b`'s vector index used `b:`'s. Each operation now checks that the stored definition belongs to its own collection and fields. Dropping or using another index's key reports that the index does not exist, and creating one is refused with an error that names the conflicting index. Stored keys are unchanged.
- **`close()` reports a failure to save batched writes.** With `flush_every_write: false` (`set_durability(true)` in Rust), writes are made durable only by `flush()` or `close()`. `close()` relied on the storage engine's own final commit, which discards a failure, so it returned success while the writes were lost (for example on a full disk). `close()` now flushes first and returns the storage error. The database is closed either way, and calling `close()` again returns success. Default durability is unchanged, and so is `close()` when every write is already durable. Rust `Database::close` and Node `close()` return the error; the C FFI `taladb_close` records it in `taladb_last_error`. The browser worker already flushed before closing and is unchanged.
- **A corrupt HNSW graph no longer panics on insert.** A stored graph node with fewer layers than a link to it (possible only in a damaged file or a crafted snapshot) caused an index-out-of-bounds panic when a vector was added next to it. The insert now fails with an error.
- **Dropping a vector index reports a storage failure.** A storage error while removing the index's legacy HNSW settings was ignored, which could leave those settings behind. The drop now fails and changes nothing.
- **Legacy (redb 2) file migration keeps every backup.** Migrating a file overwrote an existing `.v2.bak` copy, and the new copy was not synced before the original was rewritten. A new backup is now written to the first free name (`.v2.bak`, then `.v2.bak.1`, and so on), its contents are synced, and it gets the original's permissions.
- **Encryption: a new database's salt is saved durably before anything is encrypted with it.** On Node.js, React Native, the C FFI and Rust, the salt file was written without being synced. After a power loss or OS crash soon after an encrypted database was created, the data could be on disk while the salt was missing or empty. Without the salt the key cannot be derived, so that data was lost. A failed write also left a short salt file that blocked every later open. The salt is now written to a temporary file, synced, and renamed into place, and on Unix systems (Linux, macOS, iOS, Android) the directory is synced too, before anything is encrypted under it. If any step fails, the open fails and nothing is encrypted. If only the directory sync failed, the salt stays in place, and the next open syncs it again before it encrypts anything. (A filesystem that cannot sync a directory, such as some network or VM-shared folders, or a directory TalaDB may write to but not read, is not an error; there the rename is as durable as the filesystem makes it.) The order of these steps is tested on Linux and on macOS (APFS, exFAT and FAT32); iOS and Android run the same code but were not tested on a device, and power loss itself was not simulated. A message now names a short salt file and, when the database holds no data, says it can be deleted; a missing salt whose temporary file survived is pointed at. The salt is also read only after the database file is locked, so TalaDB opens of the same new database at the same time always use the same salt. (Another program that writes a salt file at that moment is not detected.) Windows has no directory sync in this path: the salt's contents are synced, and the rename is as durable as the filesystem makes it.
- **Browser: a lost encryption salt is reported, never replaced.** When the salt file of an existing encrypted OPFS database was missing or empty, the worker created a new random salt and saved it. The new salt derives a different key, so the open failed with a bare `aead::Error`, and the original salt file's name was now taken by a useless one. A salt is now created only together with a new (empty) database file. For an existing database, the open fails with "this database is encrypted but its salt file is missing", and nothing is created or changed. This also applies when the worker reopens the database after an OPFS I/O failure.
- **Browser: encryption errors say what went wrong, as on other platforms.** Opening a plaintext database with a passphrase reports "this database is not encrypted" and no longer leaves a salt file behind, and a wrong passphrase reports "wrong passphrase, or the file was not encrypted with it" instead of a bare `aead::Error`. The browser now uses the same checks as Node.js before anything is written. Encryption errors are never treated as storage I/O failures, so they do not reopen the database.
- **`compact()` compacts encrypted databases.** It returned success without doing anything, so the space freed by deletes was never reclaimed. Compaction moves stored pages without decrypting or re-encrypting anything; stored values and the salt are unchanged. It now also reports errors, for example when the database is closed.
- **Concurrent writers take turns again.** Since 0.13.2, when two or more threads wrote to one database at the same time (Rust threads, Node.js async calls, or background work through the C FFI), a thread that had just committed could start its next write ahead of a thread that was already waiting, many times in a row. Total throughput did not suffer, but a waiting write could be held back for a long time: in our runs on Linux CI runners with the default (immediate) durability and two to four busy writers, the slowest write took up to 2–6 s, where 0.13.1's slowest took at most 0.4 s (how large the difference was depended on the runner hardware). Writers that are waiting are now admitted in turn, as in 0.13.1. The order is the operating system's lock order, not a strict queue: no writer is guaranteed to go next, and on Windows one writer to an in-memory database was still seen committing many times in a row. Reads still never wait for writers. With one writer at a time, which includes the browser (its worker runs one operation at a time), nothing changes.
- **Node.js: Intel Macs and Linux arm64 can load `@taladb/node`.** `package.json` listed five platforms, but every release from 0.9.3 to 0.13.3 shipped binaries for only three (`linux-x64`, `darwin-arm64`, `win32-x64`), so `require('@taladb/node')` failed with "Cannot find module '@taladb/node-darwin-x64'" on Intel Macs, and the same for Linux arm64 (Graviton, Raspberry Pi 4/5, Docker on Apple Silicon). The release now builds all five on matching machines, installs each packed tarball into an empty project and runs a smoke test there, and refuses to publish unless all five binaries are present and built for the right OS and CPU. That check, and checks of every other package, native library and release asset (versions, contents, and an install of the packed packages), now run before anything is published to crates.io, npm or GitHub; until now the Node.js binaries were checked only after the crate and `@taladb/web` were already published. npm now receives the package tarballs that were checked and installed, byte for byte; before, `taladb` and `@taladb/react` were packed and built again while being published.
- **React Native: `close()` reports a failure to save batched writes.** The 0.13.4 `close()` fix above reached the C FFI, but React Native discarded the error: with `flush_every_write: false`, `close()` resolved while the final flush had failed and batched writes could be lost. `TalaDBModule.close()` (and `db.close()` from `taladb`) now rejects with the storage error; on the raw JSI object, `close()` throws. The database is closed and its file released either way; `TalaDBModule.close()` can be called again (on the `taladb` database object, every call after close, including a second `close()`, rejects with "TalaDB database is closed", as before). When the runtime is torn down, or `initialize` reopens over a database that is still open, the old database is still closed without an error to report (iOS logs it).
- **React Native: a name containing a NUL character no longer reaches another collection.** The synchronous methods of the raw `@taladb/react-native` object passed strings to the engine as C strings, which end at the first NUL, so `insert('notes\0x', …)` wrote to `notes` and `deleteMany('notes\0', {})` emptied `notes`. Those methods now refuse a collection, field, query or operation name containing NUL, and `TalaDBModule.initialize` refuses such a database name or configuration (on iOS, `app.db\0x` opened `app.db`). The `taladb` client sends names inside JSON, which keeps the NUL, so there `notes\0x` is a different collection from `notes`, as on every other platform. A non-string name passed to the raw methods now throws a JavaScript error; before, it was undefined behaviour in the native code (an assertion failure in debug builds).
- **React Native: errors carry the engine's message.** `insert`, `find`, `update*`, `delete*`, `count`, `aggregate`, `listCollectionNames`, `userVersion`, `flush`, `compact` and the other synchronous methods threw only "taladb_find failed" and similar. They now append the engine's message ("taladb_find failed: invalid filter: …"), as the index, vector and search methods already did.
- **C FFI: malformed search options are an error.** `taladb_search_text` and `taladb_hybrid_search` (and `searchText`/`hybridSearch` through `taladb_call`) ignored `options_json` that was not valid JSON or had a known option of the wrong type (`{"rrfK":"60"}`, `{"candidates":-1}`), and searched with the defaults. They now fail with a message naming the problem. A NULL `options_json`, documented as allowed, made a successful call leave "required string argument is null" in `taladb_last_error`; NULL, `""` and `"null"` now mean "no options" with no error. Unknown option keys are still ignored.
- **React Native iOS: the xcframework's `Headers` hold only `taladb.h`.** The C++ sources that share `cpp/` with the header, including the Android-only `TalaDBJni.cpp`, were copied into every slice as headers. They were never compiled from there.
- **React Native: `rebuildVectorIndexes` is listed among the JSI object's properties.** It could be called, but `Object.keys(__TalaDB__)` omitted it.
- **`aggregate` decrypts field-encrypted values (Rust).** On a collection handle with `with_field_encryption`, `aggregate` ran every stage on the ciphertext: `$sum` over an encrypted field returned 0, `$group` by it put each document in its own group, `$sort` ordered by ciphertext, and returned documents contained ciphertext. Values are now decrypted before the first stage runs, as `find` does. A leading `$match` is still evaluated on stored values, as `find`'s filter is, so it cannot match an encrypted field by value (`$eq` never matches and `$ne` always does); a `$match` after another stage sees decrypted values.

### Behavior changes

- `close()` can now return an error under eventual durability (`flush_every_write: false`), when the final flush fails. Code that ignored `close()` results is unaffected; code that treats an error as "still open" should note that the database is closed regardless.
- Browser: after an OPFS I/O failure, the owner's epoch changes, so requests sent by other tabs under the old epoch are refused as "not executed", and their outstanding requests report an unknown outcome, as for any other change of owner.
- Browser: a non-owner tab whose takeover failed rejects calls at once instead of after the 30-second timeout.
- Creating an index whose key is already used by another collection's index (a collection name ending in `:` next to the same name without it, combined with a field name starting with `:`), or a compound index whose field list shares a key with another one, now fails with `InvalidOperation` instead of returning success without creating the index.
- `compact()` on an encrypted database now does the work it always promised: it takes time proportional to the database size, blocks other operations while it runs, and can return an error.
- Browser: opening an existing encrypted database whose salt is missing fails with a "salt file is missing" error instead of creating a new salt (the open failed in either case). Opening an existing but empty OPFS file with a passphrase and no salt also fails; delete the file to start over. The messages of other browser encryption errors changed as described above.
- Rust: `aggregate` on a field-encrypted collection handle returns decrypted values.
- With two or more threads writing at once to an in-memory database, or with `flush_every_write: false` (`set_durability(true)` in Rust), total write throughput is back at 0.13.1 levels. In our runs that is 12–45% lower than 0.13.3, which let one writer keep the write slot while others waited. In exchange, the slowest write in those runs took at most tens of milliseconds (0.13.3: up to 0.1–1.1 s), and reads running at the same time got more CPU time. On a file database with the default durability, total write throughput is unchanged.
- React Native: `TalaDBModule.close()` and `db.close()` can reject, and the JSI `close()` can throw, under eventual durability when the final flush fails (see Fixes). The database is closed regardless.
- C FFI and React Native: search options that are not valid JSON, not an object, or have a known key of the wrong type now fail instead of being ignored. The Swift and Kotlin packages pass them through and will report these errors once they use engine 0.13.4; for example a negative `candidates` there was ignored and will be an error.
- React Native: the raw synchronous methods refuse names containing a NUL character, `TalaDBModule.initialize` refuses such a database name or configuration, and a non-string collection or field name passed to the raw methods throws.
- When `close()` runs while several threads are waiting to write, the writers still waiting now get the "database is closed" error instead of each being let in first. Writes that were acknowledged are never lost, and `close()` no longer waits for every queued writer to commit.

### Performance

- No query, search or write workload is slower than in 0.13.3 by more than the release benchmark gate allows, on x86_64 or arm64 Linux, and every result (IDs, order, scores and counts) is unchanged. The exception is the write-throughput trade-off listed under Behavior changes, for two or more concurrent writers to an in-memory database or with `flush_every_write: false`.
- **Indexed equality `count` at 100,000 documents on arm64 Linux** (`doc/count_indexed_eq/100000`), slower than in 0.12.1 since 0.13.0, measured 0.97× against 0.12.1 in the 0.13.4 release benchmark run and 1.04× against 0.13.3, within the case's normal tolerance. The existing benchmark exception (up to 8% against 0.12.1, `benchmarks/gates/exceptions.json`) is unchanged and was not needed. x86_64 is unchanged.

### Known limitations

- The Swift (`taladb-swift`) and Kotlin (`taladb-kotlin`) packages do not yet report the `close()` error added in this release: they still discard a failed final flush under eventual durability. They will report it in a later package release built on engine 0.13.4.
- React Native was tested with React Native 0.83 (New Architecture) on an iOS simulator and an Android emulator, not on physical devices. React Native 0.73–0.75 remain within the supported range but were not tested for this release.
- Browser support was tested in Chrome, Firefox and WebKit through Playwright, and in Safari 27 on macOS; Safari on iOS was not tested.

### Documentation

- The encryption guide says what is not encrypted: index keys are the indexed values, full-text indexes store each word, and document IDs, collection names and value sizes are visible. It explains that a snapshot or export of an encrypted database is plaintext, that a backup must include the salt file, and that there is no built-in way to encrypt an existing database (the guide used to suggest "export/import"). The Node.js guide's backup section now says to copy the salt file. The Rust `export_snapshot` and `crypto::rekey` documentation state that snapshots are plaintext and that `rekey` needs exclusive access.
- The web guide describes storage eviction, the difference between crash recovery and eviction, the limits of `navigator.storage.persist()`, and keeping a backup.
- The web guide explains why a write with an unknown outcome must not be retried blindly, and how a stable application-chosen `_id` makes an insert safe to retry.
- The Node.js guide lists the five prebuilt platforms and the glibc 2.34 minimum, and says which releases lack Intel macOS and Linux arm64.
- The React Native guide describes closing and durability, and gives the actual storage locations (Application Support on iOS, the no-backup files directory on Android).
- The CLI guide says the CLI cannot open encrypted databases and has no `compact` command, and no longer shows a browser export through a nonexistent `TalaDbWeb.open()`; the feature overview's snapshot example uses `TalaDBWasm.openWithSnapshot`. The vector-search API page states the range of `topK` per binding.
- `packages/bindings/web/pkg` (the generated WASM package) is no longer committed. Build it with `pnpm --filter @taladb/web build` (or `pnpm build`) before running the browser tests.
- Corrected: `storageInfo()` reports `hnsw: true`; the raw snapshot example uses `TalaDBWasm.openInMemory()` (there is no `TalaDbWeb.open()`, and the raw handle cannot open an `openDB()` database); the IndexedDB fallback limit is 32 MiB, not "about 50 MB"; `flush_every_write: false` maps to redb `Durability::None`, not `Eventual`; and an OPFS file can grow until `flush()` under eventual durability.

No storage, index, full-text, vector, snapshot or encryption format changed, and the C ABI stays at version 2 (`TALADB_FFI_ABI_VERSION`); `taladb.h` changed only in comments. Rust MSRV stays 1.90, and cache budgets and durability defaults are unchanged. No migration or index rebuild is needed. 0.13.3 opens databases, indexes, snapshots and encrypted databases written or compacted by 0.13.4, so going back to 0.13.3 needs no migration; it brings back 0.13.3's behavior for the fixes above. One effect of going back: 0.13.3 again lists the index definitions of a collection whose name ends in `:` (such as `b:`) as those of the collection without it (`b`).

## 0.13.3 — 2026-11-21

A React Native iOS hotfix. In 0.13.2 (and in every release checked back to 0.12.0), `@taladb/react-native` could not be installed or built in an iOS app. Android, the core engine and every other binding are unchanged.

### Fixes

- **React Native iOS: `pod install` works.** The bundled `TalaDBFfi.xcframework` named its simulator library `libtaladb_ffi_sim.a` and its device library `libtaladb_ffi.a`. CocoaPods refuses an xcframework whose libraries have different names ("Unable to install vendored xcframework `TalaDBFfi` ... static libraries with differing binary names"), so `pod install` stopped before the app could build. Both libraries are now named `libtaladb_ffi.a`. The release workflow and `scripts/build-ios.sh` were both changed.
- **React Native iOS: the Android JNI file is no longer compiled.** The podspec compiled every file in `cpp/`, including the Android-only `TalaDBJni.cpp`, and the iOS build failed with "'jni.h' file not found". The podspec now excludes it.
- **React Native iOS: the module builds and runs on React Native 0.82 and later.** The iOS module reached the JavaScript runtime through `RCTCxxBridge`, the legacy bridge that React Native removed in 0.82, so it did not compile. With the New Architecture, it now receives the runtime from React Native's TurboModule manager: through `installJSIBindingsWithRuntime:callInvoker:` on React Native 0.77 and later, and through `installJSIBindingsWithRuntime:` on 0.75–0.76. For that, the module now implements `getTurboModule:` with the Codegen spec. Apps on React Native 0.73–0.81 with the New Architecture disabled keep the legacy bridge path. The podspec now calls `install_modules_dependencies`, which provides the Codegen header and the `RCT_NEW_ARCH_ENABLED` flag that selects the path.
- **`scripts/build-ios.sh` completes.** Its last step merged the device (arm64) and simulator (arm64 + x86_64) libraries into one flat `ios/libtaladb_ffi.a`. `lipo` cannot merge two arm64 slices, so the script failed after building the xcframework. That flat library was never published, and the step is removed.

### Documentation

- **React Native 0.78 and earlier need Metro package exports enabled.** `taladb` selects its React Native entry point through the `exports` field of its `package.json`, which Metro reads by default only from React Native 0.79. Without `resolver.unstable_enablePackageExports: true` in `metro.config.js`, Metro may resolve `taladb` to its Node.js entry point instead. The React Native guide shows the setting. This is an existing requirement; package resolution is unchanged.

## 0.13.2 — 2026-11-20

A stabilization release: two query speed-ups, seven correctness and reliability fixes, and six security fixes. The most important one stops an encrypted database from being damaged when it is opened without its passphrase. **If your app uses encryption, read "Encrypted databases opened without a passphrase" below.**

### Security

- **An encrypted database opened without its passphrase is no longer damaged.** In 0.13.1 and earlier, opening an encrypted database without a passphrase (`Database::open`, Node `open` without `passphrase`, React Native or FFI without `passphrase` in the config) read the encrypted schema-version record as plaintext version 1. It then ran the version 1 → 2 migration and committed a plaintext version record. From then on the correct passphrase could not open the database ("ciphertext too short"). This only committed when the database had no secondary index. With one, the migration failed and nothing was written. Now every open checks what is stored before it writes anything:
  - An encrypted database opened without a passphrase is refused with an `Encryption` error. Nothing is written.
  - A plaintext database opened with a passphrase is refused ("this database is not encrypted; open it without a passphrase"). No `.taladb-salt` file is created next to it. Before, a salt file was created and left behind.
  - An existing encrypted database whose `.taladb-salt` file is missing is refused. Before, a new salt was generated, which can never decrypt the existing data.
  - A file already damaged by an earlier release is refused with or without the passphrase, and the error points to these release notes. See "Encrypted databases opened without a passphrase" for the repair.
  - No marker or storage-format change was needed.
- **Deeply nested values no longer crash the process.** A document, snapshot or backup holding arrays or objects nested thousands of levels deep overflowed the stack and aborted the process. `Value` nesting is now limited to 128 levels (`document::MAX_VALUE_DEPTH`). A deeper value is refused on write. A stored one, from a file or snapshot written elsewhere, reads back as a `Serialization` error; the database still opens and nothing is written. Every binding already caps JSON input at 64 levels, so only Rust callers building `Value`s by hand can reach the new limit.
- **Node: a deeply nested or self-referencing argument no longer crashes the process.** The Node binding converted each JavaScript argument with napi-rs's recursive conversion, which has no depth limit and runs before TalaDB's 64-level check. On Node 22 (macOS x86_64), an object nested 10,000 levels deep, such as `JSON.parse` of a request body of about 50 KB, or an object that contains itself ended the process with a segmentation fault. Every argument of every method is now converted with a 256-level limit: a deeper or self-referencing argument is refused with an error ("invalid argument: value nested deeper than 256 levels") before anything past that depth is read. Arguments up to 256 levels convert exactly as before, and the 64-level limit on filters, documents and updates is unchanged. Only an argument between 257 levels and the old crash depth gets a different error message than before. The TypeScript declarations are unchanged.
- **C FFI: a background `find` or `findNearest` with a filter that is not valid UTF-8 now fails.** `taladb_find_start` and `taladb_find_nearest_start` treated such a filter as no filter and returned every document, or an unfiltered search. They now return NULL and set `taladb_last_error`, like the synchronous calls.
- **React Native: a method kept after the database object is collected no longer reads freed memory.** Every function on `global.__TalaDB__` held a raw pointer to its native object. Code such as `const { find } = __TalaDB__` could call `find` after the garbage collector had freed that object: a use-after-free. Each function now keeps the object alive, so the database closes on an explicit `close()` or when the last reference is collected.
- **React Native: invalid numbers are refused instead of cast.** `topK`, vector `dimensions` and `setUserVersion` converted any JS number straight to an unsigned integer, which is undefined behavior in C++ for NaN, an infinity, a negative number or one too large. Those now throw an error. A non-number `setUserVersion` argument hit an assertion; it also throws now. Every in-range number converts as before, and fractions still truncate. A `number[]` query vector holding a finite value outside the 32-bit float range now throws as well.

### Performance

- **`count` on a filter an index fully answers** (a scalar range, `$in`, a multi-bound `$and` on one indexed field that never held an array, or compound equality) now counts index keys and never reads a document. `doc/count_indexed_range` takes 5–9% of its 0.13.1 time on Linux CI runners (x86_64 and arm64), 16–20× faster at 100,000 documents. Allocations at 100,000 documents fall from 78 MB to 1.9 KB.
- **An aggregation that starts with `$match` followed by `$group`** now decodes only the fields the filter, the group key and the accumulators read. `doc/aggregate_group` takes 45–72% of its 0.13.1 time on Linux CI runners. Peak memory at 100,000 documents falls from 90.8 MB to 15.7 MB (local x86_64). Every other pipeline shape is unchanged.

### Fixes

- **Restored snapshots are migrated like opened files.** `restore_from_snapshot`, and the browser's IndexedDB fallback that uses it, copied an old snapshot's tables without running the built-in migrations. A version 1 snapshot kept stale index keys, and an index-served `count` could return 0 where a file with the same contents returned 1. Restore now runs the same migration chain as opening a file, and returns a fully migrated database or an error. Restoring a version 1 snapshot is slower, because its indexes are rebuilt. The snapshot format is unchanged.
- **`updateMany`, `updateOne`, `deleteOne` and `deleteMany` choose their documents inside the write transaction.** They used to select matches in a separate read first. A matching document committed by another writer in between was skipped: `updateMany` left it unchanged, and `updateOne` or `deleteOne` returned `false` while a match existed.
- **Reads no longer wait behind a queued writer.** A writer waiting for the write slot blocked every new read until the active writer committed: in one test a read went from about 13 µs to 1.35 s. Reads now start at once. See "Known limitations" for the effect on write throughput.
- **`close` releases the file while collections and live queries are still held.** Dropping the database left the file open and locked while any `Collection` handle or watch existed. A reopen of the same path then failed with "Database already open", and a waiting watch never ended. `Database::close`, Node `close()` and FFI `taladb_close` now release the file. Afterwards every operation through a retained handle fails with "database is closed", and every watch ends with `WatchClosed`. Transactions already running finish first.
- **React Native: `TalaDBModule.close()` closes the database.** It only removed `global.__TalaDB__`, which left the file open and locked until the JavaScript garbage collector ran. An immediate `initialize()` of the same database failed with "Database already open". Close and reopen now work in sequence. A re-`initialize()` also closes the database it replaces.
- **Indexed equality returns each document once.** A document whose array held both `"a"` and a string starting with `"a\0"` was returned once per matching index key, up to four times in the tests. `find`, compound-index equality, and the counts reported by `updateMany`, `deleteMany` and `aggregate` were affected.
- **Aggregation is deterministic over `$or`, multi-field `$and` and full-text plans.** These plans fetched documents in hash-set order, which changed from call to call. `$push`, `$addToSet`, `$first`, `$last`, tie-breaking `$min`/`$max` and the last bits of a float `$sum` could differ between identical calls. Documents are now fetched in `_id` order, the order a full scan uses, so the indexed and unindexed results match exactly. `doc/aggregate_group` became 9–16% faster as a side effect.

### Behavior changes

- Opening an encrypted database without its passphrase, or a plaintext one with a passphrase, now fails instead of succeeding (see Security). Code that relied on the old silent behavior gets an `Encryption` error.
- An index-covered `count` no longer reads documents. On damaged storage: an undecodable document under a matching key is counted, an undecodable index key is an error, and an index key with no document is counted. Healthy databases count exactly as before.
- An `updateOne` or `deleteOne` that matches nothing now briefly opens, and rolls back, a write transaction. It therefore waits for the write slot like any other write.
- After `close`, retained collection handles fail instead of keeping the file open (Rust, Node, FFI, React Native).
- Counts reported by `updateMany`, `deleteMany` and `aggregate` drop where the duplicate-match bug inflated them.
- Order-dependent aggregation results over `$or`, multi-field `$and` and full-text plans may differ from a given 0.13.1 result, and are now the same on every call.
- New public Rust API, all additive: `Database::close`, `StorageBackend::close` (with a default that does nothing), and `document::MAX_VALUE_DEPTH`.

### Encrypted databases opened without a passphrase (0.13.1 and earlier)

A file damaged as described under Security has intact encrypted documents and one plaintext record: the schema version. 0.13.2 refuses to open it in either mode, with an error naming this damage, and writes nothing. The repair puts an encrypted version record back.

**The repair exists only as Rust code using the `taladb` crate.** No Node, browser or React Native API can repair a file. A database in browser storage (OPFS or IndexedDB) cannot be repaired this way.

**Before you start:**

1. Stop every process that uses the database. The file is locked while open.
2. Copy both the database file and its salt file, `<database file>.taladb-salt` (for example `app.redb.taladb-salt`), somewhere safe. Keep the copies until the repaired database has opened and you have checked your data.
3. You need the passphrase and the **original** salt file. If the salt file was lost or replaced, the key cannot be derived and the data cannot be recovered with this procedure.
4. Use `taladb` 0.13.2 with the `encryption` feature, plus `postcard = { version = "1", features = ["alloc"] }`.

**Repair:**

```rust
use std::path::Path;
use std::sync::Arc;

use taladb::crypto::{EncryptedBackend, MIN_PBKDF2_ITERATIONS, derive_key};
use taladb::engine::{RedbBackend, StorageBackend};
use taladb::index::{META_VERSION_KEY, META_VERSION_TABLE};
use taladb::{CURRENT_SCHEMA_VERSION, Database, TalaDbError};

fn repair(db: &Path, salt_file: &Path, passphrase: &str) -> Result<(), TalaDbError> {
    let salt = std::fs::read(salt_file).map_err(|e| TalaDbError::Storage(e.to_string()))?;
    let key = derive_key(passphrase, &salt, MIN_PBKDF2_ITERATIONS)?;
    let raw: Arc<dyn StorageBackend> = Arc::new(RedbBackend::open(db)?);
    let enc = EncryptedBackend::new(raw, key);

    // 1. Decrypt every document. This proves the passphrase and the salt, and
    //    that no collection holds plaintext documents. On any error, stop:
    //    nothing has been written.
    {
        let txn = enc.begin_read()?;
        for table in txn.list_tables()? {
            if table.starts_with("docs::") {
                txn.scan_all(&table)?;
            }
        }
    }

    // 2. Write the schema version back, encrypted.
    let mut txn = enc.begin_write()?;
    txn.put(META_VERSION_TABLE, META_VERSION_KEY, &postcard::to_allocvec(&CURRENT_SCHEMA_VERSION)?)?;
    txn.commit()?;
    drop(enc);

    // 3. Check that the passphrase opens it again.
    Database::open_encrypted(db, passphrase)?.close()
}
```

**Limitations:**

- **The repair cannot fix a file that later received plaintext writes.** After the damage, a 0.13.1 open without the passphrase could still add plaintext documents. Step 1 then fails ("unsupported encrypted-value format version 0x1a") and nothing is written. No tool here separates such a mixture: restore the copy you made before the damage, or export the readable data by other means.
- If you use Rust `Database::open_with_migrations`, your own migrations share the schema-version record. Write the version your last applied migration reached instead of `CURRENT_SCHEMA_VERSION`. The damaged record no longer holds it. Bindings' `userVersion` is stored separately and is unaffected.
- **Detection reads only the first document of each collection.** It catches the damage, and later plaintext writes whose `_id` sorts after the encrypted documents (the usual case, since generated ids increase with time). It does **not** catch:
  - plaintext documents whose `_id` sorts before every encrypted document in the collection, such as an older caller-supplied or synced `_id`;
  - a damaged database with no documents, for example one with only indexes or one whose documents were all deleted.

  In those cases a plain open succeeds, as it did in 0.13.1, and an open with the passphrase reports "this database is not encrypted". For the first case, step 1 of the repair fails safely. For an empty database, the repair works.

### Known limitations

- **`export_snapshot` / `exportSnapshot` of an encrypted database writes a plaintext snapshot.** Treat snapshots and backups of encrypted databases as unencrypted data.
- **Reads no longer wait for writers, at some cost to write throughput under heavy read load.** In local x86_64 measurements (4 cores), an in-memory database with 4 busy readers and 2 writers completed 44% fewer writes per second than 0.13.1, and the 99th-percentile write latency was 4.3× higher, while reads per second rose 4.5×. Without that read load, in-memory write throughput is unchanged. For file-backed databases, write throughput is unchanged and 99th-percentile write latency was 1.35–2.5× higher. Linux mixed read/write timings were not measured.
- `compact()` on an encrypted database does nothing and reports success.
- `aggregate` does not decrypt field-encrypted values (Rust API).
- In the browser, a wrong passphrase reports a bare `aead::Error` rather than the "wrong passphrase" message other bindings give.

### Known regressions

- **Indexed equality `count` at 100,000 documents on arm64 Linux** (`doc/count_indexed_eq/100000`) is still about 5% slower than in 0.12.1, as in 0.13.0 and 0.13.1. The 0.13.2 release benchmark run measured 1.055× against 0.12.1 and 0.999× against 0.13.1. It stays within the existing benchmark exception (up to 8%, `benchmarks/gates/exceptions.json`), which is unchanged. x86_64 is unchanged.

No storage, index, snapshot or vector format changed, and the C ABI stays at version 2 (`TALADB_FFI_ABI_VERSION`). Rust MSRV stays 1.90, and cache budgets and durability defaults are unchanged. No index rebuild is needed, except that restoring a version 1 snapshot rebuilds its indexes. Because no format changed, 0.13.1 opens files written by 0.13.2. Going back to 0.13.1 brings back the behavior fixed above, including the damage from opening an encrypted database without its passphrase.

## 0.13.1 — 2026-11-15

### Fixes

- **Browser ownership handover no longer stalls behind queued requests.** When a tab took over storage from an owner that had closed or been terminated, each request already queued in that tab waited out the 30-second reply timeout before the takeover could open storage — about a minute with two queued requests. Those requests now reject at once with `request was not executed`, which is safe to retry, and the takeover completes immediately. A request that was already in flight still rejects with an unknown outcome and is never replayed.
- **A default-durability IndexedDB write whose snapshot fails now says its outcome is unknown.** The write is already applied in memory, so a later successful `flush()` persists it and reopening discards it. The error was the bare storage error (for example `QuotaExceededError`), which read as a definite failure and invited a duplicate retry. The original error text is kept in the message.
- **Text search returns the same scores and order for the same query on the same data.** A document's BM25 score is the sum of its matching terms' contributions. The terms were added up in hash-map order, which changes from call to call, and floating-point addition depends on order. For a document matching three or more query terms, identical `searchText` calls could return scores that differed in the last bit. Documents scoring within that margin of each other could swap places, which also moved the `topK` cut-off and the text ranks used by hybrid search. Terms are now added in a fixed order. Scores are the same BM25 values as before, possibly differing in the last bit from a given earlier result. Queries with one or two terms are unaffected. Indexes are unchanged and no rebuild is needed.
- **Calling `create_vector_index` again with HNSW options no longer leaves the old graph in the vector cache.** The call rebuilds the graph of an existing index, as `rebuild_vector_index` does, but did not evict the graph it replaced. That entry could never be served again. Until something else pushed it out, it held cache budget, and, because the cache keeps no partial exact-search blocks while a graph is resident, exact searches on indexes larger than the cache went back to decoding every vector on every query. The call now evicts the field's cached graph and vectors, as `rebuild_vector_index` does. Results were never affected.

### Dependencies

- `Cargo.lock` now records `quinn-proto` 0.11.19, `quinn-udp` 0.5.16 and `rustix` 1.1.6, for RUSTSEC-2026-0523, -0524, -0538 and -0486. None of them is built into a published crate, package or binary: `quinn` is an optional `reqwest` dependency that no build here enables, and `rustix` is reached only through a test dependency. No dependency was added or removed.

### Known regressions

- **Indexed equality `count` at 100,000 documents on arm64 Linux** (`doc/count_indexed_eq/100000`) is still about 5% slower than in 0.12.1, as in 0.13.0. The 0.13.1 release benchmark run measured 1.053× against 0.12.1 and 0.993× against 0.13.0. It stays within the existing benchmark exception (up to 8%, `benchmarks/gates/exceptions.json`), which is unchanged. x86_64 is unchanged.

No public API, configuration option, storage, index, snapshot or vector format, or C ABI (`TALADB_FFI_ABI_VERSION` 2) changed. Cache budgets, durability defaults and Rust MSRV 1.90 are unchanged, and no index rebuild is needed. 0.13.0 opens databases, indexes, graphs and snapshots written by 0.13.1, so going back to 0.13.0 needs no migration or rebuild; it brings back 0.13.0's behavior for the fixes above.

## 0.13.0 — 2026-10-29

### Performance

- **Two-sided indexed ranges** (`{ n: { $gte: x, $lt: y } }`) on a field that has never held an array now scan only the index keys inside the window. Before, they collected the IDs of both open-ended halves and intersected them. With 100 matching documents, the cost no longer grows with the collection, and the memory the query allocates falls by 81% at 10k documents and 97% at 100k. Fields that hold arrays keep the previous plan, because different array elements can satisfy each bound.
- **Exact cosine search** on a vector index whose decoded vectors are retained in the cache no longer recomputes each stored vector's norm on every query. The norm is computed once, when the vectors are decoded, and scores are bit-for-bit identical. At 10,000 × 384-d vectors, an exact search takes 35–41% less time on Linux CI runners (x86_64 and arm64). Dot-product and Euclidean indexes, and indexes too large for the cache, are unchanged. The cached norms add 4 bytes per vector to the cache: a cosine block whose norms would not fit keeps its vectors without them and scores as before.
- **Sorted pages on an indexed field** (`find` with `sort` and `limit`, or an aggregation that starts with a bounded `$sort`) no longer copy the whole index into memory. Results are unchanged.
  - The engine checks with a few index reads that the index order is the sort order. It no longer walks every entry to check.
  - An ascending page stops reading the index at its end: a 10-row page of a 100,000-document collection went from 10 ms to 19 µs (local x86_64).
  - A descending page still reads every index key but keeps only what can reach the page: the same page takes 26–37% less time.
  - Memory is bounded by `skip + limit`, even for a run of equal values spanning the collection.
  - With `find`, documents before `skip` are no longer decoded.
  - Fields the index cannot order — missing values, arrays, mixed integers and floats, NaN or zero floats, field encryption — still scan and sort.
- **Selective unindexed queries** (`find`, `findOne`, paged or sorted `find`, and an aggregation that starts with `$match`, when no index serves the filter) now decode only the fields the filter reads, and decode the rest of a document only when it matches. On documents carrying a 1 KiB string, a query that matches nothing takes 44–52% less time on Linux CI runners (x86_64 and arm64) and allocates 2 instead of 12 times per document. The scan watches its match rate, and goes back to decoding whole documents when most of them match or when the filter reads most of each one, so broad scans cost what they did. Results, their order, and the errors returned for damaged records are unchanged.
- **Unindexed `count`** already decoded only the filtered fields. It is now 20–27% faster, because field names are no longer hashed and the document id is no longer copied. The matching step of `updateMany`, `deleteMany` and filtered vector search uses the same decoder; their total time, dominated by other work, did not measurably change.
- **ANN vector search** takes its candidates' vectors from the decoded vectors that an unfiltered exact search has cached for the field, when they come from the same data, instead of reading each candidate from storage. Scores and results are unchanged. With such vectors cached, a search over 10,000 × 384-d vectors at the native 64 MiB budget took 8–16% less time on arm64 Linux CI runners across the release benchmark runs, depending on `efSearch` (100 to 400). x86_64 runners, which are noisier, measured 7–19% less, except for one run in which the `efSearch` 100 comparison was lost in noise. The cache is usually empty when ANN runs: only an unfiltered exact search fills it, and any write or graph build makes it unusable. Searches without it are unchanged.
- **Exact vector search on indexes larger than the cache** no longer decodes every stored vector on every query. When a field's decoded vectors do not fit the cache budget, the first unfiltered exact search keeps as many of them as fit in otherwise unused cache memory. Later searches read those from memory and decode only the rest. Scores and results are bit-for-bit identical. These partial blocks never displace other cached data. They are not kept while an HNSW graph is cached, and they are given up first when the cache needs room, so ANN search is unchanged. Indexes that fit the cache, and indexes of which less than an eighth would fit, behave as before. Default budgets are unchanged. Whether this helps depends on how often the vectors change between searches:
  - **Read-mostly workloads** gain. At 10,000 × 384-d vectors and the 8 MiB budget used on phones and in the browser, a repeated exact search takes 38–51% less time than in 0.12.1 on Linux CI runners (x86_64 and arm64), and 17–19% less in the browser (headless Chromium) at a 1 MiB budget.
  - **The search that fills the cache costs more.** The first unfiltered exact search after the database is opened, or after memory pressure has emptied the cache, builds the kept vectors in fresh memory. In local x86_64 measurements it took 18–34% longer than before after opening, and up to about twice as long after a memory-pressure cycle or for a second vector field at 8 MiB.
  - **Write-heavy workloads** pay for it. Any vector write makes the kept vectors stale, and the next unfiltered exact search rebuilds them, reusing the stale memory. When every vector write is followed by one exact search, that search takes about 15–17% longer at 64 MiB (50,000 × 384-d) and 10–14% longer at 8 MiB (10,000 × 384-d) than it would without partial retention (local x86_64). With two searches per write, total search time is lower at 64 MiB and about even at 8 MiB; with five, it is 21–44% lower.

### Fixes

- **Indexed queries on strings and byte arrays containing NUL characters** now return what an unindexed scan returns. In the index, `'a\0b'` is stored inside the key range of `'a'`. As a result, `{ s: { $gt: 'a' } }` missed every `'a\0…'` value, and `count({ s: 'a' })` counted them as well. With document ids starting with byte `0xFF`, which `deriveDocId` produces for about 1 in 256 keys, `$lt`/`$lte` bounds containing NUL could also miss shorter values, and a sorted page served from the index could put `'a'` after `'a\0b'`. `find`, `count`, `updateMany` and `deleteMany` were affected alike, as far back as 0.12.1 at least. The index format is unchanged and no rebuild is needed.
- A sorted page on a string field now falls back to scanning and sorting when the index walk reaches a value containing NUL in a collection where some `_id` starts with `0xFF`. Pages that never reach such a value, and every other collection, are still served from the index.
- **Sorting a field that holds NaN no longer panics.** The sort comparator called NaN equal to every number, which is not a consistent order, and the standard library's sort can detect that and panic ("user-provided comparison function does not correctly implement a total order"). It also compared integers with floats through a rounding conversion, so integers beyond 2^53 could sort out of numeric order depending on insertion order. Both affected `find` with `sort`, `$sort`, and `$min`/`$max`, and both date back to 0.12.1 at least.
- **Text and hybrid search no longer panic on NaN scores.** A very large `k1` (such as `3e38`) or opposite infinite RRF weights produce NaN scores, which the rankers compared the same inconsistent way. NaN scores now rank after every other; finite and infinite scores rank as before.

### Behavior changes

- Unsorted results of such a range now come back in index order (by value, integers before floating-point numbers, then `_id`) instead of an order that differed between runs. An unsorted `limit` therefore selects a different, now stable, subset. Sorted queries return exactly the same results as before.
- **Where NaN sorts.** Every NaN, of either sign, now sorts after every number (`Infinity` included) and before strings, equal to every other NaN and ordered by `_id`. Before, its position depended on the input order, or the sort panicked. `$max` of a group holding NaN is now NaN, and `$min` passes over it; before, the result depended on which document came first.
- **Integers beyond 2^53 against floats.** Numbers compare by exact value: `2^53 + 1` now sorts after the float `2^53` instead of tying with it, and `i64::MAX` before the float `2^63`. Orders among other numbers, and the tie of `-0`, `0` and integer `0`, are unchanged.

### Known regressions

- **Indexed equality `count` at 100,000 documents is up to 6% slower on arm64 Linux** than in 0.12.1, about 2.5 µs per call (`doc/count_indexed_eq/100000`). The code on this path is not slower: the difference follows how the compiler lays out the binary. 0.13.0's engine source measured 2% slower, and the version-number change alone added 3%. x86_64 is unchanged. The release performance gate accepts this case on arm64 up to 8% slower than 0.12.1 (a benchmark exception in `benchmarks/gates/exceptions.json`). Every other case still has to pass the gate as before.

Existing public operations, document/index/snapshot/vector formats, cache defaults, and Rust MSRV 1.90 are preserved. 0.12.1 opens databases, indexes, graphs and snapshots written by 0.13.0, so going back to 0.12.1 needs no migration or index rebuild; it brings back 0.12.1's results for the fixes above.

## 0.12.1 — 2026-10-22

- Validate bulk mutation counts before commit in Node, WASM, and direct C bindings. An unrepresentable result rolls back document, index, statistics, and audit changes without emitting a watch event.
- Correct FTS statistics for tokenless documents, reject malformed statistics, and validate snapshot boundaries during restore.
- Bound index-backfill and bulk-mutation intermediate buffers, reduce query result retention, and preserve single-transaction atomicity and existing query ordering.
- Share filter/update parsing across bindings and preserve useful worker parser error messages.
- Update the locked QUIC/TLS dependencies to patched versions and replace the unmaintained YAML parser dependency chain with a configuration-compatible maintained fork.
- Add regression coverage for count overflow/rollback, concurrent candidate invalidation, parser parity, index/query consistency, snapshots, and YAML configuration compatibility.

Existing public operations, document/index/snapshot/vector formats, cache defaults, and Rust MSRV 1.90 are preserved. Platform runtime validation and constrained-memory deployment limits remain release prerequisites.

## 0.12.0 - 026-10-03

### Performance

- **Shared cache budget:** one configurable budget now covers exact vectors and HNSW graphs (8 MiB on Android, iOS and WASM; 64 MiB elsewhere), with clock eviction within graphs and LRU between indexes.
- **Adaptive budgets:** Node, WASM and FFI can size budgets from host memory hints and react to moderate or critical memory pressure, recovering afterwards. Fixed budgets still take precedence.
- **Bounded search memory:** ANN walks reserve memory before allocating. A walk that cannot fit falls back to exact search on the same snapshot (`execution.reason: "memoryBudget"`).
- **Filtered vector search:** filters resolve from secondary-index keys where possible, choose the cheapest intersection strategy, and stream large matches instead of holding every ID. Grouped results keep only the requested page.
- **Binary-quantized HNSW:** queries keep full precision during traversal, improving candidates without a rebuild, and construction compares packed codes directly.
- **Fewer HNSW allocations:** traversal reuses buffers, visited sets and heaps; resumable builds reuse decoded nodes between steps.

### Search and queries

- **Stopwords in ranked full-text search:** `searchText` and the text side of `hybridSearch` drop common English function words ("to", "the", "and", …) from the query. Under OR semantics a query like "kind to a classmate" matched every document containing "to"; every app had to strip these itself. Filtering happens at query time only, so existing FTS indexes need no rebuild, and a query made only of stopwords is searched as typed. Turn it off with `stopwords: false` in the BM25 options (Node, web, FFI, Kotlin) or `Bm25Params { stopwords: false, .. }`. Rankings for queries that contain stopwords change.
- **Projection can exclude fields:** `FindOptions` gains `exclude`, the complement of `fields`, for leaving out one large field such as an embedding. `_id` is always returned.
- **Projected live queries:** `Collection::watch_with_options` and the C FFI's `taladb_watch_with_options` apply `FindOptions` to every snapshot, so a screen watching documents that carry embeddings no longer receives every vector on every write. `taladb_watch` is unchanged and now delegates to it. The FFI `find` operation accepts the same `{"fields", "exclude"}` options. The additions are backwards compatible, so the ABI version stays 2.
- Rust callers that build `FindOptions` or `Bm25Params` with struct literals and no `..Default::default()` must add the new fields.

### Other

- The engine is now the `taladb` crate on crates.io, usable as the local database of any Rust application.
- Fixed retained HNSW nodes surviving graph replacement.
- Fixed indexed two-sided ranges on arrays and inclusive bounds at signed zero.
- Node now rejects malformed opening configs instead of ignoring them.
- Added browser worker/OPFS benchmarks (phone-sized budgets, reopen, latency, filtered recall, memory pressure) and native CI comparisons for filtered search, quantized recall and builds.

## 0.11.9 — 2026-10-02

Groundwork for first-party Kotlin and Swift packages that wrap the C FFI directly, without React Native. Those packages live in their own repositories (`taladb/taladb-kotlin`, `taladb/taladb-swift`) and consume prebuilt libraries from the GitHub release, so the C interface now carries an explicit version.

- **Breaking for C callers (ABI version 2):** `taladb_create_index`, `taladb_drop_index`, `taladb_create_compound_index`, `taladb_drop_compound_index`, `taladb_create_fts_index` and `taladb_drop_fts_index` return `int32_t` (1 on success, -1 on error) instead of `void`. Four of them discarded the core's error outright and the compound pair failed silently on a malformed field list, so dropping an index that did not exist "succeeded" through the FFI while the same call threw from Node.js and from the binding's own async path. The React Native HostObject now throws on these failures, which brings its synchronous index methods in line with every other binding.
- Added `taladb_ffi_abi_version()` and the `TALADB_FFI_ABI_VERSION` constant. A wrapper built in another repository compiles against one release's header and may load another release's library; a changed signature links fine and corrupts the stack at run time, so each wrapper checks this once at load.
- Added `taladb_call(handle, op, args_json)`, the synchronous twin of `taladb_call_start`. It runs the same operation table on the calling thread, which gives callers that do their own threading every operation — including `listIndexes` and `vectorCommand`, which had no direct export — without a job handle to poll.
- Added live queries to the C FFI: `taladb_watch`, `taladb_watch_next` and `taladb_watch_close`, built on the core's event-driven `WatchHandle`. `taladb_watch_next` waits with a timeout, so a caller can stop a subscription without a write arriving; writes since the last call coalesce into one snapshot. No binding used `WatchHandle` before — the TypeScript client polls `find` every 300 ms — so the Kotlin and Swift packages are its first consumers. Added `WatchHandle::next_timeout` to the core for this.
- Fixed live queries ending silently after a burst of writes. When more than 64 writes landed before a subscriber read, `notify` dropped the subscriber, and its next read failed with `WatchClosed`. Events carry no payload and every read re-runs the query, so a full channel already guarantees the subscriber wakes to the latest state; it is now kept, which is what the module documentation already promised.
- Fixed `taladb_find_nearest`, `taladb_search_text` and `taladb_hybrid_search` treating a filter that was not valid UTF-8 as no filter, matching every document instead of failing. A NULL filter — which does mean "no filter" — also left a "required string argument is null" message in `taladb_last_error` after a call that succeeded.
- Moved the FFI crate from `packages/bindings/react-native/rust` to `packages/bindings/ffi`, since it now has three consumers. The canonical header is `packages/bindings/ffi/include/taladb.h`; the React Native package keeps a byte-identical copy because an npm package cannot reach outside its own directory. `packages/bindings/ffi/scripts/gen-header.sh` writes both, and CI fails if either is stale.
- Added a compile-time assertion that the FFI handle is `Send + Sync`, and a test driving one handle from eight threads. React Native only ever called a handle from the JS thread, so nothing enforced what the native wrappers depend on.
- The release now builds `TalaDBFFI-<version>.xcframework.zip` for the Swift package — iOS device, iOS simulator and macOS slices, with `taladb.h` and a `module.modulemap` so Swift can `import TalaDBFFI` — attaches it with its SwiftPM checksum, and notifies `taladb/taladb-swift`. The React Native xcframework is unchanged.
- The release now attaches `taladb-ffi-android-<version>.zip` (the per-ABI `libtaladb_ffi.so` files and the header) with its SHA-256, and notifies `taladb/taladb-kotlin` when `NATIVE_PACKAGES_DISPATCH_TOKEN` is configured. The 16 KB page size link flag for the Rust Android library is now set in `.cargo/config.toml` rather than left to the cargo-ndk and NDK defaults, and the release build asserts the alignment with `readelf`.
- Gave `libtaladb_ffi.so` a SONAME on Linux and Android, through a `build.rs` that applies only to the FFI crate's own cdylib. rustc links a cdylib without one, so a library linked against it records the path it was handed: CMake passes an absolute path for an `IMPORTED` target, and the Kotlin package's JNI shim came out depending on the build machine's `/home/.../libtaladb_ffi.so`, which no device can load. The React Native glue links by name and was not affected.
- Stopped shipping unused `libredb-<hash>.so` files in the React Native package's `jniLibs`. `cargo ndk -o` copies every cdylib in the build, and redb 2.x — the legacy-migration dependency — declares one; `libtaladb_ffi.so` links redb statically and never loads it, so each Android app carried roughly 500 KB of dead code per 64-bit ABI.
- Fixed the remaining cause of the flaky `starting_more_jobs_than_the_cap_is_refused_not_piled_up` test. The 0.11.8 fix serialised the tests that spawn jobs through `spawn_job`, but three more start real jobs through `taladb_call_start` and still ran unserialised; they now take the same lock.

## 0.11.8 — 2026-09-20

- Roughly halved cosine vector scoring by splitting the fused dot-product-and-norm pass into two loops. The two `[f32; LANES]` accumulators shared one loop body, which exceeded what LLVM's SLP vectoriser would hold in registers, so it emitted the whole reduction scalar — on aarch64 and wasm it produced almost no vector instructions at all. Splitting the passes costs one extra walk over data already in L1 and restores vectorisation on every target. `vector/score_one/Cosine` improved 53–62% across 128–1536 dimensions and end-to-end `vector/find_nearest` improved 45% at 1,000 vectors and 50% at 10,000, measured on x86_64; aarch64 and wasm were affected more severely and should gain at least as much. Dot and Euclidean scoring were already single-accumulator and are unchanged.
- Retained decoded HNSW nodes across queries instead of rebuilding the cache per query, cutting ANN latency by ~4.6x at 10,000 vectors (`efSearch` 100: 8.31 ms to 1.80 ms; `efSearch` 400, the 99.5%-recall setting: 25.00 ms to 5.92 ms). Recall is unchanged at every setting — this removes repeated storage reads and postcard decodes, which measured at ~97% of ANN query time against under 3% for scoring itself. The cache is shared by every collection handle from one database, pinned to the vector revision its graph was built against, and evicted explicitly on index create, drop and rebuild. A query borrows it out of the shared map rather than holding the lock for the duration, so concurrent queries on one graph do not serialise; the borrow is returned by `Drop`, which covers the several fallible steps inside the retry loop and an unwind alike. Returning it also checks the revision, so a rebuild that evicts and repopulates the slot while a query is still holding the older nodes is not undone by that query finishing. The per-graph budget is 64 MiB on native and stays 8 MiB on WASM, where holding tens of megabytes is not an option; the old 8 MiB bound was sized for a cache that lived for a single query and made a 10,000-vector graph fill, flush and refill.
- Fixed a flaky test in the React Native FFI crate. `starting_more_jobs_than_the_cap_is_refused_not_piled_up` fills the process-wide job cap to prove the next spawn is refused, but three other tests in the same binary also spawn jobs — run in parallel, another test holding a single permit meant the cap never filled, the job past it was accepted, and the assertion failed. It failed roughly two runs in three here while passing every time in isolation. The four tests that spawn jobs now share a mutex, which keeps the rest of the crate parallel; `--test-threads=1` would have made every test pay for one test's need for exclusivity. The job cap itself was never wrong, and this predates 0.11.8 — it is fixed here because it surfaced while verifying this release.

- No behaviour change to scoring: both totals are bit-identical to the fused loop, including on the length-mismatch path, and are pinned by tests against the previous implementation.
- Built the browser module with WebAssembly SIMD (`-C target-feature=+simd128`). The lane-split scoring loops had no vector instructions to compile into on the wasm baseline, so the browser was running them scalar and getting none of the benefit the native targets get for free. The feature is set in `.cargo/config.toml`'s `rustflags` array rather than a `RUSTFLAGS` environment variable, because the environment variable replaces that array instead of merging with it and would silently drop the `getrandom_backend` cfg the wasm build depends on. `wasm-opt` is given `--enable-simd` to accept the result.

  **This raises the browser floor.** A WASM module that uses SIMD does not instantiate on an engine without it, so the minimum is now Safari 16.4, Chrome 91 and Firefox 89 — SIMD support, not OPFS, now sets the floor for every storage backend. The support tables in the web guide and the `@taladb/web` README previously disagreed with each other (16.4+ versus 15.2+) and have both been corrected.

## 0.11.7 — 2026-09-15

- Removed `android.permission.INTERNET` from the React Native binding's manifest. The manifest merger granted it to every consuming application, so an app that never opens a socket still shipped — and had to justify on its store listing — a network permission it did not use. The sync feature that once needed it was removed in 0.11.0; the binding opens no socket and the FFI crate pulls in no network dependency. Apps that need the permission can declare it themselves.

## 0.11.6 — 2026-09-14

- Fixed `libtaladb_jsi.so` being linked with 4 KB page alignment, which made any app bundling the React Native binding fail Google Play's 16 KB page size requirement for Android 15 and later, and prevented it loading at all on a 16 KB device. The C++ glue now links with `-Wl,-z,max-page-size=16384` explicitly; the prebuilt Rust libraries were already aligned.
- Stopped the Android binding pinning `ndkVersion` to r27 unconditionally. It now honours `ext.ndkVersion` from the consuming app's root `build.gradle` — which the React Native template sets — and falls back to r27.1 only when the app declares none. Pinning it forced every consumer onto an NDK whose default page alignment is 4 KB, regardless of what the rest of their application was built with.

- Added a CI check that links the Android glue against NDK r27 and asserts the result is 16 KB aligned. The existing job compiled both translation units but never linked them, so the defect above passed every check it had.

No API, storage-format or behaviour change: this is a link-time fix. Android consumers should rebuild to pick it up; a clean build of the `:taladb_react-native` module is needed because the object is cached per CMake configuration.

## 0.11.5 — 2026-09-13

- Raised HNSW recall by building layer 0 with `M_max0 = 2M` links, matching the algorithm and the pruning limit the same function already applied; recall@10 rose from 91.5% to 97.5% at efSearch 100 over 2,000 vectors, and from 93.5% to 99.5% at efSearch 400 over 10,000.
- Cut HNSW graph construction time by roughly 12%: 12.0s to 10.8s at 2,000 vectors and 155s to 136s at 10,000, both at 384 dimensions.
- Removed a heap clone of the stored vector on every distance computation by borrowing from the graph's decoder instead of returning an owned copy.
- Cached each node's squared norm so cosine scoring no longer recomputes it per comparison, and replaced SipHash with a multiplicative hash for internal graph node ids.
- Shared one node cache across an insert's two readers, across its back-linking pass, and across ANN retry attempts, removing repeated storage reads and decodes of nodes already in memory.
- Carried the full candidate set between layers during insertion instead of only the nearest, per Malkov/Yashunin algorithm 1.
- Added `cargo run -p taladb-core --example hnsw_profile` for measuring build time, query latency and recall against exact ground truth, with a cluster-spread argument for separating index quality from data difficulty.
- Documented the remaining graph-traversal cost and recall-at-scale gaps in the roadmap, and corrected a stale entry that described HNSW as available only in the Node binding.

No storage-format change: existing graphs open and search without a rebuild. Rebuilding an index built by an earlier version picks up the layer-0 improvement.

## 0.11.4 - 2026-09-12

- Added full-text, vector, hybrid, and aggregation queries to the React Native TypeScript surface.
- Replaced the memory-only `instant-distance` layer with portable, transactional HNSW graphs that persist and update on browser, Node.js, and React Native.
- Added configurable graph construction and query-time `efSearch`, exact rescoring, scalar/binary quantization, explicit exact/ANN modes, score thresholds, pagination, and grouping.
- Added persistent index status plus resumable, cancellable batch rebuilds with progress reporting; `db.rebuildVectorIndexes()` remains available for maintenance and legacy migration.
- Added filtered ANN as an explicit opt-in while keeping filtered queries exact by default, plus recall measurement against exact ground truth.
- Fixed the `build:cbindgen` script and config, which regenerated an unusable FFI header.
- Documented persistent HNSW lifecycle, mobile-safe rebuild scheduling, hybrid search, and package choice in the React Native guide.
- Added a CI job that compiles the React Native C++ glue and checks the generated FFI header.

## 0.11.3 — 2026-09-06

- Added authoritative single-owner browser storage and multi-tab RPC.
- Propagated IndexedDB and OPFS failures and bounded browser snapshots.
- Made schema, index, full-text, and vector reads snapshot-consistent.
- Bounded flat vector search memory and added exact fallback for stale HNSW indexes.
- Hardened mutation invariants, vector validation, and React Native async jobs.
- Expanded cross-runtime reliability tests and CI coverage.

## 0.11.2 — 2026-08-28

- Raised the Rust baseline to 1.90 and upgraded to redb 4.2 storage format v3.
- Added legacy storage migration and JSON-depth validation.
- Hardened vector limits, snapshots, passphrase handling, regex filters, and the C FFI.
- Improved array-index maintenance, OPFS validation, and React Native job limits.
- Added MSRV, fuzz, Wasm, and Miri checks.

## 0.11.1 — 2026-08-16

- Fixed Node adapter resolution in browser builds.
- Fixed shared database handling under React StrictMode.
- Fixed concurrent and duplicate hydration.
- Added document-ID validation and shared-handle reset helpers.

## 0.11.0 — 2026-08-15

- Removed sync, replication, conflict-resolution, and sync-backend APIs.
- Added change webhooks, queryable arrays, caller-supplied IDs, and `isPrimary()`.
- Renamed React `useMutation` to `useWrite` and config `sync` to `webhook`.
- Fixed browser multi-tab writes, live queries, owner handoff, and vector dimensions.
- Reduced unnecessary index rewrites.

## 0.10.2 — 2026-08-02

- Accelerated vector scoring, range scans, indexed queries, counts, and browser startup.
- Fixed LWW timestamp abuse, invalid regex handling, vector dimensions, and snapshots.
- Fixed large-number ranges, pagination overflow, React Native errors, and OPFS fallback.
- Improved storage error context, value APIs, benchmarks, lints, and crate documentation.

## 0.10.1 — 2026-08-01

- Added a decoded-vector cache for faster repeated flat search.

## 0.10.0 — 2026-07-25

- Added BM25 full-text search and ranked hybrid search.
- Added Node full-text APIs and richer schema downgrade controls.
- Upgraded full-text index storage.
- Fixed browser fallback values and migration write-back safety.

## 0.9.4 — 2026-07-13

- Added batched ID-based replication writes and deletes.
- Added live aggregation, derived IDs, cursor sync, coverage, and REST replication helpers.
- Added React and Next.js replication APIs.
- Fixed replication echo, configured collection resolution, and API documentation.

## 0.9.3 — 2026-07-12

- Added index-backed pagination and bounded top-K sorting.
- Added projection exclusion and deterministic sort ordering.
- Improved sort performance and union-field filter types.
- Fixed React hooks bypassing collection configuration.

## 0.9.2 — 2026-07-12

- Added import validation, quarantine, document versions, renames, and migrations.
- Added configurable durability, explicit flush, and native migration accessors.
- Applied migrations and validation consistently to reads and subscriptions.
- Fixed quarantine persistence and migration write-back behavior.

## 0.9.1 — 2026-07-12

- Added scoped React replication hooks.
- Added background prefetch for local replicas.

## 0.9.0 — 2026-07-11

- Added browser encryption, compound indexes, browser sync, and React Native sync plumbing.
- Added first-party Next.js sync support, React integration, examples, and end-to-end tests.
- Doubled flat vector-search throughput and bounded two-sided range scans.
- Fixed browser locking, encrypted cross-tab handling, cursors, Node opening, and bundling.

## 0.8.4 — 2026-07-11

- Added bidirectional Node sync and an HTTP sync adapter.
- Added aggregation across all runtimes.
- Added the MongoDB sync adapter.

## 0.8.3 — 2026-07-09

- Enabled HNSW in published Node binaries.
- Added Node and browser benchmark suites.
- Published benchmark results and tuning guidance.

## 0.8.2 — 2026-06-12

- Secured Studio binding, React Native filter parsing, encryption AAD, and ULID entropy.
- Fixed LWW, tombstone, CRDT, numeric-index, index-cache, and mutation races.
- Made audit writes atomic and rekey operations resumable.
- Added core live queries, atomic ID replacement, async Node writes, and primary-key plans.
- Aligned operators, errors, and index metadata across bindings.

## 0.8.0 — 2026-05-14

- Added field-level CRDT sync with deterministic clocks.
- Added grow-only set fields, incremental export, tombstones, and multi-replica merge.

## 0.7.10 — 2026-04-19

- Fixed React Native platform detection and Metro/Hermes bundling.
- Aligned the TypeScript adapter with the native JSI API.

## 0.7.9 — 2026-04-19

- Fixed Android native-library loading and Kotlin compilation.

## 0.7.8 — 2026-04-19

- Fixed React Native C++ header compilation.

## 0.7.7 — 2026-04-19

- Fixed the Android C++ runtime configuration.

## 0.7.6 — 2026-04-19

- Added the missing Android Gradle, codegen, and manifest configuration.

## 0.7.5 — 2026-04-19

- Moved runtime adapters to optional peer dependencies.
- Added a dedicated React Native export for Metro.

## 0.7.4 — 2026-04-18

- Added zero-copy `Float32Array` vector queries on React Native and Node.
- Added background vector and full-scan queries.
- Added React Native vector-index management.

## 0.7.3 — 2026-04-17

- Added database compaction across runtimes.
- Added Cloudflare Durable Objects and Bun support.
- Added the local Studio UI.
- Added Zod and Valibot collection validation.

## 0.7.2

- Added database rekeying and per-field encryption.
- Added append-only mutation audit logs and readers.

## 0.7.1

- Added query timeouts and tracing spans.
- Added snapshot and filter fuzz targets.

## 0.7.0

- Made collection creation fallible with eager name validation.
- Added encrypted-format migration and a snapshot size guard.
- Added structured tracing and bounded webhook workers.

## 0.6.1 — 2026-04-13

- Added automatic change timestamps, tombstones, and indexed change export.
- Added bidirectional Wasm changesets and collection listing.
- Added secondary-tab write propagation and debounced IndexedDB snapshots.
- Added tombstone compaction and sync type exports.

## 0.6.0 — 2026-04-12

- Added HTTP push sync.
- Fixed React Native Android and iOS native packaging.
- Fixed browser bundle resolution and pinned the Android NDK.

## 0.5.0 — 2026-04-12

- Added first-party React live-query hooks.
- Expanded package and release infrastructure.

## 0.4.0 — 2026-04-11

- Added full-text and HNSW vector indexes.
- Added index introspection and query-planner strategies.
- Fixed full-text parsing, index idempotency, and multi-tab OPFS locking.

## 0.2.1 — 2026-04-05

- Fixed ID-based sync, corrupted key handling, and encryption errors.
- Added index metadata caching and faster OR and full-text plans.
- Aligned adapter error reporting and watch backpressure.

## 0.2.0 — 2026-04-05

- Added flat vector indexes with cosine, dot-product, and Euclidean search.
- Added filtered nearest-neighbor search across browser, Node, and React Native.

## 0.1.2 — 2026-03-30

- Fixed release publishing being blocked by crates.io.

## 0.1.1 — 2026-03-30

- Fixed adapter bundling and a Rust lint.

## 0.1.0 — 2026-03-30

- Released the Rust core, CLI, and TypeScript packages.
- Added document queries, updates, indexes, full-text search, and live subscriptions.
- Added browser, Node, React Native, encryption, migration, and snapshot support.
