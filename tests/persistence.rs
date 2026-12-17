//! An oracle that restarts: keysets and spent proofs in SQLite, pool
//! holdings and pending payouts in a JSON file, resolutions restored from
//! their attestations.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{CurrencyUnit, PreMintSecrets, Proofs, State};
use cdk_common::SECP256K1;
use common::{premint, total, Handle, TestMint, FEE_PPK};
use ork::cdk_common;
use ork::{Categorical, Error, Event, OracleConfig, OracleMint, Pool};

fn question() -> Categorical {
    Categorical::yes_no("ships-q1", "Does the release ship in Q1?").unwrap()
}

fn later() -> Categorical {
    Categorical::yes_no("ships-q2", "Does the release ship in Q2?").unwrap()
}

fn key() -> Keypair {
    Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ork-test-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn open(dir: &Path) -> OracleMint<Categorical> {
    OracleMint::open(
        OracleConfig {
            events: vec![question()],
            redemption_fee_ppk: 0,
        },
        &dir.join("mint.sqlite"),
        &[1u8; 64],
        key(),
    )
    .await
    .unwrap()
}

fn pool(dir: &Path, mint: &Arc<TestMint>) -> Pool<Handle> {
    Pool::open(
        Handle(mint.clone()),
        CurrencyUnit::Sat,
        dir.join("pool.json"),
    )
    .unwrap()
}

async fn split(
    om: &OracleMint<Categorical>,
    pool: &Pool<Handle>,
    mint: &TestMint,
    amount: u64,
) -> (u64, Vec<Proofs>) {
    let coins = mint.issue(amount).await;
    let n = amount - (coins.len() as u64 * FEE_PPK).div_ceil(1000);
    let pres: Vec<PreMintSecrets> = question()
        .units()
        .iter()
        .map(|u| premint(om.active_keyset(u).unwrap().0, n))
        .collect();
    let sigs = om
        .split_into(
            pool,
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
            construct_proofs(s, pre.rs(), pre.secrets(), om.keys(&pre.keyset_id).unwrap()).unwrap()
        })
        .collect();
    (n, set)
}

#[tokio::test]
async fn restart_keeps_keysets_pool_resolutions_and_pending_payouts() {
    let dir = scratch("restart");
    let mint = TestMint::new().await;

    let mut om = open(&dir).await;
    let p = pool(&dir, &mint);
    let keysets = om.outcome_keysets("ships-q1").unwrap();
    let (n, set) = split(&om, &p, &mint, 1000).await;
    assert_eq!(p.balance(), n);
    let att = om.resolve_with("ships-q1", 1).unwrap();

    // The collateral mint drops the first payout swap: it stays pending.
    let pre = premint(mint.id, n - p.quote(n).await.unwrap().fee);
    mint.fail_next.store(true, Ordering::SeqCst);
    let r = om
        .redeem_from(&p, "ships-q1", set[1].clone(), pre.blinded_messages())
        .await;
    let Err(Error::PayoutPending(ticket)) = r else {
        panic!("expected a pending payout, got {r:?}");
    };
    drop(om);
    drop(p);

    // Restart.
    let mut om = open(&dir).await;
    assert_eq!(
        om.outcome_keysets("ships-q1").unwrap(),
        keysets,
        "same keysets after reopening"
    );
    om.restore_resolution(att.clone()).unwrap();
    om.restore_resolution(att.clone()).unwrap(); // idempotent
    assert_eq!(om.resolution("ships-q1"), Some(&att));
    assert!(
        om.active_keyset(&question().unit(1)).is_none(),
        "retired again"
    );

    // Claims burnt before the restart stay spent.
    let ys: Vec<_> = set[1].iter().map(|p| p.y().unwrap()).collect();
    let states = om.check_state(&ys).await.unwrap();
    assert!(states.iter().all(|s| s.state == State::Spent), "{states:?}");
    assert!(om
        .check_state(&set[0].iter().map(|p| p.y().unwrap()).collect::<Vec<_>>())
        .await
        .unwrap()
        .iter()
        .all(|s| s.state == State::Unspent));

    let p = pool(&dir, &mint);
    assert_eq!(p.pending(), vec![ticket]);
    let sigs = p.retry(ticket).await.unwrap();
    let proofs = construct_proofs(sigs, pre.rs(), pre.secrets(), &mint.keys).unwrap();
    assert_eq!(
        total(&proofs),
        pre.blinded_messages()
            .iter()
            .map(|b| u64::from(b.amount))
            .sum::<u64>()
    );
    assert!(p.pending().is_empty());
    drop(p);
    assert!(
        pool(&dir, &mint).pending().is_empty(),
        "finished payout saved"
    );

    // Markets can be added while running, and survive a restart too.
    om.add_event(later()).await.unwrap();
    om.add_event(later()).await.unwrap(); // same terms: no-op
    let q2 = om.outcome_keysets("ships-q2").unwrap();
    assert!(om
        .add_event(Categorical::yes_no("ships-q2", "Other terms?").unwrap())
        .await
        .is_err());
    drop(om);
    let om = OracleMint::<Categorical>::open(
        OracleConfig {
            events: vec![question(), later()],
            redemption_fee_ppk: 0,
        },
        &dir.join("mint.sqlite"),
        &[1u8; 64],
        key(),
    )
    .await
    .unwrap();
    assert_eq!(om.outcome_keysets("ships-q2").unwrap(), q2);

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn restore_rejects_foreign_or_mismatched_attestations() {
    let dir = scratch("foreign");
    let mut om = open(&dir).await;

    let other = Keypair::from_seckey_slice(&SECP256K1, &[8u8; 32]).unwrap();
    let foreign = ork::Attestation::sign(&other, &question(), 1, 0).unwrap();
    assert!(om.restore_resolution(foreign).is_err());

    let mut forged = ork::Attestation::sign(&key(), &question(), 1, 0).unwrap();
    forged.outcome = 0;
    assert!(om.restore_resolution(forged).is_err());
    assert!(om.resolution("ships-q1").is_none());

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn pool_file_is_for_one_pool() {
    let dir = scratch("poolfile");
    let mint = TestMint::new().await;
    drop(pool(&dir, &mint));
    let r = Pool::open(
        Handle(mint.clone()),
        CurrencyUnit::Usd,
        dir.join("pool.json"),
    );
    assert!(r.is_err());
    std::fs::remove_dir_all(&dir).ok();
}
