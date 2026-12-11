//! Log-difficulty-change buckets, compared with exact integer arithmetic.
//!
//! A market settles on `r = ln(D(end) / D(start))`. Because logs add,
//! the `r` of a span of epochs is the sum of the per-epoch `r` values, so one
//! set of edges, written in log terms, means the same thing for any epoch or
//! span.
//!
//! Edges are given in **log basis points** (`r * 10_000`). Each edge is
//! turned once into a rational multiplier `exp(r) = num / SCALE` with integer
//! Taylor series, and difficulties are compared as compact targets, so
//! settlement never touches floating point and gives the same answer on
//! every machine.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::Error;

/// Fixed-point scale for edge multipliers.
pub const SCALE: u128 = 1_000_000_000_000_000_000;

/// Largest supported edge magnitude, in log basis points (r = ±4, a 55x move).
pub const MAX_EDGE_BPS: i32 = 40_000;

/// `exp(bps / 10_000) * SCALE`, rounded down, in integer arithmetic.
pub fn exp_bps_fixed(bps: i32) -> u128 {
    let x = bps.unsigned_abs() as u128;
    // Taylor series of exp(x / 10_000) in fixed point.
    let mut sum = SCALE;
    let mut term = SCALE;
    let mut k = 1u128;
    while term > 0 {
        term = term * x / (10_000 * k);
        sum += term;
        k += 1;
    }
    if bps >= 0 {
        sum
    } else {
        SCALE * SCALE / sum
    }
}

/// A bucket edge: a log difficulty change, with its precomputed multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "i32", into = "i32")]
pub struct Edge {
    bps: i32,
    multiplier: u128,
}

impl Edge {
    /// Edge at `r = bps / 10_000`. For example `Edge::new(100)` is r = 0.01,
    /// about a +1% move; `Edge::new(-500)` is r = -0.05, about -4.9%.
    pub fn new(bps: i32) -> Result<Self, Error> {
        if bps.abs() > MAX_EDGE_BPS {
            return Err(Error::BadEdges(format!("edge {bps} bps out of range")));
        }
        Ok(Self {
            bps,
            multiplier: exp_bps_fixed(bps),
        })
    }

    /// Edge position in log basis points.
    pub fn bps(&self) -> i32 {
        self.bps
    }

    /// `exp(r) * SCALE`, rounded down.
    pub fn multiplier(&self) -> u128 {
        self.multiplier
    }
}

impl TryFrom<i32> for Edge {
    type Error = Error;
    fn try_from(bps: i32) -> Result<Self, Error> {
        Edge::new(bps)
    }
}

impl From<Edge> for i32 {
    fn from(e: Edge) -> i32 {
        e.bps
    }
}

/// Strictly increasing edges that split the real line into buckets.
///
/// With edges `e1 < e2 < … < ek` there are `k + 1` buckets:
/// bucket 0 is `r ≤ e1`, bucket `i` is `e_i < r ≤ e_(i+1)`, and bucket `k` is
/// `r > ek`. A value exactly on an edge falls in the lower bucket, so with a
/// single edge at 0 a flat retarget resolves DOWN.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "Vec<i32>", into = "Vec<i32>")]
pub struct BucketScheme {
    edges: Vec<Edge>,
}

