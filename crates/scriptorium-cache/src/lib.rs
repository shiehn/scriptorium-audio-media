//! `scriptorium-cache`: format-agnostic remote byte-range streaming and two-tier block caching.
//!
//! Designed for both loose remote stem files and time-interleaved multi-stem containers:
//! - **L1 (Bounded RAM Pool):** Active lookahead blocks plus **pinned "hot-head" chunks** for reachable
//!   nonlinear transitions (driven by `Wayfinder` hints) so bar-quantized switches never wait on a network RTT.
//! - **L2 (Persistent Chunk Store):** Content-addressed chunk cache backed by an abstract [`ChunkStore`] trait
//!   (local flash/SSD on Desktop/iOS/Android; OPFS `FileSystemSyncAccessHandle` on Web).
//! - **Priority Range Scheduler:** Coalesces adjacent byte-range requests and prioritizes immediate playhead needs
//!   ahead of speculative branch prefetching.
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;

/// Identifies a remote or cached audio resource (a stem file or an interleaved container).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceId(pub u64);

/// Identifies a fixed-size byte chunk within a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChunkKey {
    /// Target resource.
    pub resource: ResourceId,
    /// Zero-based chunk index (`offset = chunk_index * chunk_bytes`).
    pub chunk_index: u32,
}

/// Fetch priority for remote HTTP/2–HTTP/3 `Range` requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FetchPriority {
    /// Needed immediately by the active playhead or imminently armed transition.
    Critical = 0,
    /// Active lookahead buffer (next few seconds of current theme).
    Lookahead = 1,
    /// Speculative "hot head" of a reachable transition bridge or destination theme.
    HotHead = 2,
}

/// A planned remote byte-range fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeRequest {
    /// Resource to fetch from.
    pub resource: ResourceId,
    /// Starting byte offset.
    pub offset: u64,
    /// Byte length to request.
    pub len: usize,
    /// Priority class.
    pub priority: FetchPriority,
}

/// Cache errors.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CacheError {
    /// Backend storage or network error.
    Backend(String),
    /// Requested chunk size is invalid (must be > 0).
    InvalidChunkSize,
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CacheError::Backend(msg) => write!(f, "cache backend error: {msg}"),
            CacheError::InvalidChunkSize => write!(f, "chunk_bytes must be > 0"),
        }
    }
}

impl std::error::Error for CacheError {}

/// L2 persistent chunk storage abstraction (Disk on Desktop/Mobile, OPFS SyncAccessHandle on Web).
pub trait ChunkStore {
    /// Reads a cached chunk if present.
    fn get_chunk(&mut self, key: ChunkKey) -> Result<Option<Vec<u8>>, CacheError>;
    /// Persists a chunk.
    fn put_chunk(&mut self, key: ChunkKey, data: &[u8]) -> Result<(), CacheError>;
}

/// In-memory [`ChunkStore`] for tests and ephemeral sessions.
#[derive(Default)]
pub struct MemoryChunkStore {
    chunks: HashMap<ChunkKey, Vec<u8>>,
}

impl ChunkStore for MemoryChunkStore {
    fn get_chunk(&mut self, key: ChunkKey) -> Result<Option<Vec<u8>>, CacheError> {
        Ok(self.chunks.get(&key).cloned())
    }

    fn put_chunk(&mut self, key: ChunkKey, data: &[u8]) -> Result<(), CacheError> {
        self.chunks.insert(key, data.to_vec());
        Ok(())
    }
}

/// Cache hit/miss statistics for telemetry and benchmarking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Hits served directly from L1 RAM.
    pub l1_hits: u64,
    /// Hits promoted from L2 persistent store (zero network bytes).
    pub l2_hits: u64,
    /// Misses requiring a remote range fetch.
    pub misses: u64,
    /// Chunks evicted from L1 RAM.
    pub l1_evictions: u64,
}

/// Two-tier L1/L2 block cache with hot-head pinning and coalesced range scheduling.
pub struct BlockCache<S: ChunkStore> {
    chunk_bytes: usize,
    max_l1_bytes: usize,
    l1_used_bytes: usize,
    l1: HashMap<ChunkKey, Vec<u8>>,
    lru: VecDeque<ChunkKey>,
    pinned_heads: BTreeSet<ChunkKey>,
    pending_fetches: BTreeMap<ChunkKey, FetchPriority>,
    store: S,
    stats: CacheStats,
}

impl<S: ChunkStore> BlockCache<S> {
    /// Creates a new two-tier cache with `chunk_bytes` per block and `max_l1_bytes` RAM cap.
    pub fn new(chunk_bytes: usize, max_l1_bytes: usize, store: S) -> Result<Self, CacheError> {
        if chunk_bytes == 0 {
            return Err(CacheError::InvalidChunkSize);
        }
        Ok(Self {
            chunk_bytes,
            max_l1_bytes,
            l1_used_bytes: 0,
            l1: HashMap::new(),
            lru: VecDeque::new(),
            pinned_heads: BTreeSet::new(),
            pending_fetches: BTreeMap::new(),
            store,
            stats: CacheStats::default(),
        })
    }

