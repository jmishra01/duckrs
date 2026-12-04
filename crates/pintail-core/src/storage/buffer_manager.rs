//! A small version of duckdb/src/storage/standard_buffer_manager.cpp @ rust-port-baseline.
//!
//! Keeps blocks read from a file in memory while the instance's [`BufferPool`] has room for them, and lets the
//! pool evict those that nobody holds, least recently used first across all files. A pinned block is an
//! `Arc`, so a block in use stays valid; reading one in when the pool has no room left is C++'s
//! "failed to pin block" error.

use super::block_manager::SingleFileBlockManager;
use super::buffer_pool::BufferPool;
use parking_lot::Mutex;
use pintail_common::Result;
use pintail_common::memory_tag::MemoryTag;
use pintail_common::string_util::bytes_to_human_readable;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug)]
pub struct BufferManager {
    blocks: Arc<SingleFileBlockManager>,
    pool: Arc<BufferPool>,
    state: Mutex<State>,
    /// Blocks an append fills ahead of a checkpoint that have no id of the file yet (`PartialBlock` of
    /// `APPEND_TO_TABLE`), by the provisional id their segments have, and those that got one since.
    provisional: Mutex<HashMap<u64, Provisional>>,
}

/// Where the ids of blocks start that have none of the file yet.
pub const PROVISIONAL_BLOCK: u64 = 1 << 62;

#[derive(Debug, Clone)]
pub enum Provisional {
    /// still filling, in memory
    Open(Arc<Mutex<Vec<u8>>>),
    /// written to the file as this block
    Flushed(u64),
}

#[derive(Debug, Default)]
struct State {
    cached: HashMap<u64, Cached>,
    /// the bytes in `cached`
    used: usize,
    /// how many blocks went into `cached`, ever
    insertions: u64,
}

#[derive(Debug)]
struct Cached {
    block: Arc<Vec<u8>>,
    last_use: u64,
    tag: MemoryTag,
    /// what the pool counts for it: the block as allocated, with its header (`GetMemoryUsage`)
    size: usize,
}

impl BufferManager {
    /// The block cache of `blocks`, which takes from `pool`.
    pub fn new(blocks: Arc<SingleFileBlockManager>, pool: Arc<BufferPool>) -> Arc<Self> {
        let buffer = Arc::new(Self {
            blocks,
            pool: pool.clone(),
            state: Mutex::default(),
            provisional: Mutex::default(),
        });
        let evictable: Arc<dyn super::buffer_pool::EvictableCache> = buffer.clone();
        pool.register(Arc::downgrade(&evictable));
        buffer
    }

    /// The pool of the instance, which the blocks take from.
    pub fn pool(&self) -> &Arc<BufferPool> {
        &self.pool
    }

    /// A block an append is filling, which segments in it are read from until it is written.
    pub fn open_provisional(&self, id: u64, bytes: Arc<Mutex<Vec<u8>>>) {
        self.provisional.lock().insert(id, Provisional::Open(bytes));
    }

    /// The block `id` is now block `block` of the file.
    pub fn flushed_provisional(&self, id: u64, block: u64) {
        self.provisional.lock().insert(id, Provisional::Flushed(block));
    }

    /// The blocks of an append that went: nothing reads them any more.
    pub fn drop_provisional(&self, ids: &[u64]) {
        let mut provisional = self.provisional.lock();
        for id in ids {
            provisional.remove(id);
        }
    }

    /// The block of the file that `id` is, where it is one an append wrote; `id` itself otherwise or while it isn't
    /// written yet.
    pub fn resolve(&self, id: u64) -> u64 {
        if id < PROVISIONAL_BLOCK {
            return id;
        }
        match self.provisional.lock().get(&id) {
            Some(Provisional::Flushed(block)) => *block,
            _ => id,
        }
    }

    /// `BufferPool::GetEvictionQueueInfo` of the one queue there is here: the blocks cached now and how many went in.
    /// Evicted blocks leave it at once, so it has no dead nodes.
    pub fn eviction_queue(&self) -> (u64, u64) {
        let state = self.state.lock();
        (state.cached.len() as u64, state.insertions)
    }

    pub fn block_manager(&self) -> &Arc<SingleFileBlockManager> {
        &self.blocks
    }

    /// The bytes of this file's blocks in memory.
    pub fn used_memory(&self) -> usize {
        self.state.lock().used
    }

    /// Forgets all blocks, after a checkpoint that changed what they hold.
    pub fn clear(&self) {
        let mut state = self.state.lock();
        for (_, cached) in state.cached.drain() {
            self.pool.release(cached.tag, cached.size);
        }
        state.used = 0;
    }

