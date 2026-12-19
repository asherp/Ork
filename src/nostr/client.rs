//! The wallet side of the Nostr transport (`nostr-client` feature).
//!
//! [`NostrConnector`] is what a wallet holds to talk to an oracle that has
//! no HTTP server: it sends each request as a NIP-47 kind 23194 event,
//! NIP-44 encrypted to the oracle and signed by a **fresh key**, and waits
//! for the oracle's kind 23195 answer (docs/NOSTR.md section 5.3). It is
//! the counterpart of the `server` module's `Server`; nothing here is
//! ork-specific beyond the `ork/v1/*` helpers, so the same connector talks
//! to any mint that serves the [`crate::rpc`] envelope over Nostr (hashu's
//! mine, asherp/hashu#259, is the second one planned).
//!
//! | method | call |
//! |---|---|
//! | `v1/info` | [`NostrConnector::info`] |
//! | `v1/keys`, `v1/keys/{id}`, `v1/keysets` | [`NostrConnector::keys`], [`NostrConnector::keyset`], [`NostrConnector::keysets`] |
//! | `v1/swap` | [`NostrConnector::swap`] |
//! | `v1/checkstate` | [`NostrConnector::check_state`] |
//! | `v1/restore` | [`NostrConnector::restore`] |
//! | `ork/v1/split` | [`NostrConnector::split`] |
//! | `ork/v1/payout_quote` | [`NostrConnector::payout_quote`] |
//! | `ork/v1/merge` | [`NostrConnector::merge`] |
//! | `ork/v1/redeem` | [`NostrConnector::redeem`] |
//! | anything else | [`NostrConnector::request`], [`NostrConnector::call`] |
//!
//! With the `cdk-wallet` feature the connector also implements CDK's
//! wallet `MintConnector`, so a CDK `Wallet` can swap, check and restore
//! against a Nostr-only mint (the `wallet` module).
//!
//! **Privacy.** Every attempt is signed by a key generated for it, never
//! the wallet's npub, so the oracle and relays can't link requests to each
//! other or to the user (section 5.5). The relay connection itself uses a
//! throwaway key too.
//!
//! **Retries** (section 5.6). Requests are ephemeral, so one can be lost.
//! The connector waits [`ClientConfig::timeout`], then sends the
//! **identical** request again (same params, new key) up to
//! [`ClientConfig::attempts`] times, and takes an answer to any attempt.
//! The oracle caches mutating calls by a hash of method and params, so a
//! retry of a swap that already went through gets the original
//! signatures, not "already spent". Callers retrying by hand must do the
//! same: never re-blind. A merge or redemption answered with
//! [`codes::PAYOUT_PENDING`] is retried
//! the same way until it finishes.
//!
//! Public data (markets, keysets, attestations, the attestation key) is
//! read from the oracle's published events with [`NostrConnector::markets`]
//! and friends, which is cheaper than asking (section 5.7).

use std::fmt;
use std::time::Duration;

use cdk_common::error::ErrorResponse;
use cdk_common::nuts::{
    CheckStateRequest, CheckStateResponse, CurrencyUnit, Id, KeySet, KeysResponse, KeysetResponse,
    MintInfo, RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use nostr::nips::nip19::Nip19Profile;
use nostr::nips::nip21::Nip21;
use nostr::{Event as NostrEvent, EventId, Filter, Keys, Kind, PublicKey, RelayUrl};
use nostr_sdk::{Client, RelayPoolNotification};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;

/// Re-export of the `nostr-sdk` crate the connector talks to relays with.
pub use ::nostr_sdk as sdk;

use super::{Error, EventType, MarketContent, ProfileOrk};
use crate::attestation::Attestation;
use crate::collateral::PayoutQuote;
use crate::rpc::{
    self, codes, MergeRequest, PayoutQuoteRequest, PayoutResponse, RedeemRequest, SplitRequest,
    SplitResponse,
};

/// How patient the connector is.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// How long to wait for an answer before sending the request again.
    pub timeout: Duration,
    /// How many times to send a request (1 = no retries).
    pub attempts: u32,
    /// Request lifetime (NIP-40 `expiration`), in seconds. The oracle
    /// ignores a request that arrives later.
    pub ttl: u64,
    /// NIP-13 work to put on requests, in bits. Match the oracle's
    /// `min_pow`; 0 = none.
    pub pow: u8,
    /// How many times to retry a merge or redemption that the oracle
    /// answered with "payout pending".
    pub pending_attempts: u32,
    /// Wait between those retries.
    pub pending_delay: Duration,
    /// How long to wait for relays when connecting and when reading
    /// published events.
    pub fetch_timeout: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            attempts: 3,
            ttl: 60,
            pow: 0,
            pending_attempts: 5,
            pending_delay: Duration::from_secs(2),
            fetch_timeout: Duration::from_secs(5),
        }
    }
}

