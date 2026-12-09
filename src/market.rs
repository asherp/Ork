//! Market definitions: one Bitcoin difficulty-adjustment epoch, UP vs DOWN.

use cdk_common::nuts::CurrencyUnit;
use serde::{Deserialize, Serialize};

/// Blocks per difficulty-adjustment period.
pub const BLOCKS_PER_EPOCH: u32 = 2016;

/// Which way the difficulty moved at the end of the epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Difficulty after the retarget is strictly greater than during the epoch.
    Up,
    /// Difficulty after the retarget is lower than or equal to the epoch's difficulty.
    Down,
}

impl Outcome {
    /// Stable lowercase label, used in unit names and attestations.
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Up => "up",
            Outcome::Down => "down",
        }
    }

    /// The other side.
    pub fn opposite(&self) -> Outcome {
        match self {
            Outcome::Up => Outcome::Down,
            Outcome::Down => Outcome::Up,
        }
    }
}

/// A market on a single difficulty epoch.
///
/// Epoch `n` covers blocks `n * 2016 .. (n + 1) * 2016`. The difficulty in
/// force during the epoch is that of its first block; the next difficulty is
/// that of block `(n + 1) * 2016`, the first block after the retarget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EpochMarket {
    /// Difficulty epoch index (block height / 2016).
    pub epoch: u32,
}

impl EpochMarket {
    /// Market for epoch `epoch`.
    pub fn new(epoch: u32) -> Self {
        Self { epoch }
    }

    /// Market for the epoch that contains `height`.
    pub fn containing(height: u32) -> Self {
        Self::new(height / BLOCKS_PER_EPOCH)
    }

    /// Stable identifier, e.g. `difficulty-epoch-460`.
    pub fn id(&self) -> String {
        format!("difficulty-epoch-{}", self.epoch)
    }

    /// First block of the epoch.
    pub fn start_height(&self) -> u32 {
        self.epoch * BLOCKS_PER_EPOCH
    }

    /// First block after the retarget; the market resolves once this block exists.
    pub fn resolution_height(&self) -> u32 {
        (self.epoch + 1) * BLOCKS_PER_EPOCH
    }

    /// Cashu unit for one side of this market, e.g. `e460_up`.
    ///
    /// Each side gets its own keyset, so claims are ordinary ecash that can
    /// move peer to peer with any Cashu wallet that supports custom units.
    pub fn unit(&self, side: Outcome) -> CurrencyUnit {
        CurrencyUnit::custom(format!("e{}_{}", self.epoch, side.as_str()))
    }

    /// Resolution rule: UP if and only if the next difficulty is strictly greater.
    pub fn outcome(&self, start_difficulty: f64, next_difficulty: f64) -> Outcome {
        if next_difficulty > start_difficulty {
            Outcome::Up
        } else {
            Outcome::Down
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights_and_units() {
        let m = EpochMarket::containing(925_000);
        assert_eq!(m.epoch, 458);
        assert_eq!(m.start_height(), 923_328);
        assert_eq!(m.resolution_height(), 925_344);
        assert_eq!(m.unit(Outcome::Up).to_string(), "e458_up");
    }

    #[test]
    fn ties_resolve_down() {
        let m = EpochMarket::new(1);
        assert_eq!(m.outcome(10.0, 10.0), Outcome::Down);
        assert_eq!(m.outcome(10.0, 10.5), Outcome::Up);
    }
}
