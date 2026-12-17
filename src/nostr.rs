//! Nostr events for running an oracle with no server (`nostr` feature).
//!
//! This module builds and verifies the public events described in
//! `docs/NOSTR.md`, using existing Nostr kinds only:
//!
//! | What | Kind | Builder | Parser |
//! |---|---|---|---|
//! | Profile with the current attestation key | 0 (NIP-01) | [`profile`] | [`attestation_key_from_profile`] |
//! | Oracle announcement | 38172 (NIP-87) | [`announcement`] | |
//! | Accepted collateral mint | 38000 (NIP-87) | [`collateral_recommendation`] | |
//! | Market definition | 30078 (NIP-78), `d` = `ork/market/<id>` | [`market`] | [`parse_market`] |
//! | Keyset | 30078 (NIP-78), `d` = `ork/keyset/<id>` | [`keyset`] | [`parse_keyset`] |
//! | Attestation | 1 (NIP-01 note, in the oracle's feed) | [`attestation`] | [`parse_attestation`] |
//! | Methods the oracle answers | 13194 (NIP-47 info) | [`info`] | |
//! | Request (client, fresh key) | 23194 (NIP-47) | [`request`] | [`parse_request`] |
//! | Response | 23195 (NIP-47) | [`response`] | [`parse_response`] |
//!
//! Requests and responses carry [`crate::rpc`] JSON, NIP-44 v2 encrypted
//! between the oracle's identity and the request's (fresh) key.
//! Every event is signed by the oracle's **identity key** (its npub). The
//! **attestation key** that signs each inner [`Attestation`] is separate
//! and is published on the profile, so either key can rotate.
//!
//! Everything in this module is pure: no relays, no network. The
//! `server` submodule (`nostr-server` feature) connects to relays,
//! answers requests and publishes these events; the `client` submodule
//! (`nostr-client` feature) is the wallet side that sends requests.

use cdk_common::nuts::{Id, KeySet};
use nostr::nips::nip01::Coordinate;
use nostr::nips::nip19::{Nip19Profile, ToBech32};
use nostr::{
    Event as NostrEvent, EventBuilder, EventId, Keys, Kind, Metadata, PublicKey, RelayUrl, Tag,
    TagKind, Timestamp,
};
use serde::{Deserialize, Serialize};

/// Re-export of the `nostr` crate these events are built with.
pub use ::nostr as sdk;

use crate::attestation::Attestation;
use crate::difficulty::DifficultyEvent;
use crate::event::{Categorical, Event};
use crate::rpc;

#[cfg(feature = "nostr-client")]
pub mod client;
#[cfg(feature = "nostr-server")]
pub mod server;
#[cfg(feature = "cdk-wallet")]
pub mod wallet;

/// NIP-01 profile metadata.
pub const PROFILE_KIND: u16 = 0;
/// NIP-01 text note: attestations go in the oracle's public feed.
pub const NOTE_KIND: u16 = 1;
/// NIP-78 addressable application data: markets and keysets.
pub const APP_DATA_KIND: u16 = 30078;
/// NIP-87 Cashu mint announcement.
pub const ANNOUNCE_KIND: u16 = 38172;
/// NIP-87 mint recommendation.
pub const RECOMMEND_KIND: u16 = 38000;

/// NIP-47 info event: the methods the oracle answers.
pub const INFO_KIND: u16 = 13194;
/// NIP-47 request, ephemeral, encrypted to the oracle.
pub const REQUEST_KIND: u16 = 23194;
/// NIP-47 response, ephemeral, encrypted to the requester.
pub const RESPONSE_KIND: u16 = 23195;
/// Value of the `encryption` tag on requests, responses and the info event.
pub const ENCRYPTION: &str = "nip44_v2";

/// Hashtag on every ork event.
pub const ORK_TAG: &str = "ork";
/// Hashtag on attestation notes, so the track record is one filter:
/// `{"kinds":[1], "authors":[<identity>], "#t":["ork-attestation"]}`.
pub const ATTESTATION_HASHTAG: &str = "ork-attestation";
/// Tag carrying the full JSON payload (attestation notes).
pub const PAYLOAD_TAG: &str = "ork";
/// Version of the JSON shapes in this module.
pub const VERSION: u32 = 1;

