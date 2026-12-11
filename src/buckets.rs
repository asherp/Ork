//! Log-change buckets for numeric events, with exact integer edges.
//!
//! Many events settle on how much a positive quantity moved:
//! `r = ln(new / old)`, for a price, a rate, or Bitcoin's difficulty. A
//! [`BucketScheme`] splits the real line of `r` into ranges, and the market
//! has one outcome per range. Logs add, so the `r` of a span of periods is
//! the sum of the per-period values, and one set of edges means the same
//! thing at any scale.
//!
//! Edges are given in **log basis points** (`r * 10_000`). Each edge is
//! turned once into a rational multiplier `exp(r) = num / SCALE` with
//! integer Taylor series, so an event can compare its data against edges
//! without floating point and get the same bucket on every machine. See
//! [`crate::difficulty`] for an event that does this on block headers.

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

/// A bucket edge: a log change, with its precomputed multiplier.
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
/// single edge at 0 "no change" resolves DOWN.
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

    /// Bucket index given a test for "is `r` strictly above this edge?".
    ///
    /// `above` is called on edges in increasing order and must be monotone
    /// (once false, false for every higher edge). The result is the number
    /// of edges `r` lies strictly above, so a value exactly on an edge falls
    /// in the lower bucket.
    pub fn bucket_by(&self, mut above: impl FnMut(&Edge) -> bool) -> usize {
        self.edges.iter().take_while(|e| above(e)).count()
    }

    /// Bucket for a log change given in log basis points. Exact for
    /// integer inputs; for measured quantities prefer [`Self::bucket_by`]
    /// with an integer comparison against [`Edge::multiplier`].
    pub fn bucket_for_bps(&self, r_bps: i64) -> usize {
        self.bucket_by(|e| r_bps > i64::from(e.bps))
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
    fn edges_go_to_the_lower_bucket() {
        let s = BucketScheme::from_bps(&[-500, -100, 100, 500]).unwrap();
        assert_eq!(s.len(), 5);
        assert_eq!(s.bucket_for_bps(-501), 0);
        assert_eq!(s.bucket_for_bps(-500), 0);
        assert_eq!(s.bucket_for_bps(0), 2);
        assert_eq!(s.bucket_for_bps(100), 2);
        assert_eq!(s.bucket_for_bps(101), 3);
        assert_eq!(s.bucket_for_bps(10_000), 4);
        assert_eq!(BucketScheme::up_down().bucket_for_bps(0), 0);
        assert_eq!(s.describe(2), "-100 < r <= 100 bps");
    }

    #[test]
    fn rejects_bad_edges() {
        assert!(BucketScheme::from_bps(&[100, 100]).is_err());
        assert!(BucketScheme::from_bps(&[]).is_err());
        assert!(BucketScheme::from_bps(&[MAX_EDGE_BPS + 1]).is_err());
    }
}
