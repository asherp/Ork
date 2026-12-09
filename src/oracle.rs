//! The oracle-mint: CDK keysets and storage plus split / merge / resolve / redeem.
//!
//! Collateral is ordinary `sat` ecash. Each market side has its own keyset
//! (custom unit, see [`EpochMarket::unit`]), so claims are standard Cashu
//! proofs that wallets can hold and transfer.
//!
//! This uses CDK's building blocks directly (`cdk-signatory` for keys and
//! blind signatures, `cdk-common` types, `cdk-sqlite` storage) rather than
//! the full `cdk::Mint`, because `cdk`'s `mint` feature forces a gRPC build
//! step that needs `protoc`. Keeping to these crates means a plain
//! `cargo build` works.

use std::collections::{HashMap, HashSet};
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
use crate::difficulty::DifficultySource;
use crate::market::{EpochMarket, Outcome};
use crate::Error;

/// Configuration for an [`OracleMint`].
#[derive(Debug, Clone)]
pub struct OracleConfig {
    /// Markets offered. Keysets are created at startup, so the set is fixed
    /// for the life of the process in this scaffold.
    pub markets: Vec<EpochMarket>,
    /// Redemption fee on winning claims, in parts per thousand (10 = 1%).
    /// Rounded up to the next whole unit.
    pub redemption_fee_ppk: u64,
}

#[derive(Debug, Clone)]
struct MarketState {
    market: EpochMarket,
    resolution: Option<Attestation>,
}

/// A Cashu mint that issues YES/NO (UP/DOWN) claims on difficulty epochs.
pub struct OracleMint {
    db: Arc<MintSqliteDatabase>,
    signatory: DbSignatory,
    keysets: HashMap<Id, SignatoryKeySet>,
    active: HashMap<CurrencyUnit, Id>,
    oracle_key: Keypair,
    fee_ppk: u64,
    markets: HashMap<u32, MarketState>,
}

impl OracleMint {
    /// Build an oracle-mint backed by an in-memory database.
    ///
    /// `seed` derives the mint's keysets; `oracle_key` signs attestations.
    /// Swap `memory::empty()` for `MintSqliteDatabase::new(path)` to persist.
    pub async fn new_in_memory(
        config: OracleConfig,
        seed: &[u8],
        oracle_key: Keypair,
    ) -> Result<Self, Error> {
        let db = Arc::new(memory::empty().await?);

        // Input fees stay at zero: the oracle's revenue is the redemption fee
        // charged in `redeem`.
        let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
        let mut units = HashMap::new();
        units.insert(CurrencyUnit::Sat, (0, amounts.clone()));
        for market in &config.markets {
            for side in [Outcome::Up, Outcome::Down] {
                units.insert(market.unit(side), (0, amounts.clone()));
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

        let markets = config
            .markets
            .into_iter()
            .map(|m| {
                (
                    m.epoch,
                    MarketState {
                        market: m,
                        resolution: None,
                    },
                )
            })
            .collect();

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
    pub fn resolution(&self, epoch: u32) -> Option<&Attestation> {
        self.markets.get(&epoch).and_then(|s| s.resolution.as_ref())
    }

    /// Fee charged when redeeming `amount` winning units.
    pub fn redemption_fee(&self, amount: u64) -> u64 {
        (amount * self.fee_ppk).div_ceil(1000)
    }

    /// Deposit `sat` collateral and receive equal UP and DOWN claims.
    ///
    /// `inputs` total N sat; `up_outputs` and `down_outputs` must each total N
    /// in the market's UP and DOWN units.
    pub async fn split(
        &self,
        epoch: u32,
        inputs: Proofs,
        up_outputs: Vec<BlindedMessage>,
        down_outputs: Vec<BlindedMessage>,
    ) -> Result<(Vec<BlindSignature>, Vec<BlindSignature>), Error> {
        let state = self.open_market(epoch)?;
        let amount = self.verify_inputs(&inputs, &CurrencyUnit::Sat).await?;
        self.expect_outputs(&up_outputs, &state.market.unit(Outcome::Up), amount)?;
        self.expect_outputs(&down_outputs, &state.market.unit(Outcome::Down), amount)?;
        unique_outputs(up_outputs.iter().chain(&down_outputs))?;

        self.spend(inputs).await?;
        let up = self.signatory.blind_sign(up_outputs).await?;
        let down = self.signatory.blind_sign(down_outputs).await?;
        Ok((up, down))
    }

    /// Before resolution, return N UP + N DOWN claims for N sat.
    pub async fn merge(
        &self,
        epoch: u32,
        up_inputs: Proofs,
        down_inputs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let state = self.open_market(epoch)?;
        let up = self
            .verify_inputs(&up_inputs, &state.market.unit(Outcome::Up))
            .await?;
        let down = self
            .verify_inputs(&down_inputs, &state.market.unit(Outcome::Down))
            .await?;
        if up != down {
            return Err(Error::Unbalanced {
                expected: up,
                got: down,
            });
        }
        self.expect_outputs(&outputs, &CurrencyUnit::Sat, up)?;

        let mut all = up_inputs;
        all.extend(down_inputs);
        self.spend(all).await?;
        Ok(self.signatory.blind_sign(outputs).await?)
    }

    /// Resolve a market from on-chain data and sign an attestation.
    pub async fn resolve<S: DifficultySource>(
        &mut self,
        epoch: u32,
        source: &S,
    ) -> Result<Attestation, Error> {
        let market = self.open_market(epoch)?.market;
        let start = source.difficulty_at(market.start_height()).await?;
        let next = source.difficulty_at(market.resolution_height()).await?;
        let outcome = market.outcome(start, next);

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let att = Attestation::sign(&self.oracle_key, &market, outcome, start, next, now);

        // TODO: persist attestations and publish them (e.g. Nostr, a static
        // feed, or a mint-info extension) so the track record is auditable.
        if let Some(s) = self.markets.get_mut(&epoch) {
            s.resolution = Some(att.clone());
        }
        Ok(att)
    }

    /// After resolution, exchange winning claims for `sat`, minus the fee.
    pub async fn redeem(
        &self,
        epoch: u32,
        inputs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let state = self
            .markets
            .get(&epoch)
            .ok_or(Error::UnknownMarket(epoch))?;
        let att = state.resolution.as_ref().ok_or(Error::NotResolved(epoch))?;
        let amount = self
            .verify_inputs(&inputs, &state.market.unit(att.outcome))
            .await?;
        let payout = amount - self.redemption_fee(amount);
        self.expect_outputs(&outputs, &CurrencyUnit::Sat, payout)?;

        self.spend(inputs).await?;
        Ok(self.signatory.blind_sign(outputs).await?)
    }

    fn open_market(&self, epoch: u32) -> Result<&MarketState, Error> {
        let state = self
            .markets
            .get(&epoch)
            .ok_or(Error::UnknownMarket(epoch))?;
        if state.resolution.is_some() {
            return Err(Error::AlreadyResolved(epoch));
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

fn unique_outputs<'a>(outputs: impl IntoIterator<Item = &'a BlindedMessage>) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for o in outputs {
        if !seen.insert(o.blinded_secret) {
            return Err(Error::Duplicate);
        }
    }
    Ok(())
}
