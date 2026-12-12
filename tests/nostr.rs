//! Nostr events (`nostr` feature): build every public event an oracle
//! publishes and check that the parsers accept them and reject tampering.
#![cfg(feature = "nostr")]

use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::SECP256K1;
use ork::cdk_common;
use ork::nostr::{self as on, Endpoints, Pool, ResolvesAt};
use ork::{Attestation, Categorical, Event, OracleConfig, OracleMint};

use ork::nostr::sdk::{EventBuilder, Keys, Kind, RelayUrl, Tag, TagKind};

fn question() -> Categorical {
    Categorical::new(
        "wc2026-final",
        "Who wins the 2026 World Cup final?",
        ["Home", "Away", "Draw after extra time"],
    )
    .unwrap()
}

async fn setup() -> (OracleMint<Categorical>, Keys, Keypair) {
    let att_key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    let config = OracleConfig {
        events: vec![question()],
        redemption_fee_ppk: 10,
    };
    let om = OracleMint::new_in_memory(config, &[1u8; 64], att_key)
        .await
        .unwrap();
    (om, Keys::generate(), att_key)
}

fn pool(om: &OracleMint<Categorical>) -> Pool {
    let ev = question();
    Pool {
        pool: "https://mint.example|sat".into(),
        keysets: ev
            .units()
            .iter()
            .map(|u| om.active_keyset(u).unwrap().0)
            .collect(),
    }
}

#[tokio::test]
async fn profile_names_the_attestation_key() {
    let (om, identity, _) = setup().await;
    let ev = on::profile(
        &identity,
        "Test oracle",
        "testing",
        &om.oracle_pubkey(),
        1_765_500_000,
    )
    .unwrap();
    assert_eq!(ev.kind, Kind::Metadata);
    let ork = on::attestation_key_from_profile(&ev, &identity.public_key()).unwrap();
    assert_eq!(ork.attestation_pubkey, om.oracle_pubkey().to_string());
    assert_eq!(ork.since, 1_765_500_000);
    // Another identity's profile is refused.
    assert!(on::attestation_key_from_profile(&ev, &Keys::generate().public_key()).is_err());
}

#[tokio::test]
async fn announcement_uses_a_nostr_address() {
    let (_, identity, _) = setup().await;
    let endpoints = Endpoints {
        relays: vec![RelayUrl::parse("wss://relay.example").unwrap()],
        urls: vec!["http://abc.onion".into()],
    };
    let info = serde_json::json!({"name": "Test oracle"});
    let ev = on::announcement(
        &identity,
        "02ab",
        &endpoints,
        &[1, 2, 3, 7],
        "mainnet",
        &info,
    )
    .unwrap();
    assert_eq!(ev.kind, Kind::from(on::ANNOUNCE_KIND));
    let u: Vec<&str> = ev
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|s| s[0] == "u")
        .map(|s| s[1].as_str())
        .collect();
    assert_eq!(u.len(), 2);
    assert!(u[0].starts_with("nostr:nprofile1"));
    assert_eq!(u[1], "http://abc.onion");

    let rec = on::collateral_recommendation(&identity, "https://mint.example", "mainnet").unwrap();
    assert_eq!(rec.kind, Kind::from(on::RECOMMEND_KIND));
    assert_eq!(rec.tags.identifier(), Some("https://mint.example"));
}

