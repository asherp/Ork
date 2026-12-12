//! Collateral held at another mint, with payouts relayed through it.
//!
//! A small in-process Cashu mint plays the collateral mint (with a 10% per
//! proof input fee, so fees show up), and can be told to fail a swap or to
//! lose a swap's response, to exercise pending payouts and retries.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cdk_common::amount::SplitTarget;
use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::{
    BlindSignature, CurrencyUnit, Id, KeySetInfo, Keys, PreMintSecrets, Proofs, PublicKey,
    RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk_common::{Amount, SECP256K1};
use cdk_signatory::db_signatory::DbSignatory;
use cdk_signatory::signatory::{RotateKeyArguments, Signatory};
use ork::{cdk_common, cdk_signatory};
use ork::{Categorical, CollateralMint, Error, Event, OracleConfig, OracleMint, Pool};

const FEE_PPK: u64 = 100; // 0.1 unit per input proof

/// A minimal Cashu mint: one `sat` keyset, swap and restore.
struct TestMint {
    signatory: DbSignatory,
    id: Id,
    keys: Keys,
    spent: Mutex<HashSet<PublicKey>>,
    signed: Mutex<HashMap<PublicKey, BlindSignature>>,
    fail_next: AtomicBool,
    lose_next: AtomicBool,
    restore_offline: AtomicBool,
}

impl TestMint {
    async fn new() -> Arc<Self> {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
        let mut units = HashMap::new();
        units.insert(CurrencyUnit::Sat, (FEE_PPK, amounts.clone()));
        let signatory = DbSignatory::new(db, &[9u8; 64], units, HashMap::new())
            .await
            .unwrap();
        signatory
            .rotate_keyset(RotateKeyArguments {
                unit: CurrencyUnit::Sat,
                amounts,
                input_fee_ppk: FEE_PPK,
                keyset_id_type: KeySetVersion::Version01,
                final_expiry: None,
            })
            .await
            .unwrap();
        let ks = signatory
            .keysets()
            .await
            .unwrap()
            .keysets
            .into_iter()
            .find(|k| k.active && k.unit == CurrencyUnit::Sat)
            .unwrap();
        Arc::new(Self {
            signatory,
            id: ks.id,
            keys: ks.keys,
            spent: Mutex::new(HashSet::new()),
            signed: Mutex::new(HashMap::new()),
            fail_next: AtomicBool::new(false),
            lose_next: AtomicBool::new(false),
            restore_offline: AtomicBool::new(false),
        })
    }

    /// Fund a wallet: sign `amount` with no inputs (a stand-in for minting).
    async fn issue(&self, amount: u64) -> Proofs {
        let pre = premint(self.id, amount);
        let sigs = self
            .signatory
            .blind_sign(pre.blinded_messages())
            .await
            .unwrap();
        construct_proofs(sigs, pre.rs(), pre.secrets(), &self.keys).unwrap()
    }

    async fn do_swap(&self, req: SwapRequest) -> Result<SwapResponse, Error> {
        let err = |m: &str| Error::Collateral(m.to_string());
        let inputs = req.inputs().clone();
        let outputs = req.outputs().clone();
        let ys: Vec<PublicKey> = inputs.iter().map(|p| p.y().unwrap()).collect();
        {
            let spent = self.spent.lock().unwrap();
            if ys.iter().any(|y| spent.contains(y)) {
                return Err(err("inputs already spent"));
            }
            let signed = self.signed.lock().unwrap();
            if outputs
                .iter()
                .any(|o| signed.contains_key(&o.blinded_secret))
            {
                return Err(err("outputs already signed"));
            }
        }
        self.signatory
            .verify_proofs(inputs.clone())
            .await
            .map_err(|_| err("bad proofs"))?;
        let ins: u64 = inputs.iter().map(|p| u64::from(p.amount)).sum();
        let outs: u64 = outputs.iter().map(|o| u64::from(o.amount)).sum();
        let fee = (inputs.len() as u64 * FEE_PPK).div_ceil(1000);
        if ins != outs + fee {
            return Err(err("unbalanced"));
        }
        let sigs = self.signatory.blind_sign(outputs.clone()).await.unwrap();
        self.spent.lock().unwrap().extend(ys);
        let mut signed = self.signed.lock().unwrap();
        for (o, s) in outputs.iter().zip(&sigs) {
            signed.insert(o.blinded_secret, s.clone());
        }
        Ok(SwapResponse::new(sigs))
    }
}

/// Handle the pool holds; tests keep another to flip failure switches.
#[derive(Clone)]
struct Handle(Arc<TestMint>);

impl std::ops::Deref for Handle {
    type Target = TestMint;
    fn deref(&self) -> &TestMint {
        &self.0
    }
}

impl CollateralMint for Handle {
    fn url(&self) -> String {
        "https://collateral.test".into()
    }

    async fn keysets(&self) -> Result<Vec<KeySetInfo>, Error> {
        Ok(vec![KeySetInfo {
            id: self.id,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: FEE_PPK,
            final_expiry: None,
        }])
    }

    async fn keys(&self, id: Id) -> Result<Keys, Error> {
        assert_eq!(id, self.id);
        Ok(self.keys.clone())
    }

    async fn swap(&self, req: SwapRequest) -> Result<SwapResponse, Error> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(Error::Collateral("mint offline".into()));
        }
        let r = self.do_swap(req).await?;
        if self.lose_next.swap(false, Ordering::SeqCst) {
            return Err(Error::Collateral("connection reset".into()));
        }
        Ok(r)
    }

    async fn restore(&self, req: RestoreRequest) -> Result<RestoreResponse, Error> {
        if self.restore_offline.load(Ordering::SeqCst) {
            return Err(Error::Collateral("mint offline".into()));
        }
        let signed = self.signed.lock().unwrap();
        let mut outputs = Vec::new();
        let mut signatures = Vec::new();
        for o in req.outputs {
            if let Some(s) = signed.get(&o.blinded_secret) {
                outputs.push(o);
                signatures.push(s.clone());
            }
        }
        Ok(RestoreResponse {
            outputs,
            signatures,
        })
    }
}

