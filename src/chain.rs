//! Block data for the difficulty example, from a Bitcoin node or an
//! Esplora API (`chain` feature).
//!
//! [`Chain`] is a [`DifficultySource`] (so also a [`crate::Feed`] for
//! [`DifficultyEvent`](crate::difficulty::DifficultyEvent)) that reads
//! `nBits` from either:
//!
//! - an Esplora-compatible REST API (`/blocks/tip/height`,
//!   `/block-height/<h>`, `/block/<hash>`), or
//! - Bitcoin Core-style JSON-RPC (`getblockcount`, `getblockhash`,
//!   `getblockheader`), with a user and password or a cookie file.
//!
//! It only answers for blocks with at least [`Chain::confirmations`]
//! confirmations, so a market never settles on a block that might be
//! reorganised away. [`Chain::check_network`] compares the genesis hash
//! against a [`Network`] so an oracle can't quietly follow the wrong chain.

use std::path::PathBuf;

use serde_json::Value;

use crate::difficulty::{DifficultySource, BLOCKS_PER_EPOCH};
use crate::Error;

/// The chain parameters ork relies on. All networks here retarget every
/// [`BLOCKS_PER_EPOCH`] blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    /// Name used in NIP-87 `n` tags and configs, e.g. `testnet5`.
    pub name: &'static str,
    /// Hash of block 0, as block explorers print it.
    pub genesis_hash: &'static str,
    /// Easiest allowed target, as `nBits`.
    pub pow_limit_bits: u32,
}

/// Bitcoin mainnet.
pub const MAINNET: Network = Network {
    name: "mainnet",
    genesis_hash: "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f",
    pow_limit_bits: 0x1d00ffff,
};

/// Testnet 4 (BIP94). Has the 20-minute minimum-difficulty exception, so
/// individual blocks can carry `pow_limit_bits`; epoch-start blocks are
/// what markets settle on.
pub const TESTNET4: Network = Network {
    name: "testnet4",
    genesis_hash: "00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043",
    pow_limit_bits: 0x1d00ffff,
};

/// Testnet 5 (BIP95, mined from November 2026). Minimum difficulty about
/// one million (`0x1a0fffff`), no 20-minute exception, BIP54 from block 1.
pub const TESTNET5: Network = Network {
    name: "testnet5",
    genesis_hash: "00000000000008c1637e7d3252dc1c333d4546fd6fff6a474b200d674a91d497",
    pow_limit_bits: 0x1a0fffff,
};

impl Network {
    /// The network called `name` (`mainnet`, `testnet4`, `testnet5`).
    pub fn by_name(name: &str) -> Option<Network> {
        [MAINNET, TESTNET4, TESTNET5]
            .into_iter()
            .find(|n| n.name == name)
    }
}

/// Where block data comes from.
#[derive(Debug, Clone)]
pub enum Api {
    /// Esplora REST base URL, e.g. `http://127.0.0.1:3497/api`.
    Esplora {
        /// Base URL, without a trailing slash.
        base: String,
    },
    /// Bitcoin Core-style JSON-RPC.
    CoreRpc {
        /// RPC URL, e.g. `http://127.0.0.1:18352`.
        url: String,
        /// How to authenticate.
        auth: RpcAuth,
    },
}

/// JSON-RPC credentials.
#[derive(Debug, Clone)]
pub enum RpcAuth {
    /// No authentication.
    None,
    /// `rpcuser` / `rpcpassword`.
    UserPass(String, String),
    /// The node's `.cookie` file, read on every call (it changes when the
    /// node restarts).
    Cookie(PathBuf),
}

/// A chain data source. See the module docs.
#[derive(Debug, Clone)]
pub struct Chain {
    api: Api,
    client: reqwest::Client,
    confirmations: u32,
}

impl Chain {
    /// Read from an Esplora API at `base`.
    pub fn esplora(base: impl Into<String>) -> Self {
        Self::new(Api::Esplora {
            base: base.into().trim_end_matches('/').to_string(),
        })
    }

    /// Read from a node's JSON-RPC at `url`.
    pub fn core_rpc(url: impl Into<String>, auth: RpcAuth) -> Self {
        Self::new(Api::CoreRpc {
            url: url.into(),
            auth,
        })
    }

