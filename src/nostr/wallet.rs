//! CDK's wallet `MintConnector` over Nostr (`cdk-wallet` feature).
//!
//! With this, a CDK [`cdk::Wallet`] can use a mint that only speaks Nostr:
//!
//! ```ignore
//! let connector = NostrConnector::from_uri("nostr:nprofile1…", vec![], Default::default()).await?;
//! let wallet = WalletBuilder::new()
//!     .mint_url(connector.mint_url()?)
//!     .unit(unit)
//!     .localstore(db)
//!     .seed(seed)
//!     .client(connector)
//!     .build()?;
//! ```
//!
//! Every NUT method maps to the [`crate::rpc`] method named after its HTTP
//! path, with the NUT JSON bodies unchanged: `v1/swap`, `v1/checkstate`,
//! `v1/mint/quote/bolt11`, `v1/melt/{method}` and so on. An ork oracle
//! answers the swap, keys, info, checkstate and restore calls and refuses
//! mint and melt (it takes no Lightning); a mint that serves the same
//! envelope with mint and melt (hashu's mine, asherp/hashu#259) gets those
//! too, with no change here.
//!
//! Not over Nostr: lightning-address lookups (`fetch_lnurl_*`) and BIP-353
//! DNS lookups go to their own HTTPS/DNS hosts as with CDK's HTTP client,
//! since they concern the payee, not the mint. NUT-17 WebSocket
//! subscriptions aren't offered (the wallet polls instead), nor is
//! NUT-21/22 auth.

use async_trait::async_trait;
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::{KnownMethod, PaymentMethod};
use cdk::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, CheckStateRequest, CheckStateResponse, Id,
    KeySet, KeysetResponse, MeltOnchainRequest, MeltRequest, MintInfo, MintRequest, MintResponse,
    RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk::wallet::{
    AuthWallet, HttpClient, LnurlPayInvoiceResponse, LnurlPayResponse, MintConnector,
};
use cdk::{MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse};
use cdk::{MintQuoteRequest, MintQuoteResponse};
use cdk_common::{MeltQuoteCustomResponse, MintQuoteCustomResponse};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

/// Re-export of the `cdk` crate this connector plugs into.
pub use ::cdk;

use super::client::NostrConnector;
use super::Error;

/// CDK's error type.
type CdkError = cdk::Error;

impl NostrConnector {
    /// The address a CDK wallet stores for this mint:
    /// `nostr://nprofile1…` (a [`MintUrl`] needs a `scheme://`).
    /// [`NostrConnector::from_uri`] reads it back.
    pub fn mint_url(&self) -> Result<MintUrl, Error> {
        let uri = self.uri()?;
        let bare = uri.strip_prefix("nostr:").unwrap_or(&uri);
        format!("nostr://{bare}")
            .parse()
            .map_err(|e| Error::Invalid(format!("mint url: {e}")))
    }

    async fn nut<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> Result<T, CdkError> {
        self.request(method, params).await.map_err(to_cdk)
    }

    /// Call with a custom payment method's response shape: CDK expects
    /// the route's method name filled in when the mint leaves it out.
    async fn nut_custom<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
        payment: &PaymentMethod,
    ) -> Result<T, CdkError> {
        let mut value: Value = self.nut(method, params).await?;
        fill_methods(&mut value, payment);
        serde_json::from_value(value).map_err(|e| CdkError::Custom(e.to_string()))
    }

    /// An HTTP client for the calls that don't concern the mint.
    fn web(&self) -> Result<HttpClient, CdkError> {
        Ok(HttpClient::new(self.mint_url().map_err(to_cdk)?, None))
    }
}

/// The wire error as CDK's: NUT codes map to CDK's variants as they do
/// over HTTP; ork's own codes become `UnknownErrorResponse`.
pub fn to_cdk(e: Error) -> CdkError {
    match e {
        Error::Response(r) => r.into(),
        Error::Timeout => CdkError::Timeout,
        other => CdkError::Custom(other.to_string()),
    }
}

fn segment(method: &PaymentMethod) -> Result<&str, CdkError> {
    match method {
        PaymentMethod::Known(known) => Ok(known.as_str()),
        PaymentMethod::Custom(m) if PaymentMethod::is_valid_custom_method_name(m) => Ok(m),
        PaymentMethod::Custom(_) => Err(CdkError::InvalidPaymentMethod),
    }
}

