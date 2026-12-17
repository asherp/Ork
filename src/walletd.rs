//! `orkd`: a Cashu wallet that runs as a background service (`walletd`
//! feature).
//!
//! The oracle has to stay online: it answers requests over Nostr and posts
//! attestations when events resolve. A phone wallet that sleeps can't host
//! it, so the wallet comes first as a long-lived daemon, and the oracle will
//! later run inside it as a [`Service`].
//!
//! What the daemon is:
//!
//! - **A multi-mint CDK wallet.** One CDK [`WalletRepository`] over a
//!   SQLite file, one wallet per (mint, unit). Mints are reached over HTTP
//!   (`https://…`) or over Nostr (`nostr://nprofile1…`, through
//!   [`NostrConnector`]), so ork oracles and any mint that serves the same
//!   envelope work with no HTTP at all.
//! - **A seed it owns.** A BIP-39 mnemonic in `<dir>/seed.mnemonic`
//!   (mode 0600), created on first start. Put your own there before the
//!   first start to restore.
//! - **A local control socket.** `<dir>/orkd.sock` (mode 0600), one JSON
//!   request per line, one JSON answer per line. Only the local user can
//!   reach it; nothing listens on the network. [`methods`] lists the calls.
//! - **Background upkeep.** Every [`Config::poll_interval`] it checks the
//!   mint for proofs left pending (sends that were claimed, swaps that were
//!   interrupted) and refreshes keysets.
//! - **Services.** Anything implementing [`Service`] runs alongside the
//!   wallet with a handle to it, and gets the control calls under its
//!   name (`<name>/<method>`). The oracle will be one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cdk::mint_url::MintUrl;
use cdk::nuts::{CurrencyUnit, Token};
use cdk::wallet::{
    ReceiveOptions, SendOptions, Wallet, WalletConfig, WalletRepository, WalletRepositoryBuilder,
};
use cdk::Amount;
use cdk_common::database::WalletDatabase;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex};

use crate::nostr::client::{ClientConfig, NostrConnector};

/// Files in the data directory.
pub const SEED_FILE: &str = "seed.mnemonic";
/// The wallet database.
pub const DB_FILE: &str = "wallet.sqlite";
/// The control socket.
pub const SOCKET_FILE: &str = "orkd.sock";

/// The control calls the daemon itself answers. Services add
/// `<name>/<method>` calls of their own.
pub mod methods {
    /// `{}` → version, data directory, services, mint count.
    pub const INFO: &str = "info";
    /// `{}` → every (mint, unit) wallet with its balance.
    pub const MINTS: &str = "mints";
    /// `{mint_url, unit?}` → the wallets added. Without `unit`, one per unit
    /// the mint lists.
    pub const ADD_MINT: &str = "add_mint";
    /// `{}` → totals per unit, plus pending and reserved.
    pub const BALANCE: &str = "balance";
    /// `{token}` → `{amount, mint_url, unit}`. Adds the mint if new and
    /// swaps the proofs so the sender can't spend them again.
    pub const RECEIVE: &str = "receive";
    /// `{mint_url, unit, amount, memo?}` → `{token, fee}`.
    pub const SEND: &str = "send";
    /// `{}` → amount reclaimed from proofs that turned out unspent.
    pub const CHECK: &str = "check";
    /// `{}` → stops the daemon.
    pub const STOP: &str = "stop";
}

/// Errors from the daemon.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Wallet error from CDK.
    #[error("wallet: {0}")]
    Wallet(#[from] cdk::Error),
    /// Database error.
    #[error("database: {0}")]
    Database(String),
    /// Nostr transport error.
    #[error("nostr: {0}")]
    Nostr(#[from] crate::nostr::Error),
    /// File or socket error.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Bad request on the control socket.
    #[error("{0}")]
    Invalid(String),
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Invalid(e.to_string())
    }
}

