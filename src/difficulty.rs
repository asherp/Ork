//! Example event: Bitcoin difficulty change over a span of epochs.
//!
//! This is the first, simplest event ork runs markets on, and a model for
//! events that settle from public data anyone can re-check. Nothing in the
//! oracle-mint core depends on this module.
//!
//! A [`DifficultyEvent`] predicts the difficulty of epochs
//! `start_epoch..=end_epoch` (see [`Span`]). Its outcome is the log change
//! `r = ln(D(end) / D(start - 1))`, sorted into the buckets of a
//! [`BucketScheme`]. Settlement compares the block headers' compact targets
//! (`nBits`) against each edge's fixed-point multiplier in integer
//! arithmetic, so every verifier gets the same bucket.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;

use serde::{Deserialize, Serialize};

use crate::buckets::{BucketScheme, SCALE};
use crate::event::{Event, Feed};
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

/// Difficulty-change market on a [`Span`], settled into log-change buckets.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DifficultyEvent {
    /// Epochs predicted.
    pub span: Span,
    /// Bucket edges in log basis points.
    pub buckets: BucketScheme,
}

impl DifficultyEvent {
    /// Difficulty market on `span` with `buckets`.
    pub fn new(span: Span, buckets: BucketScheme) -> Self {
        Self { span, buckets }
    }
}

/// The two block headers a difficulty market settles on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DifficultyEvidence {
    /// Height whose difficulty is the baseline, `(start_epoch - 1) * 2016`.
    pub start_height: u32,
    /// `nBits` at `start_height` (exactly determines D(start - 1)).
    pub start_bits: u32,
    /// Height whose difficulty settles the market, `end_epoch * 2016`.
    pub end_height: u32,
    /// `nBits` at `end_height` (exactly determines D(end)).
    pub end_bits: u32,
}

impl DifficultyEvidence {
    /// Display-only `ln(D(end)/D(start - 1))` in parts per million.
    pub fn log_change_ppm(&self) -> Result<i64, Error> {
        log_change_ppm(self.start_bits, self.end_bits)
    }
}

impl Event for DifficultyEvent {
    type Evidence = DifficultyEvidence;

    /// `e486` or `e486-491`.
    fn id(&self) -> String {
        self.span.id()
    }

    fn outcomes(&self) -> usize {
        self.buckets.len()
    }

    fn describe(&self, i: usize) -> String {
        self.buckets.describe(i)
    }

    fn terms(&self) -> String {
        let edges: Vec<String> = self
            .buckets
            .edges()
            .iter()
            .map(|e| e.bps().to_string())
            .collect();
        format!(
            "bitcoin-difficulty;span={}..={};baseline_height={};end_height={};edges_bps={}",
            self.span.start_epoch,
            self.span.end_epoch,
            self.span.start_height(),
            self.span.end_height(),
            edges.join(","),
        )
    }

    fn canonical_evidence(ev: &DifficultyEvidence) -> String {
        format!(
            "start_height={};start_bits={:08x};end_height={};end_bits={:08x}",
            ev.start_height, ev.start_bits, ev.end_height, ev.end_bits
        )
    }

    fn settle(&self, ev: &DifficultyEvidence) -> Result<usize, Error> {
        if ev.start_height != self.span.start_height() || ev.end_height != self.span.end_height() {
            return Err(Error::BadEvidence(format!(
                "heights {}..{} don't match span {}",
                ev.start_height,
                ev.end_height,
                self.span.id()
            )));
        }
        bucket_bits(&self.buckets, ev.start_bits, ev.end_bits)
    }
}

/// Bucket for a difficulty move from `start_bits` to `end_bits` (compact
/// targets), in exact integer arithmetic.
pub fn bucket_bits(scheme: &BucketScheme, start_bits: u32, end_bits: u32) -> Result<usize, Error> {
    let start = CompactTarget::decode(start_bits)?;
    let end = CompactTarget::decode(end_bits)?;
    // D(end)/D(start) = T(start)/T(end). r > edge  <=>  T(start)*SCALE > T(end)*mult.
    Ok(scheme
        .bucket_by(|e| start.scaled(SCALE).cmp(&end.scaled(e.multiplier())) == Ordering::Greater))
}

