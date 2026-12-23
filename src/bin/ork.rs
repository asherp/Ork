//! `ork`: run an oracle-mint over Nostr on Bitcoin difficulty markets.
//!
//! ```text
//! ork init  [config]   create the data directory and keys, print public keys
//! ork keys  [config]   print the oracle's public keys
//! ork run   [config]   serve the oracle until Ctrl-C
//! ```
//!
//! `config` defaults to `$ORK_CONFIG`, then `ork.toml`. See
//! `examples/testnet5.toml` and docs/TESTNET5.md.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ork::cdk_common::bitcoin::secp256k1::{Keypair, SecretKey};
use ork::cdk_common::nuts::CurrencyUnit;
use ork::cdk_common::SECP256K1;
use ork::chain::{Chain, Network, Quorum, RpcAuth};
use ork::difficulty::{DifficultyEvent, Span, BLOCKS_PER_EPOCH};
use ork::http_mint::HttpMint;
use ork::nostr::server::{Config as ServerConfig, Server};
use ork::{Attestation, BucketScheme, Feed, OracleConfig, OracleMint, Pool};
use serde::{Deserialize, Serialize};

type Srv = Server<DifficultyEvent, HttpMint>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The config file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// `testnet5`, `testnet4` or `mainnet`. The chain source must agree.
    network: String,
    /// Keys, database, pool and attestations live here.
    data_dir: PathBuf,
    /// Profile and `v1/info` name.
    name: String,
    #[serde(default)]
    about: String,
    /// Relays the oracle reads and writes.
    relays: Vec<String>,
    /// Offer markets this many epochs past the current one.
    #[serde(default = "default_epochs_ahead")]
    epochs_ahead: u32,
    /// Redemption fee, parts per thousand.
    #[serde(default)]
    redemption_fee_ppk: u64,
    /// NIP-13 work required on requests, bits.
    #[serde(default)]
    min_pow: u8,
    /// How often to look at the chain, seconds.
    #[serde(default = "default_poll_secs")]
    poll_secs: u64,
    /// How often to republish the catalog, seconds.
    #[serde(default = "default_republish_secs")]
    republish_secs: u64,
    /// Bucket edges in log basis points, fixed at `ork init`.
    edges_bps: Vec<i32>,
    chain: ChainConfig,
    collateral: CollateralConfig,
}

