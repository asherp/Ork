//! The oracle-mint: CDK keysets and storage plus split / merge / resolve / redeem.
//!
//! Collateral is ordinary `sat` ecash. Depositing N sat into a market mints a
//! complete set: N claims of every bucket. Each bucket has its own keyset
//! (custom unit, see [`Market::unit`]), so claims are standard Cashu proofs
//! that wallets can hold and transfer. A complete set merges back into N sat
//! before resolution; after it, only the winning bucket redeems.
//!
//! This uses CDK's building blocks directly (`cdk-signatory` for keys and
//! blind signatures, `cdk-common` types, `cdk-sqlite` storage) rather than
//! the full `cdk::Mint`, because `cdk`'s `mint` feature forces a gRPC build
//! step that needs `protoc`. Keeping to these crates means a plain
//! `cargo build` works.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cdk_common::bitcoin::secp256k1::{Keypair, XOnlyPublicKey};
use cdk_common::mint::Operation;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, Keys, Proofs, ProofsMethods, State,
};
use cdk_common::state::check_state_transition;
use cdk_common::Amount;
use cdk_signatory::db_signatory::DbSignatory;
use cdk_signatory::signatory::{RotateKeyArguments, Signatory, SignatoryKeySet};
use cdk_sqlite::mint::memory;
use cdk_sqlite::MintSqliteDatabase;

use crate::attestation::Attestation;
use crate::buckets::BucketScheme;
use crate::difficulty::DifficultySource;
use crate::market::{Market, Span};
use crate::Error;

/// Configuration for an [`OracleMint`].
#[derive(Debug, Clone)]
pub struct OracleConfig {
    /// Markets offered. Keysets are created at startup, so the set is fixed
    /// for the life of the process in this scaffold.
    pub spans: Vec<Span>,
    /// Bucket edges used by every market, set once.
    pub buckets: BucketScheme,
    /// Optional wider (or narrower) edges by span length in epochs, since a
    /// longer span tends to move further. Falls back to `buckets`.
    pub buckets_by_len: BTreeMap<u32, BucketScheme>,
    /// Redemption fee on winning claims, in parts per thousand (10 = 1%).
    /// Rounded up to the next whole unit.
    pub redemption_fee_ppk: u64,
}

impl OracleConfig {
    /// Bucket scheme for a span.
    pub fn scheme_for(&self, span: &Span) -> &BucketScheme {
        self.buckets_by_len
            .get(&span.len())
            .unwrap_or(&self.buckets)
    }
}

#[derive(Debug, Clone)]
struct MarketState {
    market: Market,
    resolution: Option<Attestation>,
}

/// A Cashu mint that issues bucketed claims on difficulty-epoch spans.
pub struct OracleMint {
    db: Arc<MintSqliteDatabase>,
    signatory: DbSignatory,
    keysets: HashMap<Id, SignatoryKeySet>,
    active: HashMap<CurrencyUnit, Id>,
    oracle_key: Keypair,
    fee_ppk: u64,
    markets: BTreeMap<Span, MarketState>,
}

impl OracleMint {
    /// Build an oracle-mint backed by an in-memory database.
    ///
    /// `seed` derives the mint's keysets (one per (span, bucket), plus `sat`);
    /// `oracle_key` signs attestations. Swap `memory::empty()` for
    /// `MintSqliteDatabase::new(path)` to persist.
    pub async fn new_in_memory(
        config: OracleConfig,
        seed: &[u8],
        oracle_key: Keypair,
    ) -> Result<Self, Error> {
        let db = Arc::new(memory::empty().await?);

        let markets: BTreeMap<Span, MarketState> = config
            .spans
            .iter()
            .map(|span| {
                (
                    *span,
                    MarketState {
                        market: Market::new(*span, config.scheme_for(span).clone()),
                        resolution: None,
                    },
                )
            })
            .collect();

        // Input fees stay at zero: the oracle's revenue is the redemption fee
        // charged in `redeem`.
        let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
        let mut units = HashMap::new();
        units.insert(CurrencyUnit::Sat, (0, amounts.clone()));
        for state in markets.values() {
            for unit in state.market.units() {
                units.insert(unit, (0, amounts.clone()));
            }
        }

        // TODO: a payment backend for `sat` deposits and withdrawals over
        // Lightning, and the standard NUT HTTP API (keys, swap, checkstate).
        let signatory = DbSignatory::new(db.clone(), seed, units.clone(), HashMap::new()).await?;

        // Create a keyset for every unit that doesn't have an active one yet
        // (all of them on a fresh database).
        let existing: HashSet<CurrencyUnit> = signatory
            .keysets()
            .await?
            .keysets
            .into_iter()
            .filter(|ks| ks.active)
            .map(|ks| ks.unit)
            .collect();
        for (unit, (input_fee_ppk, amounts)) in units {
            if !existing.contains(&unit) {
                signatory
                    .rotate_keyset(RotateKeyArguments {
                        unit,
                        amounts,
                        input_fee_ppk,
                        keyset_id_type: KeySetVersion::Version01,
                        final_expiry: None,
                    })
                    .await?;
            }
        }

        let mut keysets = HashMap::new();
        let mut active = HashMap::new();
        for ks in signatory.keysets().await?.keysets {
            if ks.active {
                active.insert(ks.unit.clone(), ks.id);
            }
            keysets.insert(ks.id, ks);
        }

        Ok(Self {
            db,
            signatory,
            keysets,
            active,
            oracle_key,
            fee_ppk: config.redemption_fee_ppk,
            markets,
        })
    }