fn premint(id: Id, amount: u64) -> PreMintSecrets {
    let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
    PreMintSecrets::random(
        id,
        Amount::from(amount),
        &SplitTarget::None,
        &(0, amounts).into(),
    )
    .unwrap()
}

fn total(proofs: &Proofs) -> u64 {
    proofs.iter().map(|p| u64::from(p.amount)).sum()
}

fn question() -> Categorical {
    Categorical::yes_no("ships-q1", "Does the release ship in Q1?").unwrap()
}

struct World {
    om: OracleMint<Categorical>,
    mint: Arc<TestMint>,
    pool: Pool<Handle>,
}

async fn world() -> World {
    let mint = TestMint::new().await;
    let config = OracleConfig {
        events: vec![question()],
        redemption_fee_ppk: 10, // 1%
    };
    let key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    let om = OracleMint::new_in_memory(config, &[1u8; 64], key)
        .await
        .unwrap();
    let pool = Pool::new(Handle(mint.clone()), CurrencyUnit::Sat);
    World { om, mint, pool }
}

impl World {
    /// Deposit `amount` of collateral and return the complete set.
    async fn split(&self, amount: u64) -> (u64, Vec<Proofs>) {
        let coins = self.mint.issue(amount).await;
        let fee = (coins.len() as u64 * FEE_PPK).div_ceil(1000);
        let n = amount - fee;
        let pres: Vec<PreMintSecrets> = question()
            .units()
            .iter()
            .map(|u| premint(self.om.active_keyset(u).unwrap().0, n))
            .collect();
        let sigs = self
            .om
            .split_into(
                &self.pool,
                "ships-q1",
                coins,
                pres.iter().map(|p| p.blinded_messages()).collect(),
            )
            .await
            .unwrap();
        let set = pres
            .iter()
            .zip(sigs)
            .map(|(pre, s)| {
                let keys = self.om.keys(&pre.keyset_id).unwrap();
                construct_proofs(s, pre.rs(), pre.secrets(), keys).unwrap()
            })
            .collect();
        (n, set)
    }

    /// The user's blinded outputs for a payout of `amount`.
    async fn payout_outputs(&self, amount: u64) -> PreMintSecrets {
        let q = self.pool.quote(amount).await.unwrap();
        assert_eq!(q.payout, amount - q.fee);
        premint(q.keyset_id, q.payout)
    }

    /// Unblind a relayed payout and prove it spends at the collateral mint.
    async fn claim(&self, pre: &PreMintSecrets, sigs: Vec<BlindSignature>) -> u64 {
        let proofs = construct_proofs(sigs, pre.rs(), pre.secrets(), &self.mint.keys).unwrap();
        let got = total(&proofs);
        let fee = (proofs.len() as u64 * FEE_PPK).div_ceil(1000);
        let fresh = premint(self.mint.id, got - fee);
        self.mint
            .do_swap(SwapRequest::new(proofs, fresh.blinded_messages()))
            .await
            .expect("relayed payout is spendable at the collateral mint");
        got
    }
}

