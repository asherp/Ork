//! Markets: a span of predicted Bitcoin difficulty epochs, settled into
//! log-change buckets.

use cdk_common::nuts::CurrencyUnit;
use serde::{Deserialize, Serialize};

use crate::buckets::BucketScheme;
use crate::Error;

/// Blocks per difficulty-adjustment period.
pub const BLOCKS_PER_EPOCH: u32 = 2016;

/// An inclusive range of predicted difficulty epochs, `start_epoch..=end_epoch`.
///
/// Markets are named by the epoch whose difficulty they predict. Epoch `n`'s
/// difficulty is set by its first block, `n * 2016`, so a market on epoch `n`
/// resolves when epoch `n` starts, and a hashu-backed market on epoch `n` pays
/// out in hashu's epoch-`n` keyset: both unlock at the same block.
///
/// The span covers the retargets that set epochs `start_epoch..=end_epoch`.
/// Its baseline is the difficulty of the epoch before `start_epoch` (block
/// `(start_epoch - 1) * 2016`) and its outcome is the difficulty of
/// `end_epoch` (block `end_epoch * 2016`). A single-epoch market is a span with
/// `start_epoch == end_epoch`, measuring one retarget.
///
/// Epoch 0 has no baseline, so spans start at epoch 1 or later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Span {
    /// First predicted epoch (block height / 2016), at least 1.
    pub start_epoch: u32,
    /// Last predicted epoch, inclusive. The market resolves when it starts.
    pub end_epoch: u32,
}

impl Span {
    /// Span predicting epochs `start_epoch..=end_epoch`.
    pub fn new(start_epoch: u32, end_epoch: u32) -> Result<Self, Error> {
        if start_epoch == 0 || end_epoch < start_epoch {
            return Err(Error::BadSpan(start_epoch, end_epoch));
        }
        Ok(Self {
            start_epoch,
            end_epoch,
        })
    }

    /// Single-epoch span predicting epoch `epoch`'s difficulty.
    pub fn epoch(epoch: u32) -> Result<Self, Error> {
        Self::new(epoch, epoch)
    }

    /// Single-epoch span for the next retarget after `height`: it predicts the
    /// epoch after the one containing `height`. In epoch 485 this is the
    /// market on epoch 486.
    pub fn next_after(height: u32) -> Self {
        let epoch = height / BLOCKS_PER_EPOCH + 1;
        Self {
            start_epoch: epoch,
            end_epoch: epoch,
        }
    }

    /// Number of epochs (retargets) in the span.
    pub fn len(&self) -> u32 {
        self.end_epoch - self.start_epoch + 1
    }

    /// Always false: a span has at least one epoch.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// First block of the epoch before the span; its difficulty is the
    /// baseline.
    pub fn start_height(&self) -> u32 {
        self.start_epoch.saturating_sub(1) * BLOCKS_PER_EPOCH
    }

    /// First block of `end_epoch`, which sets the predicted difficulty; the
    /// market resolves once this block is final.
    pub fn end_height(&self) -> u32 {
        self.end_epoch * BLOCKS_PER_EPOCH
    }

    /// Hashu epoch whose keyset backs this market: `end_epoch`, the epoch
    /// that starts when the market resolves.
    pub fn hashu_epoch(&self) -> u32 {
        self.end_epoch
    }

    /// Stable identifier, e.g. `e486` or `e486-491`.
    pub fn id(&self) -> String {
        if self.start_epoch == self.end_epoch {
            format!("e{}", self.start_epoch)
        } else {
            format!("e{}-{}", self.start_epoch, self.end_epoch)
        }
    }
}

/// A market: a span plus the bucket scheme it settles into.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Market {
    /// Epochs covered.
    pub span: Span,
    /// Bucket edges in log basis points.
    pub buckets: BucketScheme,
}

impl Market {
    /// A market on `span` with `buckets`.
    pub fn new(span: Span, buckets: BucketScheme) -> Self {
        Self { span, buckets }
    }

    /// Cashu unit for bucket `i`, e.g. `e486_b2` or `e486-491_b0`.
    ///
    /// Each bucket gets its own keyset, so claims are ordinary ecash that can
    /// move peer to peer with any Cashu wallet that supports custom units.
    pub fn unit(&self, bucket: usize) -> CurrencyUnit {
        CurrencyUnit::custom(format!("{}_b{}", self.span.id(), bucket))
    }

    /// Units of every bucket, in order. One of each is a complete set.
    pub fn units(&self) -> Vec<CurrencyUnit> {
        (0..self.buckets.len()).map(|i| self.unit(i)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights_and_units() {
        // Block 979_000 is in epoch 485; the next market predicts epoch 486.
        let s = Span::next_after(979_000);
        assert_eq!(s, Span::epoch(486).unwrap());
        assert_eq!(s.start_height(), 485 * 2016);
        assert_eq!(s.end_height(), 486 * 2016);
        assert_eq!(s.hashu_epoch(), 486);
        let m = Market::new(s, BucketScheme::up_down());
        assert_eq!(m.unit(1).to_string(), "e486_b1");

        // The last block of an epoch still points at the next one.
        assert_eq!(Span::next_after(486 * 2016 - 1), s);
        assert_eq!(Span::next_after(486 * 2016).start_epoch, 487);

        let s = Span::new(486, 491).unwrap();
        assert_eq!(s.len(), 6);
        assert_eq!(s.start_height(), 485 * 2016);
        assert_eq!(s.end_height(), 491 * 2016);
        assert_eq!(s.hashu_epoch(), 491);
        assert_eq!(
            Market::new(s, BucketScheme::up_down()).unit(0).to_string(),
            "e486-491_b0"
        );
        assert!(Span::new(5, 4).is_err());
        assert!(Span::new(0, 3).is_err());
        assert!(Span::epoch(0).is_err());
    }
}