fn fill_methods(value: &mut Value, method: &PaymentMethod) {
    let fill = |v: &mut Value| {
        if let Value::Object(o) = v {
            o.entry("method")
                .or_insert_with(|| Value::String(method.to_string()));
        }
    };
    match value {
        Value::Array(items) => items.iter_mut().for_each(fill),
        v => fill(v),
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl MintConnector for NostrConnector {
    async fn connect_websocket(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
    ) -> Result<
        (
            cdk_common::ws_client::WsSender,
            cdk_common::ws_client::WsReceiver,
        ),
        cdk_common::ws_client::WsError,
    > {
        Err(cdk_common::ws_client::WsError::NotSupported(
            "no WebSocket subscriptions over Nostr; poll instead".into(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn resolve_dns_txt(&self, domain: &str) -> Result<Vec<String>, CdkError> {
        self.web()?.resolve_dns_txt(domain).await
    }

    async fn fetch_lnurl_pay_request(&self, url: &str) -> Result<LnurlPayResponse, CdkError> {
        self.web()?.fetch_lnurl_pay_request(url).await
    }

    async fn fetch_lnurl_invoice(&self, url: &str) -> Result<LnurlPayInvoiceResponse, CdkError> {
        self.web()?.fetch_lnurl_invoice(url).await
    }

    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, CdkError> {
        self.keys().await.map_err(to_cdk)
    }

    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, CdkError> {
        self.keyset(keyset_id).await.map_err(to_cdk)
    }

    async fn get_mint_keysets(&self) -> Result<KeysetResponse, CdkError> {
        self.keysets().await.map_err(to_cdk)
    }

    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, CdkError> {
        let method = request.method();
        let path = format!("v1/mint/quote/{}", segment(&method)?);
        Ok(match &request {
            MintQuoteRequest::Bolt11(req) => MintQuoteResponse::Bolt11(self.nut(&path, req).await?),
            MintQuoteRequest::Bolt12(req) => MintQuoteResponse::Bolt12(self.nut(&path, req).await?),
            MintQuoteRequest::Onchain(req) => {
                MintQuoteResponse::Onchain(self.nut(&path, req).await?)
            }
            MintQuoteRequest::Custom { request: req, .. } => {
                let response: MintQuoteCustomResponse<String> =
                    self.nut_custom(&path, req, &method).await?;
                MintQuoteResponse::Custom { method, response }
            }
        })
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, CdkError> {
        self.nut(&format!("v1/mint/{}", segment(method)?), &request)
            .await
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, CdkError> {
        let path = format!("v1/mint/quote/{}/check", segment(method)?);
        Ok(match method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                let r: Vec<_> = self.nut(&path, &request).await?;
                r.into_iter().map(MintQuoteResponse::Bolt11).collect()
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                let r: Vec<_> = self.nut(&path, &request).await?;
                r.into_iter().map(MintQuoteResponse::Bolt12).collect()
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                let r: Vec<_> = self.nut(&path, &request).await?;
                r.into_iter().map(MintQuoteResponse::Onchain).collect()
            }
            PaymentMethod::Custom(_) => {
                let r: Vec<MintQuoteCustomResponse<String>> =
                    self.nut_custom(&path, &request, method).await?;
                r.into_iter()
                    .map(|response| MintQuoteResponse::Custom {
                        method: method.clone(),
                        response,
                    })
                    .collect()
            }
        })
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, CdkError> {
        self.nut(&format!("v1/mint/{}/batch", segment(method)?), &request)
            .await
    }

    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, CdkError> {
        let method = request.method();
        let path = format!("v1/melt/quote/{}", segment(&method)?);
        Ok(match &request {
            MeltQuoteRequest::Bolt11(req) => {
                MeltQuoteCreateResponse::Bolt11(self.nut(&path, req).await?)
            }
            MeltQuoteRequest::Bolt12(req) => {
                MeltQuoteCreateResponse::Bolt12(self.nut(&path, req).await?)
            }
            MeltQuoteRequest::Onchain(req) => {
                MeltQuoteCreateResponse::Onchain(self.nut(&path, req).await?)
            }
            MeltQuoteRequest::Custom(req) => {
                let response: MeltQuoteCustomResponse<String> =
                    self.nut_custom(&path, req, &method).await?;
                MeltQuoteCreateResponse::Custom((method, response))
            }
        })
    }

    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, CdkError> {
        let path = format!("v1/mint/quote/{}/{quote_id}", segment(&method)?);
        Ok(match &method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                MintQuoteResponse::Bolt11(self.nut(&path, &()).await?)
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                MintQuoteResponse::Bolt12(self.nut(&path, &()).await?)
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                MintQuoteResponse::Onchain(self.nut(&path, &()).await?)
            }
            PaymentMethod::Custom(_) => {
                let response: MintQuoteCustomResponse<String> =
                    self.nut_custom(&path, &(), &method).await?;
                MintQuoteResponse::Custom { method, response }
            }
        })
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, CdkError> {
        let path = format!("v1/melt/quote/{}/{quote_id}", segment(&method)?);
        Ok(match &method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                MeltQuoteResponse::Bolt11(self.nut(&path, &()).await?)
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                MeltQuoteResponse::Bolt12(self.nut(&path, &()).await?)
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                MeltQuoteResponse::Onchain(self.nut(&path, &()).await?)
            }
            PaymentMethod::Custom(_) => {
                let response: MeltQuoteCustomResponse<String> =
                    self.nut_custom(&path, &(), &method).await?;
                MeltQuoteResponse::Custom((method, response))
            }
        })
    }

    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, CdkError> {
        let path = format!("v1/melt/{}", segment(method)?);
        Ok(match method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                MeltQuoteResponse::Bolt11(self.nut(&path, &request).await?)
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                MeltQuoteResponse::Bolt12(self.nut(&path, &request).await?)
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                let onchain = MeltOnchainRequest {
                    quote: request.quote_id().clone(),
                    fee_index: request
                        .selected_fee_index()
                        .ok_or(CdkError::InvalidPaymentRequest)?,
                    inputs: request.inputs().clone(),
                    outputs: request.outputs().clone(),
                };
                MeltQuoteResponse::Onchain(self.nut(&path, &onchain).await?)
            }
            PaymentMethod::Custom(_) => {
                let response: MeltQuoteCustomResponse<String> =
                    self.nut_custom(&path, &request, method).await?;
                MeltQuoteResponse::Custom((method.clone(), response))
            }
        })
    }

    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, CdkError> {
        self.swap(&request).await.map_err(to_cdk)
    }

    async fn get_mint_info(&self) -> Result<MintInfo, CdkError> {
        self.info().await.map_err(to_cdk)
    }

    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, CdkError> {
        self.check_state(&request).await.map_err(to_cdk)
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, CdkError> {
        self.restore(&request).await.map_err(to_cdk)
    }

    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        None
    }

    async fn set_auth_wallet(&self, _wallet: Option<AuthWallet>) {}
}