    /// Configured chunk size in bytes.
    pub fn chunk_bytes(&self) -> usize {
        self.chunk_bytes
    }

    /// Current cache statistics.
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Replaces the set of pinned "hot-head" chunks (e.g. first `head_chunks` of each reachable transition).
    pub fn set_pinned_heads(&mut self, resources: &[ResourceId], head_chunks: u32) {
        self.pinned_heads.clear();
        for &res in resources {
            for idx in 0..head_chunks {
                self.pinned_heads.insert(ChunkKey {
                    resource: res,
                    chunk_index: idx,
                });
            }
        }
    }

    /// Attempts to read a chunk from L1 RAM or L2 persistent store.
    ///
    /// On a miss, queues a remote fetch at `priority` and returns `Ok(None)`.
    pub fn get_or_queue(
        &mut self,
        key: ChunkKey,
        priority: FetchPriority,
    ) -> Result<Option<&[u8]>, CacheError> {
        if self.l1.contains_key(&key) {
            self.stats.l1_hits += 1;
            self.touch_lru(key);
            return Ok(self.l1.get(&key).map(Vec::as_slice));
        }

        if let Some(bytes) = self.store.get_chunk(key)? {
            self.stats.l2_hits += 1;
            self.insert_l1(key, bytes);
            return Ok(self.l1.get(&key).map(Vec::as_slice));
        }

        self.stats.misses += 1;
        self.queue_fetch(key, priority);
        Ok(None)
    }

    /// Stores a freshly fetched chunk into both L1 RAM and L2 persistent store.
    pub fn ingest_chunk(&mut self, key: ChunkKey, data: Vec<u8>) -> Result<(), CacheError> {
        self.pending_fetches.remove(&key);
        self.store.put_chunk(key, &data)?;
        self.insert_l1(key, data);
        Ok(())
    }

    /// Drains up to `max_requests` coalesced remote [`RangeRequest`]s ordered by priority.
    pub fn drain_coalesced_requests(&mut self, max_requests: usize) -> Vec<RangeRequest> {
        let mut by_priority: Vec<(FetchPriority, ChunkKey)> = self
            .pending_fetches
            .iter()
            .map(|(&k, &p)| (p, k))
            .collect();
        by_priority.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut out = Vec::new();
        let mut i = 0;
        while i < by_priority.len() && out.len() < max_requests {
            let (prio, first) = by_priority[i];
            let mut end_idx = first.chunk_index;
            let mut j = i + 1;
            // Coalesce contiguous chunks of the same resource & priority
            while j < by_priority.len() {
                let (np, nk) = by_priority[j];
                if np == prio && nk.resource == first.resource && nk.chunk_index == end_idx + 1 {
                    end_idx = nk.chunk_index;
                    j += 1;
                } else {
                    break;
                }
            }
            let count = (end_idx - first.chunk_index + 1) as usize;
            out.push(RangeRequest {
                resource: first.resource,
                offset: u64::from(first.chunk_index) * self.chunk_bytes as u64,
                len: count * self.chunk_bytes,
                priority: prio,
            });
            i = j;
        }
        out
    }

    fn queue_fetch(&mut self, key: ChunkKey, priority: FetchPriority) {
        self.pending_fetches
            .entry(key)
            .and_modify(|existing| {
                if priority < *existing {
                    *existing = priority;
                }
            })
            .or_insert(priority);
    }

    fn touch_lru(&mut self, key: ChunkKey) {
        if let Some(pos) = self.lru.iter().position(|&k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key);
    }

    fn insert_l1(&mut self, key: ChunkKey, data: Vec<u8>) {
        if let Some(old) = self.l1.remove(&key) {
            self.l1_used_bytes = self.l1_used_bytes.saturating_sub(old.len());
        }
        self.l1_used_bytes += data.len();
        self.l1.insert(key, data);
        self.touch_lru(key);
        self.evict_if_needed(key);
    }