impl BucketScheme {
    /// Build from edges in log basis points.
    pub fn from_bps(edges: &[i32]) -> Result<Self, Error> {
        if edges.is_empty() {
            return Err(Error::BadEdges("need at least one edge".into()));
        }
        if edges.windows(2).any(|w| w[0] >= w[1]) {
            return Err(Error::BadEdges("edges must strictly increase".into()));
        }
        Ok(Self {
            edges: edges
                .iter()
                .map(|&b| Edge::new(b))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Two buckets split at r = 0: bucket 0 is DOWN (or flat), bucket 1 is UP.
    pub fn up_down() -> Self {
        Self::from_bps(&[0]).expect("valid")
    }

    /// The edges.
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }

    /// Number of buckets (edges + 1).
    pub fn len(&self) -> usize {
        self.edges.len() + 1
    }

    /// Always false: a scheme has at least two buckets.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Bucket for a move from `start_bits` to `end_bits` (compact targets).
    pub fn bucket(&self, start_bits: u32, end_bits: u32) -> Result<usize, Error> {
        let start = CompactTarget::decode(start_bits)?;
        let end = CompactTarget::decode(end_bits)?;
        // D(end)/D(start) = T(start)/T(end). r > edge  <=>  T(start)*SCALE > T(end)*mult.
        Ok(self
            .edges
            .iter()
            .take_while(|e| start.scaled(SCALE).cmp(&end.scaled(e.multiplier)) == Ordering::Greater)
            .count())
    }

    /// Human-readable range of bucket `i`, e.g. `(-100, 100] bps`.
    pub fn describe(&self, i: usize) -> String {
        let lo = i.checked_sub(1).map(|j| self.edges[j].bps);
        let hi = self.edges.get(i).map(|e| e.bps);
        match (lo, hi) {
            (None, Some(h)) => format!("r <= {h} bps"),
            (Some(l), None) => format!("r > {l} bps"),
            (Some(l), Some(h)) => format!("{l} < r <= {h} bps"),
            (None, None) => "all".into(),
        }
    }
}

impl TryFrom<Vec<i32>> for BucketScheme {
    type Error = Error;
    fn try_from(v: Vec<i32>) -> Result<Self, Error> {
        Self::from_bps(&v)
    }
}

impl From<BucketScheme> for Vec<i32> {
    fn from(s: BucketScheme) -> Vec<i32> {
        s.edges.iter().map(|e| e.bps).collect()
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
/// across platforms); settlement uses [`BucketScheme::bucket`].
pub fn log_change_ppm(start_bits: u32, end_bits: u32) -> Result<i64, Error> {
    let s = CompactTarget::decode(start_bits)?.difficulty();
    let e = CompactTarget::decode(end_bits)?.difficulty();
    Ok(((e / s).ln() * 1e6).round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_matches_float() {
        for bps in [-40_000, -500, -100, 0, 1, 100, 500, 40_000] {
            let fixed = exp_bps_fixed(bps) as f64 / SCALE as f64;
            let float = (bps as f64 / 10_000.0).exp();
            assert!(
                (fixed / float - 1.0).abs() < 1e-12,
                "{bps}: {fixed} vs {float}"
            );
        }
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
        assert_eq!(s.bucket(0x1703_0000, 0x1703_0000).unwrap(), 0);
        // Smaller target = higher difficulty = UP.
        assert_eq!(s.bucket(0x1703_0000, 0x1702_ff00).unwrap(), 1);
        assert_eq!(s.bucket(0x1703_0000, 0x1703_0100).unwrap(), 0);
    }

    #[test]
    fn buckets_and_exponent_changes() {
        let s = BucketScheme::from_bps(&[-500, -100, 100, 500]).unwrap();
        let start = 0x1703_0000; // mantissa 0x030000, size 0x17
                                 // +3%: target / 1.03. 0x030000 / 1.03 ≈ 0x02ea85 -> bucket 3 (100 < r <= 500).
        assert_eq!(s.bucket(start, 0x1702_ea85).unwrap(), 3);
        // ~ +10%: bucket 4.
        assert_eq!(s.bucket(start, 0x1702_ba2e).unwrap(), 4);
        // -3%: bucket 1.
        assert_eq!(s.bucket(start, 0x1703_1a00).unwrap(), 1);
        // Same target written with a different exponent is flat: bucket 2.
        assert_eq!(s.bucket(0x1800_0300, 0x1703_0000).unwrap(), 2);
        // 4x harder across a byte boundary: far above the top edge.
        assert_eq!(s.bucket(0x1801_0000, 0x1740_0000).unwrap(), 4);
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
                s.bucket(start, end).unwrap(),
                expected,
                "{start:#x} {end:#x} r={r}"
            );
        }
    }

    #[test]
    fn rejects_bad_edges() {
        assert!(BucketScheme::from_bps(&[100, 100]).is_err());
        assert!(BucketScheme::from_bps(&[]).is_err());
        assert!(BucketScheme::from_bps(&[MAX_EDGE_BPS + 1]).is_err());
    }
}
