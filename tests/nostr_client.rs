//! The wallet side over Nostr (`nostr-client`, `cdk-wallet`): the
//! [`NostrConnector`] against a real [`Server`] through an in-process
//! relay, then CDK's `MintConnector` on top of it. No HTTP anywhere.
#![cfg(all(feature = "nostr-server", feature = "cdk-wallet"))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{
    CheckStateRequest, CurrencyUnit, Proofs, RestoreRequest, State, SwapRequest,
};
use cdk_common::SECP256K1;
use common::{premint, total, Handle, TestMint, FEE_PPK};
use nostr_relay_builder::MockRelay;
use ork::cdk_common;
use ork::nostr::client::{parse_uri, ClientConfig, NostrConnector};
use ork::nostr::sdk::Keys;
use ork::nostr::server::{Config, Server};
use ork::nostr::wallet::cdk::wallet::MintConnector;
use ork::nostr::Error;
use ork::rpc::{codes, MergeRequest, RedeemRequest, SplitRequest};
use ork::{Categorical, Event, OracleConfig, OracleMint, Pool};

const MARKET: &str = "ships-q1";

fn question() -> Categorical {
    Categorical::yes_no(MARKET, "Does the release ship in Q1?").unwrap()
}

struct Setup {
    _relay: MockRelay,
    server: Arc<Server<Categorical, Handle>>,
    mint: Arc<TestMint>,
    wallet: NostrConnector,
}

async fn setup() -> Setup {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await;
    let mint = TestMint::new().await;
    let att_key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    let om = OracleMint::new_in_memory(
        OracleConfig {
            events: vec![question()],
            redemption_fee_ppk: 10,
        },
        &[1u8; 64],
        att_key,
    )
    .await
    .unwrap();
    let pool = Pool::new(Handle(mint.clone()), CurrencyUnit::Sat);
    let server = Server::new(
        Keys::generate(),
        om,
        pool,
        Config::new("test oracle", vec![url.clone()]),
    )
    .await
    .unwrap();
    server.publish().await.unwrap();
    tokio::spawn(server.clone().run());
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The wallet knows the oracle only by its nostr: address.
    let uri = ork::nostr::nostr_uri(&server.public_key(), &[url]).unwrap();
    let config = ClientConfig {
        timeout: Duration::from_secs(3),
        fetch_timeout: Duration::from_secs(3),
        ..Default::default()
    };
    let wallet = NostrConnector::from_uri(&uri, vec![], config)
        .await
        .unwrap();
    Setup {
        _relay: relay,
        server,
        mint,
        wallet,
    }
}

