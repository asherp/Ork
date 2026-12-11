//! Signed, timestamped resolution records.
//!
//! Every resolution is published as an [`Attestation`] signed with the
//! oracle's Schnorr key, so anyone can audit the oracle's track record and
//! recompute the winning bucket from public block headers.

use cdk_common::bitcoin::secp256k1::schnorr::Signature;
use cdk_common::bitcoin::secp256k1::{Keypair, Message, XOnlyPublicKey};
use cdk_common::SECP256K1;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::buckets::{log_change_ppm, BucketScheme};
use crate::market::{Market, Span};
use crate::Error;

/// Domain tag mixed into every signed message.
pub const ATTESTATION_TAG: &str = "oracular/attestation/v2";

/// A signed statement of how a market resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    /// Epochs covered.
    pub span: Span,
    /// Bucket edges in log basis points.
    pub buckets: BucketScheme,
    /// Height whose difficulty is the baseline.
    pub start_height: u32,
    /// `nBits` at `start_height` (exactly determines D(start)).
    pub start_bits: u32,
    /// Height whose difficulty settles the market.
    pub end_height: u32,
    /// `nBits` at `end_height` (exactly determines D(end)).
    pub end_bits: u32,
    /// `ln(D(end)/D(start))` in parts per million. Informational; the bucket
    /// is decided by exact integer comparison.
    pub log_change_ppm: i64,
    /// Winning bucket index.
    pub bucket: usize,
    /// Unix time (seconds) when the oracle signed.
    pub attested_at: u64,
    /// Oracle public key (x-only).
    pub oracle_pubkey: XOnlyPublicKey,
    /// BIP-340 Schnorr signature over [`Attestation::digest`].
    pub signature: Signature,
}

impl Attestation {
    /// Settle `market` from the two `nBits` values and sign the result.
    pub fn sign(
        keypair: &Keypair,
        market: &Market,
        start_bits: u32,
        end_bits: u32,
        attested_at: u64,
    ) -> Result<Self, Error> {
        let (oracle_pubkey, _) = keypair.x_only_public_key();
        let mut att = Self {
            span: market.span,
            buckets: market.buckets.clone(),
            start_height: market.span.start_height(),
            start_bits,
            end_height: market.span.end_height(),
            end_bits,
            log_change_ppm: log_change_ppm(start_bits, end_bits)?,
            bucket: market.buckets.bucket(start_bits, end_bits)?,
            attested_at,
            oracle_pubkey,
            // Placeholder, replaced below once the digest is known.
            signature: Signature::from_slice(&[0u8; 64]).expect("64 bytes"),
        };
        let msg = Message::from_digest(att.digest());
        att.signature = SECP256K1.sign_schnorr(&msg, keypair);
        Ok(att)
    }

    /// Canonical text that gets hashed and signed.
    pub fn canonical_message(&self) -> String {
        let edges: Vec<String> = self
            .buckets
            .edges()
            .iter()
            .map(|e| e.bps().to_string())
            .collect();
        format!(
            "{ATTESTATION_TAG}|span={}..={}|edges_bps={}|start_height={}|start_bits={:08x}|end_height={}|end_bits={:08x}|log_change_ppm={}|bucket={}|attested_at={}|oracle={}",
            self.span.start_epoch,
            self.span.end_epoch,
            edges.join(","),
            self.start_height,
            self.start_bits,
            self.end_height,
            self.end_bits,
            self.log_change_ppm,
            self.bucket,
            self.attested_at,
            self.oracle_pubkey,
        )
    }

    /// SHA-256 of [`Attestation::canonical_message`].
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.canonical_message().as_bytes()).into()
    }

    /// Check the signature, and that the bucket follows from the signed data.
    pub fn verify(&self) -> Result<(), Error> {
        let msg = Message::from_digest(self.digest());
        SECP256K1
            .verify_schnorr(&self.signature, &msg, &self.oracle_pubkey)
            .map_err(|_| Error::BadAttestation)?;
        if self.buckets.bucket(self.start_bits, self.end_bits)? != self.bucket {
            return Err(Error::BadAttestation);
        }
        Ok(())
    }
}