/// A wallet's connection to one oracle (or any mint serving the
/// [`crate::rpc`] envelope) over Nostr relays.
#[derive(Clone)]
pub struct NostrConnector {
    oracle: PublicKey,
    relays: Vec<RelayUrl>,
    client: Client,
    config: ClientConfig,
}

impl fmt::Debug for NostrConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NostrConnector")
            .field("oracle", &self.oracle.to_hex())
            .field("relays", &self.relays)
            .finish_non_exhaustive()
    }
}

impl NostrConnector {
    /// Connect to `relays` to talk to the oracle whose identity is
    /// `oracle`. Use the relays from its `nostr:` address or NIP-65 list.
    pub async fn new(
        oracle: PublicKey,
        relays: Vec<RelayUrl>,
        config: ClientConfig,
    ) -> Result<Self, Error> {
        if relays.is_empty() {
            return Err(Error::Invalid("no relays to reach the oracle on".into()));
        }
        // The relay connection is a throwaway key (it only matters to
        // relays that want NIP-42 auth); requests are signed by their own.
        let client = Client::new(Keys::generate());
        for relay in &relays {
            client
                .add_relay(relay.clone())
                .await
                .map_err(|e| Error::Relay(e.to_string()))?;
        }
        client.connect().await;
        client.wait_for_connection(config.fetch_timeout).await;
        Ok(Self {
            oracle,
            relays,
            client,
            config,
        })
    }

    /// Connect using the oracle's address: `nostr:nprofile1…` (what its
    /// NIP-87 announcement's `u` tag carries), `nostr://nprofile1…` (the
    /// same as a URL, which is how a CDK wallet stores it), or a bare
    /// `nprofile1…`. An `npub` has no relays, so give them in `extra_relays`.
    pub async fn from_uri(
        uri: &str,
        extra_relays: Vec<RelayUrl>,
        config: ClientConfig,
    ) -> Result<Self, Error> {
        let (oracle, mut relays) = parse_uri(uri)?;
        for r in extra_relays {
            if !relays.contains(&r) {
                relays.push(r);
            }
        }
        Self::new(oracle, relays, config).await
    }

    /// The oracle's identity key.
    pub fn oracle(&self) -> PublicKey {
        self.oracle
    }

    /// The relays requests go to.
    pub fn relays(&self) -> &[RelayUrl] {
        &self.relays
    }

    /// The settings in force.
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// The relay client, e.g. to read other events.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// `nostr:nprofile1…` for the oracle and these relays.
    pub fn uri(&self) -> Result<String, Error> {
        super::nostr_uri(&self.oracle, &self.relays)
    }

