import { mediaUrl, type ClipInfo } from "../types/ipc";

const MAX_CACHED_BLOBS = 24;
const MAX_CACHED_BYTES = 128 * 1024 * 1024;
const blobCache = new Map<string, { promise: Promise<Blob | null>; bytes: number }>();
let totalCachedBytes = 0;

function evictOldestIfNeeded(): void {
  while (blobCache.size > MAX_CACHED_BLOBS || totalCachedBytes > MAX_CACHED_BYTES) {
    const oldestKey = blobCache.keys().next().value;
    if (!oldestKey) break;
    const entry = blobCache.get(oldestKey);
    totalCachedBytes = Math.max(0, totalCachedBytes - (entry?.bytes ?? 0));
    blobCache.delete(oldestKey);
  }
}

/** Removes a cached `.m4a` preview track (e.g. after clip deletion). */
export function evictAudioBlob(filePath: string): void {
  const entry = blobCache.get(filePath);
  if (!entry) return;
  totalCachedBytes = Math.max(0, totalCachedBytes - entry.bytes);
  blobCache.delete(filePath);
}

/**
 * Fetches and caches a `.m4a` preview track blob in memory (deduplicated & bounded).
 * Prefetching on app launch / card hover eliminates the cold-start silence when entering the editor.
 */
export function prefetchAudioBlob(filePath: string): Promise<Blob | null> {
  const existing = blobCache.get(filePath);
  if (existing) {
    // Touch key for simple LRU eviction order
    blobCache.delete(filePath);
    blobCache.set(filePath, existing);
    return existing.promise;
  }

  const entry: { promise: Promise<Blob | null>; bytes: number } = {
    promise: Promise.resolve(null),
    bytes: 0,
  };
  entry.promise = fetch(mediaUrl(filePath))
    .then(async (res) => {
      if (!res.ok) {
        if (blobCache.get(filePath) === entry) {
          evictAudioBlob(filePath);
        }
        return null;
      }
      const blob = await res.blob();
      if (blobCache.get(filePath) === entry) {
        entry.bytes = blob.size;
        totalCachedBytes += blob.size;
        evictOldestIfNeeded();
      }
      return blob;
    })
    .catch(() => {
      if (blobCache.get(filePath) === entry) {
        evictAudioBlob(filePath);
      }
      return null;
    });

  blobCache.set(filePath, entry);
  evictOldestIfNeeded();
  return entry.promise;
}

/** Warms all already-extracted `.m4a` preview tracks for a clip into RAM. */
export function prefetchClipAudioPreviews(clip: Pick<ClipInfo, "audioTracks">): void {
  for (const track of clip.audioTracks) {
    if (track.previewPath) {
      void prefetchAudioBlob(track.previewPath);
    }
  }
}
