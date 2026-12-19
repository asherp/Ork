//! Shared test fixtures: a minimal in-process Cashu mint that plays the
//! collateral mint (10% per-proof input fee, so fees show up), with
//! switches to fail a swap or lose its response.
#![allow(dead_code)]

pub mod http;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cdk_common::amount::SplitTarget;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::{
    BlindSignature, CurrencyUnit, Id, KeySetInfo, Keys, PreMintSecrets, Proofs, PublicKey,
    RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk_common::Amount;
use cdk_signatory::db_signatory::DbSignatory;
use cdk_signatory::signatory::{RotateKeyArguments, Signatory};
use ork::{cdk_common, cdk_signatory};
use ork::{CollateralMint, Error};

pub const FEE_PPK: u64 = 100; // 0.1 unit per input proof

/// A minimal Cashu mint: one `sat` keyset, swap and restore.
pub struct TestMint {
    signatory: DbSignatory,
    pub id: Id,
    pub keys: Keys,
    spent: Mutex<HashSet<PublicKey>>,
    signed: Mutex<HashMap<PublicKey, BlindSignature>>,
    pub fail_next: AtomicBool,
    pub lose_next: AtomicBool,
    pub restore_offline: AtomicBool,
}

impl TestMint {
    pub async fn new() -> Arc<Self> {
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
    pub async fn issue(&self, amount: u64) -> Proofs {
        let pre = premint(self.id, amount);
        let sigs = self
            .signatory
            .blind_sign(pre.blinded_messages())
            .await
            .unwrap();
        construct_proofs(sigs, pre.rs(), pre.secrets(), &self.keys).unwrap()
    }

    pub async fn do_swap(&self, req: SwapRequest) -> Result<SwapResponse, Error> {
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
pub struct Handle(pub Arc<TestMint>);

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

pub fn premint(id: Id, amount: u64) -> PreMintSecrets {
    let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
    PreMintSecrets::random(
        id,
        Amount::from(amount),
        &SplitTarget::None,
        &(0, amounts).into(),
    )
    .unwrap()
}

pub fn total(proofs: &Proofs) -> u64 {
    proofs.iter().map(|p| u64::from(p.amount)).sum()
}
