//! Ported from cpp-baseline/src/storage/metadata/metadata_reader.cpp and metadata_manager.cpp
//! @ rust-port-baseline.
//!
//! Metadata lives in chains of sub-blocks: 64 to a block, each starting with a pointer to the next.
//! C++ reads such a chain as a stream. `BinaryDeserializer` reads from a slice, so here a chain is
//! read into memory first, without those pointers, and a position in it is found by the sub-block.

use super::block_manager::{INVALID_BLOCK, SingleFileBlockManager, corrupt};
use super::buffer_manager::BufferManager;
use pintaildb_common::Result;
use pintaildb_common::serializer::{BinaryDeserializer, BinarySerializer, Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

/// `METADATA_BLOCK_COUNT`.
const METADATA_BLOCK_COUNT: u64 = 64;
/// `sizeof(block_id_t)`: the pointer in front of a sub-block.
const NEXT_POINTER_SIZE: usize = 8;

/// `MetaBlockPointer`: the block in the low 56 bits, the sub-block in the high 8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MetaBlockPointer {
    pub block_pointer: u64,
    pub offset: u32,
}

impl MetaBlockPointer {
    pub fn new(block_pointer: u64, offset: u32) -> Self {
        Self { block_pointer, offset }
    }

    pub fn is_valid(self) -> bool {
        self.block_pointer != INVALID_BLOCK
    }

    pub fn block_id(self) -> u64 {
        self.block_pointer & !(0xFF << 56)
    }

    pub fn block_index(self) -> u64 {
        self.block_pointer >> 56
    }
}

impl Deserialize for MetaBlockPointer {
    fn read_value(d: &mut BinaryDeserializer<'_>) -> Result<Self> {
        d.read_object_value(|d| {
            Ok(Self {
                block_pointer: d.read_property_with_default(100, "block_pointer")?,
                offset: d.read_property_with_default(101, "offset")?,
            })
        })
    }
}

impl Serialize for MetaBlockPointer {
    fn write_value(&self, s: &mut BinarySerializer) {
        s.write_object_value(|s| {
            s.write_property_with_default(100, "block_pointer", &self.block_pointer);
            s.write_property_with_default(101, "offset", &self.offset);
        });
    }
}

/// `GetMetadataBlockSize`.
pub fn metadata_block_size(block_size: usize) -> usize {
    (block_size / METADATA_BLOCK_COUNT as usize) & !7
}

/// The chains read so far of one reader. The metadata of a table's columns is one long chain with
/// a pointer to each column, so reading each from its pointer on would take quadratic time.
#[derive(Debug, Default)]
pub struct MetadataChains {
    data: Vec<u8>,
    /// The sub-block that each payload in `data` is of, in their order. One that several chains go on to is in it once
    /// for each of them: what a chain takes is only right from its own place on.
    order: Vec<u64>,
    /// where in `data` the payload of a sub-block starts, the first time it was read
    starts: HashMap<u64, usize>,
}

impl MetadataChains {
    /// The chain from `pointer` on, and with it what follows in memory.
    pub fn at(&mut self, buffer: &BufferManager, pointer: MetaBlockPointer) -> Result<&[u8]> {
        if !self.starts.contains_key(&pointer.block_pointer) {
            self.read_chain(buffer, pointer.block_pointer)?;
        }
        let payload = metadata_block_size(buffer.block_manager().block_size()) - NEXT_POINTER_SIZE;
        let offset = (pointer.offset as usize).max(NEXT_POINTER_SIZE) - NEXT_POINTER_SIZE;
        if offset > payload {
            return Err(corrupt(format!("metadata offset {} is out of bounds", pointer.offset)));
        }
        Ok(&self.data[self.starts[&pointer.block_pointer] + offset..])
    }

    /// The sub-blocks (as disk pointers) that `length` bytes of the chain from `pointer` on are in.
    pub fn sub_blocks(&self, buffer: &BufferManager, pointer: MetaBlockPointer, length: usize) -> Vec<u64> {
        let payload = metadata_block_size(buffer.block_manager().block_size()) - NEXT_POINTER_SIZE;
        let Some(&first) = self.starts.get(&pointer.block_pointer) else {
            return Vec::new();
        };
        let start = first + (pointer.offset as usize).max(NEXT_POINTER_SIZE) - NEXT_POINTER_SIZE;
        let end = (start + length.max(1)).div_ceil(payload).min(self.order.len());
        self.order[(start / payload).min(end)..end].to_vec()
    }