    /// Read from `api`, requiring 6 confirmations.
    pub fn new(api: Api) -> Self {
        Self {
            api,
            client: reqwest::Client::new(),
            confirmations: 6,
        }
    }

    /// Require `n` confirmations (at least 1) before reporting a block.
    pub fn with_confirmations(mut self, n: u32) -> Self {
        self.confirmations = n.max(1);
        self
    }

    /// Confirmations required before a block is reported.
    pub fn confirmations(&self) -> u32 {
        self.confirmations
    }

    /// Height of the best block.
    pub async fn tip_height(&self) -> Result<u32, Error> {
        match &self.api {
            Api::Esplora { base } => {
                let text = self.get_text(&format!("{base}/blocks/tip/height")).await?;
                text.trim()
                    .parse()
                    .map_err(|_| chain_err(format!("tip height {text:?}")))
            }
            Api::CoreRpc { .. } => {
                let v = self.rpc("getblockcount", serde_json::json!([])).await?;
                as_u32(&v, "getblockcount")
            }
        }
    }

    /// Hash of the block at `height` on the best chain.
    pub async fn block_hash(&self, height: u32) -> Result<String, Error> {
        match &self.api {
            Api::Esplora { base } => {
                let url = format!("{base}/block-height/{height}");
                let resp = self.client.get(&url).send().await.map_err(http_err)?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Err(Error::BlockNotAvailable(height));
                }
                let text = check(resp).await?.text().await.map_err(http_err)?;
                Ok(text.trim().to_string())
            }
            Api::CoreRpc { .. } => {
                let v = self
                    .rpc("getblockhash", serde_json::json!([height]))
                    .await
                    .map_err(|e| match e {
                        // -8: block height out of range.
                        Error::Chain(m) if m.contains("\"code\":-8") => {
                            Error::BlockNotAvailable(height)
                        }
                        e => e,
                    })?;
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| chain_err(format!("getblockhash returned {v}")))
            }
        }
    }

    /// `nBits` of the block with hash `hash`.
    pub async fn bits_of(&self, hash: &str) -> Result<u32, Error> {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(chain_err(format!("bad block hash {hash:?}")));
        }
        match &self.api {
            Api::Esplora { base } => {
                let v: Value = self.get_json(&format!("{base}/block/{hash}")).await?;
                as_u32(&v["bits"], "esplora block bits")
            }
            Api::CoreRpc { .. } => {
                let v = self
                    .rpc("getblockheader", serde_json::json!([hash, true]))
                    .await?;
                let bits = v["bits"]
                    .as_str()
                    .ok_or_else(|| chain_err(format!("getblockheader bits in {v}")))?;
                u32::from_str_radix(bits, 16).map_err(|_| chain_err(format!("bits {bits:?}")))
            }
        }
    }

    /// Fail unless block 0 is `network`'s genesis block.
    pub async fn check_network(&self, network: &Network) -> Result<(), Error> {
        let got = self.block_hash(0).await?;
        if got != network.genesis_hash {
            return Err(chain_err(format!(
                "chain source is not {}: genesis {got}, expected {}",
                network.name, network.genesis_hash
            )));
        }
        Ok(())
    }

    /// The epoch the best block is in.
    pub async fn tip_epoch(&self) -> Result<u32, Error> {
        Ok(self.tip_height().await? / BLOCKS_PER_EPOCH)
    }

    async fn get_text(&self, url: &str) -> Result<String, Error> {
        let resp = self.client.get(url).send().await.map_err(http_err)?;
        check(resp).await?.text().await.map_err(http_err)
    }

    async fn get_json(&self, url: &str) -> Result<Value, Error> {
        let resp = self.client.get(url).send().await.map_err(http_err)?;
        check(resp).await?.json().await.map_err(http_err)
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value, Error> {
        let Api::CoreRpc { url, auth } = &self.api else {
            unreachable!("rpc on an Esplora source");
        };
        let body = serde_json::json!({
            "jsonrpc": "1.0",
            "id": "ork",
            "method": method,
            "params": params,
        });
        let mut req = self.client.post(url).json(&body);
        match auth {
            RpcAuth::None => {}
            RpcAuth::UserPass(u, p) => req = req.basic_auth(u, Some(p)),
            RpcAuth::Cookie(path) => {
                let cookie = std::fs::read_to_string(path)
                    .map_err(|e| chain_err(format!("{}: {e}", path.display())))?;
                let (u, p) = cookie
                    .trim()
                    .split_once(':')
                    .ok_or_else(|| chain_err(format!("{} is not a cookie", path.display())))?;
                req = req.basic_auth(u, Some(p));
            }
        }
        // Core answers RPC errors with HTTP 500 and a JSON body, so read the
        // body whatever the status.
        let resp = req.send().await.map_err(http_err)?;
        let status = resp.status();
        let text = resp.text().await.map_err(http_err)?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|_| chain_err(format!("{method}: HTTP {status}: {text}")))?;
        if !v["error"].is_null() {
            return Err(chain_err(format!("{method}: {}", v["error"])));
        }
        Ok(v["result"].clone())
    }
}

