//! The oracle as a Nostr service (`nostr-server` feature).
//!
//! [`Server`] connects to the oracle's relays as its identity key and:
//!
//! - answers kind 23194 requests addressed to it ([`Server::run`]):
//!   decrypt, dispatch through [`Rpc`] to the [`OracleMint`] and its
//!   collateral [`Pool`], publish the encrypted kind 23195 response;
//! - publishes and keeps current what users read without asking
//!   ([`Server::publish`]): profile with the attestation key, relay list,
//!   NIP-87 announcement and collateral recommendation, NIP-47 info event,
//!   keysets and markets;
//! - resolves markets and posts the attestation note
//!   ([`Server::resolve_with`]).
//!
//! The oracle only ever connects out: to relays, and to its collateral
//! mints through [`CollateralMint`]. Nothing listens on a port.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nostr::{Event as NostrEvent, EventBuilder, EventId, Filter, Keys, Kind, RelayUrl, Timestamp};
use nostr_sdk::{Client, RelayPoolNotification};
use tokio::sync::RwLock;

/// Re-export of the `nostr-sdk` crate the server talks to relays with.
pub use ::nostr_sdk as sdk;

use super::{Error, EventType, Pool as MarketPool};
use crate::attestation::Attestation;
use crate::collateral::{CollateralMint, Pool};
use crate::oracle::OracleMint;
use crate::rpc::{self, Limits, Rpc};

/// How the server presents itself and what it accepts.
#[derive(Debug, Clone)]
pub struct Config {
    /// Relays the oracle reads and writes (published as its NIP-65 list and
    /// in its `nostr:` address).
    pub relays: Vec<RelayUrl>,
    /// Display name on the profile and in `v1/info`.
    pub name: String,
    /// Description on the profile and in `v1/info`.
    pub about: String,
    /// NIP-87 `n` tag, e.g. `mainnet`.
    pub network: String,
    /// Extra NIP-87 `u` tags (HTTP or onion URLs the operator opted into).
    pub urls: Vec<String>,
    /// NIP-13 work required on requests, in bits (0 = none).
    pub min_pow: u8,
    /// Largest request `content` accepted, in bytes.
    pub max_request_bytes: usize,
    /// Input, output and cache limits.
    pub limits: Limits,
}

impl Config {
    /// Defaults for an oracle on `relays`.
    pub fn new(name: impl Into<String>, relays: Vec<RelayUrl>) -> Self {
        Self {
            relays,
            name: name.into(),
            about: String::new(),
            network: "mainnet".into(),
            urls: Vec::new(),
            min_pow: 0,
            max_request_bytes: 128 * 1024,
            limits: Limits::default(),
        }
    }
}

/// An oracle-mint served over Nostr.
pub struct Server<E: EventType, C: CollateralMint> {
    identity: Keys,
    client: Client,
    oracle: RwLock<OracleMint<E>>,
    pool: Pool<C>,
    rpc: Rpc,
    config: Config,
    market_events: Mutex<HashMap<String, EventId>>,
}

