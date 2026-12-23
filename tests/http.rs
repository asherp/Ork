//! The HTTP clients against canned local servers: chain data (Esplora and
//! node JSON-RPC) and a collateral mint.
#![cfg(all(feature = "chain", feature = "http-mint"))]

mod common;

use std::sync::Arc;

use common::http::{serve, Route};
use ork::cdk_common::nuts::{CurrencyUnit, KeySetInfo, KeysResponse, KeysetResponse};
use ork::chain::{Chain, RpcAuth, TESTNET4, TESTNET5};
use ork::difficulty::{DifficultyEvent, DifficultySource, Span};
use ork::http_mint::HttpMint;
use ork::{BucketScheme, CollateralMint, Error, Feed};

const H0: &str = TESTNET5.genesis_hash;
const H2016: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const H4032: &str = "2222222222222222222222222222222222222222222222222222222222222222";

/// A testnet 5 with tip `tip`: epoch 1 at minimum difficulty, epoch 2 at
/// four times that (target a quarter).
fn esplora(tip: u32) -> Arc<Route> {
    Arc::new(move |_, path, _| match path {
        "/api/blocks/tip/height" => (200, tip.to_string()),
        "/api/block-height/0" => (200, H0.into()),
        "/api/block-height/2016" => (200, H2016.into()),
        "/api/block-height/4032" if tip >= 4032 => (200, H4032.into()),
        p if p.starts_with("/api/block-height/") => (404, "Block not found".into()),
        p if p == format!("/api/block/{H2016}") => (200, r#"{"bits": 437256191}"#.into()),
        p if p == format!("/api/block/{H4032}") => (200, r#"{"bits": 436469759}"#.into()),
        _ => (404, "not found".into()),
    })
}

#[tokio::test]
async fn esplora_source_settles_testnet5_epochs() {
    let base = serve(esplora(4040)).await;
    let chain = Chain::esplora(format!("{base}/api/")).with_confirmations(6);
    chain.check_network(&TESTNET5).await.unwrap();
    assert!(matches!(
        chain.check_network(&TESTNET4).await,
        Err(Error::Chain(_))
    ));
    assert_eq!(chain.tip_epoch().await.unwrap(), 2);
    assert_eq!(chain.bits_at(2016).await.unwrap(), TESTNET5.pow_limit_bits);

    // Epoch 2's difficulty is four times epoch 1's: a +13863 bps log change.
    let event = DifficultyEvent::new(
        Span::epoch(2).unwrap(),
        BucketScheme::from_bps(&[0, 10_000, 20_000]).unwrap(),
    );
    let ev = chain.evidence(&event).await.unwrap();
    assert_eq!((ev.start_height, ev.end_height), (2016, 4032));
    assert_eq!(ork::Event::settle(&event, &ev).unwrap(), 2);
}

#[tokio::test]
async fn esplora_waits_for_confirmations() {
    // Block 4032 exists but has only 4 confirmations.
    let base = serve(esplora(4035)).await;
    let chain = Chain::esplora(format!("{base}/api")).with_confirmations(6);
    assert!(matches!(
        chain.bits_at(4032).await,
        Err(Error::BlockNotAvailable(4032))
    ));
    let chain = chain.with_confirmations(4);
    assert_eq!(chain.bits_at(4032).await.unwrap(), 0x1a03ffff);
    assert!(matches!(
        chain.bits_at(6048).await,
        Err(Error::BlockNotAvailable(6048))
    ));
}

#[tokio::test]
async fn core_rpc_source() {
    let route: Arc<Route> = Arc::new(|method, _, body| {
        assert_eq!(method, "POST");
        let req: serde_json::Value = serde_json::from_str(body).unwrap();
        let result = match req["method"].as_str().unwrap() {
            "getblockcount" => serde_json::json!(4100),
            "getblockhash" => match req["params"][0].as_u64().unwrap() {
                0 => serde_json::json!(H0),
                2016 => serde_json::json!(H2016),
                _ => {
                    return (
                        500,
                        r#"{"result":null,"error":{"code":-8,"message":"Block height out of range"},"id":"ork"}"#.into(),
                    )
                }
            },
            "getblockheader" => serde_json::json!({ "bits": "1a0fffff" }),
            m => panic!("unexpected {m}"),
        };
        (
            200,
            serde_json::json!({"result": result, "error": null, "id": "ork"}).to_string(),
        )
    });
    let url = serve(route).await;
    let chain = Chain::core_rpc(url, RpcAuth::UserPass("u".into(), "p".into()));
    chain.check_network(&TESTNET5).await.unwrap();
    assert_eq!(chain.tip_height().await.unwrap(), 4100);
    assert_eq!(chain.bits_at(2016).await.unwrap(), 0x1a0fffff);
    assert!(matches!(
        chain.bits_at(3000).await,
        Err(Error::BlockNotAvailable(3000))
    ));
}

#[tokio::test]
async fn http_mint_speaks_nut_json() {
    let mint = common::TestMint::new().await;
    let id = mint.id;
    let keys = mint.keys.clone();
    let route: Arc<Route> = Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/v1/keysets") => (
            200,
            serde_json::to_string(&KeysetResponse {
                keysets: vec![KeySetInfo {
                    id,
                    unit: CurrencyUnit::Sat,
                    active: true,
                    input_fee_ppk: 100,
                    final_expiry: None,
                }],
            })
            .unwrap(),
        ),
        ("GET", p) if p == format!("/v1/keys/{id}") => (
            200,
            serde_json::to_string(&KeysResponse {
                keysets: vec![ork::cdk_common::nuts::KeySet {
                    id,
                    unit: CurrencyUnit::Sat,
                    active: Some(true),
                    keys: keys.clone(),
                    input_fee_ppk: 100,
                    final_expiry: None,
                }],
            })
            .unwrap(),
        ),
        ("POST", "/v1/swap") => (
            400,
            r#"{"detail":"Token already spent.","code":11001}"#.into(),
        ),
        _ => (404, "{}".into()),
    });
    let url = serve(route).await;
    let http = HttpMint::new(format!("{url}/"));
    assert_eq!(http.url(), url);
    let infos = http.keysets().await.unwrap();
    assert_eq!(infos[0].id, mint.id);
    assert_eq!(http.keys(mint.id).await.unwrap(), mint.keys);
    let err = http
        .swap(ork::cdk_common::nuts::SwapRequest::new(vec![], vec![]))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Token already spent"), "{err}");
}

