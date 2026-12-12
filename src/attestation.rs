//! Signed, timestamped resolution records.
//!
//! Every resolution is published as an [`Attestation`] signed with the
//! oracle's Schnorr key. It carries the event's terms, the evidence and the
//! winning outcome, so anyone can audit the oracle's track record and, for
//! events that settle from public data, recompute the outcome themselves.
//!
//! Attestations are plain data (serde-serializable) with no assumption about
//! how they are published.

use cdk_common::bitcoin::secp256k1::schnorr::Signature;
use cdk_common::bitcoin::secp256k1::{Keypair, Message, XOnlyPublicKey};
use cdk_common::SECP256K1;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::event::Event;
use crate::Error;

/// Domain tag mixed into every signed message.
pub const ATTESTATION_TAG: &str = "ork/attestation/v3";

/// A signed statement of how an event resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Attestation<E: Event> {
    /// The event, including its outcome rule.
    pub event: E,
    /// Data the outcome was decided from.
    pub evidence: E::Evidence,
    /// Winning outcome index.
    pub outcome: usize,
    /// Unix time (seconds) when the oracle signed.
    pub attested_at: u64,
    /// Oracle public key (x-only).
    pub oracle_pubkey: XOnlyPublicKey,
    /// BIP-340 Schnorr signature over [`Attestation::digest`].
    pub signature: Signature,
}

impl<E: Event> Attestation<E> {
    /// Settle `event` from `evidence` and sign the result.
    pub fn sign(
        keypair: &Keypair,
        event: &E,
        evidence: E::Evidence,
        attested_at: u64,
    ) -> Result<Self, Error> {
        let (oracle_pubkey, _) = keypair.x_only_public_key();
        let outcome = event.settle(&evidence)?;
        let mut att = Self {
            event: event.clone(),
            evidence,
            outcome,
            attested_at,
            oracle_pubkey,
            // Placeholder, replaced below once the digest is known.
            signature: Signature::from_slice(&[0u8; 64]).expect("64 bytes"),
        };
        let msg = Message::from_digest(att.digest());
        att.signature = SECP256K1.sign_schnorr(&msg, keypair);
        Ok(att)
    }

    /// Canonical text that gets hashed and signed:
    ///
    /// `ork/attestation/v3|event=<id>|terms=<terms>|outcomes=<n>|evidence=<evidence>|outcome=<i>|attested_at=<unix>|oracle=<xonly hex>`
    pub fn canonical_message(&self) -> String {
        format!(
            "{ATTESTATION_TAG}|event={}|terms={}|outcomes={}|evidence={}|outcome={}|attested_at={}|oracle={}",
            self.event.id(),
            self.event.terms(),
            self.event.outcomes(),
            E::canonical_evidence(&self.evidence),
            self.outcome,
            self.attested_at,
            self.oracle_pubkey,
        )
    }

    /// SHA-256 of [`Attestation::canonical_message`].
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.canonical_message().as_bytes()).into()
    }

    /// Check the signature, and that the outcome follows from the evidence
    /// under the event's rule.
    pub fn verify(&self) -> Result<(), Error> {
        let msg = Message::from_digest(self.digest());
        SECP256K1
            .verify_schnorr(&self.signature, &msg, &self.oracle_pubkey)
            .map_err(|_| Error::BadAttestation)?;
        if self.event.settle(&self.evidence)? != self.outcome {
            return Err(Error::BadAttestation);
        }
        Ok(())
    }
}