/// `d` tag of a market's app-data event.
pub fn market_d(event_id: &str) -> String {
    format!("ork/market/{event_id}")
}

/// `d` tag of a keyset's app-data event.
pub fn keyset_d(id: &Id) -> String {
    format!("ork/keyset/{id}")
}

/// Errors from building or checking Nostr events.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Signing or tag construction failed.
    #[error("nostr: {0}")]
    Nostr(String),
    /// JSON (de)serialization failed.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// The event isn't what the parser expects (kind, author, tags).
    #[error("unexpected event: {0}")]
    Unexpected(String),
    /// The Nostr signature or id doesn't verify.
    #[error("bad nostr signature")]
    BadSignature,
    /// The payload is inconsistent with itself or its tags.
    #[error("invalid payload: {0}")]
    Invalid(String),
    /// A request is expired, lacks proof of work, or is too large.
    #[error("refused: {0}")]
    Refused(String),
    /// Relay or connection failure.
    #[error("relay: {0}")]
    Relay(String),
    /// No response within the client's timeout, after every attempt.
    #[error("no response from the oracle")]
    Timeout,
    /// The oracle answered with a NUT error (`{code, detail}`).
    #[error("oracle answered {}: {}", .0.code.to_code(), .0.detail)]
    Response(cdk_common::error::ErrorResponse),
    /// The oracle-mint refused an operation.
    #[error("oracle: {0}")]
    Oracle(crate::Error),
    /// The inner attestation failed [`Attestation::verify`].
    #[error("attestation: {0}")]
    Attestation(#[from] crate::Error),
}

fn nostr_err(e: impl std::fmt::Display) -> Error {
    Error::Nostr(e.to_string())
}

/// A short, stable name for an event type, used in `t` tags and the
/// market JSON so clients know how to read `event`.
pub trait EventType: Event {
    /// For example `categorical` or `btc-difficulty`.
    const EVENT_TYPE: &'static str;
}

impl EventType for Categorical {
    const EVENT_TYPE: &'static str = "categorical";
}

impl EventType for DifficultyEvent {
    const EVENT_TYPE: &'static str = "btc-difficulty";
}

// ---------------------------------------------------------------------------
// Profile (kind 0)

/// The `ork` object in the profile's `content`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileOrk {
    /// Current attestation key (x-only hex).
    pub attestation_pubkey: String,
    /// Unix time it took effect.
    pub since: u64,
}

