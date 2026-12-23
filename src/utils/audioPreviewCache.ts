import { mediaUrl, type ClipInfo } from "../types/ipc";

const MAX_CACHED_BLOBS = 24;
const blobCache = new Map<string, Promise<Blob | null>>();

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
    return existing;
  }

  const promise = fetch(mediaUrl(filePath))
    .then(async (res) => {
      if (!res.ok) {
        blobCache.delete(filePath);
        return null;
      }
      return res.blob();
    })
    .catch(() => {
      blobCache.delete(filePath);
      return null;
    });

  blobCache.set(filePath, promise);
  while (blobCache.size > MAX_CACHED_BLOBS) {
    const oldestKey = blobCache.keys().next().value;
    if (!oldestKey) break;
    blobCache.delete(oldestKey);
  }
  return promise;
}

/** Warms all already-extracted `.m4a` preview tracks for a clip into RAM. */
export function prefetchClipAudioPreviews(clip: Pick<ClipInfo, "audioTracks">): void {
  for (const track of clip.audioTracks) {
    if (track.previewPath) {
      void prefetchAudioBlob(track.previewPath);
    }
  }
}
