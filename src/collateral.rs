//! Collateral held at another Cashu mint, and payouts relayed through it.
//!
//! An oracle-mint can take its collateral as ecash from another mint (a sat
//! mint, or hashu for hashrate) instead of issuing its own. It keeps that
//! ecash in a [`Pool`] and reaches the other mint through the
//! [`CollateralMint`] trait, as an ordinary wallet client.
//!
//! **Deposits are never linkable to payouts** (docs/NOSTR.md section 5.1).
//! When a user merges or redeems, the oracle doesn't hand over ecash it made
//! itself. The user sends blinded outputs for the *collateral mint's*
//! keyset; the oracle spends its pool proofs at the collateral mint in a
//! swap whose outputs are the user's, and passes back the collateral mint's
//! blind signatures. The oracle never sees the user's secrets, so it can't
//! recognise the collateral when it is spent later. The collateral mint's
//! input fee for that swap comes out of the user's payout (see
//! [`Pool::quote`]).
//!
//! Crash safety: the user's claims are burnt before the swap. If the swap
//! fails, or its response is lost, the payout is kept as pending and
//! [`Pool::retry`] finishes it with the very same outputs (re-sending the
//! swap, then falling back to NUT-09 restore). Pending payouts live in
//! memory in this scaffold; they need persisting before real funds.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use cdk_common::amount::SplitTarget;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, KeySetInfo, Keys, PreMintSecrets, Proof,
    Proofs, RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk_common::Amount;

use crate::Error;

/// A Cashu mint the oracle holds collateral at, seen as a wallet sees it.
///
/// Each method is one call of the standard mint API. An implementation can
/// use HTTP, Tor, or any other transport; the oracle only ever connects out.
pub trait CollateralMint: Send + Sync {
    /// The mint's URL (or other address), for display and pool names.
    fn url(&self) -> String;

    /// NUT-02 `GET /v1/keysets`.
    fn keysets(&self) -> impl Future<Output = Result<Vec<KeySetInfo>, Error>> + Send;

    /// NUT-01 `GET /v1/keys/{id}`.
    fn keys(&self, id: Id) -> impl Future<Output = Result<Keys, Error>> + Send;

    /// NUT-03 `POST /v1/swap`.
    fn swap(
        &self,
        request: SwapRequest,
    ) -> impl Future<Output = Result<SwapResponse, Error>> + Send;

    /// NUT-09 `POST /v1/restore`.
    fn restore(
        &self,
        request: RestoreRequest,
    ) -> impl Future<Output = Result<RestoreResponse, Error>> + Send;
}

/// What a payout of `amount` collateral would pay right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PayoutQuote {
    /// Keyset of the collateral mint the user's outputs must be in.
    pub keyset_id: Id,
    /// Gross amount owed to the user.
    pub amount: u64,
    /// The collateral mint's input fee for the payout swap.
    pub fee: u64,
    /// What the user's outputs must total: `amount - fee`.
    pub payout: u64,
}

/// A payout whose swap at the collateral mint hasn't completed.
#[derive(Debug, Clone)]
struct Pending {
    request: SwapRequest,
    /// How many of the request's outputs are the user's (the rest are the
    /// oracle's change).
    user_outputs: usize,
    change: Option<PreMintSecrets>,
}

/// Payout reserved from a pool, checked and ready to send.
#[derive(Debug)]
pub(crate) struct Reserved {
    inputs: Proofs,
    outputs: Vec<BlindedMessage>,
    amount: u64,
    keyset_id: Id,
}

/// The oracle's holdings at one collateral mint, in one unit.
pub struct Pool<C: CollateralMint> {
    mint: C,
    unit: CurrencyUnit,
    holdings: Mutex<Vec<Proof>>,
    pending: Mutex<BTreeMap<u64, Pending>>,
    next_ticket: AtomicU64,
}

impl<C: CollateralMint> Pool<C> {
    /// An empty pool of `unit` ecash at `mint`.
    pub fn new(mint: C, unit: CurrencyUnit) -> Self {
        Self {
            mint,
            unit,
            holdings: Mutex::new(Vec::new()),
            pending: Mutex::new(BTreeMap::new()),
            next_ticket: AtomicU64::new(1),
        }
    }

    /// The collateral mint.
    pub fn mint(&self) -> &C {
        &self.mint
    }

    /// The collateral unit.
    pub fn unit(&self) -> &CurrencyUnit {
        &self.unit
    }

    /// Pool name, `<mint url>|<unit>`, as in market events.
    pub fn name(&self) -> String {
        format!("{}|{}", self.mint.url(), self.unit)
    }

    /// Collateral held, in `unit`.
    pub fn balance(&self) -> u64 {
        self.holdings
            .lock()
            .expect("pool lock")
            .iter()
            .map(|p| u64::from(p.amount))
            .sum()
    }

    /// Tickets of payouts still waiting on the collateral mint.
    pub fn pending(&self) -> Vec<u64> {
        self.pending
            .lock()
            .expect("pool lock")
            .keys()
            .copied()
            .collect()
    }