fn default_epochs_ahead() -> u32 {
    3
}
fn default_poll_secs() -> u64 {
    60
}
fn default_republish_secs() -> u64 {
    6 * 3600
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChainConfig {
    /// Esplora (or mempool-style) API base URL(s). With several, every one
    /// must agree on each settling block.
    #[serde(default, deserialize_with = "one_or_many")]
    esplora: Vec<String>,
    /// Or a node's JSON-RPC URL.
    rpc_url: Option<String>,
    rpc_user: Option<String>,
    rpc_password: Option<String>,
    rpc_cookie: Option<PathBuf>,
    #[serde(default = "default_confirmations")]
    confirmations: u32,
}

fn default_confirmations() -> u32 {
    6
}

fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CollateralConfig {
    /// The Cashu mint whose ecash backs every market.
    mint: String,
    #[serde(default = "default_unit")]
    unit: String,
}

fn default_unit() -> String {
    "sat".into()
}

/// What `ork init` fixes for the life of the oracle.
#[derive(Debug, Serialize, Deserialize)]
struct State {
    network: String,
    /// First epoch offered. Earlier epochs are never offered.
    first_epoch: u32,
    edges_bps: Vec<i32>,
}

/// A resolution on disk, and the id of the note that announced it.
#[derive(Serialize, Deserialize)]
struct Stored {
    attestation: Attestation<DifficultyEvent>,
    note: Option<String>,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,nostr_relay_pool=warn".into()),
        )
        .init();
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let path = args
        .next()
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("ORK_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("ork.toml"));
    let result = match cmd.as_str() {
        "init" => init(&path).await,
        "keys" => keys(&path),
        "run" => run(&path).await,
        _ => {
            eprintln!("usage: ork <init|keys|run> [config]");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("ork: {e}");
        std::process::exit(1);
    }
}

fn load_config(path: &Path) -> Result<Config, BoxError> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut config: Config = toml::from_str(&text)?;
    if Network::by_name(&config.network).is_none() {
        return Err(format!("unknown network {:?}", config.network).into());
    }
    // A relative data_dir is relative to the config file.
    if config.data_dir.is_relative() {
        if let Some(dir) = path.parent() {
            config.data_dir = dir.join(&config.data_dir);
        }
    }
    BucketScheme::from_bps(&config.edges_bps)?;
    Ok(config)
}

/// Every configured source; they must all agree.
fn chain(config: &ChainConfig) -> Result<Quorum, BoxError> {
    let mut sources: Vec<Chain> = config
        .esplora
        .iter()
        .map(|b| Chain::esplora(b.clone()))
        .collect();
    if let Some(url) = &config.rpc_url {
        let auth = match (&config.rpc_cookie, &config.rpc_user, &config.rpc_password) {
            (Some(c), None, None) => RpcAuth::Cookie(c.clone()),
            (None, Some(u), Some(p)) => RpcAuth::UserPass(u.clone(), p.clone()),
            (None, None, None) => RpcAuth::None,
            _ => return Err("set rpc_cookie, or rpc_user and rpc_password".into()),
        };
        sources.push(Chain::core_rpc(url.clone(), auth));
    }
    if sources.is_empty() {
        return Err("[chain] needs esplora and/or rpc_url".into());
    }
    Ok(Quorum::new(
        sources
            .into_iter()
            .map(|c| c.with_confirmations(config.confirmations))
            .collect(),
    )?)
}

fn file(config: &Config, name: &str) -> PathBuf {
    config.data_dir.join(name)
}

/// Create the data directory, the three secrets and the state file.
async fn init(path: &Path) -> Result<(), BoxError> {
    let config = load_config(path)?;
    let network = Network::by_name(&config.network).expect("checked");
    let chain = chain(&config.chain)?;
    chain.check_network(&network).await?;
    let tip = chain.tip_height().await?;

    create_private_dir(&config.data_dir)?;
    create_private_dir(&file(&config, "attestations"))?;
    for (name, len) in [
        ("identity.key", 32),
        ("attestation.key", 32),
        ("mint.seed", 64),
    ] {
        let p = file(&config, name);
        if p.exists() {
            println!("keeping existing {}", p.display());
            continue;
        }
        let mut bytes = vec![0u8; len];
        getrandom::getrandom(&mut bytes)?;
        if len == 32 {
            // Valid secp256k1 secret (fails with negligible probability).
            SecretKey::from_slice(&bytes)?;
        }
        write_private(&p, hex(&bytes).as_bytes())?;
        println!("wrote {}", p.display());
    }

    let state_path = file(&config, "state.json");
    if state_path.exists() {
        println!("keeping existing {}", state_path.display());
    } else {
        let state = State {
            network: config.network.clone(),
            first_epoch: tip / BLOCKS_PER_EPOCH + 1,
            edges_bps: config.edges_bps.clone(),
        };
        std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
        println!(
            "chain tip {tip} (epoch {}); first market e{}",
            tip / BLOCKS_PER_EPOCH,
            state.first_epoch
        );
    }
    keys(path)
}

fn keys(path: &Path) -> Result<(), BoxError> {
    let config = load_config(path)?;
    let identity = identity_key(&config)?;
    let att = attestation_key(&config)?;
    println!(
        "identity:    {}",
        nostr::ToBech32::to_bech32(&identity.public_key())?
    );
    println!("attestation: {}", att.x_only_public_key().0);
    Ok(())
}

fn read_secret(config: &Config, name: &str) -> Result<Vec<u8>, BoxError> {
    let p = file(config, name);
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("{}: {e} (run `ork init` first)", p.display()))?;
    unhex(text.trim()).ok_or_else(|| format!("{} is not hex", p.display()).into())
}

fn identity_key(config: &Config) -> Result<nostr::Keys, BoxError> {
    let sk = nostr::SecretKey::from_slice(&read_secret(config, "identity.key")?)?;
    Ok(nostr::Keys::new(sk))
}

