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
//! swap, then falling back to NUT-09 restore). A pool made with
//! [`Pool::open`] writes its holdings and pending payouts to a JSON file
//! after every change, so neither is lost on a restart; one made with
//! [`Pool::new`] keeps them in memory only.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use cdk_common::amount::SplitTarget;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, KeySetInfo, Keys, PreMint, PreMintSecrets,
    Proof, Proofs, RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk_common::secret::Secret;
use cdk_common::Amount;
use cdk_common::SecretKey;
use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    request: SwapRequest,
    /// How many of the request's outputs are the user's (the rest are the
    /// oracle's change).
    user_outputs: usize,
    #[serde(with = "premint_serde")]
    change: Option<PreMintSecrets>,
}

/// What a persistent pool writes to its file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Snapshot {
    /// Collateral mint URL and unit, checked on reopening.
    pool: String,
    holdings: Vec<Proof>,
    /// Proofs taken out of `holdings` for a payout that hasn't been sent
    /// yet. Nothing was spent, so on reopening they go back to holdings.
    #[serde(default)]
    reserved: Vec<Proof>,
    pending: BTreeMap<u64, Pending>,
    next_ticket: u64,
}

/// `PreMintSecrets` is `Serialize` only; store its parts.
mod premint_serde {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Stored {
        keyset_id: Id,
        secrets: Vec<(BlindedMessage, Secret, SecretKey, Amount)>,
    }

    pub fn serialize<S: serde::Serializer>(
        v: &Option<PreMintSecrets>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        v.as_ref()
            .map(|p| Stored {
                keyset_id: p.keyset_id,
                secrets: p
                    .secrets
                    .iter()
                    .map(|m| {
                        (
                            m.blinded_message.clone(),
                            m.secret.clone(),
                            m.r.clone(),
                            m.amount,
                        )
                    })
                    .collect(),
            })
            .serialize(s)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<PreMintSecrets>, D::Error> {
        Ok(Option::<Stored>::deserialize(d)?.map(|st| PreMintSecrets {
            keyset_id: st.keyset_id,
            secrets: st
                .secrets
                .into_iter()
                .map(|(blinded_message, secret, r, amount)| PreMint {
                    blinded_message,
                    secret,
                    r,
                    amount,
                    derivation_index: None,
                })
                .collect(),
        }))
    }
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
    reserved: Mutex<Vec<Proof>>,
    pending: Mutex<BTreeMap<u64, Pending>>,
    next_ticket: AtomicU64,
    store: Option<PathBuf>,
    /// Serialises writes to `store`.
    save_lock: Mutex<()>,
}

impl<C: CollateralMint> Pool<C> {
    /// An empty pool of `unit` ecash at `mint`.
    pub fn new(mint: C, unit: CurrencyUnit) -> Self {
        Self {
            mint,
            unit,
            holdings: Mutex::new(Vec::new()),
            reserved: Mutex::new(Vec::new()),
            pending: Mutex::new(BTreeMap::new()),
            next_ticket: AtomicU64::new(1),
            store: None,
            save_lock: Mutex::new(()),
        }
    }

    /// A pool of `unit` ecash at `mint` kept in the JSON file at `path`:
    /// loaded if it exists, rewritten (atomically, via a temporary file)
    /// after every change. The file holds spendable ecash, so keep it
    /// private and backed up.
    pub fn open(mint: C, unit: CurrencyUnit, path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        let mut pool = Self::new(mint, unit);
        if path.exists() {
            let bytes = std::fs::read(&path).map_err(|e| store_err(&path, e))?;
            let snap: Snapshot = serde_json::from_slice(&bytes)
                .map_err(|e| Error::Collateral(format!("reading {}: {e}", path.display())))?;
            if snap.pool != pool.name() {
                return Err(Error::Collateral(format!(
                    "{} holds pool {}, not {}",
                    path.display(),
                    snap.pool,
                    pool.name()
                )));
            }
            let mut holdings = snap.holdings;
            holdings.extend(snap.reserved);
            pool.holdings = Mutex::new(holdings);
            pool.next_ticket = AtomicU64::new(
                snap.next_ticket
                    .max(snap.pending.keys().max().map_or(1, |t| t + 1)),
            );
            pool.pending = Mutex::new(snap.pending);
        }
        pool.store = Some(path);
        pool.save()?;
        Ok(pool)
    }

    /// Write the pool to its file, if it has one.
    fn save(&self) -> Result<(), Error> {
        let Some(path) = &self.store else {
            return Ok(());
        };
        let _guard = self.save_lock.lock().expect("save lock");
        let snap = Snapshot {
            pool: self.name(),
            holdings: self.holdings.lock().expect("pool lock").clone(),
            reserved: self.reserved.lock().expect("pool lock").clone(),
            pending: self.pending.lock().expect("pool lock").clone(),
            next_ticket: self.next_ticket.load(Ordering::Relaxed),
        };
        let bytes = serde_json::to_vec_pretty(&snap)
            .map_err(|e| Error::Collateral(format!("encoding pool: {e}")))?;
        let tmp = path.with_extension("tmp");
        write_private(&tmp, &bytes).map_err(|e| store_err(&tmp, e))?;
        std::fs::rename(&tmp, path).map_err(|e| store_err(path, e))?;
        Ok(())
    }

    /// Like [`Self::save`], for paths where the ecash has already moved and
    /// failing the request would lose track of it: log and carry on.
    fn save_or_warn(&self) {
        if let Err(e) = self.save() {
            tracing::error!("pool not saved: {e}");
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
        self.save_or_warn();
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
        let selected = {
            let mut holdings = self.holdings.lock().expect("pool lock");
            let selected = select(&holdings, amount)?;
            holdings.retain(|p| !selected.iter().any(|s| s.secret == p.secret));
            // Reserved proofs stay in the file (as `reserved`) until the
            // payout is pending, so a crash in between doesn't lose them.
            self.reserved
                .lock()
                .expect("pool lock")
                .extend(selected.iter().cloned());
            selected
        };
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
        self.unreserve(&reserved.inputs);
        self.holdings
            .lock()
            .expect("pool lock")
            .extend(reserved.inputs);
    }

    fn unreserve(&self, proofs: &[Proof]) {
        self.reserved
            .lock()
            .expect("pool lock")
            .retain(|p| !proofs.iter().any(|s| s.secret == p.secret));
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
        self.unreserve(pending.request.inputs());
        self.pending
            .lock()
            .expect("pool lock")
            .insert(ticket, pending.clone());
        // The payout must be on disk before its swap is sent: once sent,
        // the pool proofs are gone and only this entry can recover them.
        self.save()?;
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
        self.save_or_warn();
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

fn store_err(path: &Path, e: std::io::Error) -> Error {
    Error::Collateral(format!("{}: {e}", path.display()))
}

/// Write `bytes` to `path`, readable by the owner only where supported.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}