#[tokio::test]
async fn wallet_lifecycle_over_nostr() {
    let s = setup().await;
    let w = &s.wallet;
    assert_eq!(w.oracle(), s.server.public_key());

    // Info parses as NUT-06 (the pubkey is the identity as a 33-byte key)
    // and carries the ork section.
    let info = w.info().await.unwrap();
    assert_eq!(info.name.as_deref(), Some("test oracle"));
    let json = w.info_json().await.unwrap();
    assert_eq!(json["ork"]["markets"][0], MARKET);

    // Read the market from the oracle's published events, and check its
    // keysets against both the request channel and the published keysets.
    let (market_event, market) = w.market::<Categorical>(MARKET).await.unwrap();
    assert_eq!(w.markets::<Categorical>().await.unwrap()[0].0, market_event);
    let ids = market.pools[0].keysets.clone();
    let keysets = w.keysets().await.unwrap();
    for id in &ids {
        assert!(keysets.keysets.iter().any(|k| &k.id == id));
        let ks = w.keyset(*id).await.unwrap();
        assert_eq!(ks.keys, w.published_keyset(id).await.unwrap().keys);
    }
    let keys_of = |i: usize| {
        let ids = ids.clone();
        async move { w.keyset(ids[i]).await.unwrap().keys }
    };
    let (no_keys, yes_keys) = (keys_of(0).await, keys_of(1).await);

    // Split 1000 sat into 999 NO + 999 YES.
    let coins = s.mint.issue(1000).await;
    let n = 1000 - (coins.len() as u64 * FEE_PPK).div_ceil(1000);
    let pres: Vec<_> = ids.iter().map(|id| premint(*id, n)).collect();
    let r = w
        .split(&SplitRequest {
            market: MARKET.into(),
            inputs: coins,
            outputs: pres.iter().map(|p| p.blinded_messages()).collect(),
        })
        .await
        .unwrap();
    let mut set: Vec<Proofs> = pres
        .iter()
        .zip(r.signatures)
        .zip([&no_keys, &yes_keys])
        .map(|((p, sig), keys)| construct_proofs(sig, p.rs(), p.secrets(), keys).unwrap())
        .collect();

    // Restore finds the YES signatures again from the blinded messages.
    let restored = w
        .restore(&RestoreRequest {
            outputs: pres[1].blinded_messages(),
        })
        .await
        .unwrap();
    assert_eq!(restored.signatures.len(), set[1].len());

    // Swap the YES claims for fresh ones; the old ones show as spent.
    let fresh = premint(ids[1], n);
    let r = w
        .swap(&SwapRequest::new(set[1].clone(), fresh.blinded_messages()))
        .await
        .unwrap();
    let old_ys: Vec<_> = set[1].iter().map(|p| p.y().unwrap()).collect();
    set[1] = construct_proofs(r.signatures, fresh.rs(), fresh.secrets(), &yes_keys).unwrap();
    let states = w
        .check_state(&CheckStateRequest { ys: old_ys })
        .await
        .unwrap();
    assert!(states.states.iter().all(|s| s.state == State::Spent));

    // Quote a merge, naming the pool explicitly.
    let q = w
        .payout_quote(MARKET, n, Some("collateral.test"), Some(CurrencyUnit::Sat))
        .await
        .unwrap();
    // A pool the oracle doesn't have is refused with its own code.
    match w.payout_quote(MARKET, n, Some("other.mint"), None).await {
        Err(Error::Response(e)) => assert_eq!(e.code.to_code(), codes::UNKNOWN_POOL),
        other => panic!("expected unknown pool, got {other:?}"),
    }

    // Split a second set and merge it back before resolution.
    let coins = s.mint.issue(200).await;
    let m = 200 - (coins.len() as u64 * FEE_PPK).div_ceil(1000);
    let pres2: Vec<_> = ids.iter().map(|id| premint(*id, m)).collect();
    let r = w
        .split(&SplitRequest {
            market: MARKET.into(),
            inputs: coins,
            outputs: pres2.iter().map(|p| p.blinded_messages()).collect(),
        })
        .await
        .unwrap();
    let set2: Vec<Proofs> = pres2
        .iter()
        .zip(r.signatures)
        .zip([&no_keys, &yes_keys])
        .map(|((p, sig), keys)| construct_proofs(sig, p.rs(), p.secrets(), keys).unwrap())
        .collect();
    let mq = w.payout_quote(MARKET, m, None, None).await.unwrap();
    assert_eq!(mq.keyset_id, s.mint.id);
    let out = premint(mq.keyset_id, mq.payout);
    let paid = w
        .merge(&MergeRequest {
            market: MARKET.into(),
            inputs: set2,
            outputs: out.blinded_messages(),
        })
        .await
        .unwrap();
    let coins = construct_proofs(paid.signatures, out.rs(), out.secrets(), &s.mint.keys).unwrap();
    assert_eq!(total(&coins), mq.payout);
    assert!(q.payout <= n);

    // Resolve YES; the wallet reads the attestation from the feed and
    // checks it against the attestation key on the profile.
    s.server.resolve_with(MARKET, 1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let atts = w.attestations::<Categorical>(MARKET).await.unwrap();
    assert_eq!(atts.len(), 1);
    assert_eq!(atts[0].outcome, 1);
    assert_eq!(atts[0].event.outcomes(), 2);
    let key = w.attestation_key().await.unwrap();
    assert_eq!(key.attestation_pubkey, atts[0].oracle_pubkey.to_string());

    // Redeem YES for collateral relayed from the collateral mint.
    let q = w
        .payout_quote(MARKET, total(&set[1]), None, None)
        .await
        .unwrap();
    let out = premint(q.keyset_id, q.payout);
    let paid = w
        .redeem(&RedeemRequest {
            market: MARKET.into(),
            inputs: set[1].clone(),
            outputs: out.blinded_messages(),
        })
        .await
        .unwrap();
    let coins = construct_proofs(paid.signatures, out.rs(), out.secrets(), &s.mint.keys).unwrap();
    assert_eq!(total(&coins), q.payout);

    // Retrying the identical redemption gets the same answer from the
    // oracle's cache, not "already spent".
    let again = w
        .redeem(&RedeemRequest {
            market: MARKET.into(),
            inputs: set[1].clone(),
            outputs: out.blinded_messages(),
        })
        .await
        .unwrap();
    assert_eq!(again.signatures.len(), coins.len());

    // NO claims don't redeem; the NUT error comes through as such.
    let e = w
        .redeem(&RedeemRequest {
            market: MARKET.into(),
            inputs: set[0].clone(),
            outputs: premint(q.keyset_id, 5).blinded_messages(),
        })
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Response(_)), "{e}");
}