fn attestation_key(config: &Config) -> Result<Keypair, BoxError> {
    let sk = SecretKey::from_slice(&read_secret(config, "attestation.key")?)?;
    Ok(Keypair::from_secret_key(&SECP256K1, &sk))
}

fn event(n: u32, scheme: &BucketScheme) -> Result<DifficultyEvent, BoxError> {
    Ok(DifficultyEvent::new(Span::epoch(n)?, scheme.clone()))
}

async fn run(path: &Path) -> Result<(), BoxError> {
    let config = load_config(path)?;
    let network = Network::by_name(&config.network).expect("checked");
    let state: State = serde_json::from_slice(
        &std::fs::read(file(&config, "state.json"))
            .map_err(|e| format!("state.json: {e} (run `ork init` first)"))?,
    )?;
    if state.network != config.network {
        return Err(format!(
            "data_dir was set up for {}, config says {}",
            state.network, config.network
        )
        .into());
    }
    if state.edges_bps != config.edges_bps {
        return Err(
            "edges_bps differ from the ones fixed at `ork init`; markets' terms can't change"
                .into(),
        );
    }
    let scheme = BucketScheme::from_bps(&state.edges_bps)?;

    let chain = chain(&config.chain)?;
    chain.check_network(&network).await?;
    let tip = chain.tip_height().await?;
    let tip_epoch = tip / BLOCKS_PER_EPOCH;
    tracing::info!("{} tip {tip}, epoch {tip_epoch}", network.name);

    // Every market from the first through `epochs_ahead` past now,
    // including resolved ones, whose winners can still redeem.
    let last = (tip_epoch + config.epochs_ahead).max(state.first_epoch);
    let events = (state.first_epoch..=last)
        .map(|n| event(n, &scheme))
        .collect::<Result<Vec<_>, _>>()?;
    let seed = read_secret(&config, "mint.seed")?;
    let mut oracle = OracleMint::open(
        OracleConfig {
            events,
            redemption_fee_ppk: config.redemption_fee_ppk,
        },
        &file(&config, "mint.sqlite"),
        &seed,
        attestation_key(&config)?,
    )
    .await?;
    let stored = load_attestations(&config)?;
    for s in stored.values() {
        oracle.restore_resolution(s.attestation.clone())?;
    }
    tracing::info!("{} resolved markets restored", stored.len());

    let pool = Pool::open(
        HttpMint::new(config.collateral.mint.clone()),
        config.collateral.unit.parse::<CurrencyUnit>()?,
        file(&config, "pool.json"),
    )?;
    tracing::info!("pool {} holds {}", pool.name(), pool.balance());
    for ticket in pool.pending() {
        match pool.retry(ticket).await {
            Ok(_) => tracing::info!("pending payout {ticket} finished"),
            Err(e) => tracing::warn!("pending payout {ticket}: {e}"),
        }
    }

    let mut server_config = ServerConfig::new(
        config.name.clone(),
        config
            .relays
            .iter()
            .map(|r| nostr::RelayUrl::parse(r))
            .collect::<Result<_, _>>()?,
    );
    server_config.about = config.about.clone();
    server_config.network = network.name.to_string();
    server_config.min_pow = config.min_pow;
    if let Ok(urls) = std::env::var("ORK_PUBLIC_URLS") {
        server_config.urls = urls.split(',').map(str::to_string).collect();
    }
    let identity = identity_key(&config)?;
    tracing::info!(
        "oracle {}",
        nostr::ToBech32::to_bech32(&identity.public_key())?
    );
    let server: Arc<Srv> = Server::new(identity, oracle, pool, server_config).await?;
    server.publish().await?;
    tracing::info!("catalog published");

    // Notes that didn't go out last time.
    let mut stored = stored;
    for (id, s) in stored.iter_mut() {
        if s.note.is_none() {
            post_note(&server, &config, id, s).await;
        }
    }

    let serving = tokio::spawn(server.clone().run());
    let mut tick = tokio::time::interval(Duration::from_secs(config.poll_secs.max(10)));
    let mut last_publish = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutting down");
                break;
            }
            _ = tick.tick() => {}
        }
        if serving.is_finished() {
            return Err("request loop stopped".into());
        }
        if let Err(e) = step(&server, &config, &chain, &scheme, &mut stored).await {
            tracing::warn!("{e}");
        }
        if last_publish.elapsed() >= Duration::from_secs(config.republish_secs) {
            match server.publish().await {
                Ok(()) => last_publish = tokio::time::Instant::now(),
                Err(e) => tracing::warn!("republishing: {e}"),
            }
        }
    }
    server.client().shutdown().await;
    Ok(())
}