/// How the daemon runs.
#[derive(Debug, Clone)]
pub struct Config {
    /// Holds the seed, database and socket.
    pub data_dir: PathBuf,
    /// How often to check pending proofs and refresh keysets.
    pub poll_interval: Duration,
    /// Relays to try for Nostr mints besides those in their address.
    pub extra_relays: Vec<nostr::RelayUrl>,
    /// Patience of the Nostr connectors.
    pub nostr: ClientConfig,
}

impl Config {
    /// Defaults for a data directory.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            poll_interval: Duration::from_secs(60),
            extra_relays: Vec::new(),
            nostr: ClientConfig::default(),
        }
    }

    /// The control socket's path.
    pub fn socket_path(&self) -> PathBuf {
        self.data_dir.join(SOCKET_FILE)
    }
}

/// Something that runs inside the daemon next to the wallet: the oracle,
/// later. It gets a [`WalletHandle`] and a shutdown signal, and answers the
/// control calls named `<name>/<method>`.
#[async_trait]
pub trait Service: Send + Sync + 'static {
    /// The prefix of this service's control calls. No `/` in it.
    fn name(&self) -> &str;

    /// Runs until `shutdown` turns `true`. An error is logged; the wallet
    /// keeps running.
    async fn run(
        self: Arc<Self>,
        wallet: WalletHandle,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), Error>;

    /// Answers `<name>/<method>`. The default knows no methods.
    async fn call(&self, method: &str, _params: Value) -> Result<Value, Error> {
        Err(Error::Invalid(format!(
            "unknown method {}/{method}",
            self.name()
        )))
    }
}

/// The wallet as services and the control socket see it.
#[derive(Clone)]
pub struct WalletHandle {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    repo: WalletRepository,
    db: Arc<cdk_sqlite::WalletSqliteDatabase>,
    /// One connector per Nostr mint, shared by its wallets (one per unit).
    connectors: Mutex<BTreeMap<String, NostrConnector>>,
    /// Serializes updates of the remembered wallet list.
    remembered: Mutex<()>,
}

/// Where the daemon keeps its own list of (mint, unit) wallets in the
/// wallet database's key-value store. CDK rebuilds wallets only for the
/// units a mint lists in its info, which misses an oracle's outcome units.
const KV_NAMESPACE: &str = "orkd";
const KV_WALLETS: &str = "wallets";

/// One (mint, unit) wallet and its balance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalletEntry {
    /// The mint.
    pub mint_url: String,
    /// The unit.
    pub unit: String,
    /// Spendable balance.
    pub balance: u64,
}

/// The answer to `receive`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Received {
    /// Amount added to the wallet, after fees.
    pub amount: u64,
    /// The mint.
    pub mint_url: String,
    /// The unit.
    pub unit: String,
}

/// The answer to `send`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sent {
    /// The token to hand over (cashuB…).
    pub token: String,
    /// Fee paid to the mint for the swap, if one was needed.
    pub fee: u64,
}

/// `true` for a Nostr mint address.
pub fn is_nostr(url: &MintUrl) -> bool {
    url.to_string().starts_with("nostr:")
}

impl WalletHandle {
    /// Opens (or creates) the wallet in `config.data_dir`.
    pub async fn open(config: Config) -> Result<Self, Error> {
        std::fs::create_dir_all(&config.data_dir)?;
        restrict_dir(&config.data_dir)?;
        let seed = load_or_create_seed(&config.data_dir.join(SEED_FILE))?;
        let db_path = config.data_dir.join(DB_FILE);
        let db = cdk_sqlite::WalletSqliteDatabase::new(db_path)
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        let db = Arc::new(db);
        let repo = WalletRepositoryBuilder::new()
            .localstore(db.clone())
            .seed(seed)
            .build()
            .await?;
        let handle = Self {
            inner: Arc::new(Inner {
                config,
                repo,
                db,
                connectors: Mutex::new(BTreeMap::new()),
                remembered: Mutex::new(()),
            }),
        };
        // The repository rebuilt every stored wallet with an HTTP client;
        // give Nostr mints back their connector.
        for w in handle.inner.repo.get_wallets().await {
            if is_nostr(&w.mint_url) {
                if let Err(e) = handle.attach_nostr(&w.mint_url, &w.unit).await {
                    tracing::warn!(mint = %w.mint_url, "nostr mint not reachable yet: {e}");
                }
            }
        }
        for (url, unit) in handle.remembered().await? {
            let (Ok(url), Ok(unit)) = (parse_url(&url), parse_unit(&unit)) else {
                continue;
            };
            if let Err(e) = handle.wallet(&url, &unit).await {
                tracing::warn!(mint = %url, %unit, "wallet not restored yet: {e}");
            }
        }
        Ok(handle)
    }

