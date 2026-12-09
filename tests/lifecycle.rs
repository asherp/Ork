//! End-to-end: deposit, split, merge, resolve, redeem.

use cdk_common::amount::SplitTarget;
use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{BlindSignature, CurrencyUnit, PreMintSecrets, Proofs};
use cdk_common::{Amount, SECP256K1};
use oracular::cdk_common;
use oracular::{EpochMarket, Error, OracleConfig, OracleMint, Outcome, StaticDifficulty};

const EPOCH: u32 = 458;

async fn setup() -> OracleMint {
    let config = OracleConfig {
        markets: vec![EpochMarket::new(EPOCH)],
        redemption_fee_ppk: 10, // 1%
    };
    let oracle_key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    OracleMint::new_in_memory(config, &[1u8; 64], oracle_key)
        .await
        .unwrap()
}

/// Blank outputs for `amount` in `unit`.
fn premint(om: &OracleMint, unit: &CurrencyUnit, amount: u64) -> PreMintSecrets {
    let (id, _) = om.active_keyset(unit).unwrap();
    let amounts: Vec<u64> = (0..32).map(|i| 1u64 << i).collect();
    PreMintSecrets::random(
        id,
        Amount::from(amount),
        &SplitTarget::None,
        &(0, amounts).into(),
    )
    .unwrap()
}

/// Turn blind signatures into proofs.
fn unblind(om: &OracleMint, pre: &PreMintSecrets, sigs: Vec<BlindSignature>) -> Proofs {
    let keys = om.keys(&pre.keyset_id).unwrap();
    construct_proofs(sigs, pre.rs(), pre.secrets(), keys).unwrap()
}

/// Stand-in for a Lightning deposit: the mint issues `amount` sat directly.
async fn deposit(om: &OracleMint, amount: u64) -> Proofs {
    let pre = premint(om, &CurrencyUnit::Sat, amount);
    let sigs = om.issue_collateral(pre.blinded_messages()).await.unwrap();
    unblind(om, &pre, sigs)
}

async fn split(om: &OracleMint, sats: Proofs, amount: u64) -> (Proofs, Proofs) {
    let m = EpochMarket::new(EPOCH);
    let up = premint(om, &m.unit(Outcome::Up), amount);
    let down = premint(om, &m.unit(Outcome::Down), amount);
    let (up_sigs, down_sigs) = om
        .split(EPOCH, sats, up.blinded_messages(), down.blinded_messages())
        .await
        .unwrap();
    (unblind(om, &up, up_sigs), unblind(om, &down, down_sigs))
}

#[tokio::test]
async fn split_merge_resolve_redeem() {
    let mut om = setup().await;
    let market = EpochMarket::new(EPOCH);

    // Deposit 100 sat and split into 100 UP + 100 DOWN.
    let sats = deposit(&om, 100).await;
    let (up, down) = split(&om, sats.clone(), 100).await;

    // The same collateral cannot be split twice.
    let up2 = premint(&om, &market.unit(Outcome::Up), 100);
    let down2 = premint(&om, &market.unit(Outcome::Down), 100);
    let err = om
        .split(
            EPOCH,
            sats,
            up2.blinded_messages(),
            down2.blinded_messages(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::AlreadySpent), "{err:?}");

    // Merge a second pair back into sat before resolution.
    let (up_b, down_b) = split(&om, deposit(&om, 50).await, 50).await;
    let out = premint(&om, &CurrencyUnit::Sat, 50);
    let sigs = om
        .merge(EPOCH, up_b, down_b, out.blinded_messages())
        .await
        .unwrap();
    assert_eq!(unblind(&om, &out, sigs).len(), out.blinded_messages().len());

    // Redemption is closed before resolution.
    let out = premint(&om, &CurrencyUnit::Sat, 99);
    let err = om
        .redeem(EPOCH, up.clone(), out.blinded_messages())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotResolved(_)), "{err:?}");

    // Difficulty went up: UP wins.
    let source = StaticDifficulty::from_pairs([
        (market.start_height(), 100.0e12),
        (market.resolution_height(), 103.5e12),
    ]);
    let att = om.resolve(EPOCH, &source).await.unwrap();
    assert_eq!(att.outcome, Outcome::Up);
    att.verify().unwrap();
    assert_eq!(att.oracle_pubkey, om.oracle_pubkey());

    // Tampering breaks the signature.
    let mut forged = att.clone();
    forged.outcome = Outcome::Down;
    assert!(forged.verify().is_err());

    // Losing side cannot redeem.
    let err = om
        .redeem(EPOCH, down, out.blinded_messages())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::WrongUnit { .. }), "{err:?}");

    // Winning side redeems 100 - 1% fee = 99 sat.
    let sigs = om.redeem(EPOCH, up, out.blinded_messages()).await.unwrap();
    let paid = unblind(&om, &out, sigs);
    let total: u64 = paid.iter().map(|p| u64::from(p.amount)).sum();
    assert_eq!(total, 99);
}

#[tokio::test]
async fn attestation_roundtrips_as_json() {
    let mut om = setup().await;
    let market = EpochMarket::new(EPOCH);
    let source = StaticDifficulty::from_pairs([
        (market.start_height(), 100.0),
        (market.resolution_height(), 95.0),
    ]);
    let att = om.resolve(EPOCH, &source).await.unwrap();
    assert_eq!(att.outcome, Outcome::Down);

    let json = serde_json::to_string(&att).unwrap();
    let back: oracular::Attestation = serde_json::from_str(&json).unwrap();
    back.verify().unwrap();
}