/// One look at the chain: open new markets, resolve due ones, retry
/// pending payouts.
async fn step(
    server: &Srv,
    config: &Config,
    chain: &Quorum,
    scheme: &BucketScheme,
    stored: &mut BTreeMap<String, Stored>,
) -> Result<(), BoxError> {
    let tip = chain.tip_height().await?;
    let tip_epoch = tip / BLOCKS_PER_EPOCH;

    let offered: Vec<String> = server
        .oracle()
        .read()
        .await
        .markets()
        .map(ork::Event::id)
        .collect();
    let new = (tip_epoch + 1..=tip_epoch + config.epochs_ahead)
        .map(|n| event(n, scheme))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|e| !offered.contains(&ork::Event::id(e)))
        .collect::<Vec<_>>();
    if !new.is_empty() {
        let ids: Vec<String> = new.iter().map(ork::Event::id).collect();
        server.add_markets(new).await?;
        tracing::info!("opened {}", ids.join(", "));
    }

    let due: Vec<DifficultyEvent> = {
        let oracle = server.oracle().read().await;
        oracle
            .markets()
            .filter(|e| oracle.resolution(&ork::Event::id(*e)).is_none())
            .filter(|e| tip + 1 >= e.span.end_height() + chain.confirmations())
            .cloned()
            .collect()
    };
    for event in due {
        let id = ork::Event::id(&event);
        let evidence = chain.evidence(&event).await?;
        let result = server.resolve_with(&id, evidence).await;
        // Resolved either way once the oracle holds a resolution; keep it.
        let att = server.oracle().read().await.resolution(&id).cloned();
        let Some(attestation) = att else {
            result?;
            continue;
        };
        let note = result.as_ref().ok().map(|(_, n)| n.id.to_hex());
        tracing::info!(
            "resolved {id}: outcome {} ({})",
            attestation.outcome,
            ork::Event::describe(&attestation.event, attestation.outcome)
        );
        let s = Stored { attestation, note };
        save_attestation(config, &id, &s)?;
        stored.insert(id.clone(), s);
        if let Err(e) = result {
            tracing::warn!("posting attestation for {id}: {e}; will retry");
        }
    }

    for (id, s) in stored.iter_mut() {
        if s.note.is_none() {
            post_note(server, config, id, s).await;
        }
    }
    for ticket in server.pool().pending() {
        if let Err(e) = server.pool().retry(ticket).await {
            tracing::warn!("pending payout {ticket}: {e}");
        }
    }
    Ok(())
}

async fn post_note(server: &Srv, config: &Config, id: &str, s: &mut Stored) {
    match server.post_attestation(id).await {
        Ok(note) => {
            s.note = Some(note.id.to_hex());
            if let Err(e) = save_attestation(config, id, s) {
                tracing::warn!("saving attestation {id}: {e}");
            }
        }
        Err(e) => tracing::warn!("posting attestation for {id}: {e}"),
    }
}

fn load_attestations(config: &Config) -> Result<BTreeMap<String, Stored>, BoxError> {
    let dir = file(config, "attestations");
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&dir)? {
        let p = entry?.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let s: Stored = serde_json::from_slice(&std::fs::read(&p)?)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        out.insert(ork::Event::id(&s.attestation.event), s);
    }
    Ok(out)
}

fn save_attestation(config: &Config, id: &str, s: &Stored) -> Result<(), BoxError> {
    let dir = file(config, "attestations");
    std::fs::create_dir_all(&dir)?;
    let p = dir.join(format!("{id}.json"));
    let tmp = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(s)?)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

fn create_private_dir(p: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(p)?.write_all(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}
