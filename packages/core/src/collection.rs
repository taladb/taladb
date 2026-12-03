use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ulid::Ulid;

use crate::aggregate::{Stage, execute_pipeline};
use crate::audit::{AuditOp, write_audit_entry};
use crate::bm25::{Bm25Params, FtsStats};
use crate::clamp_to_usize;
use crate::document::{Document, Value};
use crate::engine::{ReadTxn, StorageBackend, WriteView, bump_revision, revision};
use crate::error::TalaDbError;
use crate::fts::{
    FTS_STATS_KEY, FTS_VERSION, FtsDef, HybridQuery, HybridSearchResult, TextSearchResult,
    decode_doc_len, decode_fts_def, encode_doc_len, encode_fts_key, encode_tf, fts_len_table_name,
    fts_stats_table_name, fts_table_name, token_frequencies, tokenize,
};
use crate::index::{
    CompoundIndexDef, IndexDef, META_COMPOUND_TABLE, META_INDEX_ARRAYS_TABLE, META_INDEXES_TABLE,
    adjust_index_arrays, compound_meta_key, compound_table_name, docs_table_name,
    encode_compound_keys, encode_index_keys, index_table_name, meta_key,
};
use crate::query::executor::execute;
use crate::query::filter::Filter;
use crate::query::options::{
    FindOptions, exclude_fields, partial_sort_documents, project_document, sort_documents,
};
use crate::query::planner::plan_full;
use crate::time::now_ms;
use crate::vector::{
    HnswOptions, META_HNSW_TABLE, META_VECTOR_TABLE, VectorDef, VectorMetric, VectorSearchResult,
    decode_f32_vec, encode_f32_vec, value_to_f32_vec, vec_meta_key, vec_table_name,
};
/// An index definition stored in a meta table, which records the collection
/// and field(s) it belongs to. See `Collection::scan_meta`.
///
/// Meta keys are `"{collection}::{field}"` (`"{collection}::{f1}::{f2}…"` for
/// compound indexes), which is not one-to-one: collection `b` with field `:x`
/// and collection `b:` with field `x` both use `"b:::x"`, and so do compound
/// fields `["x:", "y"]` and `["x", ":y"]` of one collection. A definition read
/// by key therefore describes this index only if [`is_index`](Self::is_index)
/// says so; otherwise the key belongs to another index, which must be neither
/// used nor modified (v0.13.4 M1-F, N-02 residual). Stored keys are unchanged.
trait MetaDef {
    fn collection(&self) -> &str;
    /// Whether this definition indexes exactly `fields`, in order. Does not
    /// allocate: it runs on every vector search (`vector_def_in`).
    fn has_fields(&self, fields: &[&str]) -> bool;
    /// The indexed field(s), for error messages.
    fn fields(&self) -> Vec<&str>;
    fn is_index(&self, collection: &str, fields: &[&str]) -> bool {
        self.collection() == collection && self.has_fields(fields)
    }
}
fn is_single_field(field: &str, fields: &[&str]) -> bool {
    matches!(fields, [only] if *only == field)
}
impl MetaDef for IndexDef {
    fn collection(&self) -> &str {
        &self.collection
    }
    fn has_fields(&self, fields: &[&str]) -> bool {
        is_single_field(&self.field, fields)
    }
    fn fields(&self) -> Vec<&str> {
        vec![&self.field]
    }
}
impl MetaDef for CompoundIndexDef {
    fn collection(&self) -> &str {
        &self.collection
    }
    fn has_fields(&self, fields: &[&str]) -> bool {
        self.fields
            .iter()
            .map(String::as_str)
            .eq(fields.iter().copied())
    }
    fn fields(&self) -> Vec<&str> {
        self.fields.iter().map(String::as_str).collect()
    }
}
impl MetaDef for FtsDef {
    fn collection(&self) -> &str {
        &self.collection
    }
    fn has_fields(&self, fields: &[&str]) -> bool {
        is_single_field(&self.field, fields)
    }
    fn fields(&self) -> Vec<&str> {
        vec![&self.field]
    }
}
impl MetaDef for VectorDef {
    fn collection(&self) -> &str {
        &self.collection
    }
    fn has_fields(&self, fields: &[&str]) -> bool {
        is_single_field(&self.field, fields)
    }
    fn fields(&self) -> Vec<&str> {
        vec![&self.field]
    }
}

/// What a meta key holds for the index being looked up. See [`MetaDef`].
enum MetaSlot<T> {
    /// No definition under the key.
    Free,
    /// This index's own definition.
    Own(T),
    /// Another index's definition, stored under the same key.
    Taken(T),
}

/// Classify the definition stored under one meta key (`stored`, as read) for
/// the index on `fields` of `collection`.
fn meta_slot<T: MetaDef>(
    stored: Option<Vec<u8>>,
    collection: &str,
    fields: &[&str],
    decode: impl FnOnce(&[u8]) -> Result<T, TalaDbError>,
) -> Result<MetaSlot<T>, TalaDbError> {
    let Some(bytes) = stored else {
        return Ok(MetaSlot::Free);
    };
    let def = decode(&bytes)?;
    Ok(if def.is_index(collection, fields) {
        MetaSlot::Own(def)
    } else {
        MetaSlot::Taken(def)
    })
}

/// Creating an index whose meta key is already used by a different index
/// (see [`MetaDef`]) would silently do nothing and leave the caller without an
/// index, so it is refused.
fn index_key_conflict(collection: &str, fields: &[&str], other: &dyn MetaDef) -> TalaDbError {
    TalaDbError::InvalidOperation(format!(
        "cannot create an index on {fields:?} of collection {collection:?}: its storage key \
         is already used by the index on {:?} of collection {:?}. Rename the field or the \
         collection so that a collection name ending in ':' is not combined with a field \
         name starting or ending with ':'",
        other.fields(),
        other.collection(),
    ))
}

#[path = "vector_api.rs"]
mod vector_api;
pub use vector_api::*;
#[path = "vector_window.rs"]
mod vector_window;

// Exact search streams anything larger than this: it reuses a decoded vector
// block or batches reads, which beats building a set. ANN keeps a larger set,
// scaled with the search budget (one ID per KiB, about 4% of it at HashSet's
// worst-case footprint), because streaming it needs a doc-to-node lookup per match.
const VECTOR_FILTER_MIN_IDS: usize = 256;
const VECTOR_FILTER_BUDGET_BYTES_PER_ID: usize = 1024;
/// A partial vector block must hold at least this share (1/n) of the table, so
/// a sliver of idle memory never pins a block that saves almost nothing.
const PARTIAL_BLOCK_MIN_SHARE: usize = 8;

const WRITE_BATCH_DOCS: usize = 128;
const WRITE_BATCH_BYTES: usize = 1024 * 1024;

const META_FTS_TABLE: &str = "meta::fts_indexes";

#[derive(Clone)]
pub(crate) struct CachedIndexes {
    revision: u64,
    indexes: Arc<Vec<IndexDef>>,
    fts_indexes: Arc<Vec<FtsDef>>,
    vec_indexes: Arc<Vec<VectorDef>>,
    compound_indexes: Arc<Vec<CompoundIndexDef>>,
    /// Storage table names for every index above, resolved once when the cache
    /// is built.
    ///
    /// These are pure functions of `(collection, field)` — constant for the
    /// life of the cache — but the write path used to `format!` each one *per
    /// document per index*, which on a bulk insert is N×M throwaway
    /// allocations for values that never change.
    tables: Arc<IndexTables>,
}

/// Precomputed storage table names for one collection's indexes.
pub(crate) struct IndexTables {
    docs: String,
    /// One per entry of `CachedIndexes::indexes`, same order.
    btree: Vec<String>,
    /// `(postings, lengths, stats)` per entry of `fts_indexes`, same order.
    fts: Vec<(String, String, String)>,
    /// One per entry of `vec_indexes`, same order.
    vectors: Vec<String>,
    /// One per entry of `compound_indexes`, same order.
    compound: Vec<String>,
}

impl IndexTables {
    fn build(
        collection: &str,
        indexes: &[IndexDef],
        fts_indexes: &[FtsDef],
        vec_indexes: &[VectorDef],
        compound_indexes: &[CompoundIndexDef],
    ) -> Self {
        Self {
            docs: docs_table_name(collection),
            btree: indexes
                .iter()
                .map(|d| index_table_name(collection, &d.field))
                .collect(),
            fts: fts_indexes
                .iter()
                .map(|d| {
                    (
                        fts_table_name(collection, &d.field),
                        fts_len_table_name(collection, &d.field),
                        fts_stats_table_name(collection, &d.field),
                    )
                })
                .collect(),
            vectors: vec_indexes
                .iter()
                .map(|d| vec_table_name(collection, &d.field))
                .collect(),
            compound: compound_indexes
                .iter()
                .map(|d| {
                    let refs: Vec<&str> =
                        d.fields.iter().map(std::string::String::as_str).collect();
                    compound_table_name(collection, &refs)
                })
                .collect(),
        }
    }
}

/// Index-definition cache shared between every `Collection` handle returned
/// by the same `Database`, keyed by collection name.
///
/// Sharing matters for correctness, not just speed: with a per-handle cache,
/// creating an index through one handle would leave every other live handle
/// with stale definitions, and their writes would silently skip maintaining
/// the new index. (Handles from *different* `Database` instances on the same
/// file still don't see each other's index DDL until reopened.)
pub(crate) type SharedIndexCache = Arc<Mutex<std::collections::HashMap<String, CachedIndexes>>>;

pub(crate) fn new_shared_index_cache() -> SharedIndexCache {
    Arc::new(Mutex::new(std::collections::HashMap::new()))
}

/// An update operation on a document.
#[derive(Debug, Clone)]
pub struct CollectionIndexInfo {
    pub btree: Vec<String>,
    pub fts: Vec<String>,
    pub vector: Vec<String>,
}

#[derive(Clone)]
pub enum Update {
    /// Apply multiple update operators atomically, in document order.
    Many(Vec<Self>),
    /// $set — set or replace field values
    Set(Vec<(String, Value)>),
    /// $unset — remove fields
    Unset(Vec<String>),
    /// $inc — increment numeric fields
    Inc(Vec<(String, Value)>),
    /// $push — append a value to an array field
    Push(String, Value),
    /// $pull — remove a value from an array field
    Pull(String, Value),
}

pub struct Collection {
    pub(crate) name: String,
    backend: Arc<dyn StorageBackend>,
    /// Shared with every handle from the same `Database` so index DDL
    /// performed through one handle is visible to all others.
    index_cache: SharedIndexCache,
    /// Live-query subscribers for this collection; notified after every
    /// successful write commit. Shared per collection name across all
    /// handles from the same `Database`.
    watch_registry: crate::watch::SharedRegistry,
    /// If `Some`, every successful mutation appends an entry to the `_audit`
    /// table. The string is the caller identity recorded in each entry.
    audit_caller: Option<String>,
    /// If `Some`, the listed field values are individually encrypted at rest
    /// using the provided key.  Only the named fields are encrypted; all other
    /// fields remain in plaintext and are fully indexable.
    #[cfg(feature = "encryption")]
    field_encryption: Option<crate::crypto::FieldEncryptionConfig>,
    /// In-memory decoded vectors for the flat search path, shared across all
    /// handles from the same `Database` and invalidated by the collection's
    /// write generation (see [`crate::watch`]). Always present because exact
    /// search remains available alongside HNSW on every platform.
    search_cache: crate::search_cache::SharedSearchCache,
}

impl Collection {
    pub fn new(name: impl Into<String>, backend: Arc<dyn StorageBackend>) -> Self {
        Self {
            name: name.into(),
            backend,
            index_cache: new_shared_index_cache(),
            watch_registry: crate::watch::new_registry(),
            audit_caller: None,
            #[cfg(feature = "encryption")]
            field_encryption: None,
            search_cache: crate::search_cache::new_shared_search_cache(),
        }
    }

    /// Attach a shared index-definition cache (called by `Database::collection()`
    /// so all handles from the same `Database` observe each other's index DDL).
    pub(crate) fn with_index_cache(mut self, cache: SharedIndexCache) -> Self {
        self.index_cache = cache;
        self
    }

    /// Attach a shared watch registry (called by `Database::collection()` so
    /// watchers created through one handle see writes made through any other
    /// handle of the same collection).
    pub(crate) fn with_watch_registry(mut self, registry: crate::watch::SharedRegistry) -> Self {
        self.watch_registry = registry;
        self
    }

    /// This collection's write generation — a counter bumped once per committed
    /// mutation, through any handle of the same `Database`.
    ///
    /// Lets a caller that cannot hold a [`crate::watch::WatchHandle`] (the
    /// worker/JS boundary, say) detect "has anything changed?" with an integer
    /// comparison, instead of re-running the query and diffing its output.
    pub fn write_generation(&self) -> u64 {
        crate::watch::generation(&self.watch_registry)
    }

    /// Subscribe to live query results.
    ///
    /// Returns a [`crate::watch::WatchHandle`] that yields a fresh snapshot of
    /// the documents matching `filter` after every write to this collection
    /// (insert, update, delete — through any handle of the same `Database`).
    /// Rapid writes may coalesce into a single snapshot; no write is ever
    /// silently skipped because the query re-runs at receive time.
    pub fn watch(&self, filter: Filter) -> crate::watch::WatchHandle {
        let reader = self.clone_reader();
        crate::watch::create_watch(&self.watch_registry, filter, move |f| {
            reader.find(f.clone())
        })
    }

    /// [`Collection::watch`], with each snapshot read through
    /// [`Collection::find_with_options`] — sorted, paged and projected the same
    /// way. Projection matters here: a snapshot crosses into the host language
    /// on every write, so leaving out a large field (an embedding, say) keeps
    /// each update small.
    pub fn watch_with_options(
        &self,
        filter: Filter,
        options: FindOptions,
    ) -> crate::watch::WatchHandle {
        let reader = self.clone_reader();
        crate::watch::create_watch(&self.watch_registry, filter, move |f| {
            reader.find_with_options(f.clone(), options.clone())
        })
    }

    /// A read-only clone of this handle for watch callbacks: shares the
    /// backend and caches, carries the field-encryption config so snapshots
    /// are decrypted like `find`, but drops audit (it never writes).
    fn clone_reader(&self) -> Self {
        Self {
            name: self.name.clone(),
            backend: Arc::clone(&self.backend),
            index_cache: Arc::clone(&self.index_cache),
            watch_registry: Arc::clone(&self.watch_registry),
            audit_caller: None,
            #[cfg(feature = "encryption")]
            field_encryption: self.field_encryption.clone(),
            search_cache: Arc::clone(&self.search_cache),
        }
    }

    /// Enable the append-only audit log for this collection handle.
    ///
    /// After each successful mutation (`insert`, `insert_many`, `update_one`,
    /// `update_many`, `delete_one`, `delete_many`) an entry is written to the
    /// `_audit` table recording the collection name, operation type, document
    /// ID, wall-clock timestamp, and the `caller` identity string supplied here.
    ///
    /// Read the log with [`crate::read_audit_log`].
    pub fn with_audit_log(mut self, caller: String) -> Self {
        self.audit_caller = Some(caller);
        self
    }

    /// Enable field-level encryption for this collection handle.
    ///
    /// Values stored in any of the listed `fields` will be individually
    /// encrypted with AES-GCM-256 using `key` before storage, and decrypted
    /// transparently on read.  All other fields remain in plaintext and are
    /// fully indexable.
    ///
    /// **Note:** Encrypted fields cannot be indexed or queried by value — the
    /// stored bytes are opaque ciphertext.  Index and filter on plaintext fields
    /// only.
    ///
    /// **Requires** the `encryption` feature flag.
    #[cfg(feature = "encryption")]
    pub fn with_field_encryption(
        mut self,
        fields: Vec<String>,
        key: crate::crypto::EncryptionKey,
    ) -> Self {
        let mut sorted = fields;
        sorted.sort();
        self.field_encryption = Some(crate::crypto::FieldEncryptionConfig {
            fields: sorted,
            key,
        });
        self
    }