    /// `Pin`: what the block holds.
    pub fn pin(&self, block_id: u64) -> Result<Arc<Vec<u8>>> {
        self.pin_tagged(block_id, MemoryTag::BaseTable)
    }

    /// [`Self::pin`] of a block of the metadata, which the pool counts as that.
    pub fn pin_metadata(&self, block_id: u64) -> Result<Arc<Vec<u8>>> {
        self.pin_tagged(block_id, MemoryTag::Metadata)
    }

    fn pin_tagged(&self, block_id: u64, tag: MemoryTag) -> Result<Arc<Vec<u8>>> {
        if block_id >= PROVISIONAL_BLOCK {
            let found = self.provisional.lock().get(&block_id).cloned();
            match found {
                Some(Provisional::Open(bytes)) => return Ok(Arc::new(bytes.lock().clone())),
                Some(Provisional::Flushed(block)) => return self.pin_tagged(block, tag),
                None => {}
            }
        }
        let clock = self.pool.tick();
        if let Some(cached) = self.state.lock().cached.get_mut(&block_id) {
            cached.last_use = clock;
            return Ok(cached.block.clone());
        }
        // outside of the lock: others can use what is in memory during the read, and the pool can evict
        // from this file to make room
        let block = Arc::new(self.blocks.read_block(block_id)?);
        let size = block.len().max(self.blocks.block_alloc_size());
        self.pool.reserve(tag, size, || {
            format!("failed to pin block of size {}", bytes_to_human_readable(size as u64))
        })?;
        let mut state = self.state.lock();
        state.used += size;
        let previous = state.cached.insert(
            block_id,
            Cached {
                block: block.clone(),
                last_use: clock,
                tag,
                size,
            },
        );
        if let Some(previous) = previous {
            // somebody else read it in the meantime
            state.used -= previous.size;
            self.pool.release(previous.tag, previous.size);
        } else {
            state.insertions += 1;
        }
        Ok(block)
    }
}

impl super::buffer_pool::EvictableCache for BufferManager {
    /// The blocks in memory that nobody holds, with when each was last used.
    fn evictable(&self, found: &mut dyn FnMut(u64, u64)) {
        for (&id, cached) in &self.state.lock().cached {
            if Arc::strong_count(&cached.block) == 1 {
                found(cached.last_use, id);
            }
        }
    }

    /// Evicts block `id` if it is in memory and nobody holds it.
    fn evict(&self, id: u64) {
        let mut state = self.state.lock();
        if state
            .cached
            .get(&id)
            .is_some_and(|cached| Arc::strong_count(&cached.block) == 1)
        {
            let cached = state.cached.remove(&id).expect("just found");
            state.used -= cached.size;
            self.pool.release(cached.tag, cached.size);
        }
    }
}

impl Drop for BufferManager {
    fn drop(&mut self) {
        // the file is closed: what it had in memory goes back to the pool
        for (_, cached) in self.state.get_mut().cached.drain() {
            self.pool.release(cached.tag, cached.size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_what_nobody_holds_least_recently_used_first() {
        let directory = std::env::temp_dir().join(format!("pintail-buffer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let blocks = Arc::new(
            SingleFileBlockManager::create(
                &directory.join("b.db"),
                16384,
                pintail_common::serializer::StorageVersion::DEFAULT,
                None,
            )
            .unwrap(),
        );
        let size = blocks.block_size();
        for id in 0..4 {
            blocks.write_block(id, &vec![id as u8; size]).unwrap();
        }
        // the pool counts blocks as allocated
        let alloc = blocks.block_alloc_size();
        let pool = BufferPool::new(2 * alloc);
        let buffer = BufferManager::new(blocks, pool.clone());

        let held = buffer.pin(0).unwrap();
        buffer.pin(1).unwrap();
        buffer.pin(2).unwrap();
        // block 1 went, and held block 0 stayed
        assert_eq!(buffer.used_memory(), 2 * alloc);
        assert_eq!(pool.used_memory(), 2 * alloc);
        assert!(buffer.state.lock().cached.contains_key(&0));
        assert!(!buffer.state.lock().cached.contains_key(&1));

        // what is held does not go: with all of the pool held, a block can't be read in
        let also_held = buffer.pin(3).unwrap();
        let error = buffer.pin(1).unwrap_err().to_string();
        assert!(error.contains("failed to pin block of size"), "{error}");
        assert_eq!(pool.used_memory(), 2 * alloc);
        drop(also_held);
        let third = buffer.pin(1).unwrap();
        assert_eq!((held[0], third[0]), (0, 1));
        assert_eq!(pool.used_by(MemoryTag::BaseTable), 2 * alloc);
        drop(buffer);
        assert_eq!(pool.used_memory(), 0);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
