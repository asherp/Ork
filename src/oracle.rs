//! The oracle-mint: CDK keysets and storage plus split / merge / resolve / redeem.
//!
//! The mint is generic over the kind of [`Event`] it runs markets on.
//! Collateral is ordinary `sat` ecash. Depositing N sat into a market mints a
//! complete set: N claims of every outcome. Each outcome has its own keyset
//! (custom unit, see [`Event::unit`]), so claims are standard Cashu proofs
//! that wallets can hold and transfer. A complete set merges back into N sat
//! before resolution; after it, only the winning outcome redeems.
//!
//! Collateral can instead be another mint's ecash, held in a
//! [`crate::Pool`]: see [`OracleMint::split_into`], [`OracleMint::merge_from`]
//! and [`OracleMint::redeem_from`], which relay payouts through the
//! collateral mint so deposits can't be linked to payouts.
//!
//! The mint has no network code of its own. Requests, evidence and
//! attestations can be carried over any transport.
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
    BlindSignature, BlindedMessage, CurrencyUnit, Id, KeySet, KeySetInfo, Keys, ProofState, Proofs,
    ProofsMethods, PublicKey, State,
};
use cdk_common::state::check_state_transition;
use cdk_common::Amount;
use cdk_signatory::db_signatory::DbSignatory;
use cdk_signatory::signatory::{RotateKeyArguments, Signatory, SignatoryKeySet};
use cdk_sqlite::mint::memory;
use cdk_sqlite::MintSqliteDatabase;

use crate::attestation::Attestation;
use crate::collateral::{CollateralMint, PayoutQuote, Pool};
use crate::event::{check_id, Event, Feed};
use crate::Error;

/// Configuration for an [`OracleMint`].
#[derive(Debug, Clone)]
pub struct OracleConfig<E> {
    /// Markets offered, one per event. Keysets are created at startup, so
    /// the set is fixed for the life of the process in this scaffold.
    pub events: Vec<E>,
    /// Redemption fee on winning claims, in parts per thousand (10 = 1%).
    /// Rounded up to the next whole unit.
    pub redemption_fee_ppk: u64,
}

#[derive(Debug, Clone)]
struct MarketState<E: Event> {
    event: E,
    resolution: Option<Attestation<E>>,
}

/// A Cashu mint that issues complete sets of outcome claims on events of
/// type `E` and redeems the winners once it has signed a resolution.
pub struct OracleMint<E: Event> {
    db: Arc<MintSqliteDatabase>,
    signatory: DbSignatory,
    keysets: HashMap<Id, SignatoryKeySet>,
    active: HashMap<CurrencyUnit, Id>,
    oracle_key: Keypair,
    mint_key: Keypair,
    fee_ppk: u64,
    markets: BTreeMap<String, MarketState<E>>,
}

impl<E: Event> OracleMint<E> {
    /// Build an oracle-mint backed by an in-memory database.
    ///
    /// `seed` derives the mint's keysets (one per (event, outcome), plus `sat`);
    /// `oracle_key` signs attestations. See [`Self::open`] to persist.
    pub async fn new_in_memory(
        config: OracleConfig<E>,
        seed: &[u8],
        oracle_key: Keypair,
    ) -> Result<Self, Error> {
        let db = Arc::new(memory::empty().await?);
        Self::with_db(config, db, seed, oracle_key).await
    }

    /// Build an oracle-mint whose keysets and spent proofs live in the
    /// SQLite file at `path` (created if missing), so it survives restarts.
    ///
    /// Resolutions are not stored here: keep each [`Attestation`] (it is
    /// public anyway) and hand it back with [`Self::restore_resolution`]
    /// after reopening, before serving requests.
    pub async fn open(
        config: OracleConfig<E>,
        path: &std::path::Path,
        seed: &[u8],
        oracle_key: Keypair,
    ) -> Result<Self, Error> {
        let path = path
            .to_str()
            .ok_or_else(|| Error::BadRequest(format!("database path {path:?} is not UTF-8")))?;
        let db = Arc::new(MintSqliteDatabase::new(path).await?);
        Self::with_db(config, db, seed, oracle_key).await
    }

