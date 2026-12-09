//! Signed, timestamped resolution records.
//!
//! Every resolution is published as an [`Attestation`] signed with the
//! oracle's Schnorr key, so anyone can audit the oracle's track record.

use cdk_common::bitcoin::secp256k1::schnorr::Signature;
use cdk_common::bitcoin::secp256k1::{Keypair, Message, XOnlyPublicKey};
use cdk_common::SECP256K1;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::market::{EpochMarket, Outcome};
use crate::Error;

/// Domain tag mixed into every signed message.
pub const ATTESTATION_TAG: &str = "oracular/attestation/v1";

/// A signed statement that a market resolved a particular way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attestation {
    /// Market identifier, e.g. `difficulty-epoch-460`.
    pub market_id: String,
    /// Difficulty epoch.
    pub epoch: u32,
    /// Winning side.
    pub outcome: Outcome,
    /// Height whose difficulty was the baseline.
    pub start_height: u32,
    /// Difficulty at `start_height`.
    pub start_difficulty: f64,
    /// Height whose difficulty decided the market.
    pub resolution_height: u32,
    /// Difficulty at `resolution_height`.
    pub resolution_difficulty: f64,
    /// Unix time (seconds) when the oracle signed.
    pub attested_at: u64,
    /// Oracle public key (x-only, hex).
    pub oracle_pubkey: XOnlyPublicKey,
    /// BIP-340 Schnorr signature over [`Attestation::digest`].
    pub signature: Signature,
}

impl Attestation {
    /// Build and sign an attestation.
    pub fn sign(
        keypair: &Keypair,
        market: &EpochMarket,
        outcome: Outcome,
        start_difficulty: f64,
        resolution_difficulty: f64,
        attested_at: u64,
    ) -> Self {
        let (oracle_pubkey, _) = keypair.x_only_public_key();
        let mut att = Self {
            market_id: market.id(),
            epoch: market.epoch,
            outcome,
            start_height: market.start_height(),
            start_difficulty,
            resolution_height: market.resolution_height(),
            resolution_difficulty,
            attested_at,
            oracle_pubkey,
            // Placeholder, replaced below once the digest is known.
            signature: Signature::from_slice(&[0u8; 64]).expect("64 bytes"),
        };
        let msg = Message::from_digest(att.digest());
        att.signature = SECP256K1.sign_schnorr(&msg, keypair);
        att
    }

    /// Canonical text that gets hashed and signed.
    pub fn canonical_message(&self) -> String {
        format!(
            "{ATTESTATION_TAG}|market={}|epoch={}|outcome={}|start_height={}|start_difficulty={}|resolution_height={}|resolution_difficulty={}|attested_at={}|oracle={}",
            self.market_id,
            self.epoch,
            self.outcome.as_str(),
            self.start_height,
            self.start_difficulty,
            self.resolution_height,
            self.resolution_difficulty,
            self.attested_at,
            self.oracle_pubkey,
        )
    }

    /// SHA-256 of [`Attestation::canonical_message`].
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.canonical_message().as_bytes()).into()
    }

    /// Check the signature against the embedded oracle key.
    pub fn verify(&self) -> Result<(), Error> {
        let msg = Message::from_digest(self.digest());
        SECP256K1
            .verify_schnorr(&self.signature, &msg, &self.oracle_pubkey)
            .map_err(|_| Error::BadAttestation)
    }
}