    pub(crate) fn with_search_cache(
        mut self,
        cache: crate::search_cache::SharedSearchCache,
    ) -> Self {
        self.search_cache = cache;
        self
    }

    pub(crate) fn node_cache(&self) -> &crate::search_cache::SharedSearchCache {
        &self.search_cache
    }

    pub(crate) fn evict_node_cache(&self, field: &str) {
        self.search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .evict_field(&self.name, field);
    }

    /// Encrypt nominated fields in `doc` in-place, if field encryption is
    /// configured.  No-op when the `encryption` feature is disabled or when
    /// `with_field_encryption` was not called.
    fn encrypt_doc(&self, _doc: &mut Document) -> Result<(), TalaDbError> {
        #[cfg(feature = "encryption")]
        if let Some(cfg) = &self.field_encryption {
            crate::crypto::encrypt_fields(_doc, cfg)?;
        }
        Ok(())
    }

    /// Decrypt nominated fields in `doc` in-place, if field encryption is
    /// configured.  No-op when the `encryption` feature is disabled or when
    /// `with_field_encryption` was not called.
    fn decrypt_doc(&self, _doc: &mut Document) -> Result<(), TalaDbError> {
        #[cfg(feature = "encryption")]
        if let Some(cfg) = &self.field_encryption {
            crate::crypto::decrypt_fields(_doc, cfg)?;
        }
        Ok(())
    }

    /// Apply [`Self::decrypt_doc`] to every document in `docs`.
    fn decrypt_docs(&self, docs: Vec<Document>) -> Result<Vec<Document>, TalaDbError> {
        #[cfg(feature = "encryption")]
        if self.field_encryption.is_some() {
            let mut out = docs;
            for doc in &mut out {
                self.decrypt_doc(doc)?;
            }
            return Ok(out);
        }
        Ok(docs)
    }
}

/// System collections that ARE addressable through [`crate::Database::collection`]
/// despite the reserved `_` prefix. They stay hidden from
/// [`crate::Database::list_collection_names`] and are never synced (the sync
/// orchestration skips every `_`-prefixed name).
///
/// - `__taladb_sync` — bidirectional-sync cursor store, one document per sync
///   target. The JS `db.sync()` orchestration reads and advances cursors
///   through the ordinary collection API, so the name must pass validation.
/// - `__taladb_replica` — replication coverage store, one document per
///   replicated scope: how far a bootstrap walk got, and whether the local copy
///   is complete enough to answer queries without the network. Read and written
///   by the JS replication coordinator through the ordinary collection API.
const ADDRESSABLE_SYSTEM_COLLECTIONS: &[&str] = &["__taladb_sync", "__taladb_replica"];

/// Validate a collection name.
///
/// Rules:
/// - Must not be empty.
/// - Must not exceed 128 characters.
/// - Must not contain `"::"` (reserved for internal table naming).
/// - Must not start with `"_"` (reserved for system collections such as
///   `_audit`; without this, `db.collection("_audit")` would allow normal
///   mutations against the append-only audit log). The explicit
///   [`ADDRESSABLE_SYSTEM_COLLECTIONS`] allowlist is exempt.
///
/// Take a caller-supplied `_id` out of an insert's fields.
///
/// ## Why the engine accepts one at all
///
/// It did not, and it did not say so: `_id` was dropped on the way in (the web
/// and React Native bindings filtered it; Node passed it through as a field that
/// the read path then overwrote with the real id). A document inserted as
/// `{ _id: 'sku-1' }` came back under a fresh ULID, `find({ _id: 'sku-1' })`
/// matched nothing, and re-running the same seed produced a second copy of every
/// row rather than recognising the first.
///
/// That matters more since replication was removed: hydrating from a server is
/// now ordinary application code — fetch, then `insert_many` — and without a
/// caller-controlled id that code cannot be run twice.
///
/// ## Why it must be a ULID
///
/// Ids are 16 raw bytes on disk; every index key ends with them, and their byte
/// order is what makes index order equal `(value, id)` order. An arbitrary
/// string cannot be stored as one. `deriveDocId(collection, key)` hashes a
/// natural key into a ULID for exactly this purpose, and the error points there.
fn take_supplied_id(fields: &mut Vec<(String, Value)>) -> Result<Option<Ulid>, TalaDbError> {
    let Some(position) = fields.iter().position(|(k, _)| k == "_id") else {
        return Ok(None);
    };
    let (_, value) = fields.remove(position);
    // A later duplicate would survive `dedupe_fields` as a plain field and
    // reappear on read, shadowing the real id.
    fields.retain(|(k, _)| k != "_id");
    let Value::Str(raw) = value else {
        return Err(TalaDbError::InvalidDocumentId(format!(
            "_id must be a string, got {}",
            value.type_name()
        )));
    };
    Ulid::from_string(&raw).map(Some).map_err(|_| {
        TalaDbError::InvalidDocumentId(format!(
            "_id \"{raw}\" is not a ULID — derive one from your natural key with \
             deriveDocId(collection, key), which maps the same key to the same id every time"
        ))
    })
}

/// Called by [`crate::Database::collection`] so callers get an error
/// immediately rather than at index-creation time.
pub fn validate_collection_name(name: &str) -> Result<(), TalaDbError> {
    if ADDRESSABLE_SYSTEM_COLLECTIONS.contains(&name) {
        return Ok(());
    }
    if name.is_empty() {
        return Err(TalaDbError::InvalidName(
            "collection name must not be empty".into(),
        ));
    }
    if name.starts_with('_') {
        return Err(TalaDbError::InvalidName(format!(
            "collection name \"{name}\" must not start with \"_\" \
             (reserved for system collections)"
        )));
    }
    if name.len() > 128 {
        return Err(TalaDbError::InvalidName(format!(
            "collection name is too long ({} chars); maximum is 128",
            name.len()
        )));
    }
    if name.contains("::") {
        return Err(TalaDbError::InvalidName(format!(
            "collection name \"{name}\" must not contain \"::\" \
             (reserved for internal table naming)"
        )));
    }
    Ok(())
}