    /// The collateral mint's input fee for `proofs`, NUT-02 rounding.
    pub async fn input_fee(&self, proofs: &[Proof]) -> Result<u64, Error> {
        let infos = self.mint.keysets().await?;
        fee_for(&infos, proofs)
    }

    /// What a payout of `amount` would pay now: the keyset the user's
    /// outputs must be in, and the collateral mint's fee that comes out of
    /// the payout. The pool may change before the payout runs; if it does,
    /// the payout fails with [`Error::Unbalanced`] and the user re-quotes.
    pub async fn quote(&self, amount: u64) -> Result<PayoutQuote, Error> {
        let infos = self.mint.keysets().await?;
        let keyset_id = active_keyset(&infos, &self.unit)?;
        let holdings = self.holdings.lock().expect("pool lock").clone();
        let selected = select(&holdings, amount)?;
        let fee = fee_for(&infos, &selected)?;
        if fee >= amount {
            return Err(Error::Collateral(format!(
                "payout of {amount} doesn't cover the collateral mint's fee of {fee}"
            )));
        }
        Ok(PayoutQuote {
            keyset_id,
            amount,
            fee,
            payout: amount - fee,
        })
    }

    /// Take a user's collateral `inputs` into the pool: swap them at the
    /// collateral mint for fresh proofs only the oracle knows, so the user
    /// can't spend them again. Returns the amount credited, net of the
    /// collateral mint's input fee.
    pub(crate) async fn deposit(&self, inputs: Proofs) -> Result<u64, Error> {
        if inputs.is_empty() {
            return Err(Error::Empty);
        }
        let infos = self.mint.keysets().await?;
        let keyset_id = active_keyset(&infos, &self.unit)?;
        for p in &inputs {
            let info = infos
                .iter()
                .find(|k| k.id == p.keyset_id)
                .ok_or(Error::BadKeyset(p.keyset_id))?;
            if info.unit != self.unit {
                return Err(Error::WrongUnit {
                    expected: self.unit.clone(),
                    got: info.unit.clone(),
                });
            }
        }
        let total: u64 = inputs.iter().map(|p| u64::from(p.amount)).sum();
        let fee = fee_for(&infos, &inputs)?;
        let credit = total
            .checked_sub(fee)
            .filter(|c| *c > 0)
            .ok_or_else(|| Error::Collateral("deposit doesn't cover the input fee".into()))?;
        let keys = self.mint.keys(keyset_id).await?;
        let pre = premint(keyset_id, &keys, credit)?;
        let response = self
            .mint
            .swap(SwapRequest::new(inputs, pre.blinded_messages()))
            .await?;
        let proofs = unblind(response.signatures, &pre, &keys)?;
        self.holdings.lock().expect("pool lock").extend(proofs);
        Ok(credit)
    }

    /// Check the user's `outputs` against a fresh quote for `amount` and
    /// reserve the pool proofs that will pay them. Nothing is spent yet;
    /// [`Self::release`] undoes this.
    pub(crate) async fn reserve(
        &self,
        amount: u64,
        outputs: Vec<BlindedMessage>,
    ) -> Result<Reserved, Error> {
        if outputs.is_empty() {
            return Err(Error::Empty);
        }
        let quote = self.quote(amount).await?;
        let mut seen = std::collections::HashSet::new();
        let mut got = 0u64;
        for o in &outputs {
            if o.keyset_id != quote.keyset_id {
                return Err(Error::BadKeyset(o.keyset_id));
            }
            if !seen.insert(o.blinded_secret) {
                return Err(Error::Duplicate);
            }
            got += u64::from(o.amount);
        }
        if got != quote.payout {
            return Err(Error::Unbalanced {
                expected: quote.payout,
                got,
            });
        }
        let mut holdings = self.holdings.lock().expect("pool lock");
        let selected = select(&holdings, amount)?;
        holdings.retain(|p| !selected.iter().any(|s| s.secret == p.secret));
        Ok(Reserved {
            inputs: selected,
            outputs,
            amount,
            keyset_id: quote.keyset_id,
        })
    }

    /// Put reserved proofs back, when the payout was refused before
    /// anything was burnt.
    pub(crate) fn release(&self, reserved: Reserved) {
        self.holdings
            .lock()
            .expect("pool lock")
            .extend(reserved.inputs);
    }

    /// Run a reserved payout: one swap at the collateral mint with the
    /// pool proofs as inputs, and the user's outputs plus the oracle's
    /// change as outputs. Returns the collateral mint's signatures on the
    /// user's outputs. On failure the payout is kept and
    /// [`Error::PayoutPending`] names the ticket for [`Self::retry`].
    pub(crate) async fn pay(&self, reserved: Reserved) -> Result<Vec<BlindSignature>, Error> {
        let in_total: u64 = reserved.inputs.iter().map(|p| u64::from(p.amount)).sum();
        let change_amount = in_total - reserved.amount;
        let change = if change_amount > 0 {
            let keys = self.mint.keys(reserved.keyset_id).await?;
            Some(premint(reserved.keyset_id, &keys, change_amount)?)
        } else {
            None
        };
        let user_outputs = reserved.outputs.len();
        let mut outputs = reserved.outputs;
        if let Some(c) = &change {
            outputs.extend(c.blinded_messages());
        }
        let pending = Pending {
            request: SwapRequest::new(reserved.inputs, outputs),
            user_outputs,
            change,
        };
        let ticket = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .expect("pool lock")
            .insert(ticket, pending.clone());
        self.complete(ticket, pending).await
    }