    /// Disconnect from the relays.
    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }

    // -----------------------------------------------------------------------
    // Transport

    /// Send one request and return the oracle's response, error or not.
    /// Retries per [`ClientConfig`]; fails with [`Error::Timeout`] if no
    /// attempt is answered.
    pub async fn call(&self, req: &rpc::Request) -> Result<rpc::Response, Error> {
        let mut notes = self.client.notifications();
        let mut sent: Vec<(Keys, EventId)> = Vec::new();
        let mut subs = Vec::new();
        let result = async {
            for _ in 0..self.config.attempts.max(1) {
                let me = Keys::generate();
                let event =
                    super::request(&me, &self.oracle, req, self.config.ttl, self.config.pow)?;
                // Subscribe before sending: responses are ephemeral, and a
                // relay only forwards them to subscriptions it already has.
                let filter = Filter::new()
                    .kind(Kind::from(super::RESPONSE_KIND))
                    .author(self.oracle)
                    .pubkey(me.public_key())
                    .event(event.id);
                let sub = self
                    .client
                    .subscribe(filter, None)
                    .await
                    .map_err(|e| Error::Relay(e.to_string()))?;
                subs.push(sub.val);
                sent.push((me, event.id));
                self.client
                    .send_event(&event)
                    .await
                    .map_err(|e| Error::Relay(e.to_string()))?;
                let wait = self.wait(&mut notes, &sent);
                match tokio::time::timeout(self.config.timeout, wait).await {
                    Ok(answer) => return answer,
                    Err(_) => continue,
                }
            }
            Err(Error::Timeout)
        }
        .await;
        for sub in &subs {
            self.client.unsubscribe(sub).await;
        }
        result
    }

    /// Wait for a response to any of the attempts in `sent`.
    async fn wait(
        &self,
        notes: &mut tokio::sync::broadcast::Receiver<RelayPoolNotification>,
        sent: &[(Keys, EventId)],
    ) -> Result<rpc::Response, Error> {
        loop {
            match notes.recv().await {
                Ok(RelayPoolNotification::Event { event, .. }) => {
                    if let Some(resp) = self.match_response(&event, sent) {
                        return Ok(resp);
                    }
                }
                Ok(RelayPoolNotification::Shutdown) | Err(RecvError::Closed) => {
                    return Err(Error::Relay("relay client shut down".into()))
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
            }
        }
    }

    fn match_response(
        &self,
        event: &NostrEvent,
        sent: &[(Keys, EventId)],
    ) -> Option<rpc::Response> {
        if event.kind != Kind::from(super::RESPONSE_KIND) {
            return None;
        }
        sent.iter()
            .find_map(|(me, id)| super::parse_response(event, me, &self.oracle, id).ok())
    }

    /// Call `method` with `params` and deserialize the result. A NUT error
    /// from the oracle is [`Error::Response`].
    pub async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> Result<T, Error> {
        let req = rpc::Request {
            method: method.to_string(),
            params: serde_json::to_value(params)?,
        };
        self.call(&req)
            .await?
            .into_result()
            .map_err(Error::Response)
    }

    /// [`Self::request`], retrying the identical request while the oracle
    /// says the payout is pending (its swap at the collateral mint hasn't
    /// gone through yet).
    async fn request_payout<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> Result<T, Error> {
        let mut tries = 0;
        loop {
            match self.request(method, params).await {
                Err(Error::Response(e))
                    if e.code.to_code() == codes::PAYOUT_PENDING
                        && tries < self.config.pending_attempts =>
                {
                    tries += 1;
                    tokio::time::sleep(self.config.pending_delay).await;
                }
                other => return other,
            }
        }
    }

    // -----------------------------------------------------------------------
    // Standard Cashu methods

    /// `v1/info`: NUT-06 mint info.
    pub async fn info(&self) -> Result<MintInfo, Error> {
        self.request("v1/info", &()).await
    }

    /// `v1/info` as raw JSON, including the `ork` section (methods,
    /// redemption fee, attestation key, collateral, markets).
    pub async fn info_json(&self) -> Result<serde_json::Value, Error> {
        self.request("v1/info", &()).await
    }

    /// `v1/keys`: keys of the active keysets (NUT-01).
    pub async fn keys(&self) -> Result<Vec<KeySet>, Error> {
        let r: KeysResponse = self.request("v1/keys", &()).await?;
        Ok(r.keysets)
    }

    /// `v1/keys/{id}`: one keyset's keys, checked against its id (NUT-02),
    /// so the oracle can't hand out other keys under a known id.
    pub async fn keyset(&self, id: Id) -> Result<KeySet, Error> {
        let r: KeysResponse = self.request(&format!("v1/keys/{id}"), &()).await?;
        let ks = r
            .keysets
            .into_iter()
            .find(|k| k.id == id)
            .ok_or_else(|| Error::Invalid(format!("keyset {id} missing from the answer")))?;
        ks.verify_id()
            .map_err(|e| Error::Invalid(format!("keyset id: {e}")))?;
        Ok(ks)
    }

    /// `v1/keysets`: every keyset, active or not (NUT-02).
    pub async fn keysets(&self) -> Result<KeysetResponse, Error> {
        self.request("v1/keysets", &()).await
    }

    /// `v1/swap` (NUT-03). On an ork oracle inputs and outputs must share
    /// one keyset.
    pub async fn swap(&self, req: &SwapRequest) -> Result<SwapResponse, Error> {
        self.request("v1/swap", req).await
    }

    /// `v1/checkstate` (NUT-07).
    pub async fn check_state(&self, req: &CheckStateRequest) -> Result<CheckStateResponse, Error> {
        self.request("v1/checkstate", req).await
    }

    /// `v1/restore` (NUT-09).
    pub async fn restore(&self, req: &RestoreRequest) -> Result<RestoreResponse, Error> {
        self.request("v1/restore", req).await
    }

    // -----------------------------------------------------------------------
    // Ork methods

    /// `ork/v1/split`: deposit collateral-mint proofs, get blind signatures
    /// on one set of outputs per outcome.
    pub async fn split(&self, req: &SplitRequest) -> Result<SplitResponse, Error> {
        self.request("ork/v1/split", req).await
    }

    /// `ork/v1/payout_quote`: what a merge (before resolution) or a
    /// redemption (after) of `amount` claims pays, at which collateral
    /// keyset, and what the outputs must total. `mint` (domain, URL, Nostr
    /// key or onion address) and `unit` pick the collateral pool; leave
    /// them `None` while the oracle has one.
    pub async fn payout_quote(
        &self,
        market: &str,
        amount: u64,
        mint: Option<&str>,
        unit: Option<CurrencyUnit>,
    ) -> Result<PayoutQuote, Error> {
        self.request(
            "ork/v1/payout_quote",
            &PayoutQuoteRequest {
                market: market.to_string(),
                amount,
                mint: mint.map(str::to_string),
                unit,
            },
        )
        .await
    }

    /// `ork/v1/merge`: return a complete set before resolution for the
    /// collateral mint's signatures on the user's outputs. Retries while
    /// the payout is pending.
    pub async fn merge(&self, req: &MergeRequest) -> Result<PayoutResponse, Error> {
        self.request_payout("ork/v1/merge", req).await
    }

    /// `ork/v1/redeem`: winning claims after resolution for the collateral
    /// mint's signatures on the user's outputs. Retries while the payout
    /// is pending.
    pub async fn redeem(&self, req: &RedeemRequest) -> Result<PayoutResponse, Error> {
        self.request_payout("ork/v1/redeem", req).await
    }

    // -----------------------------------------------------------------------
    // Published events (read, don't ask)

    async fn fetch(&self, filter: Filter) -> Result<Vec<NostrEvent>, Error> {
        let events = self
            .client
            .fetch_events(filter.author(self.oracle), self.config.fetch_timeout)
            .await
            .map_err(|e| Error::Relay(e.to_string()))?;
        Ok(events.into_iter().collect())
    }

    /// The oracle's current attestation key, from its profile (section 3.1).
    pub async fn attestation_key(&self) -> Result<ProfileOrk, Error> {
        let events = self
            .fetch(Filter::new().kind(Kind::from(super::PROFILE_KIND)))
            .await?;
        events
            .iter()
            .max_by_key(|e| e.created_at)
            .ok_or_else(|| Error::Unexpected("no profile published".into()))
            .and_then(|e| super::attestation_key_from_profile(e, &self.oracle))
    }

    /// Every market of event type `E` the oracle publishes, each with the
    /// id of the market event (pin it: attestations commit to it). Events
    /// that fail [`super::parse_market`] are skipped.
    pub async fn markets<E: EventType>(&self) -> Result<Vec<(EventId, MarketContent<E>)>, Error> {
        let events = self
            .fetch(
                Filter::new()
                    .kind(Kind::from(super::APP_DATA_KIND))
                    .hashtag(E::EVENT_TYPE),
            )
            .await?;
        Ok(events
            .iter()
            .filter_map(|e| Some((e.id, super::parse_market::<E>(e, &self.oracle).ok()?)))
            .collect())
    }

    /// One market by id, with its market event id.
    pub async fn market<E: EventType>(
        &self,
        id: &str,
    ) -> Result<(EventId, MarketContent<E>), Error> {
        let events = self
            .fetch(
                Filter::new()
                    .kind(Kind::from(super::APP_DATA_KIND))
                    .identifier(super::market_d(id)),
            )
            .await?;
        let event = events
            .iter()
            .max_by_key(|e| e.created_at)
            .ok_or_else(|| Error::Unexpected(format!("market {id} not published")))?;
        Ok((event.id, super::parse_market::<E>(event, &self.oracle)?))
    }

    /// A published keyset, checked against its id.
    pub async fn published_keyset(&self, id: &Id) -> Result<KeySet, Error> {
        let events = self
            .fetch(
                Filter::new()
                    .kind(Kind::from(super::APP_DATA_KIND))
                    .identifier(super::keyset_d(id)),
            )
            .await?;
        let event = events
            .iter()
            .max_by_key(|e| e.created_at)
            .ok_or_else(|| Error::Unexpected(format!("keyset {id} not published")))?;
        super::parse_keyset(event, &self.oracle)
    }

    /// The attestations the oracle has posted for market `id`, oldest
    /// first. More than one with different outcomes is equivocation: a
    /// signed fraud proof (section 4.4).
    pub async fn attestations<E: EventType>(&self, id: &str) -> Result<Vec<Attestation<E>>, Error> {
        let coord = format!(
            "{}:{}:{}",
            super::APP_DATA_KIND,
            self.oracle.to_hex(),
            super::market_d(id)
        );
        let mut events = self
            .fetch(
                Filter::new()
                    .kind(Kind::from(super::NOTE_KIND))
                    .hashtag(super::ATTESTATION_HASHTAG)
                    .custom_tag(nostr::SingleLetterTag::lowercase(nostr::Alphabet::A), coord),
            )
            .await?;
        events.sort_by_key(|e| e.created_at);
        Ok(events
            .iter()
            .filter_map(|e| super::parse_attestation::<E>(e, &self.oracle).ok())
            .collect())
    }
}