    /// The CDK wallet repository, for anything the control calls don't
    /// cover.
    pub fn repository(&self) -> &WalletRepository {
        &self.inner.repo
    }

    /// The daemon's configuration.
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    async fn connector(&self, url: &MintUrl) -> Result<NostrConnector, Error> {
        let key = url.to_string();
        let mut map = self.inner.connectors.lock().await;
        if let Some(c) = map.get(&key) {
            return Ok(c.clone());
        }
        let c = NostrConnector::from_uri(
            &key,
            self.inner.config.extra_relays.clone(),
            self.inner.config.nostr.clone(),
        )
        .await?;
        map.insert(key, c.clone());
        Ok(c)
    }

    async fn attach_nostr(&self, url: &MintUrl, unit: &CurrencyUnit) -> Result<Wallet, Error> {
        let c = self.connector(url).await?;
        let cfg = WalletConfig::new().with_mint_connector(Arc::new(c));
        Ok(self
            .inner
            .repo
            .set_mint_config(url.clone(), unit.clone(), cfg)
            .await?)
    }

    async fn remembered(&self) -> Result<Vec<(String, String)>, Error> {
        let raw = self
            .inner
            .db
            .kv_read(KV_NAMESPACE, "", KV_WALLETS)
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        Ok(match raw {
            Some(b) => serde_json::from_slice(&b)?,
            None => Vec::new(),
        })
    }

    async fn remember(&self, url: &MintUrl, unit: &CurrencyUnit) -> Result<(), Error> {
        let _guard = self.inner.remembered.lock().await;
        let mut list = self.remembered().await?;
        let item = (url.to_string(), unit.to_string());
        if list.contains(&item) {
            return Ok(());
        }
        list.push(item);
        self.inner
            .db
            .kv_write(KV_NAMESPACE, "", KV_WALLETS, &serde_json::to_vec(&list)?)
            .await
            .map_err(|e| Error::Database(e.to_string()))
    }

    /// The wallet for a mint and unit, created (and remembered across
    /// restarts) if new. Nostr mints get a [`NostrConnector`], others CDK's
    /// HTTP client.
    pub async fn wallet(&self, url: &MintUrl, unit: &CurrencyUnit) -> Result<Wallet, Error> {
        if let Ok(w) = self.inner.repo.get_wallet(url, unit).await {
            return Ok(w);
        }
        let w = self.create(url, unit).await?;
        self.remember(url, unit).await?;
        Ok(w)
    }

    async fn create(&self, url: &MintUrl, unit: &CurrencyUnit) -> Result<Wallet, Error> {
        if is_nostr(url) {
            let c = self.connector(url).await?;
            let cfg = WalletConfig::new().with_mint_connector(Arc::new(c));
            Ok(self
                .inner
                .repo
                .get_or_create_wallet(url.clone(), unit.clone(), Some(cfg))
                .await?)
        } else {
            Ok(self
                .inner
                .repo
                .get_or_create_wallet(url.clone(), unit.clone(), None)
                .await?)
        }
    }