impl<E: EventType, C: CollateralMint + 'static> Server<E, C> {
    /// Set up the server and connect to `config.relays`. Call
    /// [`Self::publish`], then [`Self::run`].
    pub async fn new(
        identity: Keys,
        oracle: OracleMint<E>,
        pool: Pool<C>,
        config: Config,
    ) -> Result<Arc<Self>, Error> {
        let info = rpc::mint_info(
            &config.name,
            &config.about,
            &identity.public_key().to_hex(),
            &oracle,
            &pool,
        );
        let client = Client::new(identity.clone());
        for relay in &config.relays {
            client
                .add_relay(relay.clone())
                .await
                .map_err(|e| Error::Relay(e.to_string()))?;
        }
        client.connect().await;
        client.wait_for_connection(Duration::from_secs(5)).await;
        Ok(Arc::new(Self {
            rpc: Rpc::new(info, config.limits),
            identity,
            client,
            oracle: RwLock::new(oracle),
            pool,
            config,
            market_events: Mutex::new(HashMap::new()),
        }))
    }

    /// The oracle-mint. Take the read lock to inspect it; operations that
    /// need the write lock (resolution) go through [`Self::resolve_with`].
    pub fn oracle(&self) -> &RwLock<OracleMint<E>> {
        &self.oracle
    }

    /// The collateral pool, e.g. to [`Pool::retry`] pending payouts.
    pub fn pool(&self) -> &Pool<C> {
        &self.pool
    }

    /// The relay client.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The oracle's identity public key.
    pub fn public_key(&self) -> nostr::PublicKey {
        self.identity.public_key()
    }

    /// Answer one request event. Returns the response event to publish, or
    /// `None` when the request is dropped: not for us, expired, too large,
    /// without enough work, undecryptable, or a duplicate of one running.
    /// No network: [`Self::run`] does the sending.
    pub async fn handle(&self, event: &NostrEvent) -> Option<NostrEvent> {
        let resp = match super::parse_request(
            event,
            &self.identity,
            self.config.max_request_bytes,
            self.config.min_pow,
        ) {
            Ok(req) => {
                let oracle = self.oracle.read().await;
                self.rpc.call(&oracle, &self.pool, &req).await?
            }
            Err(Error::Json(e)) => rpc::Response {
                result_type: String::new(),
                result: None,
                error: Some(cdk_common::error::ErrorResponse {
                    code: cdk_common::error::ErrorCode::from_code(rpc::codes::BAD_REQUEST),
                    detail: format!("bad request: {e}"),
                }),
            },
            Err(e) => {
                tracing::debug!("dropping request {}: {e}", event.id);
                return None;
            }
        };
        super::response(&self.identity, event, &resp).ok()
    }

    /// Serve requests until the relay client shuts down. Each request is
    /// handled in its own task, so a slow collateral mint doesn't hold up
    /// the rest.
    pub async fn run(self: Arc<Self>) -> Result<(), Error> {
        let mut notifications = self.client.notifications();
        let filter = Filter::new()
            .kind(Kind::from(super::REQUEST_KIND))
            .pubkey(self.identity.public_key())
            .since(Timestamp::now());
        self.client
            .subscribe(filter, None)
            .await
            .map_err(|e| Error::Relay(e.to_string()))?;
        loop {
            match notifications.recv().await {
                Ok(RelayPoolNotification::Event { event, .. })
                    if event.kind == Kind::from(super::REQUEST_KIND) =>
                {
                    let me = self.clone();
                    tokio::spawn(async move {
                        if let Some(resp) = me.handle(&event).await {
                            if let Err(e) = me.client.send_event(&resp).await {
                                tracing::warn!("sending response to {}: {e}", event.id);
                            }
                        }
                    });
                }
                Ok(RelayPoolNotification::Shutdown) => return Ok(()),
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("lagged, {n} notifications dropped");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
            }
        }
    }

    /// Every public event the oracle publishes, freshly signed: profile,
    /// relay list, NIP-87 announcement and collateral recommendation,
    /// NIP-47 info, then each keyset and each market. Pure; see
    /// [`Self::publish`].
    pub async fn catalog(&self) -> Result<Vec<NostrEvent>, Error> {
        let oracle = self.oracle.read().await;
        let id = &self.identity;
        let now = Timestamp::now().as_secs();
        let mut events = vec![
            super::profile(
                id,
                &self.config.name,
                &self.config.about,
                &oracle.oracle_pubkey(),
                now,
            )?,
            EventBuilder::relay_list(self.config.relays.iter().map(|r| (r.clone(), None)))
                .sign_with_keys(id)
                .map_err(super::nostr_err)?,
            super::announcement(
                id,
                &id.public_key().to_hex(),
                &super::Endpoints {
                    relays: self.config.relays.clone(),
                    urls: self.config.urls.clone(),
                },
                &[1, 2, 3, 6, 7, 9, 12, 19],
                &self.config.network,
                &self.rpc_info(&oracle),
            )?,
            super::collateral_recommendation(id, &self.pool.mint().url(), &self.config.network)?,
            super::info(id, rpc::METHODS)?,
        ];
        for info in oracle.keyset_infos() {
            if let Some(ks) = oracle.keyset(&info.id) {
                events.push(super::keyset(id, &ks)?);
            }
        }
        for event in oracle.markets() {
            let keysets = oracle
                .outcome_keysets(&event.id())
                .ok_or_else(|| Error::Invalid(format!("no keysets for {}", event.id())))?;
            let pools = vec![MarketPool {
                pool: self.pool.name(),
                keysets,
            }];
            events.push(super::market(id, event, pools, None)?);
        }
        Ok(events)
    }

    /// Publish [`Self::catalog`] to the relays. Remembers each market
    /// event's id, which its attestation will name. Call at startup and
    /// whenever the catalog changes; replaceable kinds overwrite.
    pub async fn publish(&self) -> Result<(), Error> {
        for event in self.catalog().await? {
            if event.kind == Kind::from(super::APP_DATA_KIND) {
                if let Some(d) = event.tags.identifier() {
                    if let Some(market) = d.strip_prefix("ork/market/") {
                        self.market_events
                            .lock()
                            .expect("market events")
                            .insert(market.to_string(), event.id);
                    }
                }
            }
            self.send(&event).await?;
        }
        Ok(())
    }

    /// Settle market `id` from `evidence`, sign the attestation, post it as
    /// a kind 1 note in the oracle's feed, and republish the market's
    /// keysets as retired. Returns the attestation and the note.
    ///
    /// If posting fails, the market is still resolved (redemption is open);
    /// call [`Self::post_attestation`] to try the note again.
    pub async fn resolve_with(
        &self,
        id: &str,
        evidence: E::Evidence,
    ) -> Result<(Attestation<E>, NostrEvent), Error> {
        let att = self
            .oracle
            .write()
            .await
            .resolve_with(id, evidence)
            .map_err(Error::Oracle)?;
        let note = self.post_attestation(id).await?;
        Ok((att, note))
    }

    /// Post the attestation note for resolved market `id` and republish
    /// its keysets as retired. Safe to repeat; relays drop an identical
    /// note, but a fresh signature makes a new one, so callers should
    /// remember which notes went out.
    pub async fn post_attestation(&self, id: &str) -> Result<NostrEvent, Error> {
        let oracle = self.oracle.read().await;
        let att = oracle
            .resolution(id)
            .cloned()
            .ok_or_else(|| Error::Oracle(crate::Error::NotResolved(id.into())))?;
        let market_event = match self.market_event(id) {
            Some(e) => e,
            None => {
                // Never published: publish the definition now so the
                // attestation can point at it.
                let keysets = oracle.outcome_keysets(id).unwrap_or_default();
                let m = super::market(
                    &self.identity,
                    &att.event,
                    vec![MarketPool {
                        pool: self.pool.name(),
                        keysets,
                    }],
                    None,
                )?;
                self.send(&m).await?;
                self.market_events
                    .lock()
                    .expect("market events")
                    .insert(id.to_string(), m.id);
                m.id
            }
        };
        let note = super::attestation(&self.identity, &att, market_event)?;
        self.send(&note).await?;
        for ks in oracle.outcome_keysets(id).unwrap_or_default() {
            if let Some(ks) = oracle.keyset(&ks) {
                self.send(&super::keyset(&self.identity, &ks)?).await?;
            }
        }
        Ok(note)
    }

    /// Offer new markets while running: create their keysets, update
    /// `v1/info`, and republish the catalog. Markets already offered with
    /// the same terms are skipped.
    pub async fn add_markets(&self, events: impl IntoIterator<Item = E>) -> Result<(), Error> {
        {
            let mut oracle = self.oracle.write().await;
            for event in events {
                oracle.add_event(event).await.map_err(Error::Oracle)?;
            }
            self.rpc.set_info(self.rpc_info(&oracle));
        }
        self.publish().await
    }

    /// Id of the market event last published for `id`.
    pub fn market_event(&self, id: &str) -> Option<EventId> {
        self.market_events
            .lock()
            .expect("market events")
            .get(id)
            .copied()
    }

    fn rpc_info(&self, oracle: &OracleMint<E>) -> serde_json::Value {
        rpc::mint_info(
            &self.config.name,
            &self.config.about,
            &self.identity.public_key().to_hex(),
            oracle,
            &self.pool,
        )
    }

    async fn send(&self, event: &NostrEvent) -> Result<(), Error> {
        self.client
            .send_event(event)
            .await
            .map(|_| ())
            .map_err(|e| Error::Relay(e.to_string()))
    }
}