/// Parse an oracle address into its identity and relays. Accepts
/// `nostr:` and `nostr://` prefixes, `nprofile` (with relays) and `npub`
/// or hex (without).
pub fn parse_uri(uri: &str) -> Result<(PublicKey, Vec<RelayUrl>), Error> {
    let bare = uri.trim();
    let bare = bare
        .strip_prefix("nostr://")
        .or_else(|| bare.strip_prefix("nostr:"))
        .unwrap_or(bare)
        .trim_end_matches('/');
    let bad = |e: &dyn fmt::Display| Error::Invalid(format!("oracle address {uri}: {e}"));
    if let Ok(nip21) = Nip21::parse(&format!("nostr:{bare}")) {
        return match nip21 {
            Nip21::Pubkey(pk) => Ok((pk, Vec::new())),
            Nip21::Profile(Nip19Profile {
                public_key, relays, ..
            }) => Ok((public_key, relays)),
            _ => Err(bad(&"not a public key or profile")),
        };
    }
    PublicKey::parse(bare)
        .map(|pk| (pk, Vec::new()))
        .map_err(|e| bad(&e))
}

/// Whether an oracle error means "not a method here": what an ork oracle
/// answers to a mint or melt call, for example.
pub fn is_not_implemented(e: &ErrorResponse) -> bool {
    e.code.to_code() == codes::NOT_IMPLEMENTED
}