/// Which difficulty markets to offer, and their bucket edges.
#[derive(Debug, Clone)]
pub struct DifficultyMarkets {
    /// Spans offered.
    pub spans: Vec<Span>,
    /// Bucket edges used by every span, set once.
    pub buckets: BucketScheme,
    /// Optional wider (or narrower) edges by span length in epochs, since a
    /// longer span tends to move further. Falls back to `buckets`.
    pub buckets_by_len: BTreeMap<u32, BucketScheme>,
}

impl DifficultyMarkets {
    /// Bucket scheme for a span.
    pub fn scheme_for(&self, span: &Span) -> &BucketScheme {
        self.buckets_by_len
            .get(&span.len())
            .unwrap_or(&self.buckets)
    }

    /// One event per span, each with its scheme.
    pub fn events(&self) -> Vec<DifficultyEvent> {
        self.spans
            .iter()
            .map(|s| DifficultyEvent::new(*s, self.scheme_for(s).clone()))
            .collect()
    }
}

/// Something that can report a block's compact target (`nBits`).
///
/// Settlement works on `nBits` rather than a floating-point difficulty, so it
/// is exact. A production source would query a Bitcoin Core node
/// (`getblockhash` + `getblockheader`, field `bits`) or an Esplora /
/// mempool.space API, and should only answer once the block is buried deeply
/// enough to rule out a reorg.
///
/// Every `DifficultySource` is a [`Feed`] for [`DifficultyEvent`].
pub trait DifficultySource {
    /// `nBits` of the block at `height`, or [`Error::BlockNotAvailable`] if it
    /// does not exist (or is not yet final).
    fn bits_at(&self, height: u32) -> impl Future<Output = Result<u32, Error>> + Send;
}

impl<S: DifficultySource + Sync> Feed<DifficultyEvent> for S {
    async fn evidence(&self, event: &DifficultyEvent) -> Result<DifficultyEvidence, Error> {
        let start_height = event.span.start_height();
        let end_height = event.span.end_height();
        Ok(DifficultyEvidence {
            start_height,
            start_bits: self.bits_at(start_height).await?,
            end_height,
            end_bits: self.bits_at(end_height).await?,
        })
    }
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

/// A block's compact target (`nBits`) as `mantissa * 256^exp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactTarget {
    mantissa: u32,
    exp: u32,
}

/// An integer `value * 256^exp` with `value < 2^128`.
#[derive(Debug, Clone, Copy)]
struct Scaled {
    value: u128,
    exp: u32,
}

impl CompactTarget {
    /// Decode `nBits`. Rejects negative or zero targets.
    pub fn decode(bits: u32) -> Result<Self, Error> {
        let size = bits >> 24;
        let mut mantissa = bits & 0x007f_ffff;
        if bits & 0x0080_0000 != 0 || mantissa == 0 {
            return Err(Error::BadBits(bits));
        }
        let exp = if size < 3 {
            mantissa >>= 8 * (3 - size);
            if mantissa == 0 {
                return Err(Error::BadBits(bits));
            }
            0
        } else {
            size - 3
        };
        Ok(Self { mantissa, exp })
    }

    /// Difficulty relative to the minimum (genesis) target, for display only.
    pub fn difficulty(&self) -> f64 {
        // max target = 0xffff * 256^26
        let max = 0xffff as f64 * 256f64.powi(26);
        max / (self.mantissa as f64 * 256f64.powi(self.exp as i32))
    }

    fn scaled(&self, k: u128) -> Scaled {
        // mantissa < 2^23 and k < 2^66, so the product fits in u128.
        Scaled {
            value: self.mantissa as u128 * k,
            exp: self.exp,
        }
    }
}

impl Scaled {
    fn cmp(&self, other: &Scaled) -> Ordering {
        let (mut a, mut b) = (*self, *other);
        // Bring both to the same exponent, shifting the larger-exponent side
        // up while it fits; if it can't, it is already bigger than the other
        // side's value, which is below 2^96.
        while a.exp > b.exp {
            if a.value >= 1 << 119 {
                return Ordering::Greater;
            }
            a.value <<= 8;
            a.exp -= 1;
        }
        while b.exp > a.exp {
            if b.value >= 1 << 119 {
                return Ordering::Less;
            }
            b.value <<= 8;
            b.exp -= 1;
        }
        a.value.cmp(&b.value)
    }
}

