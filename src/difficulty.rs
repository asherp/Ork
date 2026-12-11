//! Sources of on-chain difficulty data used to resolve markets.

use std::collections::HashMap;
use std::future::Future;

use crate::Error;

/// Something that can report a block's compact target (`nBits`).
///
/// Settlement works on `nBits` rather than a floating-point difficulty, so it
/// is exact. A production source would query a Bitcoin Core node
/// (`getblockhash` + `getblockheader`, field `bits`) or an Esplora /
/// mempool.space API, and should only answer once the block is buried deeply
/// enough to rule out a reorg.
pub trait DifficultySource {
    /// `nBits` of the block at `height`, or [`Error::BlockNotAvailable`] if it
    /// does not exist (or is not yet final).
    fn bits_at(&self, height: u32) -> impl Future<Output = Result<u32, Error>> + Send;
}

/// Fixed table of heights to `nBits`. Useful for tests and replays.
#[derive(Debug, Clone, Default)]
pub struct StaticDifficulty(pub HashMap<u32, u32>);

impl StaticDifficulty {
    /// Build from `(height, nBits)` pairs.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (u32, u32)>) -> Self {
        Self(pairs.into_iter().collect())
    }
}

impl DifficultySource for StaticDifficulty {
    async fn bits_at(&self, height: u32) -> Result<u32, Error> {
        self.0
            .get(&height)
            .copied()
            .ok_or(Error::BlockNotAvailable(height))
    }
}