    /// The market on `span`, if offered.
    pub fn market(&self, span: &Span) -> Option<&Market> {
        self.markets.get(span).map(|s| &s.market)
    }

    /// Active keyset id and public keys for `unit`.
    pub fn active_keyset(&self, unit: &CurrencyUnit) -> Option<(Id, &Keys)> {
        let id = self.active.get(unit)?;
        self.keysets.get(id).map(|ks| (*id, &ks.keys))
    }

    /// Public keys of any keyset this mint knows.
    pub fn keys(&self, id: &Id) -> Option<&Keys> {
        self.keysets.get(id).map(|ks| &ks.keys)
    }

    /// Issue `sat` ecash for already-received collateral.
    ///
    /// Stand-in for a Lightning deposit flow: only call this after payment
    /// has been verified.
    pub async fn issue_collateral(
        &self,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let sum = self.check_outputs(&outputs, &CurrencyUnit::Sat)?;
        if sum == 0 {
            return Err(Error::Empty);
        }
        Ok(self.signatory.blind_sign(outputs).await?)
    }

    /// The oracle's attestation public key (x-only).
    pub fn oracle_pubkey(&self) -> XOnlyPublicKey {
        self.oracle_key.x_only_public_key().0
    }

    /// Resolution of a market, if it has resolved.
    pub fn resolution(&self, span: &Span) -> Option<&Attestation> {
        self.markets.get(span).and_then(|s| s.resolution.as_ref())
    }

    /// Fee charged when redeeming `amount` winning units.
    pub fn redemption_fee(&self, amount: u64) -> u64 {
        (amount * self.fee_ppk).div_ceil(1000)
    }

    /// Deposit N `sat` and receive a complete set: N claims of every bucket.
    ///
    /// `outputs[i]` are blinded messages in bucket `i`'s unit totalling N.
    /// Returns the signatures in the same shape.
    pub async fn split(
        &self,
        span: &Span,
        inputs: Proofs,
        outputs: Vec<Vec<BlindedMessage>>,
    ) -> Result<Vec<Vec<BlindSignature>>, Error> {
        let market = &self.open_market(span)?.market;
        check_set_size(market, outputs.len())?;
        let amount = self.verify_inputs(&inputs, &CurrencyUnit::Sat).await?;
        for (i, outs) in outputs.iter().enumerate() {
            self.expect_outputs(outs, &market.unit(i), amount)?;
        }
        unique_outputs(outputs.iter().flatten())?;

        self.spend(inputs).await?;
        let lens: Vec<usize> = outputs.iter().map(Vec::len).collect();
        let mut sigs = self
            .signatory
            .blind_sign(outputs.into_iter().flatten().collect())
            .await?
            .into_iter();
        Ok(lens
            .into_iter()
            .map(|n| sigs.by_ref().take(n).collect())
            .collect())
    }

    /// Before resolution, return a complete set (N of every bucket) for N sat.
    ///
    /// `inputs[i]` are proofs in bucket `i`'s unit; all must total N.
    pub async fn merge(
        &self,
        span: &Span,
        inputs: Vec<Proofs>,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let market = &self.open_market(span)?.market;
        check_set_size(market, inputs.len())?;
        let mut amount = None;
        for (i, proofs) in inputs.iter().enumerate() {
            let got = self.verify_inputs(proofs, &market.unit(i)).await?;
            match amount {
                None => amount = Some(got),
                Some(expected) if expected != got => {
                    return Err(Error::Unbalanced { expected, got })
                }
                _ => {}
            }
        }
        let amount = amount.ok_or(Error::Empty)?;
        self.expect_outputs(&outputs, &CurrencyUnit::Sat, amount)?;

        self.spend(inputs.into_iter().flatten().collect()).await?;
        Ok(self.signatory.blind_sign(outputs).await?)
    }

    /// Resolve a market from on-chain data, sign an attestation, and retire
    /// the market's keysets (no new claims; winners can still redeem).
    pub async fn resolve<S: DifficultySource>(
        &mut self,
        span: &Span,
        source: &S,
    ) -> Result<Attestation, Error> {
        let market = self.open_market(span)?.market.clone();
        let start_bits = source.bits_at(span.start_height()).await?;
        let end_bits = source.bits_at(span.end_height()).await?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let att = Attestation::sign(&self.oracle_key, &market, start_bits, end_bits, now)?;

        // TODO: persist attestations and publish them (e.g. Nostr, a static
        // feed, or a mint-info extension) so the track record is auditable.
        for unit in market.units() {
            if let Some(ks) = self
                .active
                .remove(&unit)
                .and_then(|id| self.keysets.get_mut(&id))
            {
                ks.active = false;
            }
        }
        if let Some(s) = self.markets.get_mut(span) {
            s.resolution = Some(att.clone());
        }
        Ok(att)
    }

