//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Decoded data blocks in RAM, bounded by bytes. A miss reads object storage.

use std::sync::Arc;

use quick_cache::Weighter;
use quick_cache::sync::Cache;

use crate::block::Block;

/// A block's run, by the id the engine gave it when it opened the run, and
/// its position in the run.
pub(crate) type BlockId = (u64, u32);

#[derive(Debug, Clone, Copy)]
struct ByWeight;

impl Weighter<BlockId, Arc<Block>> for ByWeight {
    fn weight(&self, _: &BlockId, block: &Arc<Block>) -> u64 {
        block.measure()
    }
}

#[derive(Debug)]
pub(crate) struct BlockCache {
    blocks: Cache<BlockId, Arc<Block>, ByWeight>,
}

/// Blocks a cache budget holds before eviction, used to size its index.
const TYPICAL_BLOCK_BYTES: u64 = 16 * 1024;

impl BlockCache {
    pub(crate) fn new(bytes: u64) -> BlockCache {
        let items = usize::try_from(bytes / TYPICAL_BLOCK_BYTES).unwrap_or(usize::MAX).max(16);
        BlockCache { blocks: Cache::with_weighter(items, bytes.max(1), ByWeight) }
    }

    pub(crate) fn get(&self, id: BlockId) -> Option<Arc<Block>> {
        self.blocks.get(&id)
    }

    pub(crate) fn insert(&self, id: BlockId, block: Arc<Block>) {
        self.blocks.insert(id, block);
    }
}
