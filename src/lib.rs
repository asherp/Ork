#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

pub mod attestation;
pub mod difficulty;
pub mod market;
pub mod oracle;

pub use attestation::Attestation;
pub use difficulty::{DifficultySource, StaticDifficulty};
pub use market::{EpochMarket, Outcome};
pub use oracle::{OracleConfig, OracleMint};

/// Re-export of the CDK version this crate is built on.
pub use cdk;

/// Errors from oracle-mint operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No market for this epoch.
    #[error("unknown market for epoch {0}")]
    UnknownMarket(u32),
    /// Market already resolved; split and merge are closed.
    #[error("market for epoch {0} is already resolved")]
    AlreadyResolved(u32),
    /// Market not resolved yet; redemption is closed.
    #[error("market for epoch {0} is not resolved yet")]
    NotResolved(u32),
    /// Difficulty data for a height is missing.
    #[error("block {0} is not available")]
    BlockNotAvailable(u32),
    /// Inputs or outputs were empty.
    #[error("no inputs or outputs")]
    Empty,
    /// Inputs or outputs in the wrong unit.
    #[error("expected unit {expected}, got {got}")]
    WrongUnit {
        /// Required unit.
        expected: cdk::nuts::CurrencyUnit,
        /// Unit supplied.
        got: cdk::nuts::CurrencyUnit,
    },
    /// Amounts don't balance.
    #[error("unbalanced: expected {expected}, got {got}")]
    Unbalanced {
        /// Required amount.
        expected: u64,
        /// Amount supplied.
        got: u64,
    },
    /// Inputs were already spent.
    #[error("proofs already spent")]
    AlreadySpent,
    /// Attestation signature did not verify.
    #[error("attestation signature is invalid")]
    BadAttestation,
    /// Error from CDK.
    #[error(transparent)]
    Cdk(#[from] cdk::Error),
    /// Error from the CDK database layer.
    #[error(transparent)]
    Database(#[from] cdk::cdk_database::Error),
    /// Error from Cashu NUT-00 types.
    #[error(transparent)]
    Nut00(#[from] cdk::nuts::nut00::Error),
}
