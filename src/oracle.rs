//! The oracle-mint: a CDK [`Mint`] plus split / merge / resolve / redeem.
//!
//! Collateral is ordinary `sat` ecash. Each market side has its own keyset
//! (custom unit, see [`EpochMarket::unit`]), so claims are standard Cashu
//! proofs that wallets can hold and transfer. Standard NUT operations (swap,
//! check state, restore) work on claim units unchanged; the operations here
//! are the ones that cross units.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cdk::mint::{Mint, MintBuilder, UnitConfig};
use cdk::nuts::{BlindSignature, BlindedMessage, CurrencyUnit, Proofs, ProofsMethods, State};
use cdk::secp256k1::Keypair;
use cdk::Amount;
use cdk_common::mint::Operation;
use cdk_sqlite::mint::memory;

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
    /// Public name of the mint.
    pub name: String,
}

#[derive(Debug, Clone)]
struct MarketState {
    market: EpochMarket,
    resolution: Option<Attestation>,
}

/// A Cashu mint that issues YES/NO (UP/DOWN) claims on difficulty epochs.
pub struct OracleMint {
    mint: Mint,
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
        let mut builder = MintBuilder::new(db.clone()).with_name(config.name);

        // Mint-level input fees stay at zero: the oracle's revenue is the
        // redemption fee charged in `redeem`.
        let unit_config = || UnitConfig {
            amounts: (0..32).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
        };
        builder.configure_unit(CurrencyUnit::Sat, unit_config())?;
        for market in &config.markets {
            for side in [Outcome::Up, Outcome::Down] {
                builder.configure_unit(market.unit(side), unit_config())?;
            }
        }

        // TODO: register a payment processor (e.g. cdk-ldk-node or a CLN/LND
        // backend) for `sat` so users can deposit and withdraw over Lightning.
        let mint = builder.build_with_seed(db, seed).await?;
        mint.start().await?;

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
            mint,
            oracle_key,
            fee_ppk: config.redemption_fee_ppk,
            markets,
        })
    }

    /// The underlying CDK mint, for serving the standard Cashu API.
    pub fn mint(&self) -> &Mint {
        &self.mint
    }

    /// The oracle's attestation public key (x-only).
    pub fn oracle_pubkey(&self) -> cdk::secp256k1::XOnlyPublicKey {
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
        self.verify_outputs(&up_outputs, &state.market.unit(Outcome::Up), amount)?;
        self.verify_outputs(&down_outputs, &state.market.unit(Outcome::Down), amount)?;

        self.spend(inputs).await?;
        let up = self.mint.blind_sign(up_outputs).await?;
        let down = self.mint.blind_sign(down_outputs).await?;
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
        self.verify_outputs(&outputs, &CurrencyUnit::Sat, up)?;

        let mut all = up_inputs;
        all.extend(down_inputs);
        self.spend(all).await?;
        Ok(self.mint.blind_sign(outputs).await?)
    }

    /// Resolve a market from on-chain data and sign an attestation.
    pub async fn resolve<S: DifficultySource>(
        &mut self,
        epoch: u32,
        source: &S,
    ) -> Result<Attestation, Error> {
        let state = self.open_market(epoch)?;
        let market = state.market;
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
        self.verify_outputs(&outputs, &CurrencyUnit::Sat, payout)?;

        self.spend(inputs).await?;
        Ok(self.mint.blind_sign(outputs).await?)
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

    /// Check signatures and unit of `inputs`; return their total.
    async fn verify_inputs(&self, inputs: &Proofs, unit: &CurrencyUnit) -> Result<u64, Error> {
        if inputs.is_empty() {
            return Err(Error::Empty);
        }
        let v = self.mint.verify_inputs(inputs).await?;
        if v.amount.unit() != unit {
            return Err(Error::WrongUnit {
                expected: unit.clone(),
                got: v.amount.unit().clone(),
            });
        }
        Ok(v.amount.value())
    }

    /// Check unit and total of `outputs`.
    fn verify_outputs(
        &self,
        outputs: &[BlindedMessage],
        unit: &CurrencyUnit,
        expected: u64,
    ) -> Result<(), Error> {
        if outputs.is_empty() {
            return Err(Error::Empty);
        }
        let v = self.mint.verify_outputs(outputs)?;
        if v.amount.unit() != unit {
            return Err(Error::WrongUnit {
                expected: unit.clone(),
                got: v.amount.unit().clone(),
            });
        }
        if v.amount.value() != expected {
            return Err(Error::Unbalanced {
                expected,
                got: v.amount.value(),
            });
        }
        Ok(())
    }

    /// Mark proofs spent in one transaction; fails if any was seen before.
    ///
    /// TODO: this skips CDK's swap saga (pending state, recovery after a crash
    /// between spending and signing) and does not store blind signatures for
    /// NUT-09 restore. Port these operations onto a saga before real funds.
    async fn spend(&self, proofs: Proofs) -> Result<(), Error> {
        let total = proofs.total_amount()?;
        let ys = proofs.ys()?;
        let db = self.mint.localstore();
        let mut tx = db.begin_transaction().await?;
        tx.add_proofs(
            proofs,
            None,
            &Operation::new_swap(Amount::ZERO, total, Amount::ZERO),
        )
        .await
        .map_err(|_| Error::AlreadySpent)?;
        let mut acquired = tx.get_proofs(&ys).await?;
        Mint::update_proofs_state(&mut tx, &mut acquired, State::Spent).await?;
        tx.commit().await?;
        Ok(())
    }
}
