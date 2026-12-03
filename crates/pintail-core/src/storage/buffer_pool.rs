// Ported from duckdb/src/storage/buffer/buffer_pool.cpp, duckdb/src/storage/buffer/buffer_pool_reservation.cpp and
// `EvictBlocksOrThrow`, `SetMemoryLimit`, `GetMemoryUsageInfo` and `InMemoryWarning` of
// duckdb/src/storage/standard_buffer_manager.cpp @ rust-port-baseline
//
//! The memory of a database instance, which `memory_limit` bounds: one pool that the files' cached
//! blocks ([`BufferManager`]) and the operators' reservations (`QueryMemory`) all take from, by
//! [`MemoryTag`]. The databases attached to an instance share its pool, as they share C++'s buffer
//! manager, and so do all its connections.
//!
//! C++ keeps every buffer in blocks that the pool can evict. Here the cached blocks of the files can
//! be evicted; what operators hold can't, and they spill it themselves when the pool says no.

use super::buffer_manager::BufferManager;
use super::temporary_memory_manager::{TemporaryMemoryContext, TemporaryMemoryManager};
use parking_lot::{Mutex, RwLock};
use pintail_common::memory_tag::{MEMORY_TAG_COUNT, MemoryInformation, MemoryTag, MemoryUsage};
use pintail_common::string_util::bytes_to_human_readable;
use pintail_common::{Error, ErrorKind, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// `BufferPool`
#[derive(Debug)]
pub struct BufferPool {
    /// `maximum_memory`
    max_memory: AtomicUsize,
    /// `memory_usage`: all tags together
    total: AtomicUsize,
    /// `memory_usage` by tag
    used: [AtomicUsize; MEMORY_TAG_COUNT],
    /// `evicted_data_per_tag`: what went to temporary files, by tag
    evicted: [AtomicU64; MEMORY_TAG_COUNT],
    /// when cached blocks were last used, across all files, for which goes first
    clock: AtomicU64,
    /// the block caches of the files that take from this pool, which it evicts from
    caches: Mutex<Vec<Weak<BufferManager>>>,
    /// `temp_directory`, where it is set: without one, nothing can be offloaded
    temporary_directory: RwLock<Option<PathBuf>>,
    /// `GetTemporaryMemoryManager`: what each operator may hold before it spills
    temporary_memory: Arc<TemporaryMemoryManager>,
    /// `ConnectionManager::GetConnectionCount` of the instance, as its last query saw it
    connections: AtomicUsize,
}

impl BufferPool {
    pub fn new(max_memory: usize) -> Arc<Self> {
        Arc::new(Self {
            max_memory: AtomicUsize::new(max_memory),
            total: AtomicUsize::new(0),
            used: std::array::from_fn(|_| AtomicUsize::new(0)),
            evicted: std::array::from_fn(|_| AtomicU64::new(0)),
            clock: AtomicU64::new(0),
            caches: Mutex::default(),
            temporary_directory: RwLock::default(),
            temporary_memory: Arc::default(),
            connections: AtomicUsize::new(1),
        })
    }

    /// `GetMaxMemory`
    pub fn max_memory(&self) -> usize {
        self.max_memory.load(Ordering::Relaxed)
    }

    /// `GetUsedMemory`
    pub fn used_memory(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    /// What `tag` holds in memory now.
    pub fn used_by(&self, tag: MemoryTag) -> usize {
        self.used[tag.index()].load(Ordering::Relaxed)
    }

    /// `SetLimit`: the limit from now on. The cached blocks over it that nobody holds go; when what is
    /// held is over it, the limit is still taken, and what is held goes back under it as it is let go.
    pub fn set_limit(&self, bytes: usize) {
        let old = self.max_memory.swap(bytes, Ordering::Relaxed);
        if bytes < old {
            self.evict_blocks(0, bytes);
        }
    }

    /// `SetTemporaryDirectory`, for [`Self::in_memory_warning`].
    pub fn set_temporary_directory(&self, directory: Option<PathBuf>) {
        *self.temporary_directory.write() = directory;
    }

    /// `HasTemporaryDirectory`
    pub fn has_temporary_directory(&self) -> bool {
        self.temporary_directory.read().is_some()
    }

    /// The connections of the instance, which the operators' reservations leave room for.
    pub fn set_connection_count(&self, connections: usize) {
        self.connections.store(connections.max(1), Ordering::Relaxed);
    }

    /// `GetTemporaryMemoryManager`
    pub fn temporary_memory(&self) -> &Arc<TemporaryMemoryManager> {
        &self.temporary_memory
    }

    /// What the temporary memory manager reads of the instance (`UpdateConfiguration`), with the threads a
    /// query runs on.
    pub fn temporary_memory_context(&self, threads: usize) -> TemporaryMemoryContext {
        let max_memory = self.max_memory();
        TemporaryMemoryContext {
            max_memory,
            has_temporary_directory: self.has_temporary_directory(),
            threads,
            connections: self.connections.load(Ordering::Relaxed),
            // `GetOperatorMemoryLimit`
            query_max_memory: max_memory,
        }
    }

    /// `InMemoryWarning`: what an out-of-memory error adds when nothing can be offloaded.
    pub fn in_memory_warning(&self) -> &'static str {
        if self.temporary_directory.read().is_some() {
            return "";
        }
        "\nDatabase is launched in in-memory mode and no temporary directory is specified.\nUnused blocks cannot be \
         offloaded to disk.\n\nLaunch the database with a persistent storage back-end\nOr set SET \
         temp_directory='/path/to/tmp.tmp'"
    }

    /// A tick of the clock that orders the use of cached blocks.
    pub(super) fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The block cache of a file takes from this pool from now on.
    pub(super) fn register(&self, cache: Weak<BufferManager>) {
        let mut caches = self.caches.lock();
        caches.retain(|cache| cache.strong_count() > 0);
        caches.push(cache);
    }

    /// Adds `bytes` of `tag` if that keeps the pool within `limit`.
    fn try_add(&self, tag: MemoryTag, bytes: usize, limit: usize) -> bool {
        let added = self
            .total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                total.checked_add(bytes).filter(|&total| total <= limit)
            })
            .is_ok();
        if added {
            self.used[tag.index()].fetch_add(bytes, Ordering::Relaxed);
        }
        added
    }

    /// `EvictBlocks`: takes `bytes` of `tag` from the pool, evicting cached blocks for room as needed, while
    /// the pool stays within `limit`. False, with nothing taken, when what is held leaves no room.
    pub fn try_reserve_within(&self, tag: MemoryTag, bytes: usize, limit: usize) -> bool {
        if bytes == 0 || self.try_add(tag, bytes, limit) {
            return true;
        }
        self.evict_blocks(bytes, limit);
        self.try_add(tag, bytes, limit)
    }

    /// [`Self::try_reserve_within`] the limit.
    pub fn try_reserve(&self, tag: MemoryTag, bytes: usize) -> bool {
        self.try_reserve_within(tag, bytes, self.max_memory())
    }

    /// `EvictBlocksOrThrow`: [`Self::try_reserve`], or C++'s out-of-memory error, `what` saying what the
    /// memory was for ("could not allocate block of size 256.0 KiB").
    pub fn reserve(&self, tag: MemoryTag, bytes: usize, what: impl FnOnce() -> String) -> Result<()> {
        if self.try_reserve(tag, bytes) {
            return Ok(());
        }
        Err(self.out_of_memory(&what()))
    }

    /// The out-of-memory error of `EvictBlocksOrThrow`, after `what`.
    pub fn out_of_memory(&self, what: &str) -> Error {
        Error::new(
            ErrorKind::OutOfMemory,
            format!(
                "{what} ({}/{} used){}",
                bytes_to_human_readable(self.used_memory() as u64),
                bytes_to_human_readable(self.max_memory() as u64),
                self.in_memory_warning()
            ),
        )
    }

    /// Gives back `bytes` of `tag`.
    pub fn release(&self, tag: MemoryTag, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let saturating_sub = |counter: &AtomicUsize| {
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(bytes))
            });
        };
        saturating_sub(&self.used[tag.index()]);
        saturating_sub(&self.total);
    }

    /// `bytes` of `tag` went to a temporary file.
    pub fn add_evicted(&self, tag: MemoryTag, bytes: u64) {
        self.evicted[tag.index()].fetch_add(bytes, Ordering::Relaxed);
    }

    /// `bytes` of `tag` that were in a temporary file are gone from it.
    pub fn remove_evicted(&self, tag: MemoryTag, bytes: u64) {
        let _ = self.evicted[tag.index()].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |evicted| {
            Some(evicted.saturating_sub(bytes))
        });
    }

    /// The caches that are still there.
    fn live_caches(&self) -> Vec<Arc<BufferManager>> {
        self.caches.lock().iter().filter_map(Weak::upgrade).collect()
    }

    /// Evicts cached blocks that nobody holds, least recently used first across all files, until `bytes` more
    /// fit within `limit`. It goes on to a tenth below that, so that the reservations after this one don't each
    /// look through all blocks again. Whether `bytes` fit now.
    fn evict_blocks(&self, bytes: usize, limit: usize) -> bool {
        let fits = |pool: &Self| pool.used_memory().saturating_add(bytes) <= limit;
        if fits(self) {
            return true;
        }
        let caches = self.live_caches();
        let mut victims = Vec::new();
        for (cache, buffer) in caches.iter().enumerate() {
            buffer.evictable(|last_use, block| victims.push((last_use, cache, block)));
        }
        victims.sort_unstable();
        let target = (limit - limit / 10).saturating_sub(bytes);
        for (_, cache, block) in victims {
            if self.used_memory() <= target {
                break;
            }
            caches[cache].evict(block);
        }
        fits(self)
    }
}

