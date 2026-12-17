#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

pub mod attestation;
pub mod buckets;
#[cfg(feature = "chain")]
pub mod chain;
pub mod collateral;
pub mod difficulty;
pub mod event;
#[cfg(feature = "http-mint")]
pub mod http_mint;
#[cfg(feature = "nostr")]
pub mod nostr;
pub mod oracle;
pub mod rpc;

pub use attestation::Attestation;
pub use buckets::BucketScheme;
pub use collateral::{CollateralMint, PayoutQuote, Pool};
pub use event::{Categorical, Event, Feed};
pub use oracle::{OracleConfig, OracleMint};

/// Re-export of the CDK crates this crate is built on.
pub use {cdk_common, cdk_signatory};

/// Errors from oracle-mint operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No market with this event id.
    #[error("unknown market {0}")]
    UnknownMarket(String),
    /// Market already resolved; split and merge are closed.
    #[error("market {0} is already resolved")]
    AlreadyResolved(String),
    /// Market not resolved yet; redemption is closed.
    #[error("market {0} is not resolved yet")]
    NotResolved(String),
    /// Invalid event definition.
    #[error("bad event: {0}")]
    BadEvent(String),
    /// Evidence doesn't fit the event.
    #[error("bad evidence: {0}")]
    BadEvidence(String),
    /// Outcome index out of range.
    #[error("outcome {0} is out of range")]
    BadOutcome(usize),
    /// Difficulty span ends before it starts, or starts at epoch 0.
    #[error("bad span {0}..={1}")]
    BadSpan(u32, u32),
    /// Invalid bucket edges.
    #[error("bad bucket edges: {0}")]
    BadEdges(String),
    /// Invalid compact target (difficulty example).
    #[error("bad nBits {0:#010x}")]
    BadBits(u32),
    /// Split or merge didn't supply exactly one entry per outcome.
    #[error("expected a complete set of {expected} outcomes, got {got}")]
    WrongSetSize {
        /// Outcomes in the market.
        expected: usize,
        /// Entries supplied.
        got: usize,
    },
    /// Difficulty data for a height is missing (difficulty example).
    #[error("block {0} is not available")]
    BlockNotAvailable(u32),
    /// Inputs or outputs were empty.
    #[error("no inputs or outputs")]
    Empty,
    /// Inputs or outputs in the wrong unit.
    #[error("expected unit {expected}, got {got}")]
    WrongUnit {
        /// Required unit.
        expected: cdk_common::nuts::CurrencyUnit,
        /// Unit supplied.
        got: cdk_common::nuts::CurrencyUnit,
    },
    /// Amounts don't balance.
    #[error("unbalanced: expected {expected}, got {got}")]
    Unbalanced {
        /// Required amount.
        expected: u64,
        /// Amount supplied.
        got: u64,
    },
    /// Keyset is unknown, inactive, or expired.
    #[error("unknown or inactive keyset {0}")]
    BadKeyset(cdk_common::nuts::Id),
    /// The same input or output appears twice.
    #[error("duplicate inputs or outputs")]
    Duplicate,
    /// Request params missing or malformed.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// A request exceeded an abuse limit.
    #[error("limit: {0}")]
    Limit(String),
    /// Inputs (or outputs) of a swap span more than one keyset.
    #[error("swap inputs and outputs must all be in one keyset")]
    MixedKeysets,
    /// An output was already signed (NUT-03: never sign a blinded message twice).
    #[error("outputs already signed")]
    AlreadySigned,
    /// Inputs were already spent.
    #[error("proofs already spent")]
    AlreadySpent,
    /// The collateral mint refused or failed, or the pool can't pay.
    #[error("collateral: {0}")]
    Collateral(String),
    /// The user's claims are burnt but the payout swap at the collateral
    /// mint hasn't completed; finish it with [`Pool::retry`].
    #[error("payout {0} is pending at the collateral mint; retry it")]
    PayoutPending(u64),
    /// The chain data source failed or is on another network.
    #[error("chain: {0}")]
    Chain(String),
    /// Attestation signature did not verify.
    #[error("attestation signature is invalid")]
    BadAttestation,
    /// Error from CDK.
    #[error(transparent)]
    Cdk(#[from] cdk_common::Error),
    /// Error from the CDK database layer.
    #[error(transparent)]
    Database(#[from] cdk_common::database::Error),
    /// Error from Cashu NUT-00 types.
    #[error(transparent)]
    Nut00(#[from] cdk_common::nuts::nut00::Error),
}
