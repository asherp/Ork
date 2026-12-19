//! The oracle served over Nostr (`nostr-server` feature): an in-process
//! relay, the server, and a client that only ever talks to the relay.
//! Split, swap, resolve and redeem with no HTTP anywhere.
#![cfg(feature = "nostr-server")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::{CurrencyUnit, KeysResponse, Proofs, SwapRequest, SwapResponse};
use cdk_common::SECP256K1;
use common::{premint, total, Handle, TestMint, FEE_PPK};
use nostr_relay_builder::MockRelay;
use nostr_sdk::{Client, RelayPoolNotification};
use ork::cdk_common;
use ork::nostr::sdk::{Filter, Keys, Kind, PublicKey, Timestamp};
use ork::nostr::server::{Config, Server};
use ork::nostr::{self as on};
use ork::rpc::{
    codes, PayoutResponse, RedeemRequest, Request, Response, SplitRequest, SplitResponse,
};
use ork::{Categorical, Event, OracleConfig, OracleMint, PayoutQuote, Pool};
use serde::de::DeserializeOwned;
use serde::Serialize;

const MARKET: &str = "ships-q1";

fn question() -> Categorical {
    Categorical::yes_no(MARKET, "Does the release ship in Q1?").unwrap()
}

struct Setup {
    _relay: MockRelay,
    server: Arc<Server<Categorical, Handle>>,
    mint: Arc<TestMint>,
    client: Client,
    oracle: PublicKey,
}

async fn setup(min_pow: u8) -> Setup {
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
    let mut config = Config::new("test oracle", vec![url.clone()]);
    config.min_pow = min_pow;
    let server = Server::new(Keys::generate(), om, pool, config)
        .await
        .unwrap();
    server.publish().await.unwrap();
    tokio::spawn(server.clone().run());

    // The user's side: a relay connection under a throwaway key. Each
    // request is signed by its own fresh key on top of that.
    let client = Client::new(Keys::generate());
    client.add_relay(url).await.unwrap();
    client.connect().await;
    client.wait_for_connection(Duration::from_secs(5)).await;
    let oracle = server.public_key();
    // Give the server's subscription a moment to register.
    tokio::time::sleep(Duration::from_millis(200)).await;
    Setup {
        _relay: relay,
        server,
        mint,
        client,
        oracle,
    }
}