    /// Reads the chain from `first` on to its end, which can be further than anything needs: a sub-block that a
    /// checkpoint kept still goes on to the one after it, which that checkpoint may have freed. A checkpoint that
    /// stopped before its header has then written something else there, so what comes from such a sub-block on is read
    /// only as far as it goes, and is no part of the chain that others are found by.
    fn read_chain(&mut self, buffer: &BufferManager, first: u64) -> Result<()> {
        let mut next = first;
        let mut seen = HashSet::new();
        let mut past_end = false;
        while next != INVALID_BLOCK {
            let pointer = MetaBlockPointer::new(next, 0);
            let free = buffer.block_manager().is_free_sub_block(pointer);
            past_end |= next != first && free;
            // where checksums are passed over, what the last checkpoint left free is no part of the file
            if free && buffer.block_manager().ignores_metadata_checksums() {
                if past_end {
                    break;
                }
                return Err(corrupt(format!(
                    "metadata sub-block {next} is free, and yet pointed to"
                )));
            }
            let read = if seen.insert(next) {
                read_sub_block(buffer, pointer)
            } else {
                Err(corrupt(format!("the metadata chain runs into sub-block {next} again")))
            };
            let (following, payload) = match read {
                Ok(read) => read,
                Err(_) if past_end => break,
                Err(error) => return Err(error),
            };
            if !past_end {
                self.starts.entry(next).or_insert(self.data.len());
            }
            self.order.push(next);
            self.data.extend_from_slice(&payload);
            next = following;
        }
        Ok(())
    }
}

/// The sub-block at `pointer`: the one it goes on to, and what it holds.
fn read_sub_block(buffer: &BufferManager, pointer: MetaBlockPointer) -> Result<(u64, Vec<u8>)> {
    if pointer.block_index() >= METADATA_BLOCK_COUNT {
        return Err(corrupt(format!(
            "metadata block index {} exceeds metadata block count {METADATA_BLOCK_COUNT}",
            pointer.block_index()
        )));
    }
    let size = metadata_block_size(buffer.block_manager().block_size());
    let block = buffer.pin_metadata(pointer.block_id())?;
    let start = pointer.block_index() as usize * size;
    let (next, payload) = block[start..start + size].split_at(NEXT_POINTER_SIZE);
    Ok((u64::from_le_bytes(next.try_into().expect("8 bytes")), payload.to_vec()))
}

pub(super) fn take<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    let (head, tail) = data
        .split_first_chunk::<N>()
        .ok_or_else(|| corrupt("metadata ends early"))?;
    *data = tail;
    Ok(*head)
}

/// `LoadFreeList`: the free blocks, those that several segments share, and the metadata blocks with their free
/// sub-blocks (`MetadataManager::Read`).
pub fn load_free_list(buffer: &BufferManager) -> Result<()> {
    let blocks = buffer.block_manager();
    let pointer = MetaBlockPointer::new(blocks.header().free_list, 0);
    if !pointer.is_valid() {
        return Ok(());
    }
    let mut chains = MetadataChains::default();
    let mut data = chains.at(buffer, pointer)?;
    let count = u64::from_le_bytes(take(&mut data)?);
    let mut free_list = BTreeSet::new();
    for _ in 0..count {
        free_list.insert(u64::from_le_bytes(take(&mut data)?));
    }
    let count = u64::from_le_bytes(take(&mut data)?);
    let mut multi_use_blocks = HashMap::new();
    for _ in 0..count {
        let block = u64::from_le_bytes(take(&mut data)?);
        multi_use_blocks.insert(block, u32::from_le_bytes(take(&mut data)?));
    }
    // a file of the C++ baseline before v0.9 has no list of metadata blocks
    let mut metadata_blocks = std::collections::BTreeMap::new();
    if let Ok(count) = take::<8>(&mut data) {
        for _ in 0..u64::from_le_bytes(count) {
            let block = u64::from_le_bytes(take(&mut data)?);
            metadata_blocks.insert(block, u64::from_le_bytes(take(&mut data)?));
        }
    }
    blocks.set_free_list(free_list, multi_use_blocks);
    blocks.set_metadata_blocks(metadata_blocks);
    // the list was read before it could say whether its own places are in use
    let own = |&next: &u64| MetaBlockPointer::new(next, 0);
    if blocks.ignores_metadata_checksums()
        && (blocks.metadata_blocks().is_empty() || chains.starts.keys().any(|next| blocks.is_free_sub_block(own(next))))
    {
        return Err(corrupt("the file doesn't say which of its metadata is in use"));
    }
    Ok(())
}