    /// Adds a mint: one wallet for `unit`, or for every unit it lists.
    pub async fn add_mint(
        &self,
        url: &MintUrl,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<WalletEntry>, Error> {
        let units = match unit {
            Some(u) => vec![u],
            None if is_nostr(url) => {
                let info = self.connector(url).await?.info().await?;
                info.supported_units().into_iter().cloned().collect()
            }
            None => {
                let ws = self.inner.repo.add_wallet(url.clone()).await?;
                ws.iter().map(|w| w.unit.clone()).collect()
            }
        };
        if units.is_empty() {
            return Err(Error::Invalid("the mint lists no units".into()));
        }
        let mut out = Vec::new();
        for u in units {
            let w = self.wallet(url, &u).await?;
            // Loads the mint's info and keysets now rather than on first use.
            w.fetch_mint_info().await?;
            out.push(entry(&w).await?);
        }
        Ok(out)
    }

    /// Every wallet with its balance.
    pub async fn mints(&self) -> Result<Vec<WalletEntry>, Error> {
        let mut out = Vec::new();
        for w in self.inner.repo.get_wallets().await {
            out.push(entry(&w).await?);
        }
        Ok(out)
    }

    /// Totals per unit.
    pub async fn balance(&self) -> Result<Value, Error> {
        let mut spendable: BTreeMap<String, u64> = BTreeMap::new();
        let mut pending: BTreeMap<String, u64> = BTreeMap::new();
        let mut reserved: BTreeMap<String, u64> = BTreeMap::new();
        for w in self.inner.repo.get_wallets().await {
            let u = w.unit.to_string();
            *spendable.entry(u.clone()).or_default() += u64::from(w.total_balance().await?);
            *pending.entry(u.clone()).or_default() += u64::from(w.total_pending_balance().await?);
            *reserved.entry(u).or_default() += u64::from(w.total_reserved_balance().await?);
        }
        Ok(json!({ "spendable": spendable, "pending": pending, "reserved": reserved }))
    }

    /// Receives a token: adds its mint if new, then swaps the proofs.
    pub async fn receive(&self, token: &str) -> Result<Received, Error> {
        let t = Token::from_str(token.trim()).map_err(|e| Error::Invalid(format!("token: {e}")))?;
        let url = t
            .mint_url()
            .map_err(|e| Error::Invalid(format!("token: {e}")))?;
        let unit = t.unit().unwrap_or_default();
        let w = self.wallet(&url, &unit).await?;
        let amount = w.receive(token.trim(), ReceiveOptions::default()).await?;
        Ok(Received {
            amount: amount.into(),
            mint_url: url.to_string(),
            unit: unit.to_string(),
        })
    }

    /// Makes a token for `amount` from the wallet at (mint, unit).
    pub async fn send(
        &self,
        url: &MintUrl,
        unit: &CurrencyUnit,
        amount: u64,
        memo: Option<String>,
    ) -> Result<Sent, Error> {
        let w = self
            .inner
            .repo
            .get_wallet(url, unit)
            .await
            .map_err(|_| Error::Invalid(format!("no {unit} wallet at {url}")))?;
        let prepared = w
            .prepare_send(Amount::from(amount), SendOptions::default())
            .await?;
        let fee = u64::from(prepared.fee());
        let memo = memo.map(|m| cdk::wallet::SendMemo::for_token(&m));
        let token = prepared.confirm(memo).await?;
        Ok(Sent {
            token: token.to_string(),
            fee,
        })
    }

    /// Checks every wallet's pending proofs with its mint, returning what
    /// was reclaimed.
    pub async fn check(&self) -> Result<u64, Error> {
        let mut total = 0u64;
        for w in self.inner.repo.get_wallets().await {
            match w.check_all_pending_proofs().await {
                Ok(a) => total += u64::from(a),
                Err(e) => tracing::warn!(mint = %w.mint_url, unit = %w.unit, "check: {e}"),
            }
        }
        Ok(total)
    }
}

async fn entry(w: &Wallet) -> Result<WalletEntry, Error> {
    Ok(WalletEntry {
        mint_url: w.mint_url.to_string(),
        unit: w.unit.to_string(),
        balance: w.total_balance().await?.into(),
    })
}

/// The running daemon.
pub struct Daemon {
    wallet: WalletHandle,
    services: Vec<Arc<dyn Service>>,
    shutdown: watch::Sender<bool>,
}

#[derive(Deserialize)]
struct Request {
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct AddMintParams {
    mint_url: String,
    unit: Option<String>,
}

#[derive(Deserialize)]
struct ReceiveParams {
    token: String,
}

#[derive(Deserialize)]
struct SendParams {
    mint_url: String,
    unit: String,
    amount: u64,
    memo: Option<String>,
}

fn parse_url(s: &str) -> Result<MintUrl, Error> {
    MintUrl::from_str(s).map_err(|e| Error::Invalid(format!("mint url: {e}")))
}

fn parse_unit(s: &str) -> Result<CurrencyUnit, Error> {
    CurrencyUnit::from_str(s).map_err(|e| Error::Invalid(format!("unit: {e}")))
}

impl Daemon {
    /// Opens the wallet. Add services, then [`Daemon::run`].
    pub async fn open(config: Config) -> Result<Self, Error> {
        let (shutdown, _) = watch::channel(false);
        Ok(Self {
            wallet: WalletHandle::open(config).await?,
            services: Vec::new(),
            shutdown,
        })
    }

