//! `orkd` against a real ork oracle over an in-process relay: receive
//! outcome claims through the control socket, send them on to a second
//! daemon, restart and find the Nostr mint and balance again.
#![cfg(all(feature = "nostr-server", feature = "walletd", unix))]

mod common;

use std::path::PathBuf;
use std::time::Duration;

use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::CurrencyUnit;
use cdk_common::SECP256K1;
use common::{premint, Handle, TestMint, FEE_PPK};
use nostr_relay_builder::MockRelay;
use ork::cdk_common;
use ork::nostr::client::{ClientConfig, NostrConnector};
use ork::nostr::sdk::Keys;
use ork::nostr::server::{Config as ServerConfig, Server};
use ork::nostr::wallet::cdk::nuts::Token;
use ork::rpc::SplitRequest;
use ork::walletd::{client_call, methods, Config, Daemon};
use ork::{Categorical, OracleConfig, OracleMint, Pool};
use serde_json::{json, Value};

const MARKET: &str = "ships-q1";

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "orkd-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn nostr_config() -> ClientConfig {
    ClientConfig {
        timeout: Duration::from_secs(3),
        fetch_timeout: Duration::from_secs(3),
        ..Default::default()
    }
}

async fn start(dir: &std::path::Path) -> (PathBuf, tokio::task::JoinHandle<()>) {
    let mut config = Config::new(dir);
    config.nostr = nostr_config();
    config.poll_interval = Duration::from_secs(3600);
    let sock = config.socket_path();
    let daemon = Daemon::open(config).await.unwrap();
    let task = tokio::spawn(async move { daemon.run().await.unwrap() });
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (sock, task)
}

async fn call(sock: &std::path::Path, method: &str, params: Value) -> Value {
    client_call(sock, method, params).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_receives_sends_and_restarts() {
    // An oracle reachable only over Nostr.
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await;
    let mint = TestMint::new().await;
    let att_key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    let om = OracleMint::new_in_memory(
        OracleConfig {
            events: vec![Categorical::yes_no(MARKET, "Does the release ship in Q1?").unwrap()],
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
        ServerConfig::new("test oracle", vec![url.clone()]),
    )
    .await
    .unwrap();
    server.publish().await.unwrap();
    tokio::spawn(server.clone().run());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let uri = ork::nostr::nostr_uri(&server.public_key(), &[url]).unwrap();

    // Someone splits collateral and hands over the YES claims as a token.
    let w = NostrConnector::from_uri(&uri, vec![], nostr_config())
        .await
        .unwrap();
    let (_, market) = w.market::<Categorical>(MARKET).await.unwrap();
    let ids = market.pools[0].keysets.clone();
    let yes_keys = w.keyset(ids[1]).await.unwrap();
    let coins = mint.issue(100).await;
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
    let mint_url = w.mint_url().unwrap();
    let unit = yes_keys.unit.to_string();
    let token = Token::new(mint_url.clone(), yes, None, yes_keys.unit.clone()).to_string();

    // Daemon A receives it through its control socket.
    let dir_a = temp_dir("a");
    let (sock_a, task_a) = start(&dir_a).await;
    let got = call(&sock_a, methods::RECEIVE, json!({ "token": token })).await;
    assert_eq!(got["amount"], json!(n));
    assert_eq!(got["mint_url"], json!(mint_url.to_string()));
    let bal = call(&sock_a, methods::BALANCE, json!({})).await;
    assert_eq!(bal["spendable"][&unit], json!(n));

    // The same token again is refused: it's spent.
    assert!(
        client_call(&sock_a, methods::RECEIVE, json!({ "token": token }))
            .await
            .is_err()
    );

    // A sends 10 to daemon B.
    let sent = call(
        &sock_a,
        methods::SEND,
        json!({ "mint_url": mint_url.to_string(), "unit": unit, "amount": 10 }),
    )
    .await;
    let dir_b = temp_dir("b");
    let (sock_b, task_b) = start(&dir_b).await;
    let got_b = call(&sock_b, methods::RECEIVE, json!({ "token": sent["token"] })).await;
    assert_eq!(got_b["amount"], json!(10));
    let mints_b = call(&sock_b, methods::MINTS, json!({})).await;
    assert_eq!(mints_b[0]["balance"], json!(10));

    // The swap fee on A's side is what the mint charged, if anything.
    let fee = sent["fee"].as_u64().unwrap();
    let left = n - 10 - fee;
    let bal = call(&sock_a, methods::BALANCE, json!({})).await;
    assert_eq!(bal["spendable"][&unit], json!(left));

    // Unknown methods and bad params are errors, not crashes.
    assert!(client_call(&sock_a, "nope", json!({})).await.is_err());
    assert!(client_call(&sock_a, "oracle/anything", json!({}))
        .await
        .is_err());
    assert!(client_call(&sock_a, methods::SEND, json!({ "amount": 1 }))
        .await
        .is_err());

    // Stop and restart A: the Nostr mint comes back with its connector and
    // the balance is still there; sending still works.
    call(&sock_a, methods::STOP, json!({})).await;
    task_a.await.unwrap();
    assert!(!sock_a.exists());
    let (sock_a, task_a) = start(&dir_a).await;
    let bal = call(&sock_a, methods::BALANCE, json!({})).await;
    assert_eq!(bal["spendable"][&unit], json!(left));
    let sent = call(
        &sock_a,
        methods::SEND,
        json!({ "mint_url": mint_url.to_string(), "unit": unit, "amount": 5 }),
    )
    .await;
    let got_b = call(&sock_b, methods::RECEIVE, json!({ "token": sent["token"] })).await;
    assert_eq!(got_b["amount"], json!(5));

    // The seed file is private and survives restarts.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dir_a.join("seed.mnemonic"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // A second daemon on the same directory refuses to start.
    let mut config = Config::new(&dir_a);
    config.nostr = nostr_config();
    let second = Daemon::open(config).await.unwrap();
    assert!(second.run().await.is_err());

    call(&sock_a, methods::STOP, json!({})).await;
    call(&sock_b, methods::STOP, json!({})).await;
    task_a.await.unwrap();
    task_b.await.unwrap();
    let _ = std::fs::remove_dir_all(dir_a);
    let _ = std::fs::remove_dir_all(dir_b);
}
