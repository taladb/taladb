// Device Memory is an approximate capability hint, not free/available RAM.
// Keep the caller's config string unchanged for multi-tab ownership checks.
export function adaptiveConfigJson(configJson, deviceMemoryGiB) {
  const config = JSON.parse(configJson ?? '{}')
  if (config.vector_cache_bytes != null || config.vector_cache_memory_bytes != null) return configJson
  if (typeof deviceMemoryGiB !== 'number' || !Number.isFinite(deviceMemoryGiB) || deviceMemoryGiB <= 0) return configJson
  const bytes = Math.floor(deviceMemoryGiB * 1024 ** 3)
  if (!Number.isSafeInteger(bytes) || bytes <= 0) return configJson
  return JSON.stringify({ ...config, vector_cache_memory_bytes: bytes })
}

// Browser default for the storage engine's page cache (v0.14.0 M4-A, RB-04):
// 128 MiB unless the caller sets `storage_cache_bytes`. Chosen by the
// pre-registered rule in V014_M4A_CACHE_VALIDATION_REPORT.md: the smallest
// measured size within the read, write and reopen budgets on the small and
// medium workloads, and it bounds a backup's added memory to the cache size
// (redb's own default is a 1 GiB ceiling inside a 4 GiB wasm32 space).
// Databases far larger than the cache read large scans from storage more
// often; set storage_cache_bytes (up to 1 GiB) to trade memory for that.
export const BROWSER_STORAGE_CACHE_BYTES = 128 * 1024 * 1024

export function storageCacheConfigJson(configJson) {
  const config = JSON.parse(configJson ?? '{}')
  if (config.storage_cache_bytes != null) return configJson
  return JSON.stringify({ ...config, storage_cache_bytes: BROWSER_STORAGE_CACHE_BYTES })
}