    /// Adds a service to start with the daemon.
    pub fn with_service(mut self, service: Arc<dyn Service>) -> Self {
        self.services.push(service);
        self
    }

    /// The wallet.
    pub fn wallet(&self) -> &WalletHandle {
        &self.wallet
    }

    /// A sender that stops the daemon when set to `true`.
    pub fn shutdown_handle(&self) -> watch::Sender<bool> {
        self.shutdown.clone()
    }

    /// Answers one control call.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let params = if params.is_null() { json!({}) } else { params };
        let w = &self.wallet;
        match method {
            methods::INFO => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "data_dir": w.config().data_dir,
                "services": self.services.iter().map(|s| s.name().to_string()).collect::<Vec<_>>(),
                "wallets": w.repository().get_wallets().await.len(),
            })),
            methods::MINTS => Ok(serde_json::to_value(w.mints().await?)?),
            methods::ADD_MINT => {
                let p: AddMintParams = serde_json::from_value(params)?;
                let unit = p.unit.as_deref().map(parse_unit).transpose()?;
                Ok(serde_json::to_value(
                    w.add_mint(&parse_url(&p.mint_url)?, unit).await?,
                )?)
            }
            methods::BALANCE => w.balance().await,
            methods::RECEIVE => {
                let p: ReceiveParams = serde_json::from_value(params)?;
                Ok(serde_json::to_value(w.receive(&p.token).await?)?)
            }
            methods::SEND => {
                let p: SendParams = serde_json::from_value(params)?;
                let url = parse_url(&p.mint_url)?;
                let unit = parse_unit(&p.unit)?;
                Ok(serde_json::to_value(
                    w.send(&url, &unit, p.amount, p.memo).await?,
                )?)
            }
            methods::CHECK => Ok(json!({ "reclaimed": w.check().await? })),
            methods::STOP => {
                let _ = self.shutdown.send(true);
                Ok(json!({ "stopping": true }))
            }
            other => match other.split_once('/') {
                Some((name, rest)) => match self.services.iter().find(|s| s.name() == name) {
                    Some(s) => s.call(rest, params).await,
                    None => Err(Error::Invalid(format!("unknown method {other}"))),
                },
                None => Err(Error::Invalid(format!("unknown method {other}"))),
            },
        }
    }

    /// Runs until stopped: the control socket, upkeep, and services.
    pub async fn run(self) -> Result<(), Error> {
        let this = Arc::new(self);
        let path = this.wallet.config().socket_path();
        if path.exists() {
            // A live daemon answers; a stale socket from a crash doesn't.
            if UnixStream::connect(&path).await.is_ok() {
                return Err(Error::Invalid(format!(
                    "another orkd is running on {}",
                    path.display()
                )));
            }
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        restrict_file(&path)?;
        tracing::info!(socket = %path.display(), "orkd listening");

        let mut tasks = tokio::task::JoinSet::new();
        for s in &this.services {
            let s = s.clone();
            let w = this.wallet.clone();
            let rx = this.shutdown.subscribe();
            tasks.spawn(async move {
                let name = s.name().to_string();
                if let Err(e) = s.run(w, rx).await {
                    tracing::error!(service = %name, "service stopped: {e}");
                }
            });
        }
        {
            let w = this.wallet.clone();
            let mut rx = this.shutdown.subscribe();
            let every = this.wallet.config().poll_interval;
            tasks.spawn(async move {
                let mut tick = tokio::time::interval(every);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            match w.check().await {
                                Ok(0) => {}
                                Ok(a) => tracing::info!(amount = a, "reclaimed pending proofs"),
                                Err(e) => tracing::warn!("upkeep: {e}"),
                            }
                        }
                        _ = rx.changed() => break,
                    }
                }
            });
        }

        let mut rx = this.shutdown.subscribe();
        loop {
            tokio::select! {
                conn = listener.accept() => {
                    match conn {
                        Ok((stream, _)) => {
                            let d = this.clone();
                            tokio::spawn(async move {
                                if let Err(e) = d.serve(stream).await {
                                    tracing::debug!("control connection: {e}");
                                }
                            });
                        }
                        Err(e) => tracing::warn!("accept: {e}"),
                    }
                }
                _ = rx.changed() => break,
            }
        }
        tracing::info!("orkd stopping");
        drop(listener);
        let _ = std::fs::remove_file(&path);
        while tasks.join_next().await.is_some() {}
        this.wallet.repository().flush_rate_limits().await;
        Ok(())
    }

    async fn serve(&self, stream: UnixStream) -> Result<(), Error> {
        let (r, mut wr) = stream.into_split();
        let mut lines = BufReader::new(r).lines();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let answer = match serde_json::from_str::<Request>(&line) {
                Ok(req) => match self.call(&req.method, req.params).await {
                    Ok(v) => json!({ "result": v }),
                    Err(e) => json!({ "error": { "message": e.to_string() } }),
                },
                Err(e) => json!({ "error": { "message": format!("bad request: {e}") } }),
            };
            let mut out = serde_json::to_vec(&answer)?;
            out.push(b'\n');
            wr.write_all(&out).await?;
        }
        Ok(())
    }
}