    async fn with_db(
        config: OracleConfig<E>,
        db: Arc<MintSqliteDatabase>,
        seed: &[u8],
        oracle_key: Keypair,
    ) -> Result<Self, Error> {
        let mut markets = BTreeMap::new();
        for event in config.events {
            let id = event.id();
            check_event(&event)?;
            if markets.contains_key(&id) {
                return Err(Error::BadEvent(format!("duplicate event id {id}")));
            }
            markets.insert(
                id,
                MarketState {
                    event,
                    resolution: None,
                },
            );
        }

        // Input fees stay at zero: the oracle's revenue is the redemption fee
        // charged in `redeem`.
        let mut units = HashMap::new();
        units.insert(CurrencyUnit::Sat, (0, keyset_amounts()));
        for state in markets.values() {
            for unit in state.event.units() {
                units.insert(unit, (0, keyset_amounts()));
            }
        }

        // TODO: a payment backend for `sat` deposits and withdrawals over
        // Lightning, and the standard NUT HTTP API (keys, swap, checkstate).
        let signatory = DbSignatory::new(db.clone(), seed, units.clone(), HashMap::new()).await?;

        let mut mint = Self {
            db,
            signatory,
            keysets: HashMap::new(),
            active: HashMap::new(),
            oracle_key,
            mint_key: mint_key(seed)?,
            fee_ppk: config.redemption_fee_ppk,
            markets,
        };
        // Every keyset in the database is loaded, active ones as active:
        // after a restart that includes markets that had resolved, until
        // `restore_resolution` retires them again.
        for ks in mint.signatory.keysets().await?.keysets {
            if ks.active {
                mint.active.insert(ks.unit.clone(), ks.id);
            }
            mint.keysets.insert(ks.id, ks);
        }
        mint.ensure_keysets(units.into_keys()).await?;
        Ok(mint)
    }

    /// Create a keyset for each of `units` that has none yet.
    async fn ensure_keysets(
        &mut self,
        units: impl IntoIterator<Item = CurrencyUnit>,
    ) -> Result<(), Error> {
        let mut created = false;
        for unit in units {
            if self.keysets.values().any(|ks| ks.unit == unit) {
                continue;
            }
            self.signatory
                .rotate_keyset(RotateKeyArguments {
                    unit,
                    amounts: keyset_amounts(),
                    input_fee_ppk: 0,
                    keyset_id_type: KeySetVersion::Version01,
                    final_expiry: None,
                })
                .await?;
            created = true;
        }
        if created {
            for ks in self.signatory.keysets().await?.keysets {
                if !self.keysets.contains_key(&ks.id) {
                    if ks.active {
                        self.active.insert(ks.unit.clone(), ks.id);
                    }
                    self.keysets.insert(ks.id, ks);
                }
            }
        }
        Ok(())
    }

    /// Offer a new market while running, e.g. the next epoch as the chain
    /// moves on. Creates its outcome keysets. Adding a market that is
    /// already offered with the same terms does nothing.
    pub async fn add_event(&mut self, event: E) -> Result<(), Error> {
        let id = event.id();
        if let Some(existing) = self.markets.get(&id) {
            if existing.event.terms() == event.terms() {
                return Ok(());
            }
            return Err(Error::BadEvent(format!(
                "{id} is already offered with other terms"
            )));
        }
        check_event(&event)?;
        self.ensure_keysets(event.units()).await?;
        self.markets.insert(
            id,
            MarketState {
                event,
                resolution: None,
            },
        );
        Ok(())
    }

    /// The event with id `id`, if offered.
    pub fn market(&self, id: &str) -> Option<&E> {
        self.markets.get(id).map(|s| &s.event)
    }