/// Kind 0 profile for the oracle. `name` and `about` are shown by any Nostr
/// client; `ork.attestation_pubkey` names the current attestation key.
/// Rotating that key is publishing this again with the new key.
pub fn profile(
    identity: &Keys,
    name: &str,
    about: &str,
    attestation_pubkey: &cdk_common::bitcoin::secp256k1::XOnlyPublicKey,
    since: u64,
) -> Result<NostrEvent, Error> {
    let ork = ProfileOrk {
        attestation_pubkey: attestation_pubkey.to_string(),
        since,
    };
    let metadata = Metadata::new()
        .name(name)
        .about(about)
        .custom_field("bot", true)
        .custom_field("ork", serde_json::to_value(&ork)?);
    EventBuilder::metadata(&metadata)
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// Read the current attestation key from a profile event by `identity`.
pub fn attestation_key_from_profile(
    event: &NostrEvent,
    identity: &PublicKey,
) -> Result<ProfileOrk, Error> {
    check(event, PROFILE_KIND, identity)?;
    let content: serde_json::Value = serde_json::from_str(&event.content)?;
    let ork = content
        .get("ork")
        .ok_or_else(|| Error::Unexpected("profile has no ork field".into()))?;
    Ok(serde_json::from_value(ork.clone())?)
}

// ---------------------------------------------------------------------------
// NIP-87 announcement and recommendations

/// How to reach the oracle: always Nostr, plus any HTTP or onion URL the
/// operator opted into (docs/NOSTR.md section 5.8).
#[derive(Debug, Clone, Default)]
pub struct Endpoints {
    /// Relays the oracle reads and writes (also in its NIP-65 list).
    pub relays: Vec<RelayUrl>,
    /// Extra `u` tags, e.g. `https://…` or `http://….onion`.
    pub urls: Vec<String>,
}

/// The identity key as a NUT-06 `pubkey`: compressed SEC1 hex with an
/// even y (`02` + the x-only key), which is the point a Nostr key names.
/// CDK wallets parse NUT-06 pubkeys as 33-byte keys, so the bare x-only
/// hex would make `v1/info` unreadable to them.
pub fn mint_pubkey(identity: &PublicKey) -> String {
    format!("02{}", identity.to_hex())
}

/// `nostr:nprofile1…` for the identity and its relays.
pub fn nostr_uri(identity: &PublicKey, relays: &[RelayUrl]) -> Result<String, Error> {
    let profile = Nip19Profile::new(*identity, relays.iter().cloned());
    Ok(format!("nostr:{}", profile.to_bech32().map_err(nostr_err)?))
}

/// NIP-87 kind 38172 announcement. `d` = the oracle's NUT-06 pubkey, `u`
/// = its `nostr:` address first, then any opted-in URLs. `mint_info` is the
/// NUT-06 info JSON, published as `content`.
pub fn announcement(
    identity: &Keys,
    mint_pubkey: &str,
    endpoints: &Endpoints,
    nuts: &[u8],
    network: &str,
    mint_info: &serde_json::Value,
) -> Result<NostrEvent, Error> {
    let mut tags = vec![
        Tag::identifier(mint_pubkey),
        Tag::custom(
            TagKind::custom("u"),
            [nostr_uri(&identity.public_key(), &endpoints.relays)?],
        ),
    ];
    for url in &endpoints.urls {
        tags.push(Tag::custom(TagKind::custom("u"), [url.clone()]));
    }
    tags.push(Tag::custom(
        TagKind::custom("nuts"),
        [nuts.iter().map(u8::to_string).collect::<Vec<_>>().join(",")],
    ));
    tags.push(Tag::custom(TagKind::custom("n"), [network]));
    tags.push(Tag::hashtag(ORK_TAG));
    EventBuilder::new(Kind::from(ANNOUNCE_KIND), mint_info.to_string())
        .tags(tags)
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// NIP-87 kind 38000 recommendation of one accepted collateral mint, so the
/// oracle's collateral list is public and machine readable.
pub fn collateral_recommendation(
    identity: &Keys,
    mint_url: &str,
    network: &str,
) -> Result<NostrEvent, Error> {
    EventBuilder::new(Kind::from(RECOMMEND_KIND), "")
        .tags([
            Tag::identifier(mint_url),
            Tag::custom(TagKind::custom("k"), [ANNOUNCE_KIND.to_string()]),
            Tag::custom(TagKind::custom("u"), [mint_url]),
            Tag::custom(TagKind::custom("n"), [network]),
            Tag::hashtag(ORK_TAG),
        ])
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

// ---------------------------------------------------------------------------
// Markets (kind 30078)

/// One collateral pool of a market and its outcome keysets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    /// Pool name, e.g. `<collateral mint>|TiH|486`.
    pub pool: String,
    /// One keyset per outcome, in outcome order.
    pub keysets: Vec<Id>,
}

/// When a market is expected to resolve: a display hint, not signed into
/// the event's terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvesAt {
    /// At this Bitcoin block height.
    BlockHeight(u32),
    /// At this Unix time.
    UnixTime(u64),
}

/// `content` of a market event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct MarketContent<E: Event> {
    /// Shape version, [`VERSION`].
    pub version: u32,
    /// [`EventType::EVENT_TYPE`].
    pub event_type: String,
    /// [`Event::id`].
    pub id: String,
    /// [`Event::terms`]: what every attestation for this market signs.
    pub terms: String,
    /// [`Event::describe`] for each outcome.
    pub outcomes: Vec<String>,
    /// The full event, so clients can run [`Event::settle`] themselves.
    pub event: E,
    /// Expected resolution, for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolves_at: Option<ResolvesAt>,
    /// Collateral pools and their keysets.
    pub pools: Vec<Pool>,
}

