//! Transport-free request handling: one dispatcher for every transport.
//!
//! A request is a method name and JSON params; a response is a result or a
//! NUT-style error. The method names mirror the Cashu HTTP paths, and the
//! params and results are the NUT JSON bodies unchanged, so the Nostr
//! server (docs/NOSTR.md section 5.3) and an optional HTTP front end
//! (section 5.8) are thin wrappers around [`Rpc::call`].
//!
//! | method | params | result |
//! |---|---|---|
//! | `v1/info` | none | NUT-06 info JSON |
//! | `v1/keys` | none | NUT-01 `KeysResponse`, active keysets |
//! | `v1/keys/{id}` | none | NUT-01 `KeysResponse` with one keyset |
//! | `v1/keysets` | none | NUT-02 `KeysetResponse` |
//! | `v1/swap` | NUT-03 `SwapRequest` (one keyset) | NUT-03 `SwapResponse` |
//! | `v1/checkstate` | NUT-07 `CheckStateRequest` | NUT-07 `CheckStateResponse` |
//! | `v1/restore` | NUT-09 `RestoreRequest` | NUT-09 `RestoreResponse` |
//! | `ork/v1/split` | [`SplitRequest`] | [`SplitResponse`] |
//! | `ork/v1/payout_quote` | [`PayoutQuoteRequest`] | [`crate::PayoutQuote`] |
//! | `ork/v1/merge` | [`MergeRequest`] | [`PayoutResponse`] |
//! | `ork/v1/redeem` | [`RedeemRequest`] | [`PayoutResponse`] |
//!
//! Every token handed out is a blind signature on outputs the user made:
//! the oracle's own for split and swap, the collateral mint's (relayed)
//! for merge and redeem. Deposits can't be linked to payouts (section 5.1).
//!
//! **Retries are safe** (section 5.6). Successful operations are cached by
//! a hash of method and params, so an identical retry gets the original
//! response instead of "already spent". A payout whose swap at the
//! collateral mint is still pending is finished by retrying the identical
//! request. A request that is already running gets no answer, so a relay
//! delivering it twice doesn't run it twice.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use cdk_common::error::{ErrorCode, ErrorResponse};
use cdk_common::nuts::{
    BlindSignature, BlindedMessage, CheckStateRequest, CheckStateResponse, CurrencyUnit, Id,
    KeysResponse, KeysetResponse, Proofs, RestoreRequest, RestoreResponse, SwapRequest,
    SwapResponse,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::collateral::{CollateralMint, Pool};
use crate::event::Event;
use crate::oracle::OracleMint;
use crate::Error;

/// Methods [`Rpc::call`] answers. `v1/keys/{id}` is listed as `v1/keys`.
pub const METHODS: &[&str] = &[
    "v1/info",
    "v1/keys",
    "v1/keysets",
    "v1/swap",
    "v1/checkstate",
    "v1/restore",
    "ork/v1/split",
    "ork/v1/payout_quote",
    "ork/v1/merge",
    "ork/v1/redeem",
];

/// Ork's own error codes, in a range no NUT uses. NUT errors keep their
/// NUT codes (11001 already spent, 11005 unbalanced, 12001 unknown keyset…).
pub mod codes {
    /// Params missing or malformed.
    pub const BAD_REQUEST: u16 = 40000;
    /// No market with that id.
    pub const UNKNOWN_MARKET: u16 = 40001;
    /// Market resolved: split, merge and swap are closed.
    pub const ALREADY_RESOLVED: u16 = 40002;
    /// Market not resolved: redeem is closed.
    pub const NOT_RESOLVED: u16 = 40003;
    /// Split or merge without exactly one entry per outcome.
    pub const WRONG_SET_SIZE: u16 = 40004;
    /// The collateral mint refused or failed, or the pool can't pay.
    pub const COLLATERAL: u16 = 40005;
    /// Claims are burnt but the payout swap is pending: retry the
    /// identical request (same outputs) to finish it.
    pub const PAYOUT_PENDING: u16 = 40006;
    /// No collateral pool for the requested mint and unit.
    pub const UNKNOWN_POOL: u16 = 40007;
    /// The method isn't one of [`super::METHODS`].
    pub const NOT_IMPLEMENTED: u16 = 40010;
    /// Anything else.
    pub const INTERNAL: u16 = 40099;
}

/// A request: a method name and its params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// For example `v1/swap` or `ork/v1/split`.
    pub method: String,
    /// The NUT request body, or `null`.
    #[serde(default)]
    pub params: Value,
}

