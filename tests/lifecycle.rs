//! End-to-end: deposit, split into a complete set, merge, resolve, redeem.
//!
//! Runs the same oracle-mint core on two kinds of event: the Bitcoin
//! difficulty example (settled from block headers) and a categorical
//! question (settled by the oracle's declaration).

use std::collections::BTreeMap;

use cdk_common::amount::SplitTarget;
use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{BlindSignature, CurrencyUnit, PreMintSecrets, Proofs};
use cdk_common::{Amount, SECP256K1};
use ork::cdk_common;
use ork::difficulty::{DifficultyEvent, DifficultyMarkets, Span, StaticDifficulty};
use ork::{Attestation, BucketScheme, Categorical, Error, Event, OracleConfig, OracleMint};

// Edges at about -5%, -1%, +1%, +5%: five buckets.
const EDGES: [i32; 4] = [-500, -100, 100, 500];
// nBits: a baseline, ~+3% harder (bucket 3), ~+10% harder (bucket 4).
const BITS_START: u32 = 0x1703_0000;
const BITS_UP3: u32 = 0x1702_ea85;
const BITS_UP10: u32 = 0x1702_ba2e;

fn span() -> Span {
    Span::epoch(486).unwrap()
}

fn multi() -> Span {
    Span::new(486, 488).unwrap()
}

async fn setup() -> OracleMint<DifficultyEvent> {
    let mut by_len = BTreeMap::new();
    // Wider edges for three-epoch spans.
    by_len.insert(
        3,
        BucketScheme::from_bps(&[-1500, -300, 300, 1500]).unwrap(),
    );
    let markets = DifficultyMarkets {
        spans: vec![span(), multi()],
        buckets: BucketScheme::from_bps(&EDGES).unwrap(),
        buckets_by_len: by_len,
    };
    let config = OracleConfig {
        events: markets.events(),
        redemption_fee_ppk: 10, // 1%
    };
    let oracle_key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    OracleMint::new_in_memory(config, &[1u8; 64], oracle_key)
        .await
        .unwrap()
}

/// Blank outputs for `amount` in `unit`.
fn premint<E: Event>(om: &OracleMint<E>, unit: &CurrencyUnit, amount: u64) -> PreMintSecrets {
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
fn unblind<E: Event>(
    om: &OracleMint<E>,
    pre: &PreMintSecrets,
    sigs: Vec<BlindSignature>,
) -> Proofs {
    let keys = om.keys(&pre.keyset_id).unwrap();
    construct_proofs(sigs, pre.rs(), pre.secrets(), keys).unwrap()
}

fn total(proofs: &Proofs) -> u64 {
    proofs.iter().map(|p| u64::from(p.amount)).sum()
}

/// Stand-in for a Lightning deposit: the mint issues `amount` sat directly.
async fn deposit<E: Event>(om: &OracleMint<E>, amount: u64) -> Proofs {
    let pre = premint(om, &CurrencyUnit::Sat, amount);
    let sigs = om.issue_collateral(pre.blinded_messages()).await.unwrap();
    unblind(om, &pre, sigs)
}

/// Blank outputs for a complete set of `amount` in every outcome of `id`.
fn premint_set<E: Event>(om: &OracleMint<E>, id: &str, amount: u64) -> Vec<PreMintSecrets> {
    om.market(id)
        .unwrap()
        .units()
        .iter()
        .map(|u| premint(om, u, amount))
        .collect()
}

async fn split<E: Event>(om: &OracleMint<E>, id: &str, sats: Proofs, amount: u64) -> Vec<Proofs> {
    let pres = premint_set(om, id, amount);
    let sigs = om
        .split(
            id,
            sats,
            pres.iter().map(|p| p.blinded_messages()).collect(),
        )
        .await
        .unwrap();
    pres.iter()
        .zip(sigs)
        .map(|(pre, s)| unblind(om, pre, s))
        .collect()
}

#[tokio::test]
async fn split_merge_resolve_redeem() {
    let mut om = setup().await;
    let span = span();
    let id = &span.id();
    assert_eq!(om.market(id).unwrap().outcomes(), 5);

    // Deposit 100 sat and split into 100 of each of the 5 buckets.
    let sats = deposit(&om, 100).await;
    let set = split(&om, id, sats.clone(), 100).await;
    assert_eq!(set.len(), 5);
    assert!(set.iter().all(|p| total(p) == 100));

    // The same collateral cannot be split twice.
    let pres = premint_set(&om, id, 100);
    let err = om
        .split(
            id,
            sats,
            pres.iter().map(|p| p.blinded_messages()).collect(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::AlreadySpent), "{err:?}");

    // A partial set can't be split or merged.
    let pres = premint_set(&om, id, 10);
    let err = om
        .split(
            id,
            deposit(&om, 10).await,
            pres.iter().take(4).map(|p| p.blinded_messages()).collect(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::WrongSetSize { .. }), "{err:?}");

    // Merge a second complete set back into sat before resolution.
    let set_b = split(&om, id, deposit(&om, 50).await, 50).await;
    let out = premint(&om, &CurrencyUnit::Sat, 50);
    let sigs = om.merge(id, set_b, out.blinded_messages()).await.unwrap();
    assert_eq!(total(&unblind(&om, &out, sigs)), 50);

    // Redemption is closed before resolution.
    let out = premint(&om, &CurrencyUnit::Sat, 99);
    let err = om
        .redeem(id, set[3].clone(), out.blinded_messages())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotResolved(_)), "{err:?}");

    // The epoch-486 market can't resolve until epoch 486's first block,
    // which sets its difficulty, exists.
    let early = StaticDifficulty::from_pairs([(485 * 2016, BITS_START)]);
    let err = om.resolve(id, &early).await.unwrap_err();
    assert!(
        matches!(err, Error::BlockNotAvailable(h) if h == 486 * 2016),
        "{err:?}"
    );

    // Difficulty rose ~3%: bucket 3 (+1% .. +5%) wins.
    let source = StaticDifficulty::from_pairs([
        (span.start_height(), BITS_START),
        (span.end_height(), BITS_UP3),
    ]);
    let att = om.resolve(id, &source).await.unwrap();
    assert_eq!(att.outcome, 3);
    // Baseline is epoch 485's difficulty; the outcome is epoch 486's.
    assert_eq!(att.evidence.start_height, 485 * 2016);
    assert_eq!(att.evidence.end_height, 486 * 2016);
    let ppm = att.evidence.log_change_ppm().unwrap();
    assert!((28_000..29_000).contains(&ppm), "{ppm}");
    att.verify().unwrap();
    assert_eq!(att.oracle_pubkey, om.oracle_pubkey());

    // Tampering breaks the signature.
    let mut forged = att.clone();
    forged.outcome = 2;
    assert!(forged.verify().is_err());

    // Keysets are retired: no new claims in this market.
    let unit = om.market(id).unwrap().unit(0);
    assert!(om.active_keyset(&unit).is_none());

    // A losing bucket cannot redeem.
    let err = om
        .redeem(id, set[2].clone(), out.blinded_messages())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::WrongUnit { .. }), "{err:?}");

    // The winning bucket redeems 100 - 1% fee = 99 sat.
    let sigs = om
        .redeem(id, set[3].clone(), out.blinded_messages())
        .await
        .unwrap();
    assert_eq!(total(&unblind(&om, &out, sigs)), 99);
}