#[tokio::test]
async fn cdk_mint_connector_over_nostr() {
    let s = setup().await;
    let w = &s.wallet;
    let c: &(dyn MintConnector + Send + Sync) = w;

    // The wallet's mint url round-trips to the same oracle and relays.
    let url = w.mint_url().unwrap();
    assert!(url.to_string().starts_with("nostr://nprofile1"), "{url}");
    let (pk, relays) = parse_uri(&url.to_string()).unwrap();
    assert_eq!(pk, w.oracle());
    assert_eq!(relays, w.relays());

    // NUT calls through CDK's trait.
    let info = c.get_mint_info().await.unwrap();
    assert!(info.pubkey.is_some());
    let keysets = c.get_mint_keysets().await.unwrap();
    let id = keysets.keysets[0].id;
    assert_eq!(c.get_mint_keyset(id).await.unwrap().id, id);
    assert!(!c.get_mint_keys().await.unwrap().is_empty());

    // A swap with an unknown keyset fails with CDK's own error.
    let pre = premint(s.mint.id, 4);
    let coins = s.mint.issue(4).await;
    let e = c
        .post_swap(SwapRequest::new(coins, pre.blinded_messages()))
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            cdk_common::Error::UnknownKeySet | cdk_common::Error::UnknownErrorResponse(_)
        ),
        "{e:?}"
    );

    // The oracle takes no Lightning: a mint quote is "not implemented".
    let e = c
        .get_mint_quote_status(
            cdk_common::nuts::PaymentMethod::Known(cdk_common::nuts::nut00::KnownMethod::Bolt11),
            "q1",
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains(&codes::NOT_IMPLEMENTED.to_string()),
        "{e}"
    );

    // No WebSocket subscriptions: the wallet polls instead.
    assert!(c.connect_websocket("ws://x", &[]).await.is_err());
}

#[tokio::test]
async fn unanswered_requests_time_out() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await;
    let nobody = Keys::generate().public_key();
    let w = NostrConnector::new(
        nobody,
        vec![url],
        ClientConfig {
            timeout: Duration::from_millis(300),
            attempts: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(w.info().await, Err(Error::Timeout)));
}

#[tokio::test]
async fn cdk_wallet_receives_claims_over_nostr() {
    use ork::nostr::wallet::cdk::nuts::Token;
    use ork::nostr::wallet::cdk::wallet::{ReceiveOptions, WalletBuilder};

    let s = setup().await;
    let w = &s.wallet;
    let (_, market) = w.market::<Categorical>(MARKET).await.unwrap();
    let ids = market.pools[0].keysets.clone();
    let yes_keys = w.keyset(ids[1]).await.unwrap();

    // Split and keep the YES claims to pass on.
    let coins = s.mint.issue(100).await;
    let n = 100 - (coins.len() as u64 * FEE_PPK).div_ceil(1000);
    let pres: Vec<_> = ids.iter().map(|id| premint(*id, n)).collect();
    let r = w
        .split(&SplitRequest {
            market: MARKET.into(),
            inputs: coins,
            outputs: pres.iter().map(|p| p.blinded_messages()).collect(),
        })
        .await
        .unwrap();
    let yes = construct_proofs(
        r.signatures[1].clone(),
        pres[1].rs(),
        pres[1].secrets(),
        &yes_keys.keys,
    )
    .unwrap();

    // An unmodified CDK wallet, given only the connector, receives them as
    // an ordinary token: it swaps them at the oracle over Nostr so the
    // sender can't spend them again (docs/NOSTR.md section 5.2).
    let db = cdk_sqlite::wallet::memory::empty().await.unwrap();
    let mint_url = w.mint_url().unwrap();
    let wallet = WalletBuilder::new()
        .mint_url(mint_url.clone())
        .unit(yes_keys.unit.clone())
        .localstore(Arc::new(db))
        .seed([3u8; 64])
        .client(w.clone())
        .build()
        .unwrap();
    let token = Token::new(mint_url, yes, None, yes_keys.unit.clone());
    let got = wallet
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .unwrap();
    assert_eq!(u64::from(got), n);
    assert_eq!(u64::from(wallet.total_balance().await.unwrap()), n);
}