impl Request {
    /// A request with params serialized from `params`.
    pub fn new(method: impl Into<String>, params: &impl Serialize) -> Result<Self, Error> {
        Ok(Self {
            method: method.into(),
            params: serde_json::to_value(params).map_err(|e| Error::BadEvent(e.to_string()))?,
        })
    }

    /// Hash of method and params, the cache key. serde_json sorts object
    /// keys, so equal requests hash equally however they were written.
    pub fn hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(self.method.as_bytes());
        h.update([0]);
        h.update(self.params.to_string().as_bytes());
        h.finalize().into()
    }
}

/// A response, NIP-47 shaped: `result_type` echoes the method, and exactly
/// one of `result` and `error` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// The request's method.
    pub result_type: String,
    /// The NUT response body on success.
    pub result: Option<Value>,
    /// The NUT error (`{code, detail}`) on failure.
    pub error: Option<ErrorResponse>,
}

impl Response {
    fn ok(method: &str, result: Value) -> Self {
        Self {
            result_type: method.into(),
            result: Some(result),
            error: None,
        }
    }

    fn err(method: &str, error: ErrorResponse) -> Self {
        Self {
            result_type: method.into(),
            result: None,
            error: Some(error),
        }
    }

    /// Deserialize the result, or return the error.
    pub fn into_result<T: DeserializeOwned>(self) -> Result<T, ErrorResponse> {
        if let Some(e) = self.error {
            return Err(e);
        }
        serde_json::from_value(self.result.unwrap_or(Value::Null))
            .map_err(|e| error(codes::BAD_REQUEST, format!("bad result: {e}")))
    }
}

/// `ork/v1/split` params: deposit collateral-mint proofs, get a complete set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitRequest {
    /// Market (event) id.
    pub market: String,
    /// Proofs from the pool's collateral mint, worth N plus that mint's
    /// input fee.
    pub inputs: Proofs,
    /// `outputs[i]`: blinded messages for outcome `i`'s keyset, each
    /// totalling N.
    pub outputs: Vec<Vec<BlindedMessage>>,
}

/// `ork/v1/split` result: signatures in the shape of the outputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitResponse {
    /// `signatures[i]` sign `outputs[i]`.
    pub signatures: Vec<Vec<BlindSignature>>,
}

/// `ork/v1/payout_quote` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PayoutQuoteRequest {
    /// Market (event) id. Before resolution this quotes a merge, after it
    /// a redemption (net of the oracle's redemption fee).
    pub market: String,
    /// Claims being returned: N of each outcome for a merge, the winning
    /// claims for a redemption.
    pub amount: u64,
    /// Collateral mint to be paid from: its domain or URL, its Nostr
    /// pubkey (hex, `npub`, `nprofile`, `nostr:`), or its onion address.
    /// Optional while the oracle has one pool, which it defaults to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    /// Collateral unit at that mint (a mint can have several). Optional
    /// while the oracle has one pool, which it defaults to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<CurrencyUnit>,
}

/// Normalize a mint address for comparison: drop the scheme (`https://`,
/// `http://`, `nostr:`), any trailing slash, and case. Domains, onion
/// addresses and Nostr keys then compare as plain strings.
pub fn normalize_mint(address: &str) -> String {
    let a = address.trim().to_ascii_lowercase();
    let a = ["https://", "http://", "nostr:"]
        .iter()
        .find_map(|p| a.strip_prefix(p))
        .unwrap_or(&a);
    a.trim_end_matches('/').to_string()
}

/// Whether a quote's optional `mint` and `unit` select `pool`.
fn selects<C: CollateralMint>(
    pool: &Pool<C>,
    mint: Option<&str>,
    unit: Option<&CurrencyUnit>,
) -> bool {
    mint.is_none_or(|m| normalize_mint(m) == normalize_mint(&pool.mint().url()))
        && unit.is_none_or(|u| u == pool.unit())
}

/// `ork/v1/merge` params: return a complete set before resolution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeRequest {
    /// Market (event) id.
    pub market: String,
    /// `inputs[i]`: proofs of outcome `i`, all totalling N.
    pub inputs: Vec<Proofs>,
    /// Blinded messages for the collateral mint's keyset, totalling the
    /// quote's `payout`.
    pub outputs: Vec<BlindedMessage>,
}

