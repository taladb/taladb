/**
 * Browser stub for the Node.js-only config loader.
 *
 * On the browser platform, config is always passed inline via `openDB` options —
 * file-based discovery (`taladb.config.yml`) is a Node.js-only feature.
 * This stub replaces `config.ts` in the browser build so that `js-yaml` and
 * `node:fs` / `node:path` never appear in the browser-facing bundle.
 */

// ---------------------------------------------------------------------------
// Types (duplicated from config.ts — erased at runtime, kept for DX)
// ---------------------------------------------------------------------------

export interface SyncConfig {
  enabled?: boolean;
  endpoint?: string;
  headers?: Record<string, string>;
  insert_endpoint?: string;
  update_endpoint?: string;
  delete_endpoint?: string;
  exclude_fields?: string[];
}

export interface TalaDbConfig {
  vector_cache_bytes?: number;
  /** Device/host memory hint in bytes for adaptive sizing; fixed budgets take precedence. */
  vector_cache_memory_bytes?: number;
  /**
   * Storage-engine (redb) page cache for this database, in bytes, fixed when
   * it opens. Omit it to keep the engine default (a 1 GiB ceiling that fills
   * only as pages are read). From 1 MiB to 1 GiB in the browser (64 GiB on
   * Node.js). Applies to OPFS, the IndexedDB fallback and native files.
   * Separate from `vector_cache_bytes`. See docs/guide/web.md#storage-cache.
   */
  storage_cache_bytes?: number;
  sync?: SyncConfig;
}

// ---------------------------------------------------------------------------
// validateConfig — inline copy (no dynamic imports)
// ---------------------------------------------------------------------------

const ENDPOINT_FIELDS = [
  'endpoint',
  'insert_endpoint',
  'update_endpoint',
  'delete_endpoint',
] as const;

export function validateConfig(config: TalaDbConfig): void {
  if (config.storage_cache_bytes !== undefined && (!Number.isSafeInteger(config.storage_cache_bytes) || config.storage_cache_bytes < 1024 * 1024 || config.storage_cache_bytes > 1024 * 1024 * 1024)) {
    throw new Error("TalaDB config: storage_cache_bytes must be an integer from 1 MiB (1048576) to 1 GiB (1073741824)");
  }
  if (config.vector_cache_memory_bytes !== undefined && (!Number.isSafeInteger(config.vector_cache_memory_bytes) || config.vector_cache_memory_bytes <= 0)) {
    throw new Error("TalaDB config: vector_cache_memory_bytes must be a positive safe integer");
  }
  if (config.vector_cache_bytes !== undefined && (!Number.isSafeInteger(config.vector_cache_bytes) || config.vector_cache_bytes < 0)) {
    throw new Error("TalaDB config: vector_cache_bytes must be a nonnegative safe integer");
  }
  const sync = config.sync;
  if (!sync) return;
  for (const key of ENDPOINT_FIELDS) {
    const url = sync[key];
    if (url !== undefined && !url.startsWith('http://') && !url.startsWith('https://')) {
      throw new Error(
        `TalaDB config: invalid endpoint URL "${url}" — must start with http:// or https://`,
      );
    }
  }
}

// ---------------------------------------------------------------------------
// loadConfig — no-op stub (file discovery is Node.js-only)
// ---------------------------------------------------------------------------

export async function loadConfig(_configPath?: string): Promise<TalaDbConfig> {
  return {};
}