/// Of the blocks in `free`, those that a chain of metadata in use goes on to. Mostly it only names one that it went on to
/// before, and needs nothing there; which it is would take reading the metadata itself. What can't be read is left out.
pub(super) fn free_blocks_gone_on_to(blocks: &SingleFileBlockManager, free: &BTreeSet<u64>) -> BTreeSet<u64> {
    let mut found = BTreeSet::new();
    if free.is_empty() {
        return found;
    }
    let size = metadata_block_size(blocks.block_size());
    // the place that each place of a block goes on to
    let read = |block: u64| -> Vec<u64> {
        let data = blocks.read_metadata_block(block).unwrap_or_default();
        let places = data.chunks_exact(size).take(METADATA_BLOCK_COUNT as usize);
        places
            .filter_map(|place| place.first_chunk().copied().map(u64::from_le_bytes))
            .collect()
    };
    let listed = blocks.metadata_blocks();
    let mut following: HashMap<u64, Vec<u64>> = listed.keys().map(|&block| (block, read(block))).collect();
    // all that places in use go on to, and then what the free ones among those do
    let mut left: Vec<u64> = Vec::new();
    for (block, free_places) in &listed {
        let places = following[block].iter().enumerate();
        left.extend(
            places
                .filter(|(at, _)| free_places >> at & 1 == 0)
                .map(|(_, &next)| next),
        );
    }
    let mut seen = HashSet::new();
    while let Some(next) = left.pop() {
        let pointer = MetaBlockPointer::new(next, 0);
        let (block, at) = (pointer.block_id(), pointer.block_index());
        let in_free_block = free.contains(&block);
        let is_free = in_free_block
            || listed
                .get(&block)
                .is_some_and(|free| free.checked_shr(at as u32).unwrap_or(0) & 1 == 1);
        if at >= METADATA_BLOCK_COUNT || !is_free || !seen.insert(next) {
            continue;
        }
        if in_free_block {
            found.insert(block);
        }
        let places = following.entry(block).or_insert_with(|| read(block));
        left.extend(places.get(at as usize));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::buffer_pool::BufferPool;
    use super::*;
    use pintaildb_common::serializer::StorageVersion;
    use std::sync::Arc;

    /// A file of one metadata block, whose sub-blocks go on as `chains` say and are filled with their number. Those
    /// not named are free, and those of `free` too.
    fn file(name: &str, chains: &[(u64, Option<u64>)], free: &[u64]) -> (std::path::PathBuf, Arc<BufferManager>) {
        let path = std::env::temp_dir().join(format!("pintail-metadata-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let blocks = SingleFileBlockManager::create(&path, 16384, StorageVersion::DEFAULT, None).unwrap();
        let size = metadata_block_size(blocks.block_size());
        let mut data = vec![0; blocks.block_size()];
        let mut mask = u64::MAX;
        for &(at, next) in chains {
            let sub_block = &mut data[at as usize * size..][..size];
            sub_block.fill(at as u8);
            let next = next.map_or(INVALID_BLOCK, disk_pointer);
            sub_block[..NEXT_POINTER_SIZE].copy_from_slice(&next.to_le_bytes());
            if !free.contains(&at) {
                mask &= !(1 << at);
            }
        }
        blocks.write_block(0, &data).unwrap();
        blocks.set_metadata_blocks([(0, mask)].into());
        (path, BufferManager::new(Arc::new(blocks), BufferPool::new(1 << 28)))
    }

    fn disk_pointer(sub_block: u64) -> u64 {
        sub_block << 56
    }

    /// The sub-blocks that `length` bytes from `sub_block` on are in, once that chain was read.
    fn taken(chains: &MetadataChains, buffer: &BufferManager, sub_block: u64, length: usize) -> Vec<u64> {
        let pointer = MetaBlockPointer::new(disk_pointer(sub_block), 0);
        let taken = chains.sub_blocks(buffer, pointer, length);
        taken.into_iter().map(|block| block >> 56).collect()
    }

    /// A checkpoint that keeps sub-block 9 leaves it going on to 2, which another chain has taken since.
    #[test]
    fn a_kept_sub_block_takes_none_from_the_chain_it_goes_on_to() {
        let chains = [(1, Some(2)), (2, Some(3)), (3, Some(4)), (4, None), (9, Some(2))];
        let (path, buffer) = file("kept", &chains, &[]);
        let payload = metadata_block_size(buffer.block_manager().block_size()) - NEXT_POINTER_SIZE;
        for order in [[1, 9], [9, 1]] {
            let mut read = MetadataChains::default();
            for first in order {
                let pointer = MetaBlockPointer::new(disk_pointer(first), 0);
                let data = read.at(&buffer, pointer).unwrap();
                for (part, sub_block) in [first, 2, 3, 4].into_iter().enumerate() {
                    let found = &data[part * payload..][..payload];
                    assert!(found.iter().all(|byte| *byte == sub_block as u8), "{order:?}");
                }
            }
            assert_eq!(taken(&read, &buffer, 1, 4 * payload), [1, 2, 3, 4], "{order:?}");
            assert_eq!(taken(&read, &buffer, 1, 2 * payload + 1), [1, 2, 3], "{order:?}");
            assert_eq!(taken(&read, &buffer, 1, 2 * payload), [1, 2], "{order:?}");
            assert_eq!(taken(&read, &buffer, 9, 10), [9], "{order:?}");
            assert_eq!(taken(&read, &buffer, 2, payload + 1), [2, 3], "{order:?}");
            // from the middle of a sub-block on, and from its end, which is the start of the next one
            let inside = MetaBlockPointer::new(disk_pointer(1), (NEXT_POINTER_SIZE + payload - 1) as u32);
            let found = read.sub_blocks(&buffer, inside, 2);
            assert_eq!(found, [disk_pointer(1), disk_pointer(2)], "{order:?}");
        }
        std::fs::remove_file(path).unwrap();
    }

    /// What follows a kept sub-block can be free, and then others are not found by it.
    #[test]
    fn a_kept_sub_block_can_go_on_to_a_free_one() {
        let chains = [(1, Some(2)), (2, None), (9, Some(5)), (5, Some(1))];
        let (path, buffer) = file("free", &chains, &[5]);
        let payload = metadata_block_size(buffer.block_manager().block_size()) - NEXT_POINTER_SIZE;
        for order in [[1, 9], [9, 1]] {
            let mut read = MetadataChains::default();
            for first in order {
                read.at(&buffer, MetaBlockPointer::new(disk_pointer(first), 0)).unwrap();
            }
            assert_eq!(taken(&read, &buffer, 9, payload), [9], "{order:?}");
            assert_eq!(taken(&read, &buffer, 1, 2 * payload), [1, 2], "{order:?}");
        }
        std::fs::remove_file(path).unwrap();
    }

    /// Of two free blocks, the one that metadata in use goes on to, through a free place of a block in use.
    #[test]
    fn free_blocks_that_metadata_goes_on_to_are_found() {
        let (path, buffer) = file("gone-on", &[(1, Some(2)), (2, None), (7, None)], &[2]);
        let blocks = buffer.block_manager();
        let size = metadata_block_size(blocks.block_size());
        let free = BTreeSet::from([1, 2]);
        assert_eq!(free_blocks_gone_on_to(blocks, &free), BTreeSet::new());
        let mut data = blocks.read_block(0).unwrap();
        data[2 * size..][..NEXT_POINTER_SIZE].copy_from_slice(&(2 | disk_pointer(5)).to_le_bytes());
        blocks.write_block(0, &data).unwrap();
        // a free block can hold anything: here the place goes on to itself
        data.fill(0);
        data[5 * size..][..NEXT_POINTER_SIZE].copy_from_slice(&(2 | disk_pointer(5)).to_le_bytes());
        blocks.write_block(1, &data).unwrap();
        blocks.write_block(2, &data).unwrap();
        assert_eq!(free_blocks_gone_on_to(blocks, &free), BTreeSet::from([2]));
        // rows that the block was given to since can look like a place that there is not: past the places of a block, in
        // a block that the file doesn't have, in one that isn't free, or in one that can't be read
        for next in [
            u64::MAX - 1,
            1 | disk_pointer(64),
            99 | disk_pointer(3),
            7,
            3 | disk_pointer(5),
        ] {
            data[5 * size..][..NEXT_POINTER_SIZE].copy_from_slice(&next.to_le_bytes());
            blocks.write_block(2, &data).unwrap();
            let free = BTreeSet::from([1, 2, 3]);
            let found = free_blocks_gone_on_to(blocks, &free);
            assert!(found.contains(&2) && !found.contains(&1), "{next}: {found:?}");
        }
        // and it is not handed out, neither ahead of a commit nor to a checkpoint
        blocks.set_free_list(free, HashMap::new());
        assert_eq!(blocks.allocate_ahead().block, 1);
        assert_eq!(blocks.allocate_ahead().block, 3);
        std::fs::remove_file(path).unwrap();
    }
}