    fn evict_if_needed(&mut self, protect: ChunkKey) {
        let mut attempts = self.lru.len();
        while self.l1_used_bytes > self.max_l1_bytes && attempts > 0 {
            attempts -= 1;
            let Some(candidate) = self.lru.pop_front() else {
                break;
            };
            if candidate == protect || self.pinned_heads.contains(&candidate) {
                self.lru.push_back(candidate);
                continue;
            }
            if let Some(removed) = self.l1.remove(&candidate) {
                self.l1_used_bytes = self.l1_used_bytes.saturating_sub(removed.len());
                self.stats.l1_evictions += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_heads_survive_l1_eviction_and_ranges_coalesce() {
        let mut cache = BlockCache::new(4096, 8192, MemoryChunkStore::default()).unwrap();
        let theme_a = ResourceId(1);
        let bridge_ab = ResourceId(2);

        // Pin first chunk of bridge_ab as hot head
        cache.set_pinned_heads(&[bridge_ab], 1);
        cache
            .ingest_chunk(
                ChunkKey {
                    resource: bridge_ab,
                    chunk_index: 0,
                },
                vec![7u8; 4096],
            )
            .unwrap();

        // Fill L1 beyond 8192 bytes with theme_a chunks
        for idx in 0..3u32 {
            cache
                .ingest_chunk(
                    ChunkKey {
                        resource: theme_a,
                        chunk_index: idx,
                    },
                    vec![idx as u8; 4096],
                )
                .unwrap();
        }

        // Hot head must still be an L1 hit!
        let before = cache.stats().l1_hits;
        let hit = cache
            .get_or_queue(
                ChunkKey {
                    resource: bridge_ab,
                    chunk_index: 0,
                },
                FetchPriority::Critical,
            )
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(cache.stats().l1_hits, before + 1);

        // Coalescing contiguous missing chunks
        assert!(
            cache
                .get_or_queue(
                    ChunkKey {
                        resource: theme_a,
                        chunk_index: 10,
                    },
                    FetchPriority::Lookahead
                )
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .get_or_queue(
                    ChunkKey {
                        resource: theme_a,
                        chunk_index: 11,
                    },
                    FetchPriority::Lookahead
                )
                .unwrap()
                .is_none()
        );
        let reqs = cache.drain_coalesced_requests(8);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].offset, 10 * 4096);
        assert_eq!(reqs[0].len, 2 * 4096);
    }

    #[test]
    fn stream_8_stem_qoa_through_block_cache_l1_l2_and_decode() {
        use std::time::Instant;
        use scriptorium_codec::qoa::{decode_qoa, encode_qoa};

        let rate = 48_000u32;
        let frames = 20_480usize; // 4 QOA frames
        let freqs = [55.0f32, 110.0, 220.0, 330.0, 440.0, 554.37, 659.25, 880.0];
        let stems: Vec<Vec<f32>> = freqs
            .iter()
            .map(|&f| {
                (0..frames)
                    .map(|i| 0.55 * (i as f32 * f / rate as f32 * core::f32::consts::TAU).sin())
                    .collect()
            })
            .collect();
        let stem_refs: Vec<&[f32]> = stems.iter().map(Vec::as_slice).collect();
        let encoded = encode_qoa(&stem_refs, rate).unwrap();

        let chunk_bytes = 4096usize;
        let num_chunks = encoded.len().div_ceil(chunk_bytes) as u32;
        let res = ResourceId(77);

        // 1. Cold stream pass: miss -> coalesced RangeRequest -> ingest -> decode
        let t_cold = Instant::now();
        let mut store = MemoryChunkStore::default();
        let mut cache = BlockCache::new(chunk_bytes, 256 * 1024, store).unwrap();
        for idx in 0..num_chunks {
            assert!(
                cache
                    .get_or_queue(
                        ChunkKey {
                            resource: res,
                            chunk_index: idx,
                        },
                        FetchPriority::Critical
                    )
                    .unwrap()
                    .is_none()
            );
        }
        let reqs = cache.drain_coalesced_requests(8);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].offset, 0);

        for idx in 0..num_chunks {
            let start = (idx as usize) * chunk_bytes;
            let end = (start + chunk_bytes).min(encoded.len());
            cache
                .ingest_chunk(
                    ChunkKey {
                        resource: res,
                        chunk_index: idx,
                    },
                    encoded[start..end].to_vec(),
                )
                .unwrap();
        }
        assert_eq!(cache.stats().misses, u64::from(num_chunks));

        // 2. Warm L1 read + QOA decode
        let t_l1 = Instant::now();
        let mut assembled_l1 = Vec::with_capacity(encoded.len());
        for idx in 0..num_chunks {
            let slice = cache
                .get_or_queue(
                    ChunkKey {
                        resource: res,
                        chunk_index: idx,
                    },
                    FetchPriority::Critical,
                )
                .unwrap()
                .expect("L1 hit");
            assembled_l1.extend_from_slice(slice);
        }
        let decoded_l1 = decode_qoa(&assembled_l1).unwrap();
        let _l1_elapsed = t_l1.elapsed();
        let _cold_elapsed = t_cold.elapsed();
        assert_eq!(cache.stats().l1_hits, u64::from(num_chunks));
        assert_eq!(decoded_l1.frames, frames);

        // 3. L2 persistent read (fresh L1 cache over populated MemoryChunkStore)
        store = cache.store;
        let mut cache_l2 = BlockCache::new(chunk_bytes, 256 * 1024, store).unwrap();
        let mut assembled_l2 = Vec::with_capacity(encoded.len());
        for idx in 0..num_chunks {
            let slice = cache_l2
                .get_or_queue(
                    ChunkKey {
                        resource: res,
                        chunk_index: idx,
                    },
                    FetchPriority::Critical,
                )
                .unwrap()
                .expect("L2 hit");
            assembled_l2.extend_from_slice(slice);
        }
        let decoded_l2 = decode_qoa(&assembled_l2).unwrap();
        assert_eq!(cache_l2.stats().l2_hits, u64::from(num_chunks));
        assert_eq!(cache_l2.stats().misses, 0);
        assert_eq!(decoded_l2.channels, decoded_l1.channels);
    }
}