/// `ork/v1/redeem` params: winning claims after resolution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedeemRequest {
    /// Market (event) id.
    pub market: String,
    /// Proofs of the winning outcome.
    pub inputs: Proofs,
    /// Blinded messages for the collateral mint's keyset, totalling the
    /// quote's `payout`.
    pub outputs: Vec<BlindedMessage>,
}

/// `ork/v1/merge` and `ork/v1/redeem` result: the **collateral mint's**
/// signatures on the user's outputs (with its NUT-12 DLEQ proofs when it
/// gives them), for the user to unblind and check against its keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PayoutResponse {
    /// One per output, in order.
    pub signatures: Vec<BlindSignature>,
}

/// Abuse limits (docs/NOSTR.md section 5.7).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Most proofs in one request.
    pub max_inputs: usize,
    /// Most blinded messages in one request.
    pub max_outputs: usize,
    /// Completed responses kept for retries.
    pub cache_entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_inputs: 1000,
            max_outputs: 1000,
            cache_entries: 10_000,
        }
    }
}

#[derive(Default)]
struct Cache {
    done: HashMap<[u8; 32], Response>,
    order: VecDeque<[u8; 32]>,
    running: HashSet<[u8; 32]>,
    pending: HashMap<[u8; 32], u64>,
}

/// The dispatcher: routes requests to an [`OracleMint`] and its collateral
/// [`Pool`], caching results so retries are idempotent.
pub struct Rpc {
    info: std::sync::RwLock<Value>,
    limits: Limits,
    cache: Mutex<Cache>,
}

