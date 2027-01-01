---
title: React Native Guide
description: Use TalaDB in React Native apps for on-device vector search, BM25 and hybrid retrieval, and document storage — no server required.
---

# React Native

Ship a vector and document database inside your mobile app. Store application data and embeddings from a local model, then run structured queries, [vector search](/api/vector-search), [BM25 full-text](/api/search), and [hybrid RAG retrieval](/api/search#hybrid-search) directly on the phone — private by default and available offline.

TalaDB runs natively on iOS and Android via a JSI integration — calls from JavaScript go directly into the Rust engine without bridge overhead or JSON serialisation on the hot path. Large reads and vector searches are dispatched to a background thread so they do not block the JS thread.


## Requirements

- React Native **0.73+** with New Architecture enabled. Tested with 0.73.11 and 0.83.4 on an iOS 18.2 simulator and Android 11 and 15 emulators, and 0.83.4 on one Android 16 phone (ARM64) and one iPhone 13 Pro with iOS 27. The versions between them were not tested
- iOS **15.0+** and Android 7.0+ (API 24). iOS versions before 18.2 were not tested
- Expo SDK **50+** (if using Expo)
- Xcode 15+ for iOS builds
- Android NDK **r27+** for Android builds

## Installation

```bash
pnpm add taladb @taladb/react-native
```

### iOS

```bash
cd ios && pod install
```

### Android

Gradle links the native library automatically. TalaDB needs `minSdkVersion` 24 or higher and NDK r27. The templates of older React Native versions set lower ones (0.73: `minSdkVersion` 21), so check both in `android/build.gradle`:

```groovy
minSdkVersion = 24
ndkVersion = "27.1.12297006"
```

### Metro (React Native 0.78 and earlier)

`taladb` selects its React Native entry point through the `exports` field of its `package.json`. Metro reads `exports` by default only from React Native 0.79. On 0.78 and earlier, Metro may resolve `taladb` to its Node.js entry point instead, and the bundle fails or loads the wrong build. Enable package exports in `metro.config.js`:

```js
const config = {
  resolver: {
    unstable_enablePackageExports: true,
  },
};
```

Merge this into your existing `metro.config.js` (for example, into the object you pass to `mergeConfig`). Do not replace your app's current configuration with it.

### Enable the New Architecture

TalaDB requires the New Architecture for its JSI integration.

**`android/gradle.properties`**
```properties
newArchEnabled=true
```

**iOS**: it is on by default from React Native 0.76. On 0.73 to 0.75, install the pods with it switched on:
```bash
cd ios && RCT_NEW_ARCH_ENABLED=1 pod install
```
Without it, the build fails with `'ReactCommon/RCTTurboModule.h' file not found`.

The templates of these versions also target iOS 13.4, and TalaDB needs 15.0. Raise it in `ios/Podfile`, and set the app target's **iOS Deployment Target** in Xcode to the same version:
```ruby
platform :ios, '15.0'
```
Otherwise `pod install` stops with "required a higher minimum deployment target". In an app that already has a `Podfile.lock` with TalaDB, it may only warn that the platform "may not be compatible".

**Bridgeless mode on React Native 0.73**: leave it off, as it is by default. TalaDB does not work with that version's opt-in bridgeless mode on iOS: calls fail with `TALADB_NO_BRIDGE`.

## Quick start

Call `TalaDBModule.initialize` once at app startup — before any component tries to use the database.

```ts
// App.tsx
import { TalaDBModule } from '@taladb/react-native'
import { openDB } from 'taladb'

await TalaDBModule.initialize('myapp.db')

const db = await openDB('myapp.db')
const users = db.collection('users')

await users.insert({ name: 'Alice', createdAt: Date.now() })
const all = await users.find()
```

That's it. The `taladb` package detects React Native automatically — the same code you write for the browser or Node.js works here too.

Import `openDB` from `taladb`, not from `@taladb/react-native`. The latter is the low-level binding: it installs the native module and exposes the raw JSI surface synchronously, without migrations, live queries, or schema handling. Use it directly only when you specifically want synchronous calls on the JS thread.

## Change webhook

Report every committed write to a backend over HTTP. Configure it on `openDB` —
not on `TalaDBModule.initialize`, which now carries only storage settings
(durability, encryption passphrase):

```ts
import { TalaDBModule } from '@taladb/react-native'
import { openDB } from 'taladb'

await TalaDBModule.initialize('myapp.db')

const db = await openDB('myapp.db', {
  webhook: {
    enabled: true,
    endpoint: 'https://api.example.com/taladb',
    headers: { Authorization: `Bearer ${myToken}` },
    exclude_fields: ['embedding'],  // omit large vector fields
  },
})
// Every write now fires an HTTP request after the commit
```

`POST` on insert, `PUT` on update, `DELETE` on delete. Delivery happens after the
commit on a bounded in-memory queue with 3 retries and exponential backoff
(200 / 400 / 800 ms) on 5xx and network errors. The write path is never blocked;
a saturated queue drops events rather than applying back-pressure.

Observe delivery health and drain before logout or backgrounding:

```ts
db.webhookStats?.()          // { pending, delivered, failed, dropped }
await db.flushWebhook?.(5_000)
await db.close()             // drains automatically
```

The webhook is a best-effort event stream, not a durable replication queue. A
crash can lose events and a retry can duplicate one; retries reuse `event_id`
and `Idempotency-Key` so the receiver can deduplicate. If events must survive
process termination, use an outbox or reconciliation pass.

Per-op endpoint overrides are supported:

```ts
const db = await openDB('myapp.db', {
  webhook: {
    enabled: true,
    endpoint: 'https://api.example.com/events',
    insert_endpoint: 'https://api.example.com/events/insert',
    update_endpoint: 'https://api.example.com/events/update',
    delete_endpoint: 'https://api.example.com/events/delete',
  },
})
```

Delivery runs in the `taladb` TypeScript client on `fetch`, so it behaves exactly
as it does on the browser and Node.js. See the
[Change Webhook reference](/api/webhook).

## Full example

```tsx
// App.tsx
import React, { useEffect, useState } from 'react'
import { View, Text, Button, FlatList } from 'react-native'
import { TalaDBModule } from '@taladb/react-native'
import { openDB, type Collection } from 'taladb'

interface Note {
  _id?: string
  text: string
  createdAt: number
}

let notes: Collection<Note>

export default function App() {
  const [items, setItems] = useState<Note[]>([])

  useEffect(() => {
    async function init() {
      await TalaDBModule.initialize('notes.db')
      const db = await openDB('notes.db')
      notes = db.collection<Note>('notes')
      await notes.createIndex('createdAt')
      setItems(await notes.find())
    }
    init()
  }, [])

  async function addNote() {
    await notes.insert({ text: `Note ${Date.now()}`, createdAt: Date.now() })
    setItems(await notes.find())
  }

  return (
    <View style={{ flex: 1, padding: 40 }}>
      <Button title="Add Note" onPress={addNote} />
      <FlatList
        data={items}
        keyExtractor={(item) => item._id!}
        renderItem={({ item }) => <Text>{item.text}</Text>}
      />
    </View>
  )
}
```

## Vector search

TalaDB supports on-device semantic search — store embeddings from a local ML model (Core ML, TensorFlow Lite) and search them without any server.

The API is the same one you use on the browser and Node.js: promise-based, with heavy work dispatched to a background thread by the native module rather than blocking the JS thread.

```ts
interface Article {
  _id?: string
  title: string
  body: string
  embedding: number[]
}

const articles = db.collection<Article>('articles')
await articles.createVectorIndex('embedding', { dimensions: 384 })

// Insert with an embedding from your on-device model
const embedding = await myModel.embed(content)
await articles.insert({ title, body: content, embedding })

// Semantic search
const queryVec = await myModel.embed(userQuery)
const results = await articles.findNearest('embedding', queryVec, 5)

results.forEach(({ document, score }) => {
  console.log(score.toFixed(3), document.title)
})

// Filtered vector search: metadata filter applied before ranking
const filtered = await articles.findNearest('embedding', queryVec, 5, {
  category: 'faq',
})
```

Passing a `Float32Array` as the query vector takes a zero-copy path across JSI.

### Persistent approximate search on mobile

React Native uses the same transactional HNSW implementation as browser and Node. Graph nodes and links live in the database; app restarts require no warm-up. Inserts, embedding updates and deletes maintain the index atomically.

```ts
await articles.createVectorIndex('embedding', {
  dimensions: 384, indexType: 'hnsw', hnswM: 16, quantization: 'scalar',
})
const results = await articles.searchVectors('embedding', queryVector, 10,
  { category: 'notes' }, { mode: 'ann', efSearch: 200, groupBy: 'parentId' })
```

Advanced vector operations use the native background executor. For a large rebuild or flat-to-HNSW promotion, use `rebuildVectorIndex` with `batchSize`, `onProgress` and `signal`; the default batch is 32 insertions and cancellation takes effect between batches. `beginVectorBuild`/`stepVectorBuild` let the app resume a persisted build after interruption. The existing graph stays available until the replacement commits.

Graph record caching is bounded at 8 MiB per operation. This excludes query queues, result documents, the database page cache and original vectors. Scalar/binary quantization compresses graph vectors; measure memory, recall and latency on your actual mobile devices. All scores are rescored from full precision originals.

The direct `@taladb/react-native` collection also exposes the asynchronous vector methods. Its legacy `createVectorIndex` and `upgradeVectorIndex` methods are synchronous; use batched `rebuildVectorIndex` when working with an existing large collection. See [the complete vector API](/api/vector-search).

### Keyword and hybrid search

BM25 full-text ranking needs an FTS index on the field:

```ts
await articles.createFtsIndex('body')

const hits = await articles.searchText('body', 'reset my password', 5)
```

`hybridSearch` runs both retrievers and fuses their rankings with reciprocal rank fusion. The two fail differently — keyword search misses paraphrases, vector search misses exact identifiers and rare proper nouns — so fusing them recovers both. It needs an FTS index on the text field and a vector index on the vector field:

```ts
const hits = await articles.hybridSearch(
  { textField: 'body', text: userQuery },
  { vectorField: 'embedding', vector: queryVec },
  5,
)

hits.forEach(({ document, score, textRank, vectorRank }) => {
  // textRank / vectorRank are null when that retriever did not return the row
  console.log(document.title, textRank, vectorRank)
})
```

The fused `score` is meaningful only as an ordering inside one result set — it is not a similarity or a confidence.

## Where data is stored

| Platform | Location |
|---|---|
| iOS | Application Support (`NSApplicationSupportDirectory`), excluded from backup. A database left in `Documents` by an older release is moved there on `initialize`. |
| Android | `Context.getNoBackupFilesDir()` (app-private, excluded from Auto Backup). A database left in `getFilesDir()` is moved there on `initialize`. |

No special permissions are required on either platform.

## Closing and durability

`db.close()` (and `TalaDBModule.close()`) closes the native database and
releases its file, so the same name can be opened again.

With the default durability every write is synced before it is acknowledged,
and close has nothing left to sync. With `{"durability":{"flush_every_write":false}}`
in the `initialize` config, writes are batched and `await db.flush()` is the
durability barrier. Close flushes what is still batched; if that final flush
fails, close **rejects** — the database is closed anyway, and writes since the
last successful `flush()` may not be durable. From 0.13.4; earlier releases
resolved and dropped the error. Calling `TalaDBModule.close()` again succeeds;
on the object `openDB()` from `taladb` returns, a second `close()` rejects with
"TalaDB database is closed", as any call after close does.

When the app or a JS reload tears the runtime down, or `initialize` reopens
over a database that is still open, the old database is closed without anyone
to report to: a failed final flush there is lost (iOS logs it). Call
`flush()` or `close()` yourself when you need to know.

## Migrations

```ts
const db = await openDB('myapp.db', {
  migrations: [
    {
      version: 1,
      description: 'Add notes index',
      up: async (db) => {
        await db.collection('notes').createIndex('createdAt')
      },
    },
  ],
})
```

## Troubleshooting

**`__TalaDB__ JSI HostObject not found`**
`openDB` was called before `TalaDBModule.initialize` completed. Move `initialize` to the very top of your app entry point and `await` it before any database access.

**`TurboModuleRegistry.getEnforcing('TalaDB'): 'TalaDB' could not be found`** (Android)
The native module was not linked. Verify that your `android/gradle.properties` has `newArchEnabled=true` and that you are using a **custom dev client** — `@taladb/react-native` cannot run inside Expo Go.

**`New Architecture is not enabled`**
Set `newArchEnabled=true` in `android/gradle.properties`. On iOS with React Native 0.73 to 0.75, run `RCT_NEW_ARCH_ENABLED=1 pod install`.

**`required a higher minimum deployment target`** (iOS)
Your app targets an iOS version below 15.0. See [Enable the New Architecture](#enable-the-new-architecture).

**Pod install fails on iOS**
Make sure Xcode command-line tools are active: `xcode-select --install`. Then re-run `pod install`.

## Current limitations

- **Expo Go** — not supported. You must use a custom dev client (`expo prebuild`).
- **Live queries (`subscribe`)** — polling-based on React Native; native file-watch push is planned for a future release.
- **ANN recall depends on the workload** — use `measureVectorRecall` and test latency/memory on target devices.
- **Original vectors are stored as `f32`** — scalar or binary quantization compresses the HNSW graph vectors, while originals remain available for exact search and rescoring.