#[tokio::test]
async fn deposit_merge_resolve_redeem_through_the_collateral_mint() {
    let w = world().await;

    // 1000 sat in 6 proofs: the collateral mint keeps a 1 sat input fee.
    let (n, set) = w.split(1000).await;
    assert_eq!(n, 999);
    assert_eq!(w.pool.balance(), 999);
    assert!(set.iter().all(|s| total(s) == 999));

    // Merge part of the set: split each outcome's proofs off at 500.
    let (n2, set2) = w.split(600).await;
    assert_eq!(w.pool.balance(), 999 + n2);
    let pre = w.payout_outputs(n2).await;
    let sigs =
        w.om.merge_from(&w.pool, "ships-q1", set2, pre.blinded_messages())
            .await
            .unwrap();
    let paid = w.claim(&pre, sigs).await;
    let q_fee = n2 - paid;
    assert!(q_fee >= 1, "collateral fee comes out of the payout");
    assert_eq!(w.pool.balance(), 999, "pool keeps its change");

    // Resolve YES and redeem the YES claims of the first set.
    let mut om = w.om;
    om.resolve_with("ships-q1", 1).unwrap();
    let w = World { om, ..w };
    let owed = 999 - w.om.redemption_fee(999);
    let pre = w.payout_outputs(owed).await;
    let sigs =
        w.om.redeem_from(&w.pool, "ships-q1", set[1].clone(), pre.blinded_messages())
            .await
            .unwrap();
    let paid = w.claim(&pre, sigs).await;
    assert!(paid < owed && paid > owed - 5);
    assert_eq!(w.pool.balance(), 999 - owed, "the oracle keeps its fee");

    // Losing claims don't redeem.
    let pre = premint(w.mint.id, 5);
    let r =
        w.om.redeem_from(&w.pool, "ships-q1", set[0].clone(), pre.blinded_messages())
            .await;
    assert!(r.is_err());
}

#[tokio::test]
async fn wrong_payout_amount_burns_nothing() {
    let w = world().await;
    let (n, set) = w.split(256).await;
    let q = w.pool.quote(n).await.unwrap();
    // Ask for the gross amount, ignoring the collateral mint's fee.
    let greedy = premint(q.keyset_id, n);
    let r =
        w.om.merge_from(&w.pool, "ships-q1", set.clone(), greedy.blinded_messages())
            .await;
    assert!(matches!(r, Err(Error::Unbalanced { .. })));
    assert_eq!(w.pool.balance(), n);
    // The same claims still merge with the right outputs.
    let pre = w.payout_outputs(n).await;
    let sigs =
        w.om.merge_from(&w.pool, "ships-q1", set, pre.blinded_messages())
            .await
            .unwrap();
    assert_eq!(w.claim(&pre, sigs).await, q.payout);
}

#[tokio::test]
async fn failed_swap_stays_pending_and_retries() {
    let w = world().await;
    let (n, set) = w.split(300).await;
    let pre = w.payout_outputs(n).await;
    w.mint.fail_next.store(true, Ordering::SeqCst);
    let r =
        w.om.merge_from(&w.pool, "ships-q1", set.clone(), pre.blinded_messages())
            .await;
    let Err(Error::PayoutPending(ticket)) = r else {
        panic!("expected a pending payout, got {r:?}");
    };
    assert_eq!(w.pool.pending(), vec![ticket]);
    // The claims are burnt: they can't be merged again.
    let pre2 = premint(w.mint.id, 1);
    assert!(w
        .om
        .merge_from(&w.pool, "ships-q1", set, pre2.blinded_messages())
        .await
        .is_err());
    // Retrying pays the original outputs.
    let sigs = w.pool.retry(ticket).await.unwrap();
    assert!(w.claim(&pre, sigs).await > 0);
    assert!(w.pool.pending().is_empty());
}

#[tokio::test]
async fn lost_swap_response_is_recovered_by_restore() {
    let w = world().await;
    let (n, set) = w.split(300).await;
    let pre = w.payout_outputs(n).await;
    // The swap goes through at the collateral mint but its response is
    // lost. The payout recovers the signatures with NUT-09 restore at once.
    w.mint.lose_next.store(true, Ordering::SeqCst);
    let sigs =
        w.om.merge_from(&w.pool, "ships-q1", set, pre.blinded_messages())
            .await
            .unwrap();
    let paid = w.claim(&pre, sigs).await;
    assert!(paid > 0);
    assert!(w.pool.pending().is_empty());
    // The oracle's change came back too: nothing is stranded.
    let fee = n - paid;
    assert_eq!(w.pool.balance(), 0, "paid {paid} + fee {fee} = {n}");
}

#[tokio::test]
async fn lost_response_then_offline_retries_later() {
    let w = world().await;
    let (n, set) = w.split(300).await;
    let pre = w.payout_outputs(n).await;
    // Response lost and the mint then unreachable for restore: pending.
    w.mint.lose_next.store(true, Ordering::SeqCst);
    w.mint.restore_offline.store(true, Ordering::SeqCst);
    let r =
        w.om.merge_from(&w.pool, "ships-q1", set, pre.blinded_messages())
            .await;
    let Err(Error::PayoutPending(ticket)) = r else {
        panic!("expected a pending payout, got {r:?}");
    };
    // Later the mint is back: the retry's swap is refused (inputs spent),
    // and restore returns the original signatures.
    w.mint.restore_offline.store(false, Ordering::SeqCst);
    let sigs = w.pool.retry(ticket).await.unwrap();
    assert!(w.claim(&pre, sigs).await > 0);
    assert!(w.pool.pending().is_empty());
}