    /// Finish a pending payout with the same outputs as before. Safe to call
    /// any number of times. If the earlier swap went through but its
    /// response was lost, the signatures are recovered with NUT-09 restore.
    pub async fn retry(&self, ticket: u64) -> Result<Vec<BlindSignature>, Error> {
        let pending = self
            .pending
            .lock()
            .expect("pool lock")
            .get(&ticket)
            .cloned()
            .ok_or_else(|| Error::Collateral(format!("no pending payout {ticket}")))?;
        self.complete(ticket, pending).await
    }

    async fn complete(&self, ticket: u64, p: Pending) -> Result<Vec<BlindSignature>, Error> {
        let n_outputs = p.request.outputs().len();
        let sigs = match self.mint.swap(p.request.clone()).await {
            Ok(r) if r.signatures.len() == n_outputs => Some(r.signatures),
            _ => self.restore(&p.request).await,
        };
        let Some(mut sigs) = sigs else {
            return Err(Error::PayoutPending(ticket));
        };
        let change_sigs = sigs.split_off(p.user_outputs);
        if let Some(pre) = &p.change {
            let keys = self.mint.keys(pre.keyset_id).await?;
            let proofs = unblind(change_sigs, pre, &keys)?;
            self.holdings.lock().expect("pool lock").extend(proofs);
        }
        self.pending.lock().expect("pool lock").remove(&ticket);
        Ok(sigs)
    }

    /// Signatures for every output of `request`, if the mint already
    /// signed them all.
    async fn restore(&self, request: &SwapRequest) -> Option<Vec<BlindSignature>> {
        let outputs = request.outputs().clone();
        let r = self
            .mint
            .restore(RestoreRequest {
                outputs: outputs.clone(),
            })
            .await
            .ok()?;
        outputs
            .iter()
            .map(|o| {
                r.outputs
                    .iter()
                    .position(|x| x.blinded_secret == o.blinded_secret)
                    .and_then(|i| r.signatures.get(i).cloned())
            })
            .collect()
    }
}

/// The active keyset for `unit`.
fn active_keyset(infos: &[KeySetInfo], unit: &CurrencyUnit) -> Result<Id, Error> {
    infos
        .iter()
        .find(|k| k.active && &k.unit == unit)
        .map(|k| k.id)
        .ok_or_else(|| Error::Collateral(format!("collateral mint has no active {unit} keyset")))
}

/// NUT-02 input fee: the sum of each input's keyset `input_fee_ppk`,
/// rounded up to a whole unit.
fn fee_for(infos: &[KeySetInfo], proofs: &[Proof]) -> Result<u64, Error> {
    let mut ppk = 0u64;
    for p in proofs {
        ppk += infos
            .iter()
            .find(|k| k.id == p.keyset_id)
            .ok_or(Error::BadKeyset(p.keyset_id))?
            .input_fee_ppk;
    }
    Ok(ppk.div_ceil(1000))
}

/// Largest-first selection of holdings covering `amount`. Deterministic, so
/// a quote and the payout right after it pick the same proofs.
fn select(holdings: &[Proof], amount: u64) -> Result<Proofs, Error> {
    let mut sorted: Vec<&Proof> = holdings.iter().collect();
    sorted.sort_by(|a, b| b.amount.cmp(&a.amount).then(a.secret.cmp(&b.secret)));
    let mut picked = Vec::new();
    let mut sum = 0u64;
    for p in sorted {
        if sum >= amount {
            break;
        }
        sum += u64::from(p.amount);
        picked.push(p.clone());
    }
    if sum < amount {
        return Err(Error::Collateral(format!(
            "pool holds {sum}, payout needs {amount}"
        )));
    }
    Ok(picked)
}

fn premint(keyset_id: Id, keys: &Keys, amount: u64) -> Result<PreMintSecrets, Error> {
    let amounts: Vec<u64> = keys.iter().map(|(a, _)| u64::from(*a)).collect();
    PreMintSecrets::random(
        keyset_id,
        Amount::from(amount),
        &SplitTarget::None,
        &(0, amounts).into(),
    )
    .map_err(|e| Error::Collateral(e.to_string()))
}

fn unblind(sigs: Vec<BlindSignature>, pre: &PreMintSecrets, keys: &Keys) -> Result<Proofs, Error> {
    construct_proofs(sigs, pre.rs(), pre.secrets(), keys)
        .map_err(|e| Error::Collateral(e.to_string()))
}