/// Kind 30078 market definition, `d` = `ork/market/<id>`, with one `a`
/// tag per keyset event.
pub fn market<E: EventType>(
    identity: &Keys,
    event: &E,
    pools: Vec<Pool>,
    resolves_at: Option<ResolvesAt>,
) -> Result<NostrEvent, Error> {
    for p in &pools {
        if p.keysets.len() != event.outcomes() {
            return Err(Error::Invalid(format!(
                "pool {} has {} keysets for {} outcomes",
                p.pool,
                p.keysets.len(),
                event.outcomes()
            )));
        }
    }
    let content = MarketContent {
        version: VERSION,
        event_type: E::EVENT_TYPE.to_string(),
        id: event.id(),
        terms: event.terms(),
        outcomes: (0..event.outcomes()).map(|i| event.describe(i)).collect(),
        event: event.clone(),
        resolves_at,
        pools,
    };
    let mut tags = vec![
        Tag::identifier(market_d(&content.id)),
        Tag::hashtag(ORK_TAG),
        Tag::hashtag(E::EVENT_TYPE),
    ];
    for id in content.pools.iter().flat_map(|p| &p.keysets) {
        let coord = Coordinate::new(Kind::from(APP_DATA_KIND), identity.public_key())
            .identifier(keyset_d(id));
        tags.push(Tag::coordinate(coord, None));
    }
    EventBuilder::new(Kind::from(APP_DATA_KIND), serde_json::to_string(&content)?)
        .tags(tags)
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// Check a market event by `identity` and return its content. Checks that
/// `d`, `id`, `terms` and `outcomes` all agree with the embedded event.
pub fn parse_market<E: EventType>(
    event: &NostrEvent,
    identity: &PublicKey,
) -> Result<MarketContent<E>, Error> {
    check(event, APP_DATA_KIND, identity)?;
    let content: MarketContent<E> = serde_json::from_str(&event.content)?;
    let ev = &content.event;
    let consistent = content.event_type == E::EVENT_TYPE
        && content.id == ev.id()
        && content.terms == ev.terms()
        && content.outcomes.len() == ev.outcomes()
        && content
            .outcomes
            .iter()
            .enumerate()
            .all(|(i, l)| *l == ev.describe(i))
        && content
            .pools
            .iter()
            .all(|p| p.keysets.len() == ev.outcomes());
    if !consistent {
        return Err(Error::Invalid(
            "market content disagrees with its event".into(),
        ));
    }
    if event.tags.identifier() != Some(market_d(&content.id).as_str()) {
        return Err(Error::Invalid("d tag doesn't match the event id".into()));
    }
    Ok(content)
}

// ---------------------------------------------------------------------------
// Keysets (kind 30078)

/// Kind 30078 keyset event, `d` = `ork/keyset/<id>`, `content` = the NUT-02
/// keyset with its NUT-01 keys. Refuses a keyset whose id doesn't match its
/// keys. Republish with `active: Some(false)` to retire it.
pub fn keyset(identity: &Keys, keyset: &KeySet) -> Result<NostrEvent, Error> {
    keyset
        .verify_id()
        .map_err(|e| Error::Invalid(format!("keyset id: {e}")))?;
    EventBuilder::new(Kind::from(APP_DATA_KIND), serde_json::to_string(keyset)?)
        .tags([
            Tag::identifier(keyset_d(&keyset.id)),
            Tag::hashtag(ORK_TAG),
            Tag::custom(TagKind::custom("unit"), [keyset.unit.to_string()]),
        ])
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// Check a keyset event by `identity`: the keyset id must follow from its
/// keys (NUT-02) and match `d`, so keys can never change under an id.
pub fn parse_keyset(event: &NostrEvent, identity: &PublicKey) -> Result<KeySet, Error> {
    check(event, APP_DATA_KIND, identity)?;
    let ks: KeySet = serde_json::from_str(&event.content)?;
    ks.verify_id()
        .map_err(|e| Error::Invalid(format!("keyset id: {e}")))?;
    if event.tags.identifier() != Some(keyset_d(&ks.id).as_str()) {
        return Err(Error::Invalid("d tag doesn't match the keyset id".into()));
    }
    Ok(ks)
}

// ---------------------------------------------------------------------------
// Attestations (kind 1)

/// Kind 1 note announcing a resolution in the oracle's public feed.
///
/// `content` is one human-readable line. The `ork` tag carries the full
/// [`Attestation`] JSON with its inner signature by the attestation key;
/// the note itself is signed by the identity key. `market_event` is the id
/// of the exact market event the attestation is for.
pub fn attestation<E: EventType>(
    identity: &Keys,
    att: &Attestation<E>,
    market_event: EventId,
) -> Result<NostrEvent, Error> {
    att.verify()?;
    let id = att.event.id();
    let line = format!(
        "{id} resolved: {} (outcome {} of {})",
        att.event.describe(att.outcome),
        att.outcome,
        att.event.outcomes()
    );
    let coord =
        Coordinate::new(Kind::from(APP_DATA_KIND), identity.public_key()).identifier(market_d(&id));
    EventBuilder::new(Kind::from(NOTE_KIND), line)
        .tags([
            Tag::hashtag(ATTESTATION_HASHTAG),
            Tag::hashtag(E::EVENT_TYPE),
            Tag::coordinate(coord, None),
            Tag::event(market_event),
            Tag::custom(TagKind::custom("outcome"), [att.outcome.to_string()]),
            Tag::custom(TagKind::custom(PAYLOAD_TAG), [serde_json::to_string(att)?]),
        ])
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// Check an attestation note by `identity` and return the attestation.
///
/// Verifies the Nostr signature and author, the inner attestation signature
/// and that its outcome follows from its evidence, and that the `outcome`
/// and `a` tags agree with the payload. Callers should also check that
/// [`Attestation::oracle_pubkey`] is (or was) the attestation key on the
/// oracle's profile, and that the market event the `e` tag names is the one
/// they bought against.
pub fn parse_attestation<E: EventType>(
    event: &NostrEvent,
    identity: &PublicKey,
) -> Result<Attestation<E>, Error> {
    check(event, NOTE_KIND, identity)?;
    if !event.tags.hashtags().any(|t| t == ATTESTATION_HASHTAG) {
        return Err(Error::Unexpected("not an ork attestation note".into()));
    }
    let payload = tag_value(event, PAYLOAD_TAG)
        .ok_or_else(|| Error::Unexpected("no ork payload tag".into()))?;
    let att: Attestation<E> = serde_json::from_str(payload)?;
    att.verify()?;
    if tag_value(event, "outcome") != Some(att.outcome.to_string().as_str()) {
        return Err(Error::Invalid("outcome tag disagrees with payload".into()));
    }
    let want_a = format!(
        "{APP_DATA_KIND}:{}:{}",
        identity.to_hex(),
        market_d(&att.event.id())
    );
    if tag_value(event, "a") != Some(want_a.as_str()) {
        return Err(Error::Invalid("a tag doesn't name this market".into()));
    }
    Ok(att)
}

// ---------------------------------------------------------------------------
// Requests and responses (kinds 13194, 23194, 23195; NIP-47 shapes)

/// NIP-47 kind 13194 info event: `content` is the space-separated list of
/// methods the oracle answers, so NWC-style clients can see what's offered.
pub fn info(identity: &Keys, methods: &[&str]) -> Result<NostrEvent, Error> {
    EventBuilder::new(Kind::from(INFO_KIND), methods.join(" "))
        .tags([
            Tag::custom(TagKind::custom("encryption"), [ENCRYPTION]),
            Tag::hashtag(ORK_TAG),
        ])
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// Kind 23194 request to `oracle`, signed by `client` and encrypted to the
/// oracle. Use a **fresh key per request**, never your npub, so requests
/// can't be linked to each other or to you (docs/NOSTR.md section 5.5).
/// Expires `ttl` seconds from now; `pow` is NIP-13 difficulty (0 = none).
/// To retry, send the identical [`rpc::Request`] again (same outputs).
pub fn request(
    client: &Keys,
    oracle: &PublicKey,
    req: &rpc::Request,
    ttl: u64,
    pow: u8,
) -> Result<NostrEvent, Error> {
    let content = nostr::nips::nip44::encrypt(
        client.secret_key(),
        oracle,
        serde_json::to_string(req)?,
        nostr::nips::nip44::Version::V2,
    )
    .map_err(nostr_err)?;
    let mut builder = EventBuilder::new(Kind::from(REQUEST_KIND), content).tags([
        Tag::public_key(*oracle),
        Tag::custom(TagKind::custom("encryption"), [ENCRYPTION]),
        Tag::expiration(Timestamp::now() + ttl),
    ]);
    if pow > 0 {
        builder = builder.pow(pow);
    }
    builder.sign_with_keys(client).map_err(nostr_err)
}

/// Check a kind 23194 request addressed to `identity` and decrypt it.
///
/// Refuses (with [`Error::Refused`]) a request that is expired, larger than
/// `max_bytes`, or under `min_pow` bits of NIP-13 work. A request that
/// decrypts but isn't a valid [`rpc::Request`] is an [`Error::Json`]; the
/// server answers that one with an error, and drops the others.
pub fn parse_request(
    event: &NostrEvent,
    identity: &Keys,
    max_bytes: usize,
    min_pow: u8,
) -> Result<rpc::Request, Error> {
    if event.kind != Kind::from(REQUEST_KIND) {
        return Err(Error::Unexpected(format!(
            "kind {} instead of {REQUEST_KIND}",
            event.kind.as_u16()
        )));
    }
    if event.content.len() > max_bytes {
        return Err(Error::Refused("request too large".into()));
    }
    event.verify().map_err(|_| Error::BadSignature)?;
    if tag_value(event, "p") != Some(identity.public_key().to_hex().as_str()) {
        return Err(Error::Unexpected("not addressed to this oracle".into()));
    }
    if event.is_expired() {
        return Err(Error::Refused("expired".into()));
    }
    if min_pow > 0 && !event.check_pow(min_pow) {
        return Err(Error::Refused(format!("needs {min_pow} bits of work")));
    }
    if let Some(enc) = tag_value(event, "encryption") {
        if enc != ENCRYPTION {
            return Err(Error::Unexpected(format!("unsupported encryption {enc}")));
        }
    }
    let plain = nostr::nips::nip44::decrypt(identity.secret_key(), &event.pubkey, &event.content)
        .map_err(nostr_err)?;
    Ok(serde_json::from_str(&plain)?)
}

/// Kind 23195 response to `request`, encrypted to its author, with `p` =
/// the requester and `e` = the request id.
pub fn response(
    identity: &Keys,
    request: &NostrEvent,
    resp: &rpc::Response,
) -> Result<NostrEvent, Error> {
    let content = nostr::nips::nip44::encrypt(
        identity.secret_key(),
        &request.pubkey,
        serde_json::to_string(resp)?,
        nostr::nips::nip44::Version::V2,
    )
    .map_err(nostr_err)?;
    EventBuilder::new(Kind::from(RESPONSE_KIND), content)
        .tags([
            Tag::public_key(request.pubkey),
            Tag::event(request.id),
            Tag::custom(TagKind::custom("encryption"), [ENCRYPTION]),
        ])
        .sign_with_keys(identity)
        .map_err(nostr_err)
}

/// Check a kind 23195 response from `oracle` to the request `request_id`
/// that `client` sent, and decrypt it.
pub fn parse_response(
    event: &NostrEvent,
    client: &Keys,
    oracle: &PublicKey,
    request_id: &EventId,
) -> Result<rpc::Response, Error> {
    check(event, RESPONSE_KIND, oracle)?;
    if tag_value(event, "e") != Some(request_id.to_hex().as_str()) {
        return Err(Error::Unexpected("response to another request".into()));
    }
    let plain = nostr::nips::nip44::decrypt(client.secret_key(), oracle, &event.content)
        .map_err(nostr_err)?;
    Ok(serde_json::from_str(&plain)?)
}

// ---------------------------------------------------------------------------

fn check(event: &NostrEvent, kind: u16, identity: &PublicKey) -> Result<(), Error> {
    event.verify().map_err(|_| Error::BadSignature)?;
    if event.kind != Kind::from(kind) {
        return Err(Error::Unexpected(format!(
            "kind {} instead of {kind}",
            event.kind.as_u16()
        )));
    }
    if event.pubkey != *identity {
        return Err(Error::Unexpected(
            "not signed by the oracle identity".into(),
        ));
    }
    Ok(())
}

/// First value of the first tag named `name`.
fn tag_value<'a>(event: &'a NostrEvent, name: &str) -> Option<&'a str> {
    event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .find(|s| s.first().map(String::as_str) == Some(name))
        .and_then(|s| s.get(1))
        .map(String::as_str)
}
