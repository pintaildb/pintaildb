//! Blocks written ahead of a commit (`SingleFileBlockManager::newly_used_blocks`), and who holds them.
//!
//! The row groups that an append writes to blocks before its commit are nowhere but in memory until a log names the
//! blocks. A checkpoint of another connection doesn't know of them, so the block manager does
//! ([`SingleFileBlockManager::allocate_ahead`]): they are taken in memory, and free in the free list of the file, as
//! nobody has them after a crash. Each [`WrittenGroup`](super::writer::WrittenGroup) holds an [`AheadBlock`] of each of
//! its blocks. A block goes back with the last of these, on whatever thread that is: after a ROLLBACK, a statement that
//! failed or a commit that was refused, or later, if a streamed result still read it. Once a log names a block, only a
//! checkpoint can free it, as a replay reads it.
//!
//! The order of locks: those of a table (its source, then its rows, then its open blocks), then one of the leaves, which
//! nobody holds while taking another: the provisional ids and the cache of the
//! [`BufferManager`], and the state of the [`SingleFileBlockManager`]. The last is for
//! bookkeeping only; blocks are written, synced and evicted without it. The lock of the file to write comes before it.

use super::block_manager::SingleFileBlockManager;
use super::buffer_manager::BufferManager;
use std::sync::{Arc, OnceLock};

/// A block taken ahead of a commit: its id, and which taking of that block it was, as the block can be free and taken
/// again while somebody still holds this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakenAhead {
    pub block: u64,
    pub(super) serial: u64,
}

/// Holds a block that was taken ahead of a commit, or will be once it is full.
#[derive(Debug)]
pub struct AheadBlock {
    buffer: Arc<BufferManager>,
    /// the id that segments in it have, if it was open: until the block has a place, its bytes are in memory by this id
    provisional: Option<u64>,
    taken: OnceLock<TakenAhead>,
}

impl AheadBlock {
    /// Of a block that has no place in the file yet: `provisional` if it stays open, to take more segments.
    pub fn open(buffer: &Arc<BufferManager>, provisional: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            buffer: buffer.clone(),
            provisional,
            taken: OnceLock::new(),
        })
    }

    /// Takes a block of the file for it, the first time.
    pub fn place(&self) -> u64 {
        self.taken.get_or_init(|| self.blocks().allocate_ahead()).block
    }

    /// The block, once there is one.
    pub fn block(&self) -> Option<u64> {
        self.taken.get().map(|taken| taken.block)
    }

    fn blocks(&self) -> &SingleFileBlockManager {
        self.buffer.block_manager()
    }

    /// Before a log names the block: from now on only a checkpoint can free it.
    pub fn logged(&self) {
        if let Some(taken) = self.taken.get() {
            self.blocks().logged(*taken);
        }
    }
}

impl Drop for AheadBlock {
    fn drop(&mut self) {
        if let Some(id) = self.provisional {
            self.buffer.drop_provisional(id);
        }
        if let Some(taken) = self.taken.get()
            && self.blocks().is_ahead(*taken)
        {
            // what is cached of it goes before others can have the block
            self.buffer.forget(taken.block);
            self.blocks().give_back_ahead(*taken);
        }
    }
}