/// Display-only log change `ln(D(end)/D(start))` in parts per million.
///
/// Not used for settlement (floating-point `ln` can differ in the last bit
/// across platforms); settlement uses [`bucket_bits`].
pub fn log_change_ppm(start_bits: u32, end_bits: u32) -> Result<i64, Error> {
    let s = CompactTarget::decode(start_bits)?.difficulty();
    let e = CompactTarget::decode(end_bits)?.difficulty();
    Ok(((e / s).ln() * 1e6).round() as i64)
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
        let m = DifficultyEvent::new(s, BucketScheme::up_down());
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
            DifficultyEvent::new(s, BucketScheme::up_down())
                .unit(0)
                .to_string(),
            "e486-491_b0"
        );
        assert!(Span::new(5, 4).is_err());
        assert!(Span::new(0, 3).is_err());
        assert!(Span::epoch(0).is_err());
    }
    #[test]
    fn genesis_difficulty_is_one() {
        assert_eq!(CompactTarget::decode(0x1d00ffff).unwrap().difficulty(), 1.0);
        let d = CompactTarget::decode(0x1b0404cb).unwrap().difficulty();
        assert!((d - 16_307.420_938).abs() < 1e-3);
    }

    #[test]
    fn up_down_ties_go_down() {
        let s = BucketScheme::up_down();
        assert_eq!(bucket_bits(&s, 0x1703_0000, 0x1703_0000).unwrap(), 0);
        // Smaller target = higher difficulty = UP.
        assert_eq!(bucket_bits(&s, 0x1703_0000, 0x1702_ff00).unwrap(), 1);
        assert_eq!(bucket_bits(&s, 0x1703_0000, 0x1703_0100).unwrap(), 0);
    }

    #[test]
    fn buckets_and_exponent_changes() {
        let s = BucketScheme::from_bps(&[-500, -100, 100, 500]).unwrap();
        let start = 0x1703_0000; // mantissa 0x030000, size 0x17
                                 // +3%: target / 1.03. 0x030000 / 1.03 ≈ 0x02ea85 -> bucket 3 (100 < r <= 500).
        assert_eq!(bucket_bits(&s, start, 0x1702_ea85).unwrap(), 3);
        // ~ +10%: bucket 4.
        assert_eq!(bucket_bits(&s, start, 0x1702_ba2e).unwrap(), 4);
        // -3%: bucket 1.
        assert_eq!(bucket_bits(&s, start, 0x1703_1a00).unwrap(), 1);
        // Same target written with a different exponent is flat: bucket 2.
        assert_eq!(bucket_bits(&s, 0x1800_0300, 0x1703_0000).unwrap(), 2);
        // 4x harder across a byte boundary: far above the top edge.
        assert_eq!(bucket_bits(&s, 0x1801_0000, 0x1740_0000).unwrap(), 4);
    }

    #[test]
    fn spans_telescope() {
        // r over two epochs equals the sum of the two per-epoch r's.
        let (a, b, c) = (0x1703_0000, 0x1702_ea85, 0x1702_d000);
        let sum = log_change_ppm(a, b).unwrap() + log_change_ppm(b, c).unwrap();
        assert!((sum - log_change_ppm(a, c).unwrap()).abs() <= 1);
    }

    #[test]
    fn integer_buckets_match_float_reference() {
        let s = BucketScheme::from_bps(&[-2000, -500, -100, 0, 100, 500, 2000]).unwrap();
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let start = ((0x16 + next() % 3) << 24 | (0x8000 + next() % 0x77_8000)) as u32;
            let end = ((0x16 + next() % 3) << 24 | (0x8000 + next() % 0x77_8000)) as u32;
            let r = (CompactTarget::decode(end).unwrap().difficulty()
                / CompactTarget::decode(start).unwrap().difficulty())
            .ln();
            if s.edges()
                .iter()
                .any(|e| (r - e.bps() as f64 / 1e4).abs() < 1e-9)
            {
                continue;
            }
            let expected = s
                .edges()
                .iter()
                .filter(|e| r > e.bps() as f64 / 1e4)
                .count();
            assert_eq!(
                bucket_bits(&s, start, end).unwrap(),
                expected,
                "{start:#x} {end:#x} r={r}"
            );
        }
    }
}
