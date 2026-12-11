//! Markets: a span of Bitcoin difficulty epochs, settled into log-change buckets.

use cdk_common::nuts::CurrencyUnit;
use serde::{Deserialize, Serialize};

use crate::buckets::BucketScheme;
use crate::Error;

/// Blocks per difficulty-adjustment period.
pub const BLOCKS_PER_EPOCH: u32 = 2016;

/// An inclusive range of difficulty epochs, `start_epoch..=end_epoch`.
///
/// The baseline difficulty is that of the first block of `start_epoch`; the
/// final difficulty is that of the first block after `end_epoch`'s retarget.
/// A single-epoch market is a span with `start_epoch == end_epoch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Span {
    /// First epoch (block height / 2016).
    pub start_epoch: u32,
    /// Last epoch, inclusive.
    pub end_epoch: u32,
}

impl Span {
    /// Span of epochs `start_epoch..=end_epoch`.
    pub fn new(start_epoch: u32, end_epoch: u32) -> Result<Self, Error> {
        if end_epoch < start_epoch {
            return Err(Error::BadSpan(start_epoch, end_epoch));
        }
        Ok(Self {
            start_epoch,
            end_epoch,
        })
    }

    /// Single-epoch span.
    pub fn epoch(epoch: u32) -> Self {
        Self {
            start_epoch: epoch,
            end_epoch: epoch,
        }
    }

    /// Single-epoch span for the epoch containing `height`.
    pub fn containing(height: u32) -> Self {
        Self::epoch(height / BLOCKS_PER_EPOCH)
    }

    /// Number of epochs in the span.
    pub fn len(&self) -> u32 {
        self.end_epoch - self.start_epoch + 1
    }

    /// Always false: a span has at least one epoch.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// First block of the span; its difficulty is the baseline.
    pub fn start_height(&self) -> u32 {
        self.start_epoch * BLOCKS_PER_EPOCH
    }

    /// First block after the span's last retarget; the market resolves once
    /// this block is final.
    pub fn end_height(&self) -> u32 {
        (self.end_epoch + 1) * BLOCKS_PER_EPOCH
    }

    /// Stable identifier, e.g. `e458` or `e458-463`.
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

    /// Cashu unit for bucket `i`, e.g. `e458_b2` or `e458-463_b0`.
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
        let s = Span::containing(925_000);
        assert_eq!(s.start_epoch, 458);
        assert_eq!(s.start_height(), 923_328);
        assert_eq!(s.end_height(), 925_344);
        let m = Market::new(s, BucketScheme::up_down());
        assert_eq!(m.unit(1).to_string(), "e458_b1");

        let s = Span::new(458, 463).unwrap();
        assert_eq!(s.len(), 6);
        assert_eq!(s.end_height(), 464 * 2016);
        assert_eq!(
            Market::new(s, BucketScheme::up_down()).unit(0).to_string(),
            "e458-463_b0"
        );
        assert!(Span::new(5, 4).is_err());
    }
}