    /// All offered events, by id.
    pub fn markets(&self) -> impl Iterator<Item = &E> {
        self.markets.values().map(|s| &s.event)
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

    /// Full NUT-02 keyset (id, unit, keys, fee, expiry) for publishing,
    /// e.g. as a Nostr keyset event.
    pub fn keyset(&self, id: &Id) -> Option<cdk_common::nuts::KeySet> {
        self.keysets.get(id).map(Into::into)
    }

    /// Keyset of each outcome of market `id`, in outcome order (retired
    /// ones too, after resolution).
    pub fn outcome_keysets(&self, id: &str) -> Option<Vec<Id>> {
        let event = &self.markets.get(id)?.event;
        event
            .units()
            .iter()
            .map(|unit| {
                self.active.get(unit).copied().or_else(|| {
                    self.keysets
                        .values()
                        .filter(|ks| &ks.unit == unit)
                        .map(|ks| ks.id)
                        .max()
                })
            })
            .collect()
    }

    /// NUT-02 info for every keyset this mint knows, active or not.
    pub fn keyset_infos(&self) -> Vec<KeySetInfo> {
        let mut infos: Vec<KeySetInfo> = self
            .keysets
            .values()
            .map(|ks| cdk_common::mint::MintKeySetInfo::from(ks).into())
            .collect();
        infos.sort_by_key(|k| k.id);
        infos
    }

    /// NUT-01 keys of every active keyset.
    pub fn active_keysets(&self) -> Vec<KeySet> {
        let mut sets: Vec<KeySet> = self
            .active
            .values()
            .filter_map(|id| self.keyset(id))
            .collect();
        sets.sort_by_key(|k| k.id);
        sets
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
        self.spend_and_sign(Proofs::new(), outputs).await
    }

    /// The oracle's attestation public key (x-only).
    pub fn oracle_pubkey(&self) -> XOnlyPublicKey {
        self.oracle_key.x_only_public_key().0
    }

    /// The mint's own public key: the NUT-06 `pubkey` in `v1/info` and the
    /// `d` tag of its NIP-87 announcement. Derived from the keyset seed, so
    /// it is stable for the life of the mint and needs no extra secret. It
    /// is neither the Nostr identity key nor the attestation key, so each
    /// of the three can be handled on its own (docs/NOSTR.md section 3).
    pub fn mint_pubkey(&self) -> PublicKey {
        PublicKey::from(self.mint_key.public_key())
    }

    /// Resolution of a market, if it has resolved.
    pub fn resolution(&self, id: &str) -> Option<&Attestation<E>> {
        self.markets.get(id).and_then(|s| s.resolution.as_ref())
    }

    /// Fee charged when redeeming `amount` winning units.
    pub fn redemption_fee(&self, amount: u64) -> u64 {
        (amount * self.fee_ppk).div_ceil(1000)
    }

    /// Deposit N `sat` and receive a complete set: N claims of every outcome.
    ///
    /// `outputs[i]` are blinded messages in outcome `i`'s unit totalling N.
    /// Returns the signatures in the same shape.
    pub async fn split(
        &self,
        id: &str,
        inputs: Proofs,
        outputs: Vec<Vec<BlindedMessage>>,
    ) -> Result<Vec<Vec<BlindSignature>>, Error> {
        let market = &self.open_market(id)?.event;
        check_set_size(market, outputs.len())?;
        let amount = self.verify_inputs(&inputs, &CurrencyUnit::Sat).await?;
        for (i, outs) in outputs.iter().enumerate() {
            self.expect_outputs(outs, &market.unit(i), amount)?;
        }
        unique_outputs(outputs.iter().flatten())?;

        let lens: Vec<usize> = outputs.iter().map(Vec::len).collect();
        let mut sigs = self
            .spend_and_sign(inputs, outputs.into_iter().flatten().collect())
            .await?
            .into_iter();
        Ok(lens
            .into_iter()
            .map(|n| sigs.by_ref().take(n).collect())
            .collect())
    }

    /// Before resolution, return a complete set (N of every outcome) for N sat.
    ///
    /// `inputs[i]` are proofs in outcome `i`'s unit; all must total N.
    pub async fn merge(
        &self,
        id: &str,
        inputs: Vec<Proofs>,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let market = &self.open_market(id)?.event;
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

        self.spend_and_sign(inputs.into_iter().flatten().collect(), outputs)
            .await
    }

    /// Fetch evidence for a market from `feed`, then [`Self::resolve_with`].
    pub async fn resolve<F: Feed<E>>(
        &mut self,
        id: &str,
        feed: &F,
    ) -> Result<Attestation<E>, Error> {
        let event = self.open_market(id)?.event.clone();
        let evidence = feed.evidence(&event).await?;
        self.resolve_with(id, evidence)
    }

    /// Settle a market from `evidence`, sign an attestation, and retire the
    /// market's keysets (no new claims; winners can still redeem).
    pub fn resolve_with(
        &mut self,
        id: &str,
        evidence: E::Evidence,
    ) -> Result<Attestation<E>, Error> {
        let event = self.open_market(id)?.event.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let att = Attestation::sign(&self.oracle_key, &event, evidence, now)?;
        // Publishing the attestation is the caller's job (any transport), so
        // the track record is auditable. Keep it to restore after a restart.
        self.apply_resolution(id, att.clone());
        Ok(att)
    }

    /// Put back a resolution this oracle signed earlier, after reopening
    /// with [`Self::open`]. The attestation must verify, be signed by this
    /// oracle's key, and match the market's terms. Restoring a resolution
    /// that is already in place does nothing.
    pub fn restore_resolution(&mut self, att: Attestation<E>) -> Result<(), Error> {
        att.verify()?;
        if att.oracle_pubkey != self.oracle_pubkey() {
            return Err(Error::BadAttestation);
        }
        let id = att.event.id();
        let state = self.state(&id)?;
        if state.event.terms() != att.event.terms() {
            return Err(Error::BadEvent(format!(
                "attestation for {id} has other terms than the market"
            )));
        }
        match &state.resolution {
            Some(existing) if existing == &att => Ok(()),
            Some(_) => Err(Error::AlreadyResolved(id)),
            None => {
                self.apply_resolution(&id, att);
                Ok(())
            }
        }
    }

    fn apply_resolution(&mut self, id: &str, att: Attestation<E>) {
        for unit in att.event.units() {
            if let Some(ks) = self
                .active
                .remove(&unit)
                .and_then(|id| self.keysets.get_mut(&id))
            {
                ks.active = false;
            }
        }
        if let Some(s) = self.markets.get_mut(id) {
            s.resolution = Some(att);
        }
    }

    /// After resolution, exchange winning claims for `sat`, minus the fee.
    pub async fn redeem(
        &self,
        id: &str,
        inputs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let state = self.state(id)?;
        let att = state
            .resolution
            .as_ref()
            .ok_or_else(|| Error::NotResolved(id.into()))?;
        let amount = self
            .verify_inputs(&inputs, &state.event.unit(att.outcome))
            .await?;
        let payout = amount - self.redemption_fee(amount);
        self.expect_outputs(&outputs, &CurrencyUnit::Sat, payout)?;

        self.spend_and_sign(inputs, outputs).await
    }

    /// NUT-03 swap within one keyset: proofs in, fresh proofs of the same
    /// keyset out, amounts equal. Outcome claims can change hands this way
    /// but never turn into another outcome or market (DESIGN.md section 4).
    /// Closed once the keyset retires at resolution.
    pub async fn swap(
        &self,
        inputs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let keyset = inputs.first().ok_or(Error::Empty)?.keyset_id;
        if inputs.iter().any(|p| p.keyset_id != keyset)
            || outputs.iter().any(|o| o.keyset_id != keyset)
        {
            return Err(Error::MixedKeysets);
        }
        let unit = self
            .keysets
            .get(&keyset)
            .ok_or(Error::BadKeyset(keyset))?
            .unit
            .clone();
        let amount = self.verify_inputs(&inputs, &unit).await?;
        self.expect_outputs(&outputs, &unit, amount)?;
        self.spend_and_sign(inputs, outputs).await
    }

    /// NUT-07 state of each proof, by its `Y`.
    pub async fn check_state(&self, ys: &[PublicKey]) -> Result<Vec<ProofState>, Error> {
        use cdk_common::database::mint::ProofsDatabase;

        let states = self.db.get_proofs_states(ys).await?;
        Ok(ys
            .iter()
            .zip(states)
            .map(|(y, s)| ProofState::from((*y, s.unwrap_or(State::Unspent))))
            .collect())
    }

    /// NUT-09 restore: the signatures this mint already gave for any of
    /// `outputs`, with the outputs they belong to.
    pub async fn restore(
        &self,
        outputs: Vec<BlindedMessage>,
    ) -> Result<(Vec<BlindedMessage>, Vec<BlindSignature>), Error> {
        use cdk_common::database::mint::SignaturesDatabase;

        let bs: Vec<PublicKey> = outputs.iter().map(|o| o.blinded_secret).collect();
        let found = self.db.get_blind_signatures(&bs).await?;
        Ok(outputs
            .into_iter()
            .zip(found)
            .filter_map(|(o, s)| s.map(|s| (o, s)))
            .unzip())
    }

    /// What merging (before resolution) or redeeming (after) `claims` units
    /// of market `id` would pay through `pool` right now: the collateral
    /// mint's keyset for the user's outputs and the total they must have.
    pub async fn payout_quote<C: CollateralMint>(
        &self,
        pool: &Pool<C>,
        id: &str,
        claims: u64,
    ) -> Result<PayoutQuote, Error> {
        let state = self.state(id)?;
        let owed = match state.resolution {
            Some(_) => claims - self.redemption_fee(claims),
            None => claims,
        };
        pool.quote(owed).await
    }

    /// Deposit another mint's ecash into `pool` and receive a complete set.
    ///
    /// `inputs` are proofs from the pool's collateral mint. The oracle swaps
    /// them at that mint at once (so they can't be spent twice), and the
    /// set is N of every outcome, where N is their total minus the
    /// collateral mint's input fee. `outputs[i]` are the user's blinded
    /// messages in outcome `i`'s unit, each totalling N.
    ///
    /// One pool per oracle-mint for now: every pool's deposits back the
    /// same outcome keysets.
    pub async fn split_into<C: CollateralMint>(
        &self,
        pool: &Pool<C>,
        id: &str,
        inputs: Proofs,
        outputs: Vec<Vec<BlindedMessage>>,
    ) -> Result<Vec<Vec<BlindSignature>>, Error> {
        let market = &self.open_market(id)?.event;
        check_set_size(market, outputs.len())?;
        let total: u64 = inputs.iter().map(|p| u64::from(p.amount)).sum();
        let fee = pool.input_fee(&inputs).await?;
        let amount = total.saturating_sub(fee);
        for (i, outs) in outputs.iter().enumerate() {
            self.expect_outputs(outs, &market.unit(i), amount)?;
        }
        unique_outputs(outputs.iter().flatten())?;

        // TODO: journal between taking the deposit and signing, so a crash
        // here can't keep the collateral without issuing the set.
        let credited = pool.deposit(inputs).await?;
        debug_assert_eq!(credited, amount);
        let lens: Vec<usize> = outputs.iter().map(Vec::len).collect();
        let mut sigs = self
            .spend_and_sign(Proofs::new(), outputs.into_iter().flatten().collect())
            .await?
            .into_iter();
        Ok(lens
            .into_iter()
            .map(|n| sigs.by_ref().take(n).collect())
            .collect())
    }

    /// Before resolution, return a complete set (N of every outcome) and be
    /// paid N collateral, minus the collateral mint's fee, through `pool`.
    ///
    /// `outputs` are the user's blinded messages for the collateral mint's
    /// keyset ([`Pool::quote`] says which keyset and how much). The oracle
    /// relays them to the collateral mint and returns that mint's
    /// signatures, so it never learns the user's secrets.
    pub async fn merge_from<C: CollateralMint>(
        &self,
        pool: &Pool<C>,
        id: &str,
        inputs: Vec<Proofs>,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let market = &self.open_market(id)?.event;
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
        self.relay_payout(
            pool,
            inputs.into_iter().flatten().collect(),
            amount,
            outputs,
        )
        .await
    }

    /// After resolution, exchange winning claims for collateral paid through
    /// `pool`, minus the oracle's redemption fee and the collateral mint's
    /// input fee. Outputs as in [`Self::merge_from`].
    pub async fn redeem_from<C: CollateralMint>(
        &self,
        pool: &Pool<C>,
        id: &str,
        inputs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let state = self.state(id)?;
        let att = state
            .resolution
            .as_ref()
            .ok_or_else(|| Error::NotResolved(id.into()))?;
        let amount = self
            .verify_inputs(&inputs, &state.event.unit(att.outcome))
            .await?;
        let owed = amount - self.redemption_fee(amount);
        self.relay_payout(pool, inputs, owed, outputs).await
    }

    /// Reserve pool proofs and check the user's outputs, burn the claims,
    /// then swap at the collateral mint. If the burn fails nothing moves;
    /// if the swap fails the payout stays pending for [`Pool::retry`].
    async fn relay_payout<C: CollateralMint>(
        &self,
        pool: &Pool<C>,
        claims: Proofs,
        amount: u64,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        let reserved = pool.reserve(amount, outputs).await?;
        if let Err(e) = self.spend(claims).await {
            pool.release(reserved);
            return Err(e);
        }
        pool.pay(reserved).await
    }

    fn state(&self, id: &str) -> Result<&MarketState<E>, Error> {
        self.markets
            .get(id)
            .ok_or_else(|| Error::UnknownMarket(id.into()))
    }

    fn open_market(&self, id: &str) -> Result<&MarketState<E>, Error> {
        let state = self.state(id)?;
        if state.resolution.is_some() {
            return Err(Error::AlreadyResolved(id.into()));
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

    /// Sign `outputs`, then in one database transaction mark `proofs` spent
    /// and store the signatures (for NUT-09 restore). If the proofs turn
    /// out to be spent, or an output was signed before, nothing commits and
    /// the signatures are dropped unreturned.
    ///
    /// TODO: the deposit in `split_into` still happens before this, outside
    /// the transaction. Port that onto a saga before real funds.
    async fn spend_and_sign(
        &self,
        proofs: Proofs,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, Error> {
        use cdk_common::database::mint::SignaturesDatabase;
        use cdk_common::database::MintDatabase;

        let bs: Vec<PublicKey> = outputs.iter().map(|o| o.blinded_secret).collect();
        if self
            .db
            .get_blind_signatures(&bs)
            .await?
            .iter()
            .any(Option::is_some)
        {
            return Err(Error::AlreadySigned);
        }
        let sigs = self.signatory.blind_sign(outputs).await?;
        let mut tx = self.db.begin_transaction().await?;
        if !proofs.is_empty() {
            Self::spend_in(&mut tx, proofs).await?;
        }
        tx.add_blind_signatures(&bs, &sigs, None)
            .await
            .map_err(|_| Error::AlreadySigned)?;
        tx.commit().await?;
        Ok(sigs)
    }

    /// Mark proofs spent in one transaction; fails if any was seen before.
    async fn spend(&self, proofs: Proofs) -> Result<(), Error> {
        use cdk_common::database::MintDatabase;

        let mut tx = self.db.begin_transaction().await?;
        Self::spend_in(&mut tx, proofs).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn spend_in(
        tx: &mut Box<
            dyn cdk_common::database::mint::Transaction<cdk_common::database::Error> + Send + Sync,
        >,
        proofs: Proofs,
    ) -> Result<(), Error> {
        let total = proofs.total_amount()?;
        let ys = proofs.ys()?;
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
        Ok(())
    }
}

fn keyset_amounts() -> Vec<u64> {
    (0..32).map(|i| 1u64 << i).collect()
}

fn check_event<E: Event>(event: &E) -> Result<(), Error> {
    let id = event.id();
    check_id(&id)?;
    if event.outcomes() < 2 {
        return Err(Error::BadEvent(format!("{id} has fewer than two outcomes")));
    }
    Ok(())
}

fn check_set_size<E: Event>(event: &E, got: usize) -> Result<(), Error> {
    let expected = event.outcomes();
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

/// The mint key: secp256k1 key from SHA-256 of a domain tag and the seed.
fn mint_key(seed: &[u8]) -> Result<Keypair, Error> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"ork/mint-key/v1");
    h.update(seed);
    let secret: [u8; 32] = h.finalize().into();
    Keypair::from_seckey_slice(&cdk_common::SECP256K1, &secret)
        .map_err(|e| Error::BadEvent(format!("mint key: {e}")))
}