impl MemoryUsage for BufferPool {
    fn used_memory(&self) -> u64 {
        BufferPool::used_memory(self) as u64
    }

    fn max_memory(&self) -> u64 {
        BufferPool::max_memory(self) as u64
    }

    fn memory_usage_info(&self) -> Vec<MemoryInformation> {
        MemoryTag::ALL
            .iter()
            .map(|&tag| MemoryInformation {
                tag,
                size: self.used_by(tag) as u64,
                evicted_data: self.evicted[tag.index()].load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// `BufferPoolReservation`: bytes of a tag taken from the pool, given back when it goes.
#[derive(Debug)]
pub struct BufferPoolReservation {
    pool: Arc<BufferPool>,
    tag: MemoryTag,
    size: usize,
}

impl BufferPoolReservation {
    pub fn new(pool: Arc<BufferPool>, tag: MemoryTag) -> Self {
        Self { pool, tag, size: 0 }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// `Resize` to `size`, if the pool has room for what it grows by; false, with nothing changed, if not.
    pub fn try_resize(&mut self, size: usize) -> bool {
        if size > self.size {
            if !self.pool.try_reserve(self.tag, size - self.size) {
                return false;
            }
        } else {
            self.pool.release(self.tag, self.size - size);
        }
        self.size = size;
        true
    }
}

impl Drop for BufferPoolReservation {
    fn drop(&mut self) {
        self.pool.release(self.tag, self.size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_share_the_limit_and_come_back() {
        let pool = BufferPool::new(1000);
        assert!(pool.try_reserve(MemoryTag::HashTable, 600));
        assert!(!pool.try_reserve(MemoryTag::OrderBy, 500));
        assert!(pool.try_reserve(MemoryTag::OrderBy, 400));
        assert_eq!(pool.used_memory(), 1000);
        pool.release(MemoryTag::HashTable, 600);
        assert_eq!(pool.used_by(MemoryTag::HashTable), 0);
        assert_eq!(pool.used_by(MemoryTag::OrderBy), 400);
        {
            let mut reservation = BufferPoolReservation::new(pool.clone(), MemoryTag::ColumnData);
            assert!(reservation.try_resize(500));
            assert!(!reservation.try_resize(700));
            assert!(reservation.try_resize(100));
            assert_eq!(pool.used_memory(), 500);
        }
        assert_eq!(pool.used_memory(), 400);
        let error = pool
            .reserve(MemoryTag::HashTable, 2000, || {
                "could not allocate block of size 2.0 KiB".into()
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("could not allocate block of size 2.0 KiB (400 bytes/1000 bytes used)")
        );
        assert_eq!(pool.memory_usage_info().len(), MEMORY_TAG_COUNT);
    }
}