    /// After resolution, exchange winning claims for `sat`, minus the fee.
    pub async fn redeem(
        &self,
        span: &Span,
        inputs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let state = self.markets.get(span).ok_or(Error::UnknownMarket(*span))?;
        let att = state.resolution.as_ref().ok_or(Error::NotResolved(*span))?;
        let amount = self
            .verify_inputs(&inputs, &state.market.unit(att.bucket))
            .await?;
        let payout = amount - self.redemption_fee(amount);
        self.expect_outputs(&outputs, &CurrencyUnit::Sat, payout)?;

        self.spend(inputs).await?;
        Ok(self.signatory.blind_sign(outputs).await?)
    }

    fn open_market(&self, span: &Span) -> Result<&MarketState, Error> {
        let state = self.markets.get(span).ok_or(Error::UnknownMarket(*span))?;
        if state.resolution.is_some() {
            return Err(Error::AlreadyResolved(*span));
        }
        Ok(state)
    }

    /// Check keysets, uniqueness and signatures of `inputs`; return their total.
    async fn verify_inputs(&self, inputs: &Proofs, unit: &CurrencyUnit) -> Result<u64, Error> {
        if inputs.is_empty() {
            return Err(Error::Empty);
        }
        let mut seen = HashSet::new();
        let mut total = 0u64;
        for p in inputs {
            let ks = self
                .keysets
                .get(&p.keyset_id)
                .ok_or(Error::BadKeyset(p.keyset_id))?;
            if &ks.unit != unit {
                return Err(Error::WrongUnit {
                    expected: unit.clone(),
                    got: ks.unit.clone(),
                });
            }
            if !seen.insert(p.secret.clone()) {
                return Err(Error::Duplicate);
            }
            total += u64::from(p.amount);
        }
        self.signatory.verify_proofs(inputs.clone()).await?;
        Ok(total)
    }

    /// Check keysets and uniqueness of `outputs`; return their total.
    fn check_outputs(&self, outputs: &[BlindedMessage], unit: &CurrencyUnit) -> Result<u64, Error> {
        let mut total = 0u64;
        for o in outputs {
            let ks = self
                .keysets
                .get(&o.keyset_id)
                .ok_or(Error::BadKeyset(o.keyset_id))?;
            if !ks.active || ks.is_expired() {
                return Err(Error::BadKeyset(o.keyset_id));
            }
            if &ks.unit != unit {
                return Err(Error::WrongUnit {
                    expected: unit.clone(),
                    got: ks.unit.clone(),
                });
            }
            total += u64::from(o.amount);
        }
        unique_outputs(outputs)?;
        Ok(total)
    }

    /// Like [`Self::check_outputs`], and require a non-empty exact total.
    fn expect_outputs(
        &self,
        outputs: &[BlindedMessage],
        unit: &CurrencyUnit,
        expected: u64,
    ) -> Result<(), Error> {
        if outputs.is_empty() {
            return Err(Error::Empty);
        }
        let got = self.check_outputs(outputs, unit)?;
        if got != expected {
            return Err(Error::Unbalanced { expected, got });
        }
        Ok(())
    }

    /// Mark proofs spent in one transaction; fails if any was seen before.
    ///
    /// TODO: no pending state or crash recovery between spending and
    /// signing, and blind signatures aren't stored for NUT-09 restore. Port
    /// these operations onto a saga, as CDK's swap does, before real funds.
    async fn spend(&self, proofs: Proofs) -> Result<(), Error> {
        use cdk_common::database::MintDatabase;

        let total = proofs.total_amount()?;
        let ys = proofs.ys()?;
        let mut tx = self.db.begin_transaction().await?;
        tx.add_proofs(
            proofs,
            None,
            &Operation::new_swap(Amount::ZERO, total, Amount::ZERO),
        )
        .await
        .map_err(|_| Error::AlreadySpent)?;
        let mut acquired = tx.get_proofs(&ys).await?;
        check_state_transition(acquired.state, State::Spent).map_err(|_| Error::AlreadySpent)?;
        tx.update_proofs_state(&mut acquired, State::Spent)
            .await
            .map_err(|_| Error::AlreadySpent)?;
        tx.commit().await?;
        Ok(())
    }
}

fn check_set_size(market: &Market, got: usize) -> Result<(), Error> {
    let expected = market.buckets.len();
    if got != expected {
        return Err(Error::WrongSetSize { expected, got });
    }
    Ok(())
}

fn unique_outputs<'a>(outputs: impl IntoIterator<Item = &'a BlindedMessage>) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for o in outputs {
        if !seen.insert(o.blinded_secret) {
            return Err(Error::Duplicate);
        }
    }
    Ok(())
}