#[tokio::test]
async fn market_and_keysets_round_trip() {
    let (om, identity, _) = setup().await;
    let me = identity.public_key();
    let ev = on::market(
        &identity,
        &question(),
        vec![pool(&om)],
        Some(ResolvesAt::UnixTime(1_784_000_000)),
    )
    .unwrap();
    assert_eq!(ev.tags.identifier(), Some("ork/market/wc2026-final"));
    let content = on::parse_market::<Categorical>(&ev, &me).unwrap();
    assert_eq!(content.event, question());
    assert_eq!(content.outcomes[2], "Draw after extra time");
    assert_eq!(content.terms, question().terms());

    for id in &content.pools[0].keysets {
        let ks = om.keyset(id).unwrap();
        let kev = on::keyset(&identity, &ks).unwrap();
        assert_eq!(on::parse_keyset(&kev, &me).unwrap().id, *id);
    }

    // A pool with the wrong number of keysets is refused.
    let mut short = pool(&om);
    short.keysets.pop();
    assert!(on::market(&identity, &question(), vec![short], None).is_err());

    // Content that disagrees with its embedded event is refused.
    let mut content = content;
    content.terms.push_str(" (edited)");
    let forged = EventBuilder::new(
        Kind::from(on::APP_DATA_KIND),
        serde_json::to_string(&content).unwrap(),
    )
    .tag(Tag::identifier("ork/market/wc2026-final"))
    .sign_with_keys(&identity)
    .unwrap();
    assert!(on::parse_market::<Categorical>(&forged, &me).is_err());
}

#[tokio::test]
async fn keyset_with_swapped_keys_is_refused() {
    let (om, identity, _) = setup().await;
    let ids = pool(&om).keysets;
    let mut ks = om.keyset(&ids[0]).unwrap();
    ks.keys = om.keyset(&ids[1]).unwrap().keys;
    assert!(on::keyset(&identity, &ks).is_err());
    // Even if signed by hand, the parser rejects it.
    let forged = EventBuilder::new(
        Kind::from(on::APP_DATA_KIND),
        serde_json::to_string(&ks).unwrap(),
    )
    .tag(Tag::identifier(on::keyset_d(&ks.id)))
    .sign_with_keys(&identity)
    .unwrap();
    assert!(on::parse_keyset(&forged, &identity.public_key()).is_err());
}

#[tokio::test]
async fn attestation_note_round_trips_and_rejects_tampering() {
    let (om, identity, att_key) = setup().await;
    let me = identity.public_key();
    let market = on::market(&identity, &question(), vec![pool(&om)], None).unwrap();
    let att = Attestation::sign(&att_key, &question(), 1, 1_784_000_100).unwrap();

    let note = on::attestation(&identity, &att, market.id).unwrap();
    assert_eq!(note.kind, Kind::TextNote);
    assert!(note.content.contains("wc2026-final resolved: Away"));
    let back = on::parse_attestation::<Categorical>(&note, &me).unwrap();
    assert_eq!(back, att);
    assert_eq!(back.oracle_pubkey, om.oracle_pubkey());

    // Wrong author.
    let other = Keys::generate();
    let stolen = on::attestation(&other, &att, market.id).unwrap();
    assert!(on::parse_attestation::<Categorical>(&stolen, &me).is_err());

    // Outcome tag that disagrees with the signed payload.
    let mut tags: Vec<Tag> = note
        .tags
        .iter()
        .filter(|t| t.as_slice()[0] != "outcome")
        .cloned()
        .collect();
    tags.push(Tag::custom(TagKind::custom("outcome"), ["0"]));
    let lying = EventBuilder::new(Kind::TextNote, note.content.clone())
        .tags(tags)
        .sign_with_keys(&identity)
        .unwrap();
    assert!(on::parse_attestation::<Categorical>(&lying, &me).is_err());

    // Payload whose inner signature no longer matches.
    let mut bent = att.clone();
    bent.outcome = 0;
    let json = serde_json::to_string(&bent).unwrap();
    let tags: Vec<Tag> = note
        .tags
        .iter()
        .map(|t| {
            if t.as_slice()[0] == on::PAYLOAD_TAG {
                Tag::custom(TagKind::custom(on::PAYLOAD_TAG), [json.clone()])
            } else if t.as_slice()[0] == "outcome" {
                Tag::custom(TagKind::custom("outcome"), ["0"])
            } else {
                t.clone()
            }
        })
        .collect();
    let forged = EventBuilder::new(Kind::TextNote, note.content.clone())
        .tags(tags)
        .sign_with_keys(&identity)
        .unwrap();
    assert!(on::parse_attestation::<Categorical>(&forged, &me).is_err());
}