impl Setup {
    /// One request over the relay, from a fresh key; waits for the reply.
    async fn raw(&self, req: &Request, pow: u8) -> Option<Response> {
        // Without asked-for work, re-sign until the id has no accidental
        // 8 bits of work (1 in 256 random ids do), so "no work" is real.
        let (me, event) = loop {
            let me = Keys::generate();
            let event = on::request(&me, &self.oracle, req, 60, pow).unwrap();
            if pow > 0 || !event.check_pow(8) {
                break (me, event);
            }
        };
        let mut notes = self.client.notifications();
        self.client
            .subscribe(
                Filter::new()
                    .kind(Kind::from(on::RESPONSE_KIND))
                    .author(self.oracle)
                    .event(event.id),
                None,
            )
            .await
            .unwrap();
        self.client.send_event(&event).await.unwrap();
        let wait = async {
            loop {
                if let Ok(RelayPoolNotification::Event { event: resp, .. }) = notes.recv().await {
                    if let Ok(r) = on::parse_response(&resp, &me, &self.oracle, &event.id) {
                        return r;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .ok()
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> Result<T, cdk_common::error::ErrorResponse> {
        self.raw(&Request::new(method, params).unwrap(), 0)
            .await
            .expect("a response")
            .into_result()
    }
}

#[tokio::test]
async fn split_swap_resolve_redeem_over_nostr() {
    let s = setup(0).await;
    let ev = question();

    // Public events are on the relay: profile, info, keysets, market.
    let published = s
        .client
        .fetch_events(Filter::new().author(s.oracle), Duration::from_secs(3))
        .await
        .unwrap();
    let kinds: Vec<u16> = published.iter().map(|e| e.kind.as_u16()).collect();
    for k in [0, 10002, 38172, 38000, 13194, 30078] {
        assert!(kinds.contains(&k), "kind {k} published: {kinds:?}");
    }
    let market = published
        .iter()
        .find(|e| e.tags.identifier() == Some(on::market_d(MARKET).as_str()))
        .unwrap();
    let content = on::parse_market::<Categorical>(market, &s.oracle).unwrap();
    let outcome_keysets = content.pools[0].keysets.clone();

    // Keys over the request channel agree with the published market.
    let keys: KeysResponse = s.call("v1/keys", &()).await.unwrap();
    for id in &outcome_keysets {
        assert!(keys.keysets.iter().any(|k| &k.id == id));
    }
    let keys_of = |id| {
        keys.keysets
            .iter()
            .find(|k| k.id == id)
            .unwrap()
            .keys
            .clone()
    };

    // Split 1000 sat of collateral into 999 YES + 999 NO.
    let coins = s.mint.issue(1000).await;
    let n = 1000 - (coins.len() as u64 * FEE_PPK).div_ceil(1000);
    let pres: Vec<_> = outcome_keysets.iter().map(|id| premint(*id, n)).collect();
    let r: SplitResponse = s
        .call(
            "ork/v1/split",
            &SplitRequest {
                market: MARKET.into(),
                inputs: coins,
                outputs: pres.iter().map(|p| p.blinded_messages()).collect(),
            },
        )
        .await
        .unwrap();
    let set: Vec<Proofs> = pres
        .iter()
        .zip(r.signatures)
        .map(|(p, sig)| construct_proofs(sig, p.rs(), p.secrets(), &keys_of(p.keyset_id)).unwrap())
        .collect();
    assert_eq!(ev.outcomes(), set.len());

    // Pass the YES claims on: swap them for fresh ones.
    let fresh = premint(outcome_keysets[1], n);
    let r: SwapResponse = s
        .call(
            "v1/swap",
            &SwapRequest::new(set[1].clone(), fresh.blinded_messages()),
        )
        .await
        .unwrap();
    let yes = construct_proofs(
        r.signatures,
        fresh.rs(),
        fresh.secrets(),
        &keys_of(outcome_keysets[1]),
    )
    .unwrap();

    // Resolve YES: the attestation note lands in the oracle's feed.
    let (att, note) = s.server.resolve_with(MARKET, 1).await.unwrap();
    assert_eq!(att.outcome, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let feed = s
        .client
        .fetch_events(
            Filter::new()
                .kind(Kind::from(on::NOTE_KIND))
                .author(s.oracle)
                .hashtag(on::ATTESTATION_HASHTAG),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    let got = feed
        .iter()
        .find(|e| e.id == note.id)
        .expect("attestation in feed");
    let parsed = on::parse_attestation::<Categorical>(got, &s.oracle).unwrap();
    assert_eq!(parsed.outcome, 1);

    // Redeem YES for collateral relayed from the collateral mint.
    let q: PayoutQuote = s
        .call(
            "ork/v1/payout_quote",
            &serde_json::json!({"market": MARKET, "amount": total(&yes)}),
        )
        .await
        .unwrap();
    let out = premint(q.keyset_id, q.payout);
    let paid: PayoutResponse = s
        .call(
            "ork/v1/redeem",
            &RedeemRequest {
                market: MARKET.into(),
                inputs: yes,
                outputs: out.blinded_messages(),
            },
        )
        .await
        .unwrap();
    let coins = construct_proofs(paid.signatures, out.rs(), out.secrets(), &s.mint.keys).unwrap();
    assert_eq!(total(&coins), q.payout);

    // NO claims don't redeem.
    let e = s
        .call::<PayoutResponse>(
            "ork/v1/redeem",
            &RedeemRequest {
                market: MARKET.into(),
                inputs: set[0].clone(),
                outputs: premint(q.keyset_id, 5).blinded_messages(),
            },
        )
        .await
        .unwrap_err();
    assert!(e.detail.contains("unit"), "{}", e.detail);
}

#[tokio::test]
async fn requests_are_checked() {
    let s = setup(8).await;
    let info = Request::new("v1/info", &()).unwrap();

    // Without the required work the request is dropped; with it, answered.
    assert!(s.raw(&info, 0).await.is_none());
    let r = s.raw(&info, 8).await.expect("answered");
    let v: serde_json::Value = r.into_result().unwrap();
    // NUT-06 pubkey: the mint key, a separate key from the Nostr identity.
    let mint_key = s.server.oracle().read().await.mint_pubkey().to_hex();
    assert_eq!(v["pubkey"], mint_key);
    assert!(!mint_key.contains(&s.oracle.to_hex()));

    // Not addressed to the oracle, or expired: dropped without a reply.
    let me = Keys::generate();
    let other = Keys::generate().public_key();
    let ev = on::request(&me, &other, &info, 60, 8).unwrap();
    assert!(s.server.handle(&ev).await.is_none());
    let expired = ork::nostr::sdk::EventBuilder::new(Kind::from(on::REQUEST_KIND), "x")
        .tags([
            ork::nostr::sdk::Tag::public_key(s.oracle),
            ork::nostr::sdk::Tag::expiration(Timestamp::from(1)),
        ])
        .pow(8)
        .sign_with_keys(&me)
        .unwrap();
    assert!(s.server.handle(&expired).await.is_none());

    // Garbage that decrypts gets a bad-request answer; unknown methods
    // get not-implemented (NWC clients that wander in).
    let r = s
        .raw(
            &Request {
                method: "pay_invoice".into(),
                params: serde_json::json!({"invoice": "lnbc1"}),
            },
            8,
        )
        .await
        .unwrap();
    assert_eq!(r.error.unwrap().code.to_code(), codes::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn markets_added_while_running_are_published_and_served() {
    let s = setup(0).await;
    let next = Categorical::yes_no("ships-q2", "Does the release ship in Q2?").unwrap();
    s.server.add_markets([next.clone()]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let info: serde_json::Value = s.call("v1/info", &()).await.unwrap();
    let markets = info["ork"]["markets"].as_array().unwrap();
    assert!(markets.iter().any(|m| m == "ships-q2"), "{info}");

    let published = s
        .client
        .fetch_events(
            Filter::new()
                .author(s.oracle)
                .identifier(on::market_d("ships-q2")),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    let market = published.iter().next().expect("new market published");
    let content = on::parse_market::<Categorical>(market, &s.oracle).unwrap();
    let keys: KeysResponse = s.call("v1/keys", &()).await.unwrap();
    for id in &content.pools[0].keysets {
        assert!(keys.keysets.iter().any(|k| &k.id == id));
    }

    // A resolution whose note didn't go out can be posted again.
    s.server
        .oracle()
        .write()
        .await
        .resolve_with("ships-q2", 0)
        .unwrap();
    let note = s.server.post_attestation("ships-q2").await.unwrap();
    let parsed = on::parse_attestation::<Categorical>(&note, &s.oracle).unwrap();
    assert_eq!(parsed.outcome, 0);
    assert!(
        s.server.post_attestation(MARKET).await.is_err(),
        "not resolved"
    );
}