/// Sends one control call to a running daemon and returns its result.
pub async fn client_call(socket: &Path, method: &str, params: Value) -> Result<Value, Error> {
    let stream = UnixStream::connect(socket).await.map_err(|e| {
        Error::Invalid(format!(
            "can't reach orkd at {} ({e}); is it running?",
            socket.display()
        ))
    })?;
    let (r, mut wr) = stream.into_split();
    let mut req = serde_json::to_vec(&json!({ "method": method, "params": params }))?;
    req.push(b'\n');
    wr.write_all(&req).await?;
    let mut lines = BufReader::new(r).lines();
    let line = lines
        .next_line()
        .await?
        .ok_or_else(|| Error::Invalid("orkd closed the connection".into()))?;
    let mut v: Value = serde_json::from_str(&line)?;
    if let Some(e) = v.get("error") {
        let msg = e.get("message").and_then(Value::as_str).unwrap_or("error");
        return Err(Error::Invalid(msg.to_string()));
    }
    Ok(v.get_mut("result").map(Value::take).unwrap_or(Value::Null))
}

fn load_or_create_seed(path: &Path) -> Result<[u8; 64], Error> {
    let words = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        let m =
            bip39::Mnemonic::generate(12).map_err(|e| Error::Invalid(format!("mnemonic: {e}")))?;
        write_private(path, format!("{m}\n").as_bytes())?;
        tracing::info!(path = %path.display(), "created a new wallet seed; back it up");
        m.to_string()
    };
    let m = bip39::Mnemonic::parse(words.trim())
        .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    Ok(m.to_seed_normalized(""))
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(unix)]
fn restrict_dir(path: &Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