impl Rpc {
    /// A dispatcher answering `v1/info` with `info` (see [`mint_info`]).
    pub fn new(info: Value, limits: Limits) -> Self {
        Self {
            info: std::sync::RwLock::new(info),
            limits,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// Replace the `v1/info` answer, e.g. after markets were added.
    pub fn set_info(&self, info: Value) {
        *self.info.write().expect("info lock") = info;
    }

    /// The limits in force.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Handle one request. Returns `None` only when the identical request
    /// is already running (a duplicate delivery): its answer will come from
    /// that run.
    pub async fn call<E: Event, C: CollateralMint>(
        &self,
        oracle: &OracleMint<E>,
        pool: &Pool<C>,
        req: &Request,
    ) -> Option<Response> {
        let mutating = matches!(
            req.method.as_str(),
            "v1/swap" | "ork/v1/split" | "ork/v1/merge" | "ork/v1/redeem"
        );
        if !mutating {
            return Some(self.dispatch(oracle, pool, req).await);
        }

        let key = req.hash();
        let pending = {
            let mut cache = self.cache.lock().expect("rpc cache");
            if let Some(done) = cache.done.get(&key) {
                return Some(done.clone());
            }
            if !cache.running.insert(key) {
                return None;
            }
            cache.pending.get(&key).copied()
        };

        let outcome = match pending {
            Some(ticket) => pool
                .retry(ticket)
                .await
                .map(|signatures| to_value(&PayoutResponse { signatures })),
            None => self.mutate(oracle, pool, req).await,
        };

        let mut cache = self.cache.lock().expect("rpc cache");
        cache.running.remove(&key);
        let response = match outcome {
            Ok(result) => {
                cache.pending.remove(&key);
                let response = Response::ok(&req.method, result);
                cache.done.insert(key, response.clone());
                cache.order.push_back(key);
                while cache.order.len() > self.limits.cache_entries {
                    if let Some(old) = cache.order.pop_front() {
                        cache.done.remove(&old);
                    }
                }
                response
            }
            Err(e) => {
                if let Error::PayoutPending(ticket) = e {
                    cache.pending.insert(key, ticket);
                }
                Response::err(&req.method, to_error(e))
            }
        };
        Some(response)
    }

    async fn dispatch<E: Event, C: CollateralMint>(
        &self,
        oracle: &OracleMint<E>,
        pool: &Pool<C>,
        req: &Request,
    ) -> Response {
        let m = req.method.as_str();
        let result: Result<Value, ErrorResponse> = match m {
            "v1/info" => Ok(self.info.read().expect("info lock").clone()),
            "v1/keys" => Ok(to_value(&KeysResponse {
                keysets: oracle.active_keysets(),
            })),
            "v1/keysets" => Ok(to_value(&KeysetResponse {
                keysets: oracle.keyset_infos(),
            })),
            "v1/checkstate" => match params::<CheckStateRequest>(req) {
                Ok(p) if p.ys.len() > self.limits.max_inputs => Err(too_many(true)),
                Ok(p) => oracle
                    .check_state(&p.ys)
                    .await
                    .map(|states| to_value(&CheckStateResponse { states }))
                    .map_err(to_error),
                Err(e) => Err(e),
            },
            "v1/restore" => match params::<RestoreRequest>(req) {
                Ok(p) if p.outputs.len() > self.limits.max_outputs => Err(too_many(false)),
                Ok(p) => oracle
                    .restore(p.outputs)
                    .await
                    .map(|(outputs, signatures)| {
                        to_value(&RestoreResponse {
                            outputs,
                            signatures,
                        })
                    })
                    .map_err(to_error),
                Err(e) => Err(e),
            },
            "ork/v1/payout_quote" => match params::<PayoutQuoteRequest>(req) {
                Ok(p) if !selects(pool, p.mint.as_deref(), p.unit.as_ref()) => Err(error(
                    codes::UNKNOWN_POOL,
                    format!(
                        "no collateral pool for mint {} unit {}; this oracle pays from {}",
                        p.mint.as_deref().unwrap_or("(any)"),
                        p.unit
                            .as_ref()
                            .map(|u| u.to_string())
                            .unwrap_or("(any)".into()),
                        pool.name()
                    ),
                )),
                Ok(p) => oracle
                    .payout_quote(pool, &p.market, p.amount)
                    .await
                    .map(|q| to_value(&q))
                    .map_err(to_error),
                Err(e) => Err(e),
            },
            _ => match m.strip_prefix("v1/keys/") {
                Some(id) => id
                    .parse::<Id>()
                    .ok()
                    .and_then(|id| oracle.keyset(&id))
                    .map(|ks| to_value(&KeysResponse { keysets: vec![ks] }))
                    .ok_or_else(|| error(12001, format!("unknown keyset {id}"))),
                None => Err(error(
                    codes::NOT_IMPLEMENTED,
                    format!("method {m} is not implemented"),
                )),
            },
        };
        match result {
            Ok(v) => Response::ok(m, v),
            Err(e) => Response::err(m, e),
        }
    }

    async fn mutate<E: Event, C: CollateralMint>(
        &self,
        oracle: &OracleMint<E>,
        pool: &Pool<C>,
        req: &Request,
    ) -> Result<Value, Error> {
        match req.method.as_str() {
            "v1/swap" => {
                let p: SwapRequest = params(req).map_err(bad_request)?;
                self.check_counts(p.inputs().len(), p.outputs().len())?;
                let sigs = oracle.swap(p.inputs().clone(), p.outputs().clone()).await?;
                Ok(to_value(&SwapResponse::new(sigs)))
            }
            "ork/v1/split" => {
                let p: SplitRequest = params(req).map_err(bad_request)?;
                self.check_counts(p.inputs.len(), p.outputs.iter().map(Vec::len).sum())?;
                let signatures = oracle
                    .split_into(pool, &p.market, p.inputs, p.outputs)
                    .await?;
                Ok(to_value(&SplitResponse { signatures }))
            }
            "ork/v1/merge" => {
                let p: MergeRequest = params(req).map_err(bad_request)?;
                self.check_counts(p.inputs.iter().map(Vec::len).sum(), p.outputs.len())?;
                let signatures = oracle
                    .merge_from(pool, &p.market, p.inputs, p.outputs)
                    .await?;
                Ok(to_value(&PayoutResponse { signatures }))
            }
            "ork/v1/redeem" => {
                let p: RedeemRequest = params(req).map_err(bad_request)?;
                self.check_counts(p.inputs.len(), p.outputs.len())?;
                let signatures = oracle
                    .redeem_from(pool, &p.market, p.inputs, p.outputs)
                    .await?;
                Ok(to_value(&PayoutResponse { signatures }))
            }
            m => Err(Error::BadRequest(format!("{m} is not implemented"))),
        }
    }

    fn check_counts(&self, inputs: usize, outputs: usize) -> Result<(), Error> {
        if inputs > self.limits.max_inputs {
            return Err(Error::Limit("too many inputs".into()));
        }
        if outputs > self.limits.max_outputs {
            return Err(Error::Limit("too many outputs".into()));
        }
        Ok(())
    }
}

/// A NUT-06 info object for `v1/info` and the NIP-87 announcement, with an
/// `ork` section: methods, redemption fee, markets and collateral pool.
///
/// `pubkey` is the mint's own key ([`OracleMint::mint_pubkey`], compressed
/// hex): not the Nostr identity key and not the attestation key.
pub fn mint_info<E: Event, C: CollateralMint>(
    name: &str,
    description: &str,
    pubkey: &str,
    oracle: &OracleMint<E>,
    pool: &Pool<C>,
) -> Value {
    serde_json::json!({
        "name": name,
        "pubkey": pubkey,
        "version": format!("ork/{}", env!("CARGO_PKG_VERSION")),
        "description": description,
        "nuts": {
            "4": { "methods": [], "disabled": true },
            "5": { "methods": [], "disabled": true },
            "7": { "supported": true },
            "9": { "supported": true },
            "12": { "supported": true },
            "19": { "cached_endpoints": [
                { "method": "POST", "path": "/v1/swap" },
                { "method": "POST", "path": "/ork/v1/split" },
                { "method": "POST", "path": "/ork/v1/merge" },
                { "method": "POST", "path": "/ork/v1/redeem" },
            ]},
        },
        "ork": {
            "version": 1,
            "methods": METHODS,
            "redemption_fee_ppk": oracle.redemption_fee(1000),
            "attestation_pubkey": oracle.oracle_pubkey().to_string(),
            "collateral": [pool.name()],
            "markets": oracle.markets().map(|e| e.id()).collect::<Vec<_>>(),
        },
    })
}

fn params<T: DeserializeOwned>(req: &Request) -> Result<T, ErrorResponse> {
    serde_json::from_value(req.params.clone())
        .map_err(|e| error(codes::BAD_REQUEST, format!("bad params: {e}")))
}

fn bad_request(e: ErrorResponse) -> Error {
    Error::BadRequest(e.detail)
}

fn to_value(v: &impl Serialize) -> Value {
    serde_json::to_value(v).expect("NUT types serialize")
}

fn error(code: u16, detail: impl Into<String>) -> ErrorResponse {
    ErrorResponse {
        code: ErrorCode::from_code(code),
        detail: detail.into(),
    }
}

fn too_many(inputs: bool) -> ErrorResponse {
    if inputs {
        ErrorResponse {
            code: ErrorCode::MaxInputsExceeded,
            detail: "too many inputs".into(),
        }
    } else {
        ErrorResponse {
            code: ErrorCode::MaxOutputsExceeded,
            detail: "too many outputs".into(),
        }
    }
}

/// The wire error for an [`Error`]: NUT codes where a NUT defines one,
/// [`codes`] otherwise.
pub fn to_error(e: Error) -> ErrorResponse {
    let detail = e.to_string();
    let code = match e {
        Error::Cdk(inner) => return inner.into(),
        Error::AlreadySpent => ErrorCode::TokenAlreadySpent,
        Error::AlreadySigned => ErrorCode::BlindedMessageAlreadySigned,
        Error::Unbalanced { .. } => ErrorCode::TransactionUnbalanced,
        Error::Duplicate => ErrorCode::DuplicateInputs,
        Error::WrongUnit { .. } => ErrorCode::UnitMismatch,
        Error::MixedKeysets => ErrorCode::MultipleUnits,
        Error::BadKeyset(_) => ErrorCode::KeysetNotFound,
        Error::Limit(ref m) if m.contains("inputs") => ErrorCode::MaxInputsExceeded,
        Error::Limit(_) => ErrorCode::MaxOutputsExceeded,
        Error::Empty | Error::BadRequest(_) => ErrorCode::from_code(codes::BAD_REQUEST),
        Error::UnknownMarket(_) => ErrorCode::from_code(codes::UNKNOWN_MARKET),
        Error::AlreadyResolved(_) => ErrorCode::from_code(codes::ALREADY_RESOLVED),
        Error::NotResolved(_) => ErrorCode::from_code(codes::NOT_RESOLVED),
        Error::WrongSetSize { .. } => ErrorCode::from_code(codes::WRONG_SET_SIZE),
        Error::Collateral(_) => ErrorCode::from_code(codes::COLLATERAL),
        Error::PayoutPending(_) => ErrorCode::from_code(codes::PAYOUT_PENDING),
        _ => ErrorCode::from_code(codes::INTERNAL),
    };
    ErrorResponse { code, detail }
}