impl Collection {
    fn invalidate_index_cache(&self) {
        let mut guard = self
            .index_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&self.name);
    }

    /// Drop the decoded-vector cache entry for a field. Data writes invalidate
    /// via the write generation, but `create`/`drop_vector_index` rewrite the
    /// vec table without bumping it, so they evict explicitly.
    fn evict_vector_cache(&self, field: &str) {
        self.evict_node_cache(field);
    }

    fn load_indexes_in(&self, rtxn: &dyn ReadTxn) -> Result<CachedIndexes, TalaDbError> {
        let version = revision(rtxn, &format!("schema::{}", self.name))?;
        if let Some(cached) = self
            .index_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.name)
            .filter(|c| c.revision == version)
        {
            return Ok(cached.clone());
        }
        let indexes = self.read_indexes(rtxn)?;
        let fts_indexes = self.read_fts_indexes(rtxn)?;
        let vec_indexes = self.read_vector_indexes(rtxn)?;
        let compound_indexes = self.read_compound_indexes(rtxn)?;
        let tables = IndexTables::build(
            &self.name,
            &indexes,
            &fts_indexes,
            &vec_indexes,
            &compound_indexes,
        );
        let cached = CachedIndexes {
            revision: version,
            indexes: Arc::new(indexes),
            fts_indexes: Arc::new(fts_indexes),
            vec_indexes: Arc::new(vec_indexes),
            compound_indexes: Arc::new(compound_indexes),
            tables: Arc::new(tables),
        };
        let mut guard = self
            .index_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.get(&self.name).is_none_or(|c| c.revision <= version) {
            guard.insert(self.name.clone(), cached.clone());
        }
        Ok(cached)
    }

    // ------------------------------------------------------------------
    // Index management
    // ------------------------------------------------------------------

    pub fn create_index(&self, field: &str) -> Result<(), TalaDbError> {
        let meta_key = meta_key(&self.name, field);
        let mut wtxn = self.backend.begin_write()?;

        // Idempotent: no-op if already exists
        match meta_slot(
            wtxn.get(META_INDEXES_TABLE, meta_key.as_bytes())?,
            &self.name,
            &[field],
            |v| Ok(postcard::from_bytes::<IndexDef>(v)?),
        )? {
            MetaSlot::Free => {}
            MetaSlot::Own(_) => return Ok(()),
            MetaSlot::Taken(other) => return Err(index_key_conflict(&self.name, &[field], &other)),
        }

        // Write index metadata
        let def = IndexDef {
            collection: self.name.clone(),
            field: field.to_string(),
        };
        let bytes = postcard::to_allocvec(&def)?;
        wtxn.put(META_INDEXES_TABLE, meta_key.as_bytes(), &bytes)?;

        // Build bounded batches in the writer's snapshot, publishing the
        // completed index and metadata together at commit.
        let docs_table = docs_table_name(&self.name);
        let idx_table = index_table_name(&self.name, field);
        // A table left behind by v0.13.3 (which maintained index tables for
        // another collection's definitions, v0.13.4 M1 / N-02) may hold stale
        // entries. Rebuild from scratch; in a healthy database the table does
        // not exist and this is a no-op.
        wtxn.delete_table(&idx_table)?;
        let mut arrays = 0u64;
        for_each_document_batch(wtxn.as_mut(), &docs_table, &mut |wtxn, docs| {
            let mut keys = Vec::new();
            for doc in docs {
                if let Some(val) = doc.get(field) {
                    arrays += u64::from(matches!(val, Value::Array(_)));
                    keys.extend(encode_index_keys(val, doc.id));
                }
            }
            let ops: Vec<crate::engine::KvOp<'_>> = keys
                .iter()
                .map(|k| crate::engine::KvOp::Put(k.as_slice(), &[]))
                .collect();
            wtxn.apply_batch(&idx_table, &ops)?;
            Ok(())
        })?;
        wtxn.put(
            META_INDEX_ARRAYS_TABLE,
            meta_key.as_bytes(),
            &arrays.to_le_bytes(),
        )?;

        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        Ok(())
    }

    pub fn drop_index(&self, field: &str) -> Result<(), TalaDbError> {
        let meta_key = meta_key(&self.name, field);
        let mut wtxn = self.backend.begin_write()?;

        // Another index stored under the same key is not this one to drop.
        if !matches!(
            meta_slot(
                wtxn.get(META_INDEXES_TABLE, meta_key.as_bytes())?,
                &self.name,
                &[field],
                |v| Ok(postcard::from_bytes::<IndexDef>(v)?),
            )?,
            MetaSlot::Own(_)
        ) {
            return Err(TalaDbError::IndexNotFound(meta_key));
        }

        wtxn.delete_table(&index_table_name(&self.name, field))?;

        // Remove metadata
        wtxn.delete(META_INDEXES_TABLE, meta_key.as_bytes())?;
        wtxn.delete(META_INDEX_ARRAYS_TABLE, meta_key.as_bytes())?;
        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        Ok(())
    }

    // ------------------------------------------------------------------
    // FTS index management
    // ------------------------------------------------------------------

    /// Create a full-text search index on a string field.
    /// After calling this, `Filter::Contains(field, query)` will use the index.
    pub fn create_fts_index(&self, field: &str) -> Result<(), TalaDbError> {
        let meta_key = format!("{}::{}", self.name, field);
        let mut wtxn = self.backend.begin_write()?;

        // Idempotent: no-op if already exists
        match meta_slot(
            wtxn.get(META_FTS_TABLE, meta_key.as_bytes())?,
            &self.name,
            &[field],
            |v| Ok(decode_fts_def(v)?),
        )? {
            MetaSlot::Free => {}
            MetaSlot::Own(_) => return Ok(()),
            MetaSlot::Taken(other) => return Err(index_key_conflict(&self.name, &[field], &other)),
        }

        let def = FtsDef {
            collection: self.name.clone(),
            field: field.to_string(),
            version: FTS_VERSION,
        };
        let bytes = postcard::to_allocvec(&def)?;
        wtxn.put(META_FTS_TABLE, meta_key.as_bytes(), &bytes)?;

        // Backfill existing documents
        let docs_table = docs_table_name(&self.name);
        let fts_table = fts_table_name(&self.name, field);
        let len_table = fts_len_table_name(&self.name, field);
        // A table left behind by v0.13.3 (which maintained index tables for
        // another collection's definitions, v0.13.4 M1 / N-02) may hold stale
        // entries. Rebuild from scratch; in a healthy database the table does
        // not exist and this is a no-op.
        for table in [
            &fts_table,
            &len_table,
            &fts_stats_table_name(&self.name, field),
        ] {
            wtxn.delete_table(table)?;
        }
        let mut stats = FtsStats::default();
        // Batch writes without publishing metadata before the final commit.
        for_each_document_batch(wtxn.as_mut(), &docs_table, &mut |wtxn, docs| {
            let mut postings: Vec<(Vec<u8>, [u8; 4])> = Vec::new();
            let mut lengths: Vec<([u8; 16], [u8; 4])> = Vec::new();
            for doc in docs {
                if let Some(crate::document::Value::Str(text)) = doc.get(field) {
                    let (freqs, doc_len) = token_frequencies(text);
                    for (token, tf) in &freqs {
                        postings.push((encode_fts_key(token, &doc.id), encode_tf(*tf)));
                    }
                    lengths.push((doc.id.to_bytes(), encode_doc_len(doc_len)));
                    stats.add_doc(doc_len);
                }
            }
            let posting_ops: Vec<crate::engine::KvOp<'_>> = postings
                .iter()
                .map(|(k, v)| crate::engine::KvOp::Put(k.as_slice(), v.as_slice()))
                .collect();
            wtxn.apply_batch(&fts_table, &posting_ops)?;
            let len_ops: Vec<crate::engine::KvOp<'_>> = lengths
                .iter()
                .map(|(k, v)| crate::engine::KvOp::Put(k.as_slice(), v.as_slice()))
                .collect();
            wtxn.apply_batch(&len_table, &len_ops)?;
            Ok(())
        })?;
        let stats_table = fts_stats_table_name(&self.name, field);
        wtxn.put(&stats_table, FTS_STATS_KEY, &postcard::to_allocvec(&stats)?)?;

        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        Ok(())
    }

    /// Drop a full-text search index and all its entries.
    pub fn drop_fts_index(&self, field: &str) -> Result<(), TalaDbError> {
        let meta_key = format!("{}::{}", self.name, field);
        let mut wtxn = self.backend.begin_write()?;

        // Another index stored under the same key is not this one to drop.
        if !matches!(
            meta_slot(
                wtxn.get(META_FTS_TABLE, meta_key.as_bytes())?,
                &self.name,
                &[field],
                |v| Ok(decode_fts_def(v)?),
            )?,
            MetaSlot::Own(_)
        ) {
            return Err(TalaDbError::IndexNotFound(format!("fts:{meta_key}")));
        }

        // Clear all FTS entries for this field, plus its ranking side tables
        for table in [
            fts_table_name(&self.name, field),
            fts_len_table_name(&self.name, field),
            fts_stats_table_name(&self.name, field),
        ] {
            wtxn.delete_table(&table)?;
        }
        wtxn.delete(META_FTS_TABLE, meta_key.as_bytes())?;
        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        Ok(())
    }

    /// Rank documents against a free-text query using BM25.
    ///
    /// Unlike the `$contains` filter, which requires *every* token to be
    /// present, this uses OR semantics: a document matching more query terms
    /// simply scores higher. That is what BM25 is built for, and it is the
    /// behaviour hybrid retrieval needs.
    ///
    /// Returns at most `top_k` results, most relevant first.
    pub fn search_text(
        &self,
        field: &str,
        query: &str,
        top_k: usize,
    ) -> Result<Vec<TextSearchResult>, TalaDbError> {
        self.search_text_with(field, query, top_k, &Bm25Params::default(), None)
    }

    /// [`Collection::search_text`] with explicit BM25 tuning and an optional
    /// metadata pre-filter.
    ///
    /// As with `find_nearest`, the filter is resolved *before* ranking, so
    /// `top_k` is `k` documents that actually match rather than whatever
    /// survives a post-filter.
    pub fn search_text_with(
        &self,
        field: &str,
        query: &str,
        top_k: usize,
        params: &Bm25Params,
        pre_filter: Option<Filter>,
    ) -> Result<Vec<TextSearchResult>, TalaDbError> {
        let txn = self.backend.begin_read()?;
        self.search_text_in(txn.as_ref(), field, query, top_k, params, pre_filter)
    }

    fn search_text_in(
        &self,
        rtxn: &dyn ReadTxn,
        field: &str,
        query: &str,
        top_k: usize,
        params: &Bm25Params,
        pre_filter: Option<Filter>,
    ) -> Result<Vec<TextSearchResult>, TalaDbError> {
        let def = self
            .read_fts_indexes(rtxn)?
            .into_iter()
            .find(|d| d.field == field)
            .ok_or_else(|| TalaDbError::IndexNotFound(format!("fts:{}::{}", self.name, field)))?;

        // A v0 index has no term frequencies, lengths, or corpus stats, so
        // every match would score identically. Failing loudly beats returning
        // a ranking that only looks like one.
        if !def.supports_ranking() {
            return Err(TalaDbError::InvalidOperation(format!(
                "fts index on '{}.{}' predates ranking support; drop and recreate it to enable search_text",
                self.name, field
            )));
        }

        let tokens = {
            let (freqs, _) = token_frequencies(query);
            let mut tokens = freqs.into_keys().collect::<Vec<_>>();
            // Each score is summed term by term below, and float addition is
            // not associative: hash order would make identical queries round,
            // and so rank near-ties, differently from one call to the next.
            tokens.sort_unstable();
            if params.stopwords {
                crate::fts::without_stopwords(tokens)
            } else {
                tokens
            }
        };
        if tokens.is_empty() || top_k == 0 {
            return Ok(vec![]);
        }

        // Resolve the pre-filter up front so scoring skips candidates that
        // could never appear in the result.
        let id_filter: Option<HashSet<[u8; 16]>> = match pre_filter {
            Some(filter) => Some(self.matching_ids_in(rtxn, &filter)?),
            None => None,
        };
        if let Some(ids) = &id_filter
            && ids.is_empty()
        {
            return Ok(vec![]);
        }

        let fts_table = fts_table_name(&self.name, field);
        let len_table = fts_len_table_name(&self.name, field);
        let stats_table = fts_stats_table_name(&self.name, field);

        let stats = decode_fts_stats(rtxn.get(&stats_table, FTS_STATS_KEY)?, &stats_table)?;
        let avg_len = stats.avg_doc_len();

        // Cache length alongside score: one hash entry/probe per candidate,
        // and at most one length lookup even when several query terms match.
        let mut scores: HashMap<[u8; 16], (f32, u32)> = HashMap::new();
        for token in &tokens {
            use crate::engine::ScanFlow;
            use std::ops::Bound;
            let (start, end) = crate::fts::fts_token_range(token);
            let mut doc_freq = 0u64;
            // IDF is global even with a metadata filter. Count without copying
            // postings, then stream scores using that exact corpus frequency.
            rtxn.scan(
                &fts_table,
                Bound::Included(&start),
                Bound::Included(&end),
                &mut |_, _| {
                    doc_freq += 1;
                    Ok(ScanFlow::Continue)
                },
            )?;
            if doc_freq == 0 {
                continue;
            }
            let token_idf = crate::bm25::idf(stats.doc_count, doc_freq);
            rtxn.scan(
                &fts_table,
                Bound::Included(&start),
                Bound::Included(&end),
                &mut |key, value| {
                    let Some(ulid) = crate::fts::ulid_from_fts_key(key) else {
                        return Ok(ScanFlow::Continue);
                    };
                    let id = ulid.to_bytes();
                    if id_filter.as_ref().is_some_and(|ids| !ids.contains(&id)) {
                        return Ok(ScanFlow::Continue);
                    }
                    let entry = match scores.entry(id) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            let len = rtxn
                                .get(&len_table, &id)?
                                .map(|b| decode_doc_len(&b))
                                .unwrap_or(0);
                            entry.insert((0.0, len))
                        }
                    };
                    entry.0 += crate::bm25::term_score(
                        crate::fts::decode_tf(value),
                        entry.1,
                        avg_len,
                        token_idf,
                        params,
                    );
                    Ok(ScanFlow::Continue)
                },
            )?;
        }

        let mut ranked: Vec<([u8; 16], f32)> = scores
            .into_iter()
            .map(|(id, (score, _))| (id, score))
            .collect();
        let compare = |a: &([u8; 16], f32), b: &([u8; 16], f32)| {
            crate::bm25::cmp_scores_desc(a.1, b.1).then_with(|| a.0.cmp(&b.0))
        };
        // Selection requires a total order. Keep the historical full sort for
        // non-finite scores permitted by caller-supplied BM25 parameters.
        if top_k < ranked.len() && ranked.iter().all(|(_, score)| score.is_finite()) {
            ranked.select_nth_unstable_by(top_k, compare);
            ranked.truncate(top_k);
        }
        ranked.sort_by(compare);
        ranked.truncate(top_k);

        let docs_table = docs_table_name(&self.name);
        let mut out = Vec::with_capacity(ranked.len());
        for chunk in ranked.chunks(WRITE_BATCH_DOCS) {
            let keys: Vec<&[u8]> = chunk.iter().map(|(id, _)| id.as_slice()).collect();
            for ((_, score), bytes) in chunk.iter().zip(rtxn.get_many(&docs_table, &keys)?) {
                if let Some(bytes) = bytes {
                    let mut document: Document = postcard::from_bytes(&bytes)?;
                    self.decrypt_doc(&mut document)?;
                    out.push(TextSearchResult {
                        document,
                        score: *score,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Hybrid retrieval: rank by BM25 *and* vector similarity, then fuse the
    /// two rankings with reciprocal rank fusion.
    ///
    /// This is what "hybrid search" means everywhere else in the industry —
    /// sparse plus dense — and it exists because the two retrievers fail
    /// differently. Keyword search misses paraphrases; vector search misses
    /// exact identifiers, product codes, and rare proper nouns. Fusing them
    /// recovers both, and a document both retrievers like outranks one that
    /// only a single retriever loved.
    ///
    /// The optional filter is applied to both sides before ranking, so the
    /// two candidate pools stay comparable.
    pub fn hybrid_search(
        &self,
        query: HybridQuery<'_>,
    ) -> Result<Vec<HybridSearchResult>, TalaDbError> {
        let HybridQuery {
            text_field,
            text,
            vector_field,
            vector,
            top_k,
            filter,
            rrf,
            bm25,
            candidates,
        } = query;

        if top_k == 0 {
            return Ok(vec![]);
        }
        // Fusing only `top_k` from each side loses documents that sit just
        // outside one ranking but high in the other — exactly the recall the
        // technique is meant to recover. Over-fetch, fuse, then truncate.
        //
        // `saturating_mul`, not `*`: `top_k` arrives from the caller — a `u32`
        // from JS through the wasm and napi bindings, a raw `usize` through the
        // React Native FFI — and on wasm32 a `usize` is 32 bits, so `top_k * 4`
        // overflows from `top_k > u32::MAX / 4`. Saturating is the right answer
        // rather than an error: a pool larger than the collection already means
        // "fetch everything", which is what saturating gives you.
        let pool = candidates.unwrap_or_else(|| top_k.saturating_mul(4).max(20));

        let txn = self.backend.begin_read()?;
        let text_hits =
            self.search_text_in(txn.as_ref(), text_field, text, pool, &bm25, filter.clone())?;
        let vector_hits = self
            .search_vectors_in(
                txn.as_ref(),
                vector_field,
                vector,
                pool,
                filter,
                &VectorQueryOptions::default(),
            )?
            .hits;

        let mut fused: HashMap<[u8; 16], FusedEntry> = HashMap::new();
        let mut docs: HashMap<[u8; 16], Document> = HashMap::new();

        for (rank, hit) in text_hits.into_iter().enumerate() {
            let id = hit.document.id.to_bytes();
            let entry = fused.entry(id).or_default();
            entry.score += crate::bm25::rrf_contribution(rank, rrf.k, rrf.text_weight);
            entry.text_rank = Some(rank);
            docs.entry(id).or_insert(hit.document);
        }

        for (rank, hit) in vector_hits.into_iter().enumerate() {
            let id = hit.document.id.to_bytes();
            let entry = fused.entry(id).or_default();
            entry.score += crate::bm25::rrf_contribution(rank, rrf.k, rrf.vector_weight);
            entry.vector_rank = Some(rank);
            docs.entry(id).or_insert(hit.document);
        }

        let mut ranked: Vec<([u8; 16], FusedEntry)> = fused.into_iter().collect();
        // Ties break on ULID so identical queries return identical order.
        ranked.sort_by(|a, b| {
            crate::bm25::cmp_scores_desc(a.1.score, b.1.score).then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(top_k);

        Ok(ranked
            .into_iter()
            .filter_map(|(id, entry)| {
                docs.remove(&id).map(|document| HybridSearchResult {
                    document,
                    score: entry.score,
                    text_rank: entry.text_rank,
                    vector_rank: entry.vector_rank,
                })
            })
            .collect())
    }

    // ------------------------------------------------------------------
    // Compound index management
    // ------------------------------------------------------------------

    /// Create a compound index on an ordered list of fields.
    ///
    /// A compound index accelerates queries where all listed fields are
    /// constrained by equality (`Filter::Eq`), e.g.:
    ///
    /// ```ignore
    /// col.create_compound_index(&["lastName", "firstName"])?;
    /// col.find(Filter::And(vec![
    ///     Filter::Eq("lastName".into(), Value::Str("Smith".into())),
    ///     Filter::Eq("firstName".into(), Value::Str("John".into())),
    /// ]))?;
    /// ```
    ///
    /// Backfills existing documents. The index name is derived from the
    /// field list, so `["a","b"]` and `["b","a"]` are two distinct indexes.
    pub fn create_compound_index(&self, fields: &[&str]) -> Result<(), TalaDbError> {
        if fields.len() < 2 {
            return Err(TalaDbError::InvalidOperation(
                "compound index requires at least 2 fields".into(),
            ));
        }
        if fields
            .iter()
            .any(|field| field.is_empty() || field.contains("::"))
        {
            return Err(TalaDbError::InvalidOperation(
                "compound index fields must be non-empty and must not contain '::'".into(),
            ));
        }
        let unique: std::collections::HashSet<&str> = fields.iter().copied().collect();
        if unique.len() != fields.len() {
            return Err(TalaDbError::InvalidOperation(
                "compound index fields must be unique".into(),
            ));
        }
        let meta_key = compound_meta_key(&self.name, fields);
        let mut wtxn = self.backend.begin_write()?;

        // Idempotent
        match meta_slot(
            wtxn.get(META_COMPOUND_TABLE, meta_key.as_bytes())?,
            &self.name,
            fields,
            |v| Ok(postcard::from_bytes::<CompoundIndexDef>(v)?),
        )? {
            MetaSlot::Free => {}
            MetaSlot::Own(_) => return Ok(()),
            MetaSlot::Taken(other) => return Err(index_key_conflict(&self.name, fields, &other)),
        }

        let def = CompoundIndexDef {
            collection: self.name.clone(),
            fields: fields
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
        };
        let bytes = postcard::to_allocvec(&def)?;
        wtxn.put(META_COMPOUND_TABLE, meta_key.as_bytes(), &bytes)?;

        // Backfill existing documents
        let docs_table = docs_table_name(&self.name);
        let ctable = compound_table_name(&self.name, fields);
        // A table left behind by v0.13.3 (which maintained index tables for
        // another collection's definitions, v0.13.4 M1 / N-02) may hold stale
        // entries. Rebuild from scratch; in a healthy database the table does
        // not exist and this is a no-op.
        wtxn.delete_table(&ctable)?;
        for_each_document_batch(wtxn.as_mut(), &docs_table, &mut |wtxn, docs| {
            let mut keys = Vec::new();
            for doc in docs {
                let vals: Option<Vec<&crate::document::Value>> =
                    fields.iter().map(|f| doc.get(f)).collect();
                if let Some(v) = vals {
                    keys.extend(encode_compound_keys(&v, doc.id)?);
                }
            }
            let ops: Vec<crate::engine::KvOp<'_>> = keys
                .iter()
                .map(|k| crate::engine::KvOp::Put(k.as_slice(), &[]))
                .collect();
            wtxn.apply_batch(&ctable, &ops)?;

            Ok(())
        })?;

        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        Ok(())
    }

    /// Drop a compound index and all its stored entries.
    pub fn drop_compound_index(&self, fields: &[&str]) -> Result<(), TalaDbError> {
        let meta_key = compound_meta_key(&self.name, fields);
        let mut wtxn = self.backend.begin_write()?;

        // Another index stored under the same key is not this one to drop.
        if !matches!(
            meta_slot(
                wtxn.get(META_COMPOUND_TABLE, meta_key.as_bytes())?,
                &self.name,
                fields,
                |v| Ok(postcard::from_bytes::<CompoundIndexDef>(v)?),
            )?,
            MetaSlot::Own(_)
        ) {
            return Err(TalaDbError::IndexNotFound(format!("compound:{meta_key}")));
        }

        wtxn.delete_table(&compound_table_name(&self.name, fields))?;
        wtxn.delete(META_COMPOUND_TABLE, meta_key.as_bytes())?;
        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        Ok(())
    }

    fn read_compound_indexes(
        &self,
        rtxn: &dyn crate::engine::ReadTxn,
    ) -> Result<Vec<CompoundIndexDef>, TalaDbError> {
        self.scan_meta(rtxn, META_COMPOUND_TABLE, |v| Ok(postcard::from_bytes(v)?))
    }

    /// Decode every entry of a meta table that belongs to this collection.
    ///
    /// Meta keys are `"{collection}::{...}"`, so the collection's entries form a
    /// contiguous key range — this seeks straight to it instead of reading the
    /// whole table and filtering, and streams the values rather than
    /// materialising every row first.
    ///
    /// The range is not exact: collection `b:` stores `"b:::v"`, which also
    /// starts with `"b::"`. Each definition records its collection, so entries
    /// of another collection are skipped here (v0.13.4 M1 / N-02). Stored keys
    /// are unchanged.
    fn scan_meta<T: MetaDef>(
        &self,
        rtxn: &dyn crate::engine::ReadTxn,
        table: &str,
        decode: impl Fn(&[u8]) -> Result<T, TalaDbError>,
    ) -> Result<Vec<T>, TalaDbError> {
        let prefix = format!("{}::", self.name);
        let start = prefix.into_bytes();
        // Successor of the prefix: same bytes with the final one incremented,
        // which is the first key that cannot start with `prefix`. `:` is 0x3A,
        // so it never overflows.
        let mut end = start.clone();
        if let Some(last) = end.last_mut() {
            *last += 1;
        }
        let mut out = Vec::new();
        let mut err = None;
        rtxn.scan(
            table,
            std::ops::Bound::Included(start.as_slice()),
            std::ops::Bound::Excluded(end.as_slice()),
            &mut |_, v| match decode(v) {
                Ok(def) => {
                    if def.collection() == self.name {
                        out.push(def);
                    }
                    Ok(crate::engine::ScanFlow::Continue)
                }
                Err(e) => {
                    err = Some(e);
                    Ok(crate::engine::ScanFlow::Stop)
                }
            },
        )?;
        match err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    // ------------------------------------------------------------------
    // Vector index management
    // ------------------------------------------------------------------

    /// Create a vector index on `field`.
    ///
    /// - `dimensions`: expected length of every stored vector.
    /// - `metric`: similarity metric used by `find_nearest` (default: Cosine).
    /// - `hnsw`: when `Some`, builds a persistent HNSW approximate-nearest-
    ///   neighbor graph in addition to the flat vector table. Available on
    ///   native, browser/Wasm, and mobile targets.
    ///
    /// Backfills any existing documents that already have a numeric array in
    /// `field`. Silently skips documents where `field` is absent or not a
    /// numeric array.
    pub fn create_vector_index(
        &self,
        field: &str,
        dimensions: usize,
        metric: Option<VectorMetric>,
        hnsw: Option<HnswOptions>,
    ) -> Result<(), TalaDbError> {
        self.create_vector_index_with_options(
            field,
            dimensions,
            metric,
            hnsw.map(|h| crate::GraphOptions {
                m: h.m,
                ef_construction: h.ef_construction,
                ..Default::default()
            }),
        )
    }

    pub fn create_vector_index_with_options(
        &self,
        field: &str,
        dimensions: usize,
        metric: Option<VectorMetric>,
        hnsw: Option<crate::GraphOptions>,
    ) -> Result<(), TalaDbError> {
        if dimensions == 0 {
            return Err(TalaDbError::InvalidOperation(
                "vector dimensions must be positive".into(),
            ));
        }
        if let Some(opts) = &hnsw {
            opts.validate(metric.unwrap_or_default())?;
        }
        let meta_key = vec_meta_key(&self.name, field);
        let mut wtxn = self.backend.begin_write()?;

        let existing = match meta_slot(
            wtxn.get(META_VECTOR_TABLE, meta_key.as_bytes())?,
            &self.name,
            &[field],
            |v| Ok(postcard::from_bytes::<VectorDef>(v)?),
        )? {
            MetaSlot::Free => None,
            MetaSlot::Own(def) => Some(def),
            MetaSlot::Taken(other) => return Err(index_key_conflict(&self.name, &[field], &other)),
        };
        if let Some(existing) = existing {
            if existing.dimensions != dimensions || existing.metric != metric.unwrap_or_default() {
                return Err(TalaDbError::InvalidOperation(
                    "existing vector index has different dimensions or metric".into(),
                ));
            }
            if let Some(options) = hnsw {
                self.build_graph_in(wtxn.as_mut(), &existing, options)?;
                wtxn.commit()?;
                // As in `rebuild_vector_index`: the new graph has a new table
                // name, so the old one's cache entry can never be served.
                self.evict_node_cache(field);
            }
            return Ok(());
        }

        let resolved_metric = metric.unwrap_or_default();
        let def = VectorDef {
            collection: self.name.clone(),
            field: field.to_string(),
            dimensions,
            metric: resolved_metric,
        };
        let bytes = postcard::to_allocvec(&def)?;
        wtxn.put(META_VECTOR_TABLE, meta_key.as_bytes(), &bytes)?;

        // Backfill existing documents into flat vec table
        let docs_table = docs_table_name(&self.name);
        let existing = wtxn.range(
            &docs_table,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
        )?;
        let vtable = vec_table_name(&self.name, field);
        // A table left behind by v0.13.3 (which maintained index tables for
        // another collection's definitions, v0.13.4 M1 / N-02) may hold stale
        // entries. Rebuild from scratch; in a healthy database the table does
        // not exist and this is a no-op.
        wtxn.delete_table(&vtable)?;
        // Flat backfill keeps a single encoded copy; graph construction reads it.
        let mut encoded: Vec<([u8; 16], Vec<u8>)> = Vec::new();
        for (_, doc_bytes) in existing {
            let doc: Document = postcard::from_bytes(&doc_bytes)?;
            // Backfill stays lenient where the write path is strict: a document
            // written *before* this index existed is not a caller error, and
            // failing the whole `create_vector_index` on one stray vector leaves
            // no way forward. Pinned by `backfill_skips_documents_without_a_
            // usable_vector`. Writes made once the index exists are rejected —
            // see `write_docs_and_indexes`.
            if let Some(val) = doc.get(field)
                && let Some(vec) = value_to_f32_vec(val)
                && vec.len() == dimensions
                && vec.iter().all(|v| v.is_finite())
            {
                encoded.push((doc.id.to_bytes(), encode_f32_vec(&vec)));
            }
        }
        let ops: Vec<crate::engine::KvOp<'_>> = encoded
            .iter()
            .map(|(k, v)| crate::engine::KvOp::Put(k.as_slice(), v.as_slice()))
            .collect();
        wtxn.apply_batch(&vtable, &ops)?;
        let vector_revision = bump_revision(wtxn.as_mut(), &vtable)?;
        let _ = vector_revision;

        if let Some(opts) = hnsw {
            self.build_graph_in(wtxn.as_mut(), &def, opts)?;
        }
        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        self.evict_vector_cache(field);
        self.evict_node_cache(field);
        Ok(())
    }

    /// Drop a vector index and remove all stored vectors for that field.
    /// Also removes any HNSW graph and options associated with this index.
    pub fn drop_vector_index(&self, field: &str) -> Result<(), TalaDbError> {
        let meta_key = vec_meta_key(&self.name, field);
        let mut wtxn = self.backend.begin_write()?;

        // Another index stored under the same key is not this one to drop.
        if !matches!(
            meta_slot(
                wtxn.get(META_VECTOR_TABLE, meta_key.as_bytes())?,
                &self.name,
                &[field],
                |v| Ok(postcard::from_bytes::<VectorDef>(v)?),
            )?,
            MetaSlot::Own(_)
        ) {
            return Err(TalaDbError::VectorIndexNotFound(format!(
                "{}::{}",
                self.name, field
            )));
        }

        // Remove flat vector entries
        let vtable = vec_table_name(&self.name, field);
        let all = wtxn.range(
            &vtable,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
        )?;
        let ops: Vec<crate::engine::KvOp<'_>> = all
            .iter()
            .map(|(k, _)| crate::engine::KvOp::Delete(k.as_slice()))
            .collect();
        wtxn.apply_batch(&vtable, &ops)?;
        bump_revision(wtxn.as_mut(), &vtable)?;

        // Remove both legacy HNSW metadata and the persistent graph. `delete`
        // creates a missing table rather than failing, so an error here is a
        // real storage failure and must abort the drop (v0.13.4 M1 / N-07).
        wtxn.delete(META_HNSW_TABLE, meta_key.as_bytes())?;
        self.drop_graph_in(wtxn.as_mut(), field)?;

        wtxn.delete(META_VECTOR_TABLE, meta_key.as_bytes())?;
        bump_revision(wtxn.as_mut(), &format!("schema::{}", self.name))?;
        wtxn.commit()?;
        self.invalidate_index_cache();
        self.evict_vector_cache(field);
        self.evict_node_cache(field);
        Ok(())
    }

    /// Search for the `top_k` most similar documents to `query` using the
    /// named vector index.
    ///
    /// Ready persistent HNSW graphs serve unfiltered queries. Flat and legacy
    /// indexes use exact scanning; `search_vectors` reports the execution path
    /// and can require ANN explicitly. Embedding writes maintain the graph in
    /// the document transaction. Metadata-only updates do not touch the graph.
    /// A supplied filter defaults to exact search; opt into filtered ANN with
    /// `VectorQueryOptions::mode` when approximate retrieval is appropriate.
    ///
    /// Results are ordered by descending similarity score (highest first).
    #[tracing::instrument(skip(self, query, pre_filter), fields(collection = %self.name, field, top_k))]
    pub fn find_nearest(
        &self,
        field: &str,
        query: &[f32],
        top_k: usize,
        pre_filter: Option<Filter>,
    ) -> Result<Vec<VectorSearchResult>, TalaDbError> {
        Ok(self
            .search_vectors(
                field,
                query,
                top_k,
                pre_filter,
                &VectorQueryOptions::default(),
            )?
            .hits)
    }

    fn matching_ids_in(
        &self,
        txn: &dyn ReadTxn,
        filter: &Filter,
    ) -> Result<HashSet<[u8; 16]>, TalaDbError> {
        let cache = self.load_indexes_in(txn)?;
        let plan = plan_full(
            filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );
        crate::query::executor::matching_ids(
            &plan,
            filter,
            txn,
            &self.name,
            &cache.indexes,
            &cache.compound_indexes,
        )
    }

    // Memory pressure lowers the budget and with it this limit.
    fn ann_filter_id_limit(&self) -> usize {
        (self
            .search_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .budget()
            / VECTOR_FILTER_BUDGET_BYTES_PER_ID)
            .max(VECTOR_FILTER_MIN_IDS)
    }

    // At most `limit` IDs are retained by any filter branch or union. Larger
    // matches switch to a visitor (for ANN, a bitmap charged to the graph loan).
    fn bounded_vector_ids_in(
        &self,
        txn: &dyn ReadTxn,
        filter: &Filter,
        limit: usize,
    ) -> Result<Option<HashSet<[u8; 16]>>, TalaDbError> {
        let cache = self.load_indexes_in(txn)?;
        let plan = plan_full(
            filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );
        crate::query::executor::matching_ids_limited(
            &plan,
            filter,
            txn,
            &self.name,
            &cache.indexes,
            &cache.compound_indexes,
            limit,
        )
    }

    fn visit_vector_ids_in(
        &self,
        txn: &dyn ReadTxn,
        filter: &Filter,
        accept: &mut dyn FnMut([u8; 16]) -> Result<(), TalaDbError>,
    ) -> Result<(), TalaDbError> {
        let cache = self.load_indexes_in(txn)?;
        let plan = if cache.fts_indexes.is_empty() {
            crate::query::QueryPlan::FullScan
        } else {
            plan_full(
                filter,
                &cache.indexes,
                &cache.fts_indexes,
                &cache.compound_indexes,
            )
        };
        crate::query::executor::visit_matching_ids(
            &plan,
            filter,
            txn,
            &self.name,
            &cache.indexes,
            &cache.compound_indexes,
            accept,
        )
    }

    fn find_nearest_in(
        &self,
        txn: &dyn ReadTxn,
        field: &str,
        query: &[f32],
        top_k: usize,
        pre_filter: Option<Filter>,
        options: &VectorQueryOptions,
    ) -> Result<(Vec<VectorSearchResult>, usize), TalaDbError> {
        use crate::vector::{RetainedVectors, VectorMetric};
        let cache = self.load_indexes_in(txn)?;
        let def = cache
            .vec_indexes
            .iter()
            .find(|d| d.field == field)
            .ok_or_else(|| TalaDbError::VectorIndexNotFound(format!("{}::{}", self.name, field)))?;
        if def.dimensions == 0 {
            return Err(TalaDbError::InvalidOperation(
                "vector dimensions must be positive".into(),
            ));
        }
        if query.len() != def.dimensions {
            return Err(TalaDbError::VectorDimensionMismatch {
                expected: def.dimensions,
                got: query.len(),
            });
        }
        if !query.iter().all(|v| v.is_finite()) {
            return Err(TalaDbError::InvalidOperation(
                "query vector must contain finite values".into(),
            ));
        }
        if top_k == 0 {
            return Ok((vec![], 0));
        }
        let table = vec_table_name(&self.name, field);
        let generation = revision(txn, &table)?;
        let cache_key = vec_meta_key(&self.name, field);
        let allowed = pre_filter
            .as_ref()
            .map(|f| self.bounded_vector_ids_in(txn, f, VECTOR_FILTER_MIN_IDS))
            .transpose()?
            .flatten();
        if allowed.as_ref().is_some_and(HashSet::is_empty) {
            return Ok((vec![], 0));
        }
        let norm = crate::vector::l2_norm(query);
        let mut ranker = vector_window::Ranker::new(top_k, options);
        let mut computations = 0;
        // `stored_norm_sq` comes from a retained block; streamed vectors
        // recompute it. Both give the same bits (see `RetainedVectors`).
        let mut score =
            |id: Ulid, values: &[f32], stored_norm_sq: Option<f32>| -> Result<(), TalaDbError> {
                if values.len() != query.len() {
                    return Ok(());
                }
                computations += 1;
                let similarity = match stored_norm_sq {
                    Some(norm_sq) => {
                        crate::vector::score_with_norms(&def.metric, query, norm, values, norm_sq)
                    }
                    None => crate::vector::score_with_query_norm(&def.metric, query, norm, values),
                };
                ranker.offer(self, txn, id, similarity)
            };
        // Sparse filters batch point reads in key order. Dense filters use an
        // existing decoded block or one contiguous scan, decoding only matches.
        // Filtered reads never populate the full-vector cache. A partial block
        // supplies only the vectors up to its last ID; the rest come from
        // storage exactly as they would without a block.
        if let Some(filter) = &pre_filter
            && allowed.is_none()
        {
            let cached = self
                .search_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .vectors(&cache_key, generation);
            if let Some(retained) = cached.as_ref().filter(|r| !r.partial) {
                // Blocks are built by ordered scans. Reuse their vectors without
                // building an ID map or copying a collection-sized block.
                let block = &retained.block;
                self.visit_vector_ids_in(txn, filter, &mut |id| {
                    let id = Ulid::from_bytes(id);
                    if let Ok(i) = block.ids.binary_search(&id) {
                        let start = i * block.dimensions;
                        score(
                            id,
                            &block.values[start..start + block.dimensions],
                            retained.norm_sq(i),
                        )?;
                    }
                    Ok(())
                })?;
            } else {
                let prefix = cached.as_ref().and_then(|r| Some((r, r.resume_after()?)));
                let chunk_size = (64 * 1024 / def.dimensions.saturating_mul(4)).clamp(1, 256);
                let mut keys = Vec::with_capacity(chunk_size);
                let mut flush = |keys: &mut Vec<[u8; 16]>| -> Result<(), TalaDbError> {
                    // The batch visits keys in sorted order; score the ones the
                    // prefix covers from it, in that order, and read the rest.
                    if let Some((retained, last)) = prefix {
                        keys.sort_unstable();
                        keys.dedup();
                        let covered = keys.partition_point(|key| *key <= last);
                        let block = &retained.block;
                        for key in keys.drain(..covered) {
                            let id = Ulid::from_bytes(key);
                            if let Ok(i) = block.ids.binary_search(&id) {
                                let start = i * block.dimensions;
                                score(
                                    id,
                                    &block.values[start..start + block.dimensions],
                                    retained.norm_sq(i),
                                )?;
                            }
                        }
                    }
                    crate::query::key_batch::visit(txn, &table, keys, &mut |id, bytes| {
                        if let Some(values) = decode_f32_vec(bytes) {
                            score(Ulid::from_bytes(*id), &values, None)?;
                        }
                        Ok(())
                    })
                };
                self.visit_vector_ids_in(txn, filter, &mut |id| {
                    keys.push(id);
                    if keys.len() == chunk_size {
                        flush(&mut keys)?;
                    }
                    Ok(())
                })?;
                if !keys.is_empty() {
                    flush(&mut keys)?;
                }
            }
        } else if let Some(ids) = allowed {
            let count = usize::try_from(txn.count_entries(&table)?).unwrap_or(usize::MAX);
            if ids.len() <= count / 8 {
                let mut keys: Vec<_> = ids.into_iter().collect();
                keys.sort_unstable();
                // Bound batched copies by roughly 64 KiB, except when one
                // vector alone is larger. Table opens amortise across the batch.
                let chunk_size = (64 * 1024 / def.dimensions.saturating_mul(4)).clamp(1, 256);
                for chunk in keys.chunks(chunk_size) {
                    let refs: Vec<_> = chunk.iter().map(<[u8; 16]>::as_slice).collect();
                    for (id, bytes) in chunk.iter().zip(txn.get_many(&table, &refs)?) {
                        if let Some(bytes) = bytes
                            && let Some(values) = decode_f32_vec(&bytes)
                        {
                            score(Ulid::from_bytes(*id), &values, None)?;
                        }
                    }
                }
            } else {
                let cached = self
                    .search_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .vectors(&cache_key, generation);
                let mut resume = None;
                if let Some(retained) = &cached {
                    let block = &retained.block;
                    for (i, (id, values)) in block
                        .ids
                        .iter()
                        .zip(block.values.chunks_exact(block.dimensions))
                        .enumerate()
                    {
                        if ids.contains(&id.to_bytes()) {
                            score(*id, values, retained.norm_sq(i))?;
                        }
                    }
                    resume = retained.resume_after();
                }
                // Without a block, or after a partial one, scan in key order.
                if cached.is_none() || resume.is_some() {
                    txn.scan(
                        &table,
                        resume.as_ref().map_or(std::ops::Bound::Unbounded, |key| {
                            std::ops::Bound::Excluded(key.as_slice())
                        }),
                        std::ops::Bound::Unbounded,
                        &mut |key, bytes| {
                            if let Ok(id) = <[u8; 16]>::try_from(key)
                                && ids.contains(&id)
                                && let Some(values) = decode_f32_vec(bytes)
                            {
                                score(Ulid::from_bytes(id), &values, None)?;
                            }
                            Ok(crate::engine::ScanFlow::Continue)
                        },
                    )?;
                }
            }
        } else {
            // An older block stays resident until `reserve_block` below,
            // which may reuse its buffers for this revision's block.
            let (cached, epoch) = {
                let mut cache = self
                    .search_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (cache.current_vectors(&cache_key, generation), cache.epoch)
            };
            if let Some(retained) = cached {
                let block = &retained.block;
                for (i, (id, values)) in block
                    .ids
                    .iter()
                    .zip(block.values.chunks_exact(block.dimensions))
                    .enumerate()
                {
                    score(*id, values, retained.norm_sq(i))?;
                }
                // A partial block ends at its last ID: stream the rest of the
                // table after it, in key order, as an uncached scan would.
                if let Some(after) = retained.resume_after() {
                    txn.scan(
                        &table,
                        std::ops::Bound::Excluded(after.as_slice()),
                        std::ops::Bound::Unbounded,
                        &mut |key, bytes| {
                            if let Ok(id) = <[u8; 16]>::try_from(key)
                                && let Some(values) = decode_f32_vec(bytes)
                            {
                                score(Ulid::from_bytes(id), &values, None)?;
                            }
                            Ok(crate::engine::ScanFlow::Continue)
                        },
                    )?;
                }
            } else {
                let count = usize::try_from(txn.count_entries(&table)?).unwrap_or(usize::MAX);
                // Reserve before decoding a block: a full one, with norms for
                // cosine if they fit, else the prefix that fits in idle memory
                // (`SearchCache::reserve_block`). Only cosine reads the stored
                // norm; other metrics retain none. Concurrent exact queries
                // that cannot claim space simply stream the table.
                let lease = self
                    .search_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reserve_block(
                        &cache_key,
                        generation,
                        count,
                        def.dimensions,
                        def.metric == VectorMetric::Cosine,
                        count.div_ceil(PARTIAL_BLOCK_MIN_SHARE),
                    );
                let retain = lease.is_some();
                let (mut reservation, capacity, norms, block) = match lease {
                    Some(lease) => (
                        Some(lease.reservation),
                        lease.capacity,
                        lease.norms,
                        lease.block,
                    ),
                    None => (None, count, false, RetainedVectors::default()),
                };
                // Declared after the reservation, so it is freed first.
                let mut retained = block;
                retained.block.dimensions = def.dimensions;
                // No-ops for buffers reused from a stale block.
                if retain {
                    retained.block.ids.reserve_exact(capacity);
                    retained
                        .block
                        .values
                        .reserve_exact(capacity.saturating_mul(def.dimensions));
                    if norms {
                        retained.norms.reserve_exact(capacity);
                    }
                }
                txn.scan(
                    &table,
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Unbounded,
                    &mut |key, bytes| {
                        if let Ok(id) = <[u8; 16]>::try_from(key)
                            && let Some(values) = decode_f32_vec(bytes)
                            && values.len() == def.dimensions
                        {
                            // The prefix ends at the first valid vector that
                            // does not fit; that one and all after it stream.
                            let keep = retain && retained.block.ids.len() < capacity;
                            retained.partial |= retain && !keep;
                            // A retained cosine block computes each norm once,
                            // and this first query scores with it too.
                            let norm_sq = (keep && norms).then(|| crate::vector::norm_sq(&values));
                            score(Ulid::from_bytes(id), &values, norm_sq)?;
                            if keep {
                                retained.block.ids.push(Ulid::from_bytes(id));
                                retained.block.values.extend(values);
                                retained.norms.extend(norm_sq);
                            }
                        }
                        Ok(crate::engine::ScanFlow::Continue)
                    },
                )?;
                if retain && retained.bytes() <= reservation.as_ref().unwrap().bytes {
                    let mut cache = self
                        .search_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    drop(reservation.take());
                    cache.insert_vectors(&cache_key, generation, retained, epoch);
                }
            }
        }
        self.load_results_in(txn, ranker.ranked())
            .map(|rows| (rows, computations))
    }

    /// Promote a flat/legacy index or compact an existing persistent HNSW graph.
    pub fn upgrade_vector_index(&self, field: &str) -> Result<(), TalaDbError> {
        self.rebuild_vector_index(field, None)
    }

    /// Load full documents for a set of `(Ulid, score)` pairs.
    fn load_results_in(
        &self,
        rtxn: &dyn ReadTxn,
        scored: Vec<(ulid::Ulid, f32)>,
    ) -> Result<Vec<VectorSearchResult>, TalaDbError> {
        self.load_results_limited_in(rtxn, scored, None)
    }

    pub(super) fn load_results_limited_in(
        &self,
        rtxn: &dyn ReadTxn,
        scored: Vec<(ulid::Ulid, f32)>,
        limit: Option<usize>,
    ) -> Result<Vec<VectorSearchResult>, TalaDbError> {
        let docs_table = docs_table_name(&self.name);
        let mut results = Vec::with_capacity(limit.map_or(scored.len(), |n| n.min(scored.len())));
        for (id, score) in scored {
            if limit.is_some_and(|n| results.len() >= n) {
                break;
            }
            if let Some(bytes) = rtxn.get(&docs_table, &id.to_bytes())? {
                let mut document: Document = postcard::from_bytes(&bytes)?;
                // Match `find`: encrypted fields come back as plaintext.
                self.decrypt_doc(&mut document)?;
                results.push(VectorSearchResult { document, score });
            }
        }
        Ok(results)
    }

    /// Return a description of all indexes on this collection.
    pub fn list_indexes(&self) -> Result<CollectionIndexInfo, TalaDbError> {
        let btree = self.load_indexes()?.into_iter().map(|d| d.field).collect();
        let fts = self
            .load_fts_indexes()?
            .into_iter()
            .map(|d| d.field)
            .collect();
        let vector = self
            .load_vector_indexes()?
            .into_iter()
            .map(|d| d.field)
            .collect();
        Ok(CollectionIndexInfo { btree, fts, vector })
    }

    fn load_vector_indexes(&self) -> Result<Vec<VectorDef>, TalaDbError> {
        let rtxn = self.backend.begin_read()?;
        self.read_vector_indexes(rtxn.as_ref())
    }

    fn read_vector_indexes(
        &self,
        rtxn: &dyn crate::engine::ReadTxn,
    ) -> Result<Vec<VectorDef>, TalaDbError> {
        self.scan_meta(rtxn, META_VECTOR_TABLE, |v| Ok(postcard::from_bytes(v)?))
    }

    fn load_fts_indexes(&self) -> Result<Vec<FtsDef>, TalaDbError> {
        let rtxn = self.backend.begin_read()?;
        self.read_fts_indexes(rtxn.as_ref())
    }

    fn read_fts_indexes(
        &self,
        rtxn: &dyn crate::engine::ReadTxn,
    ) -> Result<Vec<FtsDef>, TalaDbError> {
        // Tolerates pre-versioning metadata; see `decode_fts_def`.
        self.scan_meta(rtxn, META_FTS_TABLE, |v| Ok(decode_fts_def(v)?))
    }

    fn load_indexes(&self) -> Result<Vec<IndexDef>, TalaDbError> {
        let rtxn = self.backend.begin_read()?;
        self.read_indexes(rtxn.as_ref())
    }

    fn read_indexes(
        &self,
        rtxn: &dyn crate::engine::ReadTxn,
    ) -> Result<Vec<IndexDef>, TalaDbError> {
        self.scan_meta(rtxn, META_INDEXES_TABLE, |v| Ok(postcard::from_bytes(v)?))
    }

    // ------------------------------------------------------------------
    // Write helpers
    // ------------------------------------------------------------------

    fn write_doc_and_indexes_with_compound(
        &self,
        doc: &Document,
        old_doc: Option<&Document>,
        cache: &CachedIndexes,
        wtxn: &mut dyn crate::engine::WriteTxn,
    ) -> Result<(), TalaDbError> {
        self.write_docs_and_indexes(&[(doc, old_doc)], cache, wtxn)
    }

    /// Write `docs` and maintain every index, grouping storage operations by
    /// table so each table is resolved **once per batch** rather than once per
    /// document per index.
    ///
    /// Ordering within a table is deletes-before-puts, which is safe because
    /// every index key embeds the document's ULID: one document's delete can
    /// never target another's insert. FTS corpus statistics are likewise
    /// accumulated in memory and written once, instead of a read-modify-write
    /// of the same record per document.
    ///
    /// Each element is `(new_doc, previous_version)`; `None` means an insert.
    fn write_docs_and_indexes(
        &self,
        docs: &[(&Document, Option<&Document>)],
        cache: &CachedIndexes,
        wtxn: &mut dyn crate::engine::WriteTxn,
    ) -> Result<(), TalaDbError> {
        use crate::engine::KvOp;
        if docs.is_empty() {
            return Ok(());
        }
        let tables = &cache.tables;

        // An update whose indexed field did not change produces a delete and a
        // put of the *same* key — work that cancels out. Detecting that here is
        // what keeps `$set` on one field from paying for every other index on
        // the collection: without it, flagging 2500 documents re-tokenized a
        // full-text field none of them touched, once per document, plus a
        // storage read each for the recorded document length.
        //
        // Only meaningful for updates (`old_doc` is `Some`) and only when the
        // id is unchanged, since every index key embeds it.
        fn unchanged<'a>(doc: &'a Document, old_doc: Option<&&'a Document>, field: &str) -> bool {
            old_doc.is_some_and(|old| old.id == doc.id && old.get(field) == doc.get(field))
        }

        // --- document bodies ---
        let mut doc_keys: Vec<[u8; 16]> = Vec::with_capacity(docs.len());
        let mut doc_bodies: Vec<Vec<u8>> = Vec::with_capacity(docs.len());
        for (doc, _) in docs {
            doc_keys.push(doc.id.to_bytes());
            doc_bodies.push(crate::document::value_depth::encode(doc)?);
        }
        let body_ops: Vec<KvOp<'_>> = doc_keys
            .iter()
            .zip(&doc_bodies)
            .map(|(k, v)| KvOp::Put(k.as_slice(), v.as_slice()))
            .collect();
        wtxn.apply_batch(&tables.docs, &body_ops)?;
        // Storage has copied these bytes. Release the serialized bodies before
        // allocating scalar/FTS/vector index operations for the same batch.
        drop(body_ops);
        drop(doc_bodies);
        drop(doc_keys);

        // --- secondary indexes ---
        for (idx, table) in cache.indexes.iter().zip(&tables.btree) {
            let mut removed = 0u64;
            let mut added = 0u64;
            let mut keys: Vec<(Vec<u8>, bool)> = Vec::new(); // (key, is_delete)
            for (doc, old_doc) in docs {
                if unchanged(doc, old_doc.as_ref(), &idx.field) {
                    continue;
                }
                if let Some(old) = old_doc
                    && let Some(old_val) = old.get(&idx.field)
                {
                    removed += u64::from(matches!(old_val, Value::Array(_)));
                    keys.extend(
                        encode_index_keys(old_val, old.id)
                            .into_iter()
                            .map(|k| (k, true)),
                    );
                }
                if let Some(new_val) = doc.get(&idx.field) {
                    added += u64::from(matches!(new_val, Value::Array(_)));
                    keys.extend(
                        encode_index_keys(new_val, doc.id)
                            .into_iter()
                            .map(|k| (k, false)),
                    );
                }
            }
            // Count empty/unindexable arrays even when no key was produced.
            adjust_index_arrays(wtxn, &self.name, &idx.field, removed, added)?;
            if keys.is_empty() {
                continue;
            }
            // Deletes first: an update whose indexed value is unchanged emits
            // the same key twice, and the put must win.
            let ops: Vec<KvOp<'_>> = keys
                .iter()
                .filter(|(_, del)| *del)
                .map(|(k, _)| KvOp::Delete(k.as_slice()))
                .chain(
                    keys.iter()
                        .filter(|(_, del)| !*del)
                        .map(|(k, _)| KvOp::Put(k.as_slice(), &[])),
                )
                .collect();
            wtxn.apply_batch(table, &ops)?;
        }

        // --- FTS indexes ---
        for (fts, (fts_table, len_table, stats_table)) in cache.fts_indexes.iter().zip(&tables.fts)
        {
            let mut posting_deletes: Vec<Vec<u8>> = Vec::new();
            let mut posting_puts: Vec<(Vec<u8>, [u8; 4])> = Vec::new();
            let mut len_deletes: Vec<[u8; 16]> = Vec::new();
            let mut len_puts: Vec<([u8; 16], [u8; 4])> = Vec::new();
            let mut removed_total: Vec<u32> = Vec::new();
            let mut added_total: Vec<u32> = Vec::new();

            for (doc, old_doc) in docs {
                // Re-tokenizing unchanged text is the most expensive no-op in
                // this function — see `unchanged`.
                if unchanged(doc, old_doc.as_ref(), &fts.field) {
                    continue;
                }
                if let Some(old) = old_doc
                    && let Some(crate::document::Value::Str(old_text)) = old.get(&fts.field)
                {
                    for token in tokenize(old_text) {
                        posting_deletes.push(encode_fts_key(&token, &old.id));
                    }
                    // Trust the recorded length over a re-tokenization of the
                    // old text: if the tokenizer ever changes, the stored value
                    // is what the running totals were actually built from.
                    let stored = wtxn
                        .get(len_table, &old.id.to_bytes())?
                        .map(|b| decode_doc_len(&b));
                    removed_total.push(stored.unwrap_or_else(|| token_frequencies(old_text).1));
                    len_deletes.push(old.id.to_bytes());
                }
                if let Some(crate::document::Value::Str(new_text)) = doc.get(&fts.field) {
                    let (freqs, doc_len) = token_frequencies(new_text);
                    for (token, tf) in &freqs {
                        posting_puts.push((encode_fts_key(token, &doc.id), encode_tf(*tf)));
                    }
                    len_puts.push((doc.id.to_bytes(), encode_doc_len(doc_len)));
                    added_total.push(doc_len);
                }
            }

            if !posting_deletes.is_empty() || !posting_puts.is_empty() {
                let ops: Vec<KvOp<'_>> = posting_deletes
                    .iter()
                    .map(|k| KvOp::Delete(k.as_slice()))
                    .chain(
                        posting_puts
                            .iter()
                            .map(|(k, v)| KvOp::Put(k.as_slice(), v.as_slice())),
                    )
                    .collect();
                wtxn.apply_batch(fts_table, &ops)?;
            }
            if !len_deletes.is_empty() || !len_puts.is_empty() {
                let ops: Vec<KvOp<'_>> = len_deletes
                    .iter()
                    .map(|k| KvOp::Delete(k.as_slice()))
                    .chain(
                        len_puts
                            .iter()
                            .map(|(k, v)| KvOp::Put(k.as_slice(), v.as_slice())),
                    )
                    .collect();
                wtxn.apply_batch(len_table, &ops)?;
            }
            if !removed_total.is_empty() || !added_total.is_empty() {
                adjust_fts_stats_batch(wtxn, stats_table, &removed_total, &added_total)?;
            }
        }

        // --- vector indexes ---
        for (vdef, vtable) in cache.vec_indexes.iter().zip(&tables.vectors) {
            let mut deletes: Vec<[u8; 16]> = Vec::new();
            let mut puts: Vec<([u8; 16], Vec<u8>)> = Vec::new();
            for (doc, old_doc) in docs {
                // An embedding is the largest value in a typical document;
                // rewriting it because some other field changed is pure cost.
                if unchanged(doc, old_doc.as_ref(), &vdef.field) {
                    continue;
                }
                if old_doc.is_some() {
                    deletes.push(doc.id.to_bytes());
                }
                if let Some(val) = doc.get(&vdef.field)
                    && let Some(vec) = value_to_f32_vec(val)
                {
                    // A wrong-length vector used to be skipped here, which
                    // stored the document but left it out of the index: it
                    // could never be returned by `find_nearest`, and nothing
                    // said so. On a vector database that is the worst kind of
                    // failure — a silently incomplete result set. Reject the
                    // write instead; the transaction rolls back uncommitted.
                    //
                    // Only a value that *parses* as a vector is checked. A
                    // missing field, or a `null` standing in for "not embedded
                    // yet", is still perfectly legal.
                    if vec.len() != vdef.dimensions {
                        return Err(TalaDbError::VectorDimensionMismatch {
                            expected: vdef.dimensions,
                            got: vec.len(),
                        });
                    }
                    if vec.iter().any(|v| !v.is_finite()) {
                        return Err(TalaDbError::InvalidOperation(
                            "vector components must be finite f32 values".into(),
                        ));
                    }
                    puts.push((doc.id.to_bytes(), encode_f32_vec(&vec)));
                }
            }
            if deletes.is_empty() && puts.is_empty() {
                continue;
            }
            let ops: Vec<KvOp<'_>> = deletes
                .iter()
                .map(|k| KvOp::Delete(k.as_slice()))
                .chain(
                    puts.iter()
                        .map(|(k, v)| KvOp::Put(k.as_slice(), v.as_slice())),
                )
                .collect();
            wtxn.apply_batch(vtable, &ops)?;
            let generation = bump_revision(wtxn, vtable)?;
            self.maintain_graph_in(wtxn, vtable, generation, &ops)?;
        }

        // --- compound indexes ---
        for (cidx, ctable) in cache.compound_indexes.iter().zip(&tables.compound) {
            let field_refs: Vec<&str> = cidx
                .fields
                .iter()
                .map(std::string::String::as_str)
                .collect();
            let mut deletes: Vec<Vec<u8>> = Vec::new();
            let mut puts: Vec<Vec<u8>> = Vec::new();
            for (doc, old_doc) in docs {
                // Unchanged only when *every* member field is unchanged — the
                // compound key is built from all of them.
                if field_refs
                    .iter()
                    .all(|f| unchanged(doc, old_doc.as_ref(), f))
                    && old_doc.is_some()
                {
                    continue;
                }
                if let Some(old) = old_doc {
                    let old_vals: Option<Vec<&Value>> =
                        field_refs.iter().map(|f| old.get(f)).collect();
                    if let Some(v) = old_vals {
                        deletes.extend(encode_compound_keys(&v, old.id)?);
                    }
                }
                let new_vals: Option<Vec<&Value>> = field_refs.iter().map(|f| doc.get(f)).collect();
                if let Some(v) = new_vals {
                    puts.extend(encode_compound_keys(&v, doc.id)?);
                }
            }
            if deletes.is_empty() && puts.is_empty() {
                continue;
            }
            let ops: Vec<KvOp<'_>> = deletes
                .iter()
                .map(|k| KvOp::Delete(k.as_slice()))
                .chain(puts.iter().map(|k| KvOp::Put(k.as_slice(), &[])))
                .collect();
            wtxn.apply_batch(ctable, &ops)?;
        }

        Ok(())
    }

    // ------------------------------------------------------------------
    // Public API
    // ------------------------------------------------------------------

    pub fn insert(&self, mut fields: Vec<(String, Value)>) -> Result<Ulid, TalaDbError> {
        let supplied = take_supplied_id(&mut fields)?;
        // Auto-stamp `_changed_at` so callers always have a last-modified time.
        // Engine-owned: a caller-supplied value is dropped.
        fields.retain(|(k, _)| k != "_changed_at");
        fields.push(("_changed_at".into(), Value::Int(now_ms() as i64)));
        let mut doc = match supplied {
            Some(id) => Document::with_id(id, fields),
            None => Document::new(fields),
        };
        // Encrypt nominated fields before writing indexes or the doc body.
        // Index entries are written from the plaintext doc, so encrypted fields
        // are not indexable (intentional — see `with_field_encryption` docs).
        self.encrypt_doc(&mut doc)?;
        let mut wtxn = self.backend.begin_write()?;
        let cache = self.load_indexes_in(&WriteView(wtxn.as_ref()))?;
        // The existence check belongs inside the exclusive write transaction.
        // A read transaction followed by a write transaction lets two callers
        // both observe "absent" and then overwrite each other sequentially.
        if supplied.is_some()
            && wtxn
                .get(&docs_table_name(&self.name), &doc.id.to_bytes())?
                .is_some()
        {
            return Err(TalaDbError::DuplicateId(doc.id.to_string()));
        }
        self.write_doc_and_indexes_with_compound(&doc, None, &cache, wtxn.as_mut())?;
        let id = doc.id;
        // Audit row commits atomically with the insert.
        if let Some(caller) = &self.audit_caller {
            write_audit_entry(
                wtxn.as_mut(),
                &self.name,
                AuditOp::Insert,
                &id.to_string(),
                caller,
            )?;
        }
        wtxn.commit()?;
        crate::watch::notify(&self.watch_registry);
        Ok(id)
    }

    pub fn insert_many(&self, items: Vec<Vec<(String, Value)>>) -> Result<Vec<Ulid>, TalaDbError> {
        let ts = now_ms() as i64;
        let mut supplied_ids: Vec<Ulid> = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut docs: Vec<Document> = Vec::with_capacity(items.len());
        for mut fields in items {
            let supplied = take_supplied_id(&mut fields)?;
            fields.retain(|(k, _)| k != "_changed_at");
            fields.push(("_changed_at".into(), Value::Int(ts)));
            docs.push(match supplied {
                Some(id) => {
                    // Within the batch as well as against storage: two documents
                    // carrying one id would otherwise have the second silently
                    // overwrite the first, and `insert_many` would report two
                    // ids for one stored document.
                    if !seen_ids.insert(id) {
                        return Err(TalaDbError::DuplicateId(id.to_string()));
                    }
                    supplied_ids.push(id);
                    Document::with_id(id, fields)
                }
                None => Document::new(fields),
            });
        }
        for doc in &mut docs {
            self.encrypt_doc(doc)?;
        }
        let mut wtxn = self.backend.begin_write()?;
        let cache = self.load_indexes_in(&WriteView(wtxn.as_ref()))?;
        let docs_table = docs_table_name(&self.name);
        let supplied_keys: Vec<[u8; 16]> = supplied_ids.iter().map(Ulid::to_bytes).collect();
        let supplied_refs: Vec<&[u8]> = supplied_keys.iter().map(<[u8; 16]>::as_slice).collect();
        for (id, stored) in supplied_ids
            .iter()
            .zip(wtxn.get_many(&docs_table, &supplied_refs)?)
        {
            if stored.is_some() {
                return Err(TalaDbError::DuplicateId(id.to_string()));
            }
        }
        // One batched pass over the whole insert: every index table is opened
        // once, not once per document.
        let batch: Vec<(&Document, Option<&Document>)> = docs.iter().map(|d| (d, None)).collect();
        self.write_docs_and_indexes(&batch, &cache, wtxn.as_mut())?;
        let mut ids = Vec::with_capacity(docs.len());
        for doc in &docs {
            // Audit rows commit atomically with the batch.
            if let Some(caller) = &self.audit_caller {
                write_audit_entry(
                    wtxn.as_mut(),
                    &self.name,
                    AuditOp::Insert,
                    &doc.id.to_string(),
                    caller,
                )?;
            }
            ids.push(doc.id);
        }
        wtxn.commit()?;
        crate::watch::notify(&self.watch_registry);
        Ok(ids)
    }

    #[tracing::instrument(skip(self, filter), fields(collection = %self.name))]
    pub fn find(&self, filter: Filter) -> Result<Vec<Document>, TalaDbError> {
        let rtxn = self.backend.begin_read()?;
        let cache = self.load_indexes_in(rtxn.as_ref())?;
        let qplan = plan_full(
            &filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );

        let docs = execute(&qplan, &filter, rtxn.as_ref(), &self.name, None)?;
        self.decrypt_docs(docs)
    }

    /// Return the first document matching `filter`, or `None`.
    ///
    /// Stops at the first match rather than materialising the whole result set
    /// and taking its head — on an unindexed predicate that is the difference
    /// between decoding one document and decoding the entire collection.
    ///
    /// "First" means first in the plan's natural order (index order for an
    /// index-backed plan, `_id` order for a scan), which is the same document
    /// the previous implementation returned.
    pub fn find_one(&self, filter: Filter) -> Result<Option<Document>, TalaDbError> {
        let rtxn = self.backend.begin_read()?;
        let cache = self.load_indexes_in(rtxn.as_ref())?;
        let qplan = plan_full(
            &filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );

        let docs = crate::query::executor::execute_limited(
            &qplan,
            &filter,
            rtxn.as_ref(),
            &self.name,
            None,
            Some(1),
        )?;
        Ok(self.decrypt_docs(docs)?.into_iter().next())
    }

    /// Like `find`, but with sort, pagination, and field projection.
    ///
    /// Processing order:
    /// 1. Filter (index-accelerated where possible)
    /// 2. Sort (`options.sort`)
    /// 3. Skip (`options.skip`)
    /// 4. Limit (`options.limit`)
    /// 5. Projection (`options.fields`, then `options.exclude`)
    #[tracing::instrument(skip(self, filter, options), fields(collection = %self.name))]
    pub fn find_with_options(
        &self,
        filter: Filter,
        options: FindOptions,
    ) -> Result<Vec<Document>, TalaDbError> {
        let deadline = options.timeout.map(|d| std::time::Instant::now() + d);
        let rtxn = self.backend.begin_read()?;
        let cache = self.load_indexes_in(rtxn.as_ref())?;
        let qplan = plan_full(
            &filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );

        // Without a sort the result is the plan's natural order, so `skip +
        // limit` documents are all that can ever be observed — stop the walk
        // there instead of decoding the rest and throwing them away. With a
        // sort, every candidate can still reach the page, so no limit is
        // pushed down.
        let pushdown = if options.sort.is_empty() {
            options
                .limit
                .map(|l| clamp_to_usize(options.skip).saturating_add(clamp_to_usize(l)))
        } else {
            None
        };
        let indexed = if matches!(filter, Filter::All) && options.timeout.is_none() {
            if let Some(limit) = options.limit {
                let skip = clamp_to_usize(options.skip);
                let keep = skip.saturating_add(clamp_to_usize(limit));
                self.sorted_index_candidates(rtxn.as_ref(), &cache, &options.sort, skip, keep)?
            } else {
                None
            }
        } else {
            None
        };
        // Rows of rank below `skipped` were left out without being decoded.
        let (mut docs, skipped) = match indexed {
            Some(page) => (page.docs, page.skipped),
            None => (
                crate::query::executor::execute_limited(
                    &qplan,
                    &filter,
                    rtxn.as_ref(),
                    &self.name,
                    deadline,
                    pushdown,
                )?,
                0,
            ),
        };
        // Decrypt encrypted fields before sorting/projecting.
        docs = self.decrypt_docs(docs)?;

        // Sort — if both sort and limit are set, use a partial sort (O(n + k log k))
        // which is dramatically faster than the O(n log n) full sort when
        // `skip + limit` is small compared to the candidate set.
        if !options.sort.is_empty() {
            if let Some(limit) = options.limit {
                let keep = clamp_to_usize(options.skip).saturating_add(clamp_to_usize(limit));
                partial_sort_documents(&mut docs, &options.sort, keep - skipped);
            } else {
                sort_documents(&mut docs, &options.sort);
            }
        }

        // Skip
        let skip = clamp_to_usize(options.skip) - skipped;
        if skip > 0 {
            if skip >= docs.len() {
                return Ok(vec![]);
            }
            docs.drain(..skip);
        }

        // Limit
        if let Some(limit) = options.limit {
            docs.truncate(clamp_to_usize(limit));
        }

        // Projection
        if let Some(ref fields) = options.fields {
            docs = docs
                .into_iter()
                .map(|d| project_document(d, fields))
                .collect();
        }
        if let Some(ref exclude) = options.exclude {
            docs = docs
                .into_iter()
                .map(|d| exclude_fields(d, exclude))
                .collect();
        }

        Ok(docs)
    }

    /// Serve a bounded `$sort` (+`$skip`/`$limit`) straight from a secondary
    /// index, decoding only the documents on the requested page.
    ///
    /// Returns `None` when the shape doesn't qualify and the caller should fall
    /// back to the ordinary scan-then-sort path.
    ///
    /// Why this exists: without it, `[$sort, $skip, $limit]` over an unfiltered
    /// collection decodes **every** document just to order them and then throw
    /// all but a page away — the dominant cost of paging a large catalog.
    /// Walking the index touches no documents at all.
    ///
    /// Correctness rests on two facts:
    /// * index keys are `encode_value_prefix(value) ++ ulid` with an
    ///   order-preserving encoding, so index order **is** `(value, id)` order —
    ///   the total order the sort comparator defines. This holds for every value
    ///   type *except* a field mixing `Int` and `Float`: those carry distinct
    ///   type tags (`TAG_INT` < `TAG_FLOAT`), so the index groups all integers
    ///   before all floats while `cmp_values` compares them numerically. We
    ///   detect that case below and decline the fast path;
    /// * only the *first* sort key needs to be indexed. Documents past the run
    ///   of ties that straddles the page boundary compare strictly worse on that
    ///   first key, so no later key can pull them onto the page. We therefore
    ///   take the page plus the rest of its boundary tie-run, decode just those,
    ///   and let the normal pipeline order them on the full multi-key spec.
    fn aggregate_via_sorted_index(
        &self,
        pipeline: &[Stage],
    ) -> Result<Option<Vec<Document>>, TalaDbError> {
        let Some(Stage::Sort(specs)) = pipeline.first() else {
            return Ok(None);
        };
        if specs.is_empty() {
            return Ok(None);
        }
        // Only worth it when the reachable set is bounded by a `$limit`.
        let Some(keep) = crate::aggregate::reachable_after_sort(&pipeline[1..]) else {
            return Ok(None);
        };

        let rtxn = self.backend.begin_read()?;
        let cache = self.load_indexes_in(rtxn.as_ref())?;
        // `$skip` runs inside the pipeline, so every row up to `keep` is needed.
        let Some(page) = self.sorted_index_candidates(rtxn.as_ref(), &cache, specs, 0, keep)?
        else {
            return Ok(None);
        };
        Ok(Some(execute_pipeline(page.docs, pipeline)?))
    }

    /// The candidates for the first `keep` rows of `sort`, read from the index
    /// on its first key — or `None` when the index cannot prove its order is
    /// the sort's order, and the caller must scan and sort.
    fn sorted_index_candidates(
        &self,
        rtxn: &dyn ReadTxn,
        cache: &CachedIndexes,
        sort: &[crate::query::options::SortSpec],
        skip: usize,
        keep: usize,
    ) -> Result<Option<crate::query::sorted_index::SortedPage>, TalaDbError> {
        let Some(spec) = sort.first() else {
            return Ok(None);
        };
        #[cfg(feature = "encryption")]
        if self.field_encryption.is_some() {
            return Ok(None);
        }
        if !cache.indexes.iter().any(|i| i.field == spec.field) {
            return Ok(None);
        }
        // Entry count alone cannot prove completeness: multiple array entries
        // can conceal a missing field, and array sort compares whole values.
        let arrays = rtxn.get(
            META_INDEX_ARRAYS_TABLE,
            meta_key(&self.name, &spec.field).as_bytes(),
        )?;
        if arrays.as_deref() != Some(0u64.to_le_bytes().as_slice()) {
            return Ok(None);
        }
        // A document without the field has no index entry, and mixed Int/Float,
        // NaN and signed zero order differently in the index than in the sort.
        // Any of them sends the query to the scan-and-sort path.
        if !crate::query::sorted_index::index_order_is_sort_order(rtxn, &self.name, &spec.field)? {
            return Ok(None);
        }
        crate::query::sorted_index::sorted_page(rtxn, &self.name, sort, skip, keep)
    }

    /// Execute an aggregation pipeline against the collection.
    ///
    /// If the first stage is `Stage::Match`, the query planner is consulted so
    /// that any available index can be used to narrow the candidate set before
    /// the remaining stages run. An unfiltered, bounded `$sort` is instead served
    /// directly from that field's index — see `aggregate_via_sorted_index`.
    ///
    /// With `with_field_encryption` (the `encryption` feature), every stage
    /// sees decrypted values, except a leading `$match`: like
    /// [`find`](Self::find), it is evaluated on stored values, so it cannot
    /// match an encrypted field by value (`$eq` never matches, `$ne` always
    /// does). Filter on plaintext fields there.
    pub fn aggregate(
        &self,
        pipeline: crate::aggregate::Pipeline,
    ) -> Result<Vec<Document>, TalaDbError> {
        if let Some(page) = self.aggregate_via_sorted_index(&pipeline)? {
            return Ok(page);
        }

        let (initial_docs, rest_start) = if let Some(Stage::Match(filter)) = pipeline.first() {
            let rtxn = self.backend.begin_read()?;
            let cache = self.load_indexes_in(rtxn.as_ref())?;
            let plan = plan_full(
                filter,
                &cache.indexes,
                &cache.fts_indexes,
                &cache.compound_indexes,
            );

            let docs = match pipeline.get(1) {
                // `$group` reads only its key's and accumulators' fields, so
                // decode just those and the filter's. Any other next stage
                // sees whole documents.
                Some(Stage::Group { key, accumulators }) => {
                    let fields = crate::query::filter_document::fields_with(
                        filter,
                        crate::aggregate::group_input_fields(key, accumulators),
                    );
                    crate::query::executor::execute_projected(
                        &plan,
                        filter,
                        rtxn.as_ref(),
                        &self.name,
                        fields,
                    )?
                }
                _ => execute(&plan, filter, rtxn.as_ref(), &self.name, None)?,
            };
            (docs, 1usize)
        } else {
            let rtxn = self.backend.begin_read()?;
            let docs = execute(
                &crate::query::planner::QueryPlan::FullScan,
                &Filter::All,
                rtxn.as_ref(),
                &self.name,
                None,
            )?;
            (docs, 0usize)
        };

        // Field-encrypted values are decrypted before any stage sees them, as
        // `find` returns them. Without this, `$group`, `$sum`, `$sort` and the
        // returned documents worked on ciphertext bytes. A leading `$match`
        // above is planned on stored values, so it still cannot match an
        // encrypted field by value — the same rule as `find`.
        let initial_docs = self.decrypt_docs(initial_docs)?;
        execute_pipeline(initial_docs, &pipeline[rest_start..])
    }

    pub fn insert_with_id(&self, doc: Document) -> Result<Ulid, TalaDbError> {
        let mut fields = doc.fields;
        fields.retain(|(key, _)| key != "_id");
        fields.push(("_id".into(), Value::Str(doc.id.to_string())));
        self.insert(fields)
    }

    /// Insert or replace a document preserving its ULID, in a single write
    /// transaction.
    ///
    /// Unlike `delete_by_id` followed by `insert_with_id`, this:
    /// - maintains secondary/FTS/vector/compound indexes against the previous
    ///   version of the document,
    /// - is atomic (no window where the document is absent).
    pub fn replace_with_id(&self, mut doc: Document) -> Result<Ulid, TalaDbError> {
        // Symmetric with the find/find_by_id read paths, which decrypt:
        // documents flowing through sync (find → export → import → replace)
        // arrive here as plaintext and must be re-encrypted before storage.
        self.encrypt_doc(&mut doc)?;
        let docs_table = docs_table_name(&self.name);
        let id = doc.id;
        let mut wtxn = self.backend.begin_write()?;
        let cache = self.load_indexes_in(&WriteView(wtxn.as_ref()))?;
        // Read the previous version inside the write txn so old index entries
        // are computed from the bytes actually being replaced.
        let old_doc: Option<Document> = match wtxn.get(&docs_table, &id.to_bytes())? {
            Some(bytes) => Some(postcard::from_bytes(&bytes)?),
            None => None,
        };
        self.write_doc_and_indexes_with_compound(&doc, old_doc.as_ref(), &cache, wtxn.as_mut())?;
        wtxn.commit()?;
        crate::watch::notify(&self.watch_registry);
        Ok(id)
    }

    pub fn find_by_id(&self, id: Ulid) -> Result<Option<Document>, TalaDbError> {
        let docs_table = docs_table_name(&self.name);
        let rtxn = self.backend.begin_read()?;
        match rtxn.get(&docs_table, &id.to_bytes())? {
            Some(bytes) => {
                let mut doc: Document = postcard::from_bytes(&bytes)?;
                // Match `find`: encrypted fields come back as plaintext.
                self.decrypt_doc(&mut doc)?;
                Ok(Some(doc))
            }
            None => Ok(None),
        }
    }

    pub fn delete_by_id(&self, id: Ulid) -> Result<bool, TalaDbError> {
        self.delete_one(Filter::Eq("_id".into(), Value::Str(id.to_string())))
    }

    /// Plan `filter` and collect its candidate ids inside the write
    /// transaction that will mutate them.
    ///
    /// Selection used to run in a separate read transaction that was dropped
    /// before `begin_write`, so a match committed by another writer in between
    /// was skipped (a phantom). redb admits one writer at a time, so reading
    /// through the writer's own view makes selection and mutation observe one
    /// state. Callers still decode each candidate and re-check the full filter:
    /// candidate selection may return a superset (index keys, projected
    /// decode), and the mutation needs the stored bytes for old-index cleanup.
    fn write_candidates(
        &self,
        filter: &Filter,
        wtxn: &dyn crate::engine::WriteTxn,
    ) -> Result<(CachedIndexes, Vec<Ulid>), TalaDbError> {
        let view = WriteView(wtxn);
        let cache = self.load_indexes_in(&view)?;
        let qplan = plan_full(
            filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );
        let candidates = crate::query::executor::candidate_ids(&qplan, filter, &view, &self.name)?;
        Ok((cache, candidates))
    }

    pub fn update_one(&self, filter: Filter, update: Update) -> Result<bool, TalaDbError> {
        let regex_cache = filter.compile_regex_cache()?;
        let docs_table = docs_table_name(&self.name);
        let mut wtxn = self.backend.begin_write()?;
        let (cache, candidates) = self.write_candidates(&filter, wtxn.as_ref())?;
        for candidate in candidates {
            let stored_old: Document = match wtxn.get(&docs_table, &candidate.to_bytes())? {
                Some(bytes) => postcard::from_bytes(&bytes)?,
                None => continue, // deleted since the snapshot
            };
            if !filter.matches_with_cache(&stored_old, &regex_cache)? {
                continue; // modified since the snapshot and no longer matches
            }
            // Clone BEFORE decryption: the write path needs the exact stored
            // ciphertext to compute matching old-index entries. Re-encrypting
            // with fresh nonces would produce different bytes and leak stale
            // index entries on any encrypted-field index.
            let mut new_doc = stored_old.clone();
            self.decrypt_doc(&mut new_doc)?;
            apply_update(&mut new_doc, update)?;
            self.encrypt_doc(&mut new_doc)?;
            self.write_doc_and_indexes_with_compound(
                &new_doc,
                Some(&stored_old),
                &cache,
                wtxn.as_mut(),
            )?;
            // Audit row commits atomically with the update.
            if let Some(caller) = &self.audit_caller {
                write_audit_entry(
                    wtxn.as_mut(),
                    &self.name,
                    AuditOp::Update,
                    &stored_old.id.to_string(),
                    caller,
                )?;
            }
            wtxn.commit()?;
            crate::watch::notify(&self.watch_registry);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn update_many(&self, filter: Filter, update: Update) -> Result<u64, TalaDbError> {
        self.update_many_result(filter, update, Ok)
    }

    /// Binding adapter: prepare the narrow result before committing any writes.
    #[doc(hidden)]
    pub fn update_many_u32(&self, filter: Filter, update: Update) -> Result<u32, TalaDbError> {
        self.update_many_result(filter, update, mutation_count_u32)
    }

    /// C binding adapter: keep the signed result distinct from its error sentinel.
    #[doc(hidden)]
    pub fn update_many_i32(&self, filter: Filter, update: Update) -> Result<i32, TalaDbError> {
        self.update_many_result(filter, update, mutation_count_i32)
    }

    fn update_many_result<T>(
        &self,
        filter: Filter,
        update: Update,
        convert_count: impl FnOnce(u64) -> Result<T, TalaDbError>,
    ) -> Result<T, TalaDbError> {
        let mut count = 0u64;
        let regex_cache = filter.compile_regex_cache()?;
        let docs_table = docs_table_name(&self.name);
        let mut wtxn = self.backend.begin_write()?;
        let (cache, candidates) = self.write_candidates(&filter, wtxn.as_ref())?;
        for chunk in candidates.chunks(WRITE_BATCH_DOCS) {
            let cand_keys: Vec<[u8; 16]> = chunk.iter().map(Ulid::to_bytes).collect();
            let cand_refs: Vec<&[u8]> = cand_keys.iter().map(<[u8; 16]>::as_slice).collect();
            let stored = wtxn.get_many(&docs_table, &cand_refs)?;
            let mut pairs = Vec::with_capacity(chunk.len());
            for bytes in stored.into_iter().flatten() {
                let stored_old: Document = postcard::from_bytes(&bytes)?;
                if !filter.matches_with_cache(&stored_old, &regex_cache)? {
                    continue;
                }
                let mut new_doc = stored_old.clone();
                self.decrypt_doc(&mut new_doc)?;
                apply_update(&mut new_doc, update.clone())?;
                self.encrypt_doc(&mut new_doc)?;
                if let Some(caller) = &self.audit_caller {
                    write_audit_entry(
                        wtxn.as_mut(),
                        &self.name,
                        AuditOp::Update,
                        &stored_old.id.to_string(),
                        caller,
                    )?;
                }
                pairs.push((new_doc, stored_old));
                count += 1;
            }
            let batch: Vec<(&Document, Option<&Document>)> =
                pairs.iter().map(|(new, old)| (new, Some(old))).collect();
            self.write_docs_and_indexes(&batch, &cache, wtxn.as_mut())?;
        }
        // Conversion belongs to the transaction: an unrepresentable binding
        // result must roll back bodies, indexes and audit rows together.
        let result = convert_count(count)?;
        wtxn.commit()?;
        crate::watch::notify(&self.watch_registry);
        Ok(result)
    }

    pub fn delete_one(&self, filter: Filter) -> Result<bool, TalaDbError> {
        let regex_cache = filter.compile_regex_cache()?;
        let docs_table = docs_table_name(&self.name);
        let mut wtxn = self.backend.begin_write()?;
        let (cache, candidates) = self.write_candidates(&filter, wtxn.as_ref())?;
        for candidate in candidates {
            let current: Document = match wtxn.get(&docs_table, &candidate.to_bytes())? {
                Some(bytes) => postcard::from_bytes(&bytes)?,
                None => continue,
            };
            if !filter.matches_with_cache(&current, &regex_cache)? {
                continue;
            }
            let doc_id = current.id.to_string();
            self.delete_doc_and_indexes_with_compound(&current, &cache, wtxn.as_mut())?;
            // Audit row commits atomically with the delete.
            if let Some(caller) = &self.audit_caller {
                write_audit_entry(wtxn.as_mut(), &self.name, AuditOp::Delete, &doc_id, caller)?;
            }
            wtxn.commit()?;
            crate::watch::notify(&self.watch_registry);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn delete_many(&self, filter: Filter) -> Result<u64, TalaDbError> {
        self.delete_many_result(filter, Ok)
    }

    /// Binding adapter: prepare the narrow result before committing any writes.
    #[doc(hidden)]
    pub fn delete_many_u32(&self, filter: Filter) -> Result<u32, TalaDbError> {
        self.delete_many_result(filter, mutation_count_u32)
    }

    /// C binding adapter: keep the signed result distinct from its error sentinel.
    #[doc(hidden)]
    pub fn delete_many_i32(&self, filter: Filter) -> Result<i32, TalaDbError> {
        self.delete_many_result(filter, mutation_count_i32)
    }

    fn delete_many_result<T>(
        &self,
        filter: Filter,
        convert_count: impl FnOnce(u64) -> Result<T, TalaDbError>,
    ) -> Result<T, TalaDbError> {
        let mut count = 0u64;
        let regex_cache = filter.compile_regex_cache()?;
        let docs_table = docs_table_name(&self.name);
        let mut wtxn = self.backend.begin_write()?;
        let (cache, candidates) = self.write_candidates(&filter, wtxn.as_ref())?;
        for chunk in candidates.chunks(WRITE_BATCH_DOCS) {
            let keys: Vec<[u8; 16]> = chunk.iter().map(Ulid::to_bytes).collect();
            let refs: Vec<&[u8]> = keys.iter().map(<[u8; 16]>::as_slice).collect();
            let mut deleted = Vec::with_capacity(chunk.len());
            for bytes in wtxn.get_many(&docs_table, &refs)?.into_iter().flatten() {
                let current: Document = postcard::from_bytes(&bytes)?;
                if !filter.matches_with_cache(&current, &regex_cache)? {
                    continue;
                }
                if let Some(caller) = &self.audit_caller {
                    write_audit_entry(
                        wtxn.as_mut(),
                        &self.name,
                        AuditOp::Delete,
                        &current.id.to_string(),
                        caller,
                    )?;
                }
                deleted.push(current);
                count += 1;
            }
            let batch: Vec<&Document> = deleted.iter().collect();
            self.delete_docs_and_indexes(&batch, &cache, wtxn.as_mut())?;
        }
        let result = convert_count(count)?;
        wtxn.commit()?;
        crate::watch::notify(&self.watch_registry);
        Ok(result)
    }

    pub fn count(&self, filter: Filter) -> Result<u64, TalaDbError> {
        // Fast path: unfiltered count reads redb's table length directly,
        // which is O(1) and avoids deserialising every document.
        if matches!(filter, Filter::All) {
            let rtxn = self.backend.begin_read()?;
            return rtxn.count_entries(&docs_table_name(&self.name));
        }
        // Run the query without the field-decryption pass that `find` does —
        // only the match count matters, not field contents. When the index
        // keys alone decide the filter (equality, or a range/`$in`/compound
        // equality the index covers), they answer the question and no
        // document is fetched or decoded at all.

        let rtxn = self.backend.begin_read()?;
        let cache = self.load_indexes_in(rtxn.as_ref())?;
        let qplan = plan_full(
            &filter,
            &cache.indexes,
            &cache.fts_indexes,
            &cache.compound_indexes,
        );
        crate::query::executor::count_matching_with_indexes(
            &qplan,
            &filter,
            rtxn.as_ref(),
            &self.name,
            &cache.indexes,
            &cache.compound_indexes,
        )
    }

    fn delete_doc_and_indexes_with_compound(
        &self,
        doc: &Document,
        cache: &CachedIndexes,
        wtxn: &mut dyn crate::engine::WriteTxn,
    ) -> Result<(), TalaDbError> {
        self.delete_docs_and_indexes(std::slice::from_ref(&doc), cache, wtxn)
    }

    /// Delete `docs` and every index entry they own, grouped by table so each
    /// table is resolved once per batch. Mirror of [`Self::write_docs_and_indexes`].
    fn delete_docs_and_indexes(
        &self,
        docs: &[&Document],
        cache: &CachedIndexes,
        wtxn: &mut dyn crate::engine::WriteTxn,
    ) -> Result<(), TalaDbError> {
        use crate::engine::KvOp;
        if docs.is_empty() {
            return Ok(());
        }
        let tables = &cache.tables;
        let ids: Vec<[u8; 16]> = docs.iter().map(|d| d.id.to_bytes()).collect();

        let body_ops: Vec<KvOp<'_>> = ids.iter().map(|k| KvOp::Delete(k.as_slice())).collect();
        wtxn.apply_batch(&tables.docs, &body_ops)?;

        for (idx, table) in cache.indexes.iter().zip(&tables.btree) {
            let removed = docs
                .iter()
                .filter(|d| matches!(d.get(&idx.field), Some(Value::Array(_))))
                .count() as u64;
            adjust_index_arrays(wtxn, &self.name, &idx.field, removed, 0)?;
            let keys: Vec<Vec<u8>> = docs
                .iter()
                .filter_map(|doc| {
                    doc.get(&idx.field)
                        .map(|val| encode_index_keys(val, doc.id))
                })
                .flatten()
                .collect();
            let ops: Vec<KvOp<'_>> = keys.iter().map(|k| KvOp::Delete(k.as_slice())).collect();
            wtxn.apply_batch(table, &ops)?;
        }

        for (fts, (fts_table, len_table, stats_table)) in cache.fts_indexes.iter().zip(&tables.fts)
        {
            let mut posting_keys: Vec<Vec<u8>> = Vec::new();
            let mut len_keys: Vec<[u8; 16]> = Vec::new();
            let mut removed: Vec<u32> = Vec::new();
            for doc in docs {
                if let Some(crate::document::Value::Str(text)) = doc.get(&fts.field) {
                    for token in tokenize(text) {
                        posting_keys.push(encode_fts_key(&token, &doc.id));
                    }
                    let stored = wtxn
                        .get(len_table, &doc.id.to_bytes())?
                        .map(|b| decode_doc_len(&b));
                    removed.push(stored.unwrap_or_else(|| token_frequencies(text).1));
                    len_keys.push(doc.id.to_bytes());
                }
            }
            let ops: Vec<KvOp<'_>> = posting_keys
                .iter()
                .map(|k| KvOp::Delete(k.as_slice()))
                .collect();
            wtxn.apply_batch(fts_table, &ops)?;
            let len_ops: Vec<KvOp<'_>> = len_keys
                .iter()
                .map(|k| KvOp::Delete(k.as_slice()))
                .collect();
            wtxn.apply_batch(len_table, &len_ops)?;
            adjust_fts_stats_batch(wtxn, stats_table, &removed, &[])?;
        }

        for vtable in &tables.vectors {
            let ops: Vec<KvOp<'_>> = ids.iter().map(|k| KvOp::Delete(k.as_slice())).collect();
            wtxn.apply_batch(vtable, &ops)?;
            let generation = bump_revision(wtxn, vtable)?;
            self.maintain_graph_in(wtxn, vtable, generation, &ops)?;
        }

        for (cidx, ctable) in cache.compound_indexes.iter().zip(&tables.compound) {
            let field_refs: Vec<&str> = cidx
                .fields
                .iter()
                .map(std::string::String::as_str)
                .collect();
            let mut keys: Vec<Vec<u8>> = Vec::new();
            for doc in docs {
                let vals: Option<Vec<&Value>> = field_refs.iter().map(|f| doc.get(f)).collect();
                if let Some(v) = vals {
                    // A delete must remove every key the write path wrote, or an
                    // array member leaves entries pointing at a document that no
                    // longer exists.
                    keys.extend(encode_compound_keys(&v, doc.id)?);
                }
            }
            let ops: Vec<KvOp<'_>> = keys.iter().map(|k| KvOp::Delete(k.as_slice())).collect();
            wtxn.apply_batch(ctable, &ops)?;
        }

        Ok(())
    }
}

fn mutation_count_u32(count: u64) -> Result<u32, TalaDbError> {
    u32::try_from(count)
        .map_err(|_| TalaDbError::InvalidOperation("result count exceeds u32 range".into()))
}

fn mutation_count_i32(count: u64) -> Result<i32, TalaDbError> {
    i32::try_from(count)
        .map_err(|_| TalaDbError::InvalidOperation("result count exceeds i32 range".into()))
}

/// Scan the writer's snapshot between batches, releasing borrowed storage
/// before editing index tables. All batches share the caller's transaction.
fn for_each_document_batch(
    txn: &mut dyn crate::engine::WriteTxn,
    table: &str,
    apply: &mut impl FnMut(&mut dyn crate::engine::WriteTxn, &[Document]) -> Result<(), TalaDbError>,
) -> Result<(), TalaDbError> {
    use crate::engine::ScanFlow;
    use std::ops::Bound;
    let mut last: Option<Vec<u8>> = None;
    let mut docs = Vec::with_capacity(WRITE_BATCH_DOCS);
    loop {
        let mut bytes = 0usize;
        let start = last.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut next = None;
        txn.scan(table, start, Bound::Unbounded, &mut |key, value| {
            docs.push(postcard::from_bytes(value)?);
            let cursor = next.get_or_insert_with(Vec::new);
            cursor.clear();
            cursor.extend_from_slice(key);
            bytes = bytes.saturating_add(value.len());
            Ok(
                if docs.len() >= WRITE_BATCH_DOCS || bytes >= WRITE_BATCH_BYTES {
                    ScanFlow::Stop
                } else {
                    ScanFlow::Continue
                },
            )
        })?;
        if docs.is_empty() {
            break;
        }
        apply(txn, &docs)?;
        last = next;
        docs.clear();
    }
    Ok(())
}

/// A document's running fusion state while the two rankings are merged.
#[derive(Default)]
struct FusedEntry {
    score: f32,
    text_rank: Option<usize>,
    vector_rank: Option<usize>,
}

/// Apply a document's arrival and/or departure to a field's corpus statistics.
///
/// Read-modify-write is safe here because every caller already holds the
/// single write transaction.
/// Apply a batch of document arrivals and departures to a field's corpus
/// statistics: one read-modify-write of the stats record regardless of how many
/// documents moved.
///
/// `add_doc`/`remove_doc` are commutative counter updates, so folding them in
/// memory and persisting once is identical to applying each in turn — and turns
/// an O(N) sequence of read-modify-writes on a single hot key into O(1).
fn adjust_fts_stats_batch(
    wtxn: &mut dyn crate::engine::WriteTxn,
    stats_table: &str,
    removed_lens: &[u32],
    added_lens: &[u32],
) -> Result<(), TalaDbError> {
    if removed_lens.is_empty() && added_lens.is_empty() {
        return Ok(());
    }
    let mut stats = decode_fts_stats(wtxn.get(stats_table, FTS_STATS_KEY)?, stats_table)?;
    for len in removed_lens {
        stats.remove_doc(*len);
    }
    for len in added_lens {
        stats.add_doc(*len);
    }
    wtxn.put(stats_table, FTS_STATS_KEY, &postcard::to_allocvec(&stats)?)?;
    Ok(())
}

fn decode_fts_stats(bytes: Option<Vec<u8>>, table: &str) -> Result<FtsStats, TalaDbError> {
    // Missing stats are legitimate for empty/legacy indexes. Existing bytes
    // must decode completely: replacing corruption with zeros damages ranking
    // and would let a subsequent write persist fabricated corpus statistics.
    let Some(bytes) = bytes else {
        return Ok(FtsStats::default());
    };
    let (stats, rest) = postcard::take_from_bytes::<FtsStats>(&bytes).map_err(|e| {
        TalaDbError::Serialization(format!("corrupt FTS statistics in '{table}': {e}"))
    })?;
    if !rest.is_empty() {
        return Err(TalaDbError::Serialization(format!(
            "corrupt FTS statistics in '{table}': trailing bytes"
        )));
    }
    Ok(stats)
}

fn apply_update(doc: &mut Document, update: Update) -> Result<(), TalaDbError> {
    match update {
        Update::Many(updates) => {
            for update in updates {
                apply_update(doc, update)?;
            }
        }
        Update::Set(pairs) => {
            for (k, v) in pairs {
                doc.set(k, v);
            }
        }
        Update::Unset(keys) => {
            for k in keys {
                doc.remove(&k);
            }
        }
        Update::Inc(pairs) => {
            for (k, delta) in pairs {
                if !matches!(delta, Value::Int(_) | Value::Float(_)) {
                    return Err(TalaDbError::TypeError {
                        expected: "numeric $inc delta".into(),
                        got: delta.type_name().into(),
                    });
                }
                let new_val = match (doc.get(&k), &delta) {
                    (Some(Value::Int(n)), Value::Int(d)) => {
                        Value::Int(n.checked_add(*d).ok_or_else(|| {
                            TalaDbError::InvalidOperation(format!(
                                "$inc overflows i64 on field \"{k}\""
                            ))
                        })?)
                    }
                    (Some(Value::Float(n)), Value::Float(d)) => Value::Float(n + d),
                    (Some(Value::Int(n)), Value::Float(d)) => Value::Float(*n as f64 + d),
                    (Some(Value::Float(n)), Value::Int(d)) => Value::Float(n + *d as f64),
                    (None, _) => delta,
                    (Some(existing), _) => {
                        return Err(TalaDbError::TypeError {
                            expected: "numeric".into(),
                            got: existing.type_name().into(),
                        });
                    }
                };
                doc.set(k, new_val);
            }
        }
        Update::Push(key, val) => match doc.get(&key).cloned() {
            Some(Value::Array(mut arr)) => {
                arr.push(val);
                doc.set(key, Value::Array(arr));
            }
            None => {
                doc.set(key, Value::Array(vec![val]));
            }
            Some(existing) => {
                return Err(TalaDbError::TypeError {
                    expected: "array".into(),
                    got: existing.type_name().into(),
                });
            }
        },
        Update::Pull(key, val) => {
            if let Some(Value::Array(arr)) = doc.get(&key).cloned() {
                let filtered: Vec<Value> = arr.into_iter().filter(|v| v != &val).collect();
                doc.set(key, Value::Array(filtered));
            }
        }
    }
    // Auto-advance _changed_at on every mutation so LWW always has a fresh timestamp.
    doc.set("_changed_at", Value::Int(now_ms() as i64));
    Ok(())
}

#[cfg(test)]
mod mutation_result_tests {
    use super::*;
    use std::cell::Cell;

    fn narrow_test_count(count: u64) -> Result<u8, TalaDbError> {
        u8::try_from(count)
            .map_err(|_| TalaDbError::InvalidOperation("test count exceeds u8 range".into()))
    }

    #[test]
    fn count_conversion_failure_rolls_back_all_batches_and_emits_no_watch_event() {
        let db = crate::Database::open_in_memory().unwrap();
        let col = db.collection("docs").unwrap().with_audit_log("test".into());
        col.insert_many(
            (0..257)
                .map(|i| {
                    vec![
                        ("n".into(), Value::Int(i)),
                        ("bucket".into(), Value::Int(i % 3)),
                        ("body".into(), Value::Str("original text".into())),
                        (
                            "v".into(),
                            Value::Array(vec![Value::Float(1.0), Value::Float(i as f64 / 257.0)]),
                        ),
                    ]
                })
                .collect(),
        )
        .unwrap();
        col.create_index("n").unwrap();
        col.create_compound_index(&["bucket", "n"]).unwrap();
        col.create_fts_index("body").unwrap();
        col.create_vector_index(
            "v",
            2,
            None,
            Some(HnswOptions {
                m: 4,
                ef_construction: 16,
            }),
        )
        .unwrap();
        let snapshot = db.export_snapshot().unwrap();
        let before_hits = col.find_nearest("v", &[1.0, 0.0], 10, None).unwrap();
        let watch = crate::watch::create_watch(&col.watch_registry, Filter::All, |_| Ok(vec![]));
        for (delete, signed) in [(false, false), (true, false), (false, true), (true, true)] {
            let converted = Cell::new(false);
            let convert = |count| {
                assert_eq!(
                    count, 257,
                    "conversion must follow all three mutation batches"
                );
                converted.set(true);
                if signed {
                    i8::try_from(count).map(i32::from).map_err(|_| {
                        TalaDbError::InvalidOperation("test count exceeds i8 range".into())
                    })
                } else {
                    narrow_test_count(count).map(i32::from)
                }
            };
            let result = if delete {
                col.delete_many_result(Filter::All, convert)
            } else {
                col.update_many_result(
                    Filter::All,
                    Update::Many(vec![
                        Update::Inc(vec![("n".into(), Value::Int(1))]),
                        Update::Set(vec![
                            ("body".into(), Value::Str("replacement text".into())),
                            (
                                "v".into(),
                                Value::Array(vec![Value::Float(0.0), Value::Float(1.0)]),
                            ),
                        ]),
                    ]),
                    convert,
                )
            };
            assert!(converted.get());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("test count exceeds")
            );
            assert_eq!(
                db.export_snapshot().unwrap(),
                snapshot,
                "body, scalar/compound/FTS/vector/graph indexes, generations and audit must roll back"
            );
            assert!(watch.try_next().unwrap().is_none());
            let after_hits = col.find_nearest("v", &[1.0, 0.0], 10, None).unwrap();
            assert_eq!(
                before_hits
                    .iter()
                    .map(|h| (h.document.id, h.score.to_bits()))
                    .collect::<Vec<_>>(),
                after_hits
                    .iter()
                    .map(|h| (h.document.id, h.score.to_bits()))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn prepared_counts_commit_and_notify_and_empty_mutations_return_zero() {
        let db = crate::Database::open_in_memory().unwrap();
        let col = db.collection("docs").unwrap();
        col.insert_many(vec![vec![("n".into(), Value::Int(1))]; 2])
            .unwrap();
        let watch = crate::watch::create_watch(&col.watch_registry, Filter::All, |_| Ok(vec![]));
        assert_eq!(
            col.update_many_u32(Filter::All, Update::Inc(vec![("n".into(), Value::Int(1))]))
                .unwrap(),
            2
        );
        assert_eq!(col.count(Filter::Eq("n".into(), Value::Int(2))).unwrap(), 2);
        assert!(watch.try_next().unwrap().is_some());
        assert_eq!(col.delete_many_u32(Filter::All).unwrap(), 2);
        assert_eq!(col.count(Filter::All).unwrap(), 0);
        assert!(watch.try_next().unwrap().is_some());
        assert_eq!(col.delete_many_u32(Filter::All).unwrap(), 0);
        assert_eq!(
            col.update_many_u32(Filter::All, Update::Set(vec![("n".into(), Value::Int(9))]))
                .unwrap(),
            0
        );
    }

    #[test]
    fn binding_count_conversion_has_an_exact_u32_boundary() {
        assert_eq!(mutation_count_u32(0).unwrap(), 0);
        assert_eq!(mutation_count_u32(u64::from(u32::MAX)).unwrap(), u32::MAX);
        assert!(mutation_count_u32(u64::from(u32::MAX) + 1).is_err());
        assert!(mutation_count_u32(u64::MAX).is_err());
    }

    #[test]
    fn c_binding_count_conversion_has_an_exact_i32_boundary() {
        assert_eq!(mutation_count_i32(0).unwrap(), 0);
        assert_eq!(mutation_count_i32(i32::MAX as u64).unwrap(), i32::MAX);
        for count in [i32::MAX as u64 + 1, u64::from(u32::MAX), 1 << 32, u64::MAX] {
            assert!(mutation_count_i32(count).is_err());
        }
    }
}