#[tokio::test]
async fn quorum_needs_every_source_to_agree() {
    use ork::chain::Quorum;
    let a = serve(esplora(4040)).await;
    let b = serve(esplora(4100)).await;
    // A third source that lies about block 4032's difficulty.
    let liar: Arc<Route> = Arc::new(|m, path, body| {
        if path == format!("/api/block/{H4032}") {
            return (200, r#"{"bits": 437256191}"#.into());
        }
        esplora(4040)(m, path, body)
    });
    let c = serve(liar).await;
    let src = |base: &str| Chain::esplora(format!("{base}/api")).with_confirmations(6);

    let honest = Quorum::new(vec![src(&a), src(&b)]).unwrap();
    honest.check_network(&TESTNET5).await.unwrap();
    assert_eq!(honest.tip_height().await.unwrap(), 4040, "lowest tip");
    assert_eq!(honest.bits_at(4032).await.unwrap(), 0x1a03ffff);

    let mixed = Quorum::new(vec![src(&a), src(&c)]).unwrap();
    assert!(matches!(mixed.bits_at(2016).await, Ok(0x1a0fffff)));
    let e = mixed.bits_at(4032).await.unwrap_err();
    assert!(e.to_string().contains("disagree"), "{e}");
    assert!(Quorum::new(vec![]).is_err());
}