#[tokio::test]
async fn multi_epoch_span_settles_on_total_change() {
    let mut om = setup().await;
    let span = multi();
    let id = &span.id();
    // Three-epoch span uses its own wider edges.
    assert_eq!(
        Vec::<i32>::from(om.market(id).unwrap().buckets.clone()),
        vec![-1500, -300, 300, 1500]
    );

    // Intermediate retargets don't matter; only the span's endpoints do.
    // ~+10% over the span falls in bucket 3 (+3% .. +15%).
    let source = StaticDifficulty::from_pairs([
        (span.start_height(), BITS_START),
        (span.end_height(), BITS_UP10),
    ]);
    let att = om.resolve(id, &source).await.unwrap();
    assert_eq!(att.outcome, 3);
    att.verify().unwrap();

    let json = serde_json::to_string(&att).unwrap();
    let back: Attestation<DifficultyEvent> = serde_json::from_str(&json).unwrap();
    assert_eq!(back, att);
    back.verify().unwrap();
}

#[tokio::test]
async fn up_down_is_one_edge_at_zero() {
    let config = OracleConfig {
        events: vec![DifficultyEvent::new(span(), BucketScheme::up_down())],
        redemption_fee_ppk: 0,
    };
    let key = Keypair::from_seckey_slice(&SECP256K1, &[9u8; 32]).unwrap();
    let mut om = OracleMint::new_in_memory(config, &[2u8; 64], key)
        .await
        .unwrap();
    let span = span();
    // Flat retarget: bucket 0 (DOWN).
    let source = StaticDifficulty::from_pairs([
        (span.start_height(), BITS_START),
        (span.end_height(), BITS_START),
    ]);
    assert_eq!(om.resolve(&span.id(), &source).await.unwrap().outcome, 0);
}

#[tokio::test]
async fn categorical_event_on_the_same_core() {
    let event =
        Categorical::new("cup-final", "Who wins the final?", ["Home", "Away", "Draw"]).unwrap();
    let config = OracleConfig {
        events: vec![event.clone()],
        redemption_fee_ppk: 20, // 2%
    };
    let key = Keypair::from_seckey_slice(&SECP256K1, &[3u8; 32]).unwrap();
    let mut om = OracleMint::new_in_memory(config, &[4u8; 64], key)
        .await
        .unwrap();
    let id = "cup-final";
    assert_eq!(om.market(id).unwrap().unit(2).to_string(), "cup-final_b2");

    let set = split(&om, id, deposit(&om, 50).await, 50).await;
    assert_eq!(set.len(), 3);

    // The oracle can't declare an outcome that doesn't exist.
    assert!(matches!(
        om.resolve_with(id, 3).unwrap_err(),
        Error::BadOutcome(3)
    ));

    let att = om.resolve_with(id, 1).unwrap();
    assert_eq!(att.outcome, 1);
    assert_eq!(att.event.describe(att.outcome), "Away");
    att.verify().unwrap();
    assert!(matches!(
        om.resolve_with(id, 0).unwrap_err(),
        Error::AlreadyResolved(_)
    ));

    let json = serde_json::to_string(&att).unwrap();
    let back: Attestation<Categorical> = serde_json::from_str(&json).unwrap();
    back.verify().unwrap();

    // "Away" redeems 50 - 2% = 49 sat.
    let out = premint(&om, &CurrencyUnit::Sat, 49);
    let sigs = om
        .redeem(id, set[1].clone(), out.blinded_messages())
        .await
        .unwrap();
    assert_eq!(total(&unblind(&om, &out, sigs)), 49);
}

#[tokio::test]
async fn rejects_duplicate_event_ids() {
    let a = Categorical::yes_no("x", "Q1?").unwrap();
    let b = Categorical::yes_no("x", "Q2?").unwrap();
    let config = OracleConfig {
        events: vec![a, b],
        redemption_fee_ppk: 0,
    };
    let key = Keypair::from_seckey_slice(&SECP256K1, &[5u8; 32]).unwrap();
    let err = OracleMint::new_in_memory(config, &[6u8; 64], key)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Error::BadEvent(_)), "{err:?}");
}
