//! A collateral mint reached over the standard Cashu HTTP API
//! (`http-mint` feature).
//!
//! [`HttpMint`] implements [`CollateralMint`] with four NUT endpoints:
//! `GET /v1/keysets`, `GET /v1/keys/{id}`, `POST /v1/swap` and
//! `POST /v1/restore`. That is all an oracle needs to hold another mint's
//! ecash and relay payouts through it, so any Cashu mint works, including
//! test mints that issue free ecash against a fake Lightning backend.
//!
//! The oracle only connects out, as a wallet would; nothing listens.

use cdk_common::error::ErrorResponse;
use cdk_common::nuts::{
    Id, KeySetInfo, Keys, KeysResponse, KeysetResponse, RestoreRequest, RestoreResponse,
    SwapRequest, SwapResponse,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::{CollateralMint, Error};

/// A Cashu mint at an `https://` (or `http://`) URL.
#[derive(Debug, Clone)]
pub struct HttpMint {
    url: String,
    client: reqwest::Client,
}

impl HttpMint {
    /// The mint at `url`, e.g. `https://testnut.cashu.space`.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into().trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let resp = self
            .client
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .map_err(|e| Error::Collateral(e.to_string()))?;
        decode(resp).await
    }

    async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, Error> {
        let resp = self
            .client
            .post(format!("{}{path}", self.url))
            .json(body)
            .send()
            .await
            .map_err(|e| Error::Collateral(e.to_string()))?;
        decode(resp).await
    }
}

async fn decode<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T, Error> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| Error::Collateral(e.to_string()))?;
    if !status.is_success() {
        // NUT-00 error body: {"detail": ..., "code": ...}.
        let detail = serde_json::from_str::<ErrorResponse>(&text)
            .map(|e| format!("{} ({})", e.detail, e.code))
            .unwrap_or(text);
        return Err(Error::Collateral(format!("HTTP {status}: {detail}")));
    }
    serde_json::from_str(&text).map_err(|e| Error::Collateral(format!("bad response: {e}")))
}

impl CollateralMint for HttpMint {
    fn url(&self) -> String {
        self.url.clone()
    }

    async fn keysets(&self) -> Result<Vec<KeySetInfo>, Error> {
        let r: KeysetResponse = self.get("/v1/keysets").await?;
        Ok(r.keysets)
    }

    async fn keys(&self, id: Id) -> Result<Keys, Error> {
        let r: KeysResponse = self.get(&format!("/v1/keys/{id}")).await?;
        r.keysets
            .into_iter()
            .find(|k| k.id == id)
            .map(|k| k.keys)
            .ok_or(Error::BadKeyset(id))
    }

    async fn swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        self.post("/v1/swap", &request).await
    }

    async fn restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.post("/v1/restore", &request).await
    }
}