impl DifficultySource for Chain {
    async fn bits_at(&self, height: u32) -> Result<u32, Error> {
        let tip = self.tip_height().await?;
        if tip.saturating_add(1) < height.saturating_add(self.confirmations) {
            return Err(Error::BlockNotAvailable(height));
        }
        let hash = self.block_hash(height).await?;
        self.bits_of(&hash).await
    }
}

async fn check(resp: reqwest::Response) -> Result<reqwest::Response, Error> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let url = resp.url().to_string();
    let body = resp.text().await.unwrap_or_default();
    Err(chain_err(format!("{url}: HTTP {status}: {body}")))
}

fn as_u32(v: &Value, what: &str) -> Result<u32, Error> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| chain_err(format!("{what}: {v}")))
}

fn chain_err(msg: String) -> Error {
    Error::Chain(msg)
}

fn http_err(e: reqwest::Error) -> Error {
    Error::Chain(e.to_string())
}

/// Several independent chain sources that must agree. The tip is the
/// lowest any of them reports, and a block's `nBits` is only reported
/// when every source returns the same block hash and the same `nBits`
/// for that height, so one wrong or compromised explorer can stall a
/// resolution but can't change its outcome.
#[derive(Debug, Clone)]
pub struct Quorum {
    sources: Vec<Chain>,
}

impl Quorum {
    /// Agreement of all of `sources` (at least one).
    pub fn new(sources: Vec<Chain>) -> Result<Self, Error> {
        if sources.is_empty() {
            return Err(chain_err("no chain sources".into()));
        }
        Ok(Self { sources })
    }

    /// The sources.
    pub fn sources(&self) -> &[Chain] {
        &self.sources
    }

    /// The most confirmations any source requires.
    pub fn confirmations(&self) -> u32 {
        self.sources
            .iter()
            .map(Chain::confirmations)
            .max()
            .unwrap_or(1)
    }

    /// Fail unless every source is on `network`.
    pub async fn check_network(&self, network: &Network) -> Result<(), Error> {
        for s in &self.sources {
            s.check_network(network).await?;
        }
        Ok(())
    }

    /// The lowest tip any source reports.
    pub async fn tip_height(&self) -> Result<u32, Error> {
        let mut tip = u32::MAX;
        for s in &self.sources {
            tip = tip.min(s.tip_height().await?);
        }
        Ok(tip)
    }
}

impl DifficultySource for Quorum {
    async fn bits_at(&self, height: u32) -> Result<u32, Error> {
        let tip = self.tip_height().await?;
        if tip.saturating_add(1) < height.saturating_add(self.confirmations()) {
            return Err(Error::BlockNotAvailable(height));
        }
        let mut agreed: Option<(String, u32)> = None;
        for s in &self.sources {
            let hash = s.block_hash(height).await?;
            let bits = s.bits_of(&hash).await?;
            match &agreed {
                None => agreed = Some((hash, bits)),
                Some(a) if a == &(hash.clone(), bits) => {}
                Some((h, b)) => {
                    return Err(chain_err(format!(
                        "sources disagree at {height}: {h} / {b:08x} vs {hash} / {bits:08x}"
                    )))
                }
            }
        }
        Ok(agreed.expect("at least one source").1)
    }
}
