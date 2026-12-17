//! The `ork` binary end to end: `init` against a testnet 5 chain source,
//! then `run` publishes markets to a relay and resolves the one that is
//! due, keeping its attestation on disk.
#![cfg(feature = "cli")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::http::{serve, Route};
use nostr_relay_builder::MockRelay;
use nostr_sdk::{Client, Filter, Keys, Kind};
use ork::chain::TESTNET5;

const H2016: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const H4032: &str = "2222222222222222222222222222222222222222222222222222222222222222";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_then_run_resolves_due_epoch() {
    let esplora: Arc<Route> = Arc::new(|_, path, _| match path {
        "/blocks/tip/height" => (200, "4040".into()),
        "/block-height/0" => (200, TESTNET5.genesis_hash.into()),
        "/block-height/2016" => (200, H2016.into()),
        "/block-height/4032" => (200, H4032.into()),
        p if p == format!("/block/{H2016}") => (200, r#"{"bits": 437256191}"#.into()),
        p if p == format!("/block/{H4032}") => (200, r#"{"bits": 436469759}"#.into()),
        _ => (404, "not found".into()),
    });
    let base = serve(esplora).await;
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await;

    let dir = std::env::temp_dir().join(format!("ork-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("ork.toml");
    std::fs::write(
        &config,
        format!(
            r#"
network = "testnet5"
data_dir = "data"
name = "Ork testnet 5 (test)"
relays = ["{relay_url}"]
epochs_ahead = 2
poll_secs = 10
edges_bps = [-500, 0, 500]

[chain]
esplora = "{base}"
confirmations = 6

[collateral]
mint = "https://mint.invalid"
"#
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_ork");
    let out = std::process::Command::new(bin)
        .args(["init", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("first market e3"), "{stdout}");
    let npub = stdout
        .lines()
        .find_map(|l| l.strip_prefix("identity:"))
        .unwrap()
        .trim()
        .to_string();
    // A second init keeps the keys.
    let again = std::process::Command::new(bin)
        .args(["init", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&again.stdout).contains(&npub));

    // Pretend the oracle started an epoch earlier, so e2 is due now.
    let state = dir.join("data/state.json");
    let text = std::fs::read_to_string(&state).unwrap();
    std::fs::write(
        &state,
        text.replace("\"first_epoch\": 3", "\"first_epoch\": 2"),
    )
    .unwrap();

    let mut child = tokio::process::Command::new(bin)
        .args(["run", config.to_str().unwrap()])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let att = dir.join("data/attestations/e2.json");
    let mut stored = None;
    for _ in 0..100 {
        if let Ok(t) = std::fs::read_to_string(&att) {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if !v["note"].is_null() {
                stored = Some(v);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let stored = stored.expect("e2 resolved and its note posted");
    // Difficulty went up four times: above +500 bps, the top bucket.
    assert_eq!(stored["attestation"]["outcome"], 3);

    let oracle = nostr_sdk::PublicKey::parse(&npub).unwrap();
    let client = Client::new(Keys::generate());
    client.add_relay(relay_url).await.unwrap();
    client.connect().await;
    let events = client
        .fetch_events(Filter::new().author(oracle), Duration::from_secs(3))
        .await
        .unwrap();
    let ds: Vec<String> = events
        .iter()
        .filter(|e| e.kind == Kind::from(ork::nostr::APP_DATA_KIND))
        .filter_map(|e| e.tags.identifier().map(str::to_string))
        .collect();
    for m in ["e2", "e3", "e4"] {
        assert!(ds.contains(&ork::nostr::market_d(m)), "{m} in {ds:?}");
    }
    assert!(events
        .iter()
        .any(|e| e.kind == Kind::from(ork::nostr::NOTE_KIND)));
    let announce = events
        .iter()
        .find(|e| e.kind == Kind::from(ork::nostr::ANNOUNCE_KIND))
        .unwrap();
    assert!(announce
        .tags
        .iter()
        .any(|t| t.as_slice() == ["n", "testnet5"]));

    child.kill().await.ok();
    std::fs::remove_dir_all(&dir).ok();
}
