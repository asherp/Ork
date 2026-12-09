//! Sources of on-chain difficulty data used to resolve markets.

use std::collections::HashMap;
use std::future::Future;

use crate::Error;

/// Something that can report the difficulty in force at a block height.
///
/// A production source would query a Bitcoin Core node (`getblockhash` +
/// `getblockheader`) or an Esplora/mempool.space API, and should only answer
/// once the block is buried deeply enough to rule out a reorg.
pub trait DifficultySource {
    /// Difficulty of the block at `height`, or [`Error::BlockNotAvailable`]
    /// if it does not exist (or is not yet final).
    fn difficulty_at(&self, height: u32) -> impl Future<Output = Result<f64, Error>> + Send;
}

/// Fixed table of heights to difficulties. Useful for tests and replays.
#[derive(Debug, Clone, Default)]
pub struct StaticDifficulty(pub HashMap<u32, f64>);

impl StaticDifficulty {
    /// Build from `(height, difficulty)` pairs.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (u32, f64)>) -> Self {
        Self(pairs.into_iter().collect())
    }
}

impl DifficultySource for StaticDifficulty {
    async fn difficulty_at(&self, height: u32) -> Result<f64, Error> {
        self.0
            .get(&height)
            .copied()
            .ok_or(Error::BlockNotAvailable(height))
    }
}
