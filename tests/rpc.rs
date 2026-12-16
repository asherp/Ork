//! The transport-free dispatcher: every method, retries, pending payouts.

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cdk_common::bitcoin::secp256k1::Keypair;
use cdk_common::dhke::construct_proofs;
use cdk_common::error::ErrorResponse;
use cdk_common::nuts::{
    CheckStateRequest, CheckStateResponse, CurrencyUnit, KeysResponse, KeysetResponse,
    PreMintSecrets, Proofs, RestoreRequest, RestoreResponse, State, SwapRequest, SwapResponse,
};
use cdk_common::SECP256K1;
use common::{premint, total, Handle, TestMint, FEE_PPK};
use ork::cdk_common;
use ork::rpc::{
    codes, Limits, PayoutResponse, RedeemRequest, Request, Response, Rpc, SplitRequest,
    SplitResponse,
};
use ork::{Categorical, Event, OracleConfig, OracleMint, PayoutQuote, Pool};
use serde::de::DeserializeOwned;
use serde::Serialize;

const MARKET: &str = "ships-q1";

struct World {
    om: OracleMint<Categorical>,
    mint: Arc<TestMint>,
    pool: Pool<Handle>,
    rpc: Rpc,
}

async fn world() -> World {
    let mint = TestMint::new().await;
    let config = OracleConfig {
        events: vec![Categorical::yes_no(MARKET, "Does the release ship in Q1?").unwrap()],
        redemption_fee_ppk: 10,
    };
    let key = Keypair::from_seckey_slice(&SECP256K1, &[7u8; 32]).unwrap();
    let om = OracleMint::new_in_memory(config, &[1u8; 64], key)
        .await
        .unwrap();
    let pool = Pool::new(Handle(mint.clone()), CurrencyUnit::Sat);
    let info = ork::rpc::mint_info("test oracle", "", "00", &om, &pool);
    World {
        om,
        mint,
        pool,
        rpc: Rpc::new(info, Limits::default()),
    }
}

impl World {
    async fn raw(&self, req: &Request) -> Response {
        self.rpc
            .call(&self.om, &self.pool, req)
            .await
            .expect("not a duplicate")
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &impl Serialize,
    ) -> Result<T, ErrorResponse> {
        let resp = self.raw(&Request::new(method, params).unwrap()).await;
        assert_eq!(resp.result_type, method);
        resp.into_result()
    }

    fn outcome_pres(&self, n: u64) -> Vec<PreMintSecrets> {
        self.om
            .market(MARKET)
            .unwrap()
            .units()
            .iter()
            .map(|u| premint(self.om.active_keyset(u).unwrap().0, n))
            .collect()
    }

    fn unblind(&self, pre: &PreMintSecrets, sigs: Vec<cdk_common::nuts::BlindSignature>) -> Proofs {
        let keys = self.om.keys(&pre.keyset_id).unwrap();
        construct_proofs(sigs, pre.rs(), pre.secrets(), keys).unwrap()
    }

    async fn split(&self, amount: u64) -> (SplitRequest, Vec<PreMintSecrets>, Vec<Proofs>) {
        let coins = self.mint.issue(amount).await;
        let fee = (coins.len() as u64 * FEE_PPK).div_ceil(1000);
        let pres = self.outcome_pres(amount - fee);
        let req = SplitRequest {
            market: MARKET.into(),
            inputs: coins,
            outputs: pres.iter().map(|p| p.blinded_messages()).collect(),
        };
        let r: SplitResponse = self.call("ork/v1/split", &req).await.unwrap();
        let set = pres
            .iter()
            .zip(r.signatures)
            .map(|(p, s)| self.unblind(p, s))
            .collect();
        (req, pres, set)
    }
}

fn code(e: &ErrorResponse) -> u16 {
    e.code.to_code()
}

#[tokio::test]
async fn every_method_end_to_end() {
    let w = world().await;

    let info: serde_json::Value = w.call("v1/info", &()).await.unwrap();
    assert_eq!(info["name"], "test oracle");
    assert_eq!(info["ork"]["markets"][0], MARKET);

    let keysets: KeysetResponse = w.call("v1/keysets", &()).await.unwrap();
    assert_eq!(keysets.keysets.len(), 3, "sat plus one per outcome");
    let keys: KeysResponse = w.call("v1/keys", &()).await.unwrap();
    assert_eq!(keys.keysets.len(), 3);
    let one: KeysResponse = w
        .call(&format!("v1/keys/{}", keysets.keysets[0].id), &())
        .await
        .unwrap();
    assert_eq!(one.keysets[0].id, keysets.keysets[0].id);
    let e = w
        .call::<KeysResponse>("v1/keys/00ffffffffffffff", &())
        .await;
    assert_eq!(code(&e.unwrap_err()), 12001);

    // Split 1000 sat of collateral (1 sat collateral-mint fee): 999 of each.
    let (split_req, pres, set) = w.split(1000).await;
    assert!(set.iter().all(|s| total(s) == 999));
    assert_eq!(w.pool.balance(), 999);

    // An identical retry gets the original answer, not "already spent".
    let again: SplitResponse = w.call("ork/v1/split", &split_req).await.unwrap();
    assert_eq!(again.signatures.len(), 2);
    assert_eq!(w.pool.balance(), 999, "the retry moved nothing");

    // Restore finds the signatures for the NO outputs.
    let restored: RestoreResponse = w
        .call(
            "v1/restore",
            &RestoreRequest {
                outputs: pres[0].blinded_messages(),
            },
        )
        .await
        .unwrap();
    assert_eq!(restored.signatures.len(), pres[0].blinded_messages().len());

    // Swap YES claims for fresh YES claims; the old ones are then spent.
    let yes_id = pres[1].keyset_id;
    let fresh = premint(yes_id, 999);
    let swapped: SwapResponse = w
        .call(
            "v1/swap",
            &SwapRequest::new(set[1].clone(), fresh.blinded_messages()),
        )
        .await
        .unwrap();
    let yes = w.unblind(&fresh, swapped.signatures);
    let ys = |p: &Proofs| p.iter().map(|p| p.y().unwrap()).collect::<Vec<_>>();
    let states: CheckStateResponse = w
        .call("v1/checkstate", &CheckStateRequest { ys: ys(&set[1]) })
        .await
        .unwrap();
    assert!(states.states.iter().all(|s| s.state == State::Spent));
    let states: CheckStateResponse = w
        .call("v1/checkstate", &CheckStateRequest { ys: ys(&yes) })
        .await
        .unwrap();
    assert!(states.states.iter().all(|s| s.state == State::Unspent));

    // Swapping across keysets (NO in, YES out) is refused.
    let e = w
        .call::<SwapResponse>(
            "v1/swap",
            &SwapRequest::new(set[0].clone(), premint(yes_id, 999).blinded_messages()),
        )
        .await
        .unwrap_err();
    assert_eq!(code(&e), 11009);

    // Redeem before resolution: refused, nothing burnt.
    let q: PayoutQuote = w
        .call(
            "ork/v1/payout_quote",
            &serde_json::json!({"market": MARKET, "amount": 999}),
        )
        .await
        .unwrap();
    assert_eq!(q.amount, 999, "before resolution a quote is for a merge");
    let mut w = w;
    w.om.resolve_with(MARKET, 1).unwrap();

    let q: PayoutQuote = w
        .call(
            "ork/v1/payout_quote",
            &serde_json::json!({"market": MARKET, "amount": 999}),
        )
        .await
        .unwrap();
    assert_eq!(q.amount, 999 - w.om.redemption_fee(999));
    // Naming the mint (any address form) and unit selects the same pool;
    // another mint or unit is refused.
    let named: PayoutQuote = w
        .call(
            "ork/v1/payout_quote",
            &serde_json::json!({"market": MARKET, "amount": 999,
                "mint": "COLLATERAL.test/", "unit": "sat"}),
        )
        .await
        .unwrap();
    assert_eq!(named, q);
    for other in [
        serde_json::json!({"market": MARKET, "amount": 999, "mint": "https://other.test"}),
        serde_json::json!({"market": MARKET, "amount": 999, "unit": "usd"}),
    ] {
        let e = w
            .call::<PayoutQuote>("ork/v1/payout_quote", &other)
            .await
            .unwrap_err();
        assert_eq!(code(&e), codes::UNKNOWN_POOL);
    }

    let out = premint(q.keyset_id, q.payout);
    let redeem = RedeemRequest {
        market: MARKET.into(),
        inputs: yes,
        outputs: out.blinded_messages(),
    };
    let paid: PayoutResponse = w.call("ork/v1/redeem", &redeem).await.unwrap();
    let coins = construct_proofs(paid.signatures, out.rs(), out.secrets(), &w.mint.keys).unwrap();
    assert_eq!(total(&coins), q.payout);
    let again: PayoutResponse = w.call("ork/v1/redeem", &redeem).await.unwrap();
    assert_eq!(again.signatures.len(), out.blinded_messages().len());

    // Splits are closed after resolution; unknown methods and bad params
    // get ork's codes.
    let coins = w.mint.issue(10).await;
    let e = w
        .call::<SplitResponse>(
            "ork/v1/split",
            &SplitRequest {
                market: MARKET.into(),
                inputs: coins,
                outputs: vec![vec![], vec![]],
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code(&e), codes::ALREADY_RESOLVED);
    let e = w.call::<()>("pay_invoice", &()).await.unwrap_err();
    assert_eq!(code(&e), codes::NOT_IMPLEMENTED);
    let e = w
        .call::<SplitResponse>("ork/v1/split", &serde_json::json!({"market": 1}))
        .await
        .unwrap_err();
    assert_eq!(code(&e), codes::BAD_REQUEST);
}

#[tokio::test]
async fn pending_payout_finishes_on_identical_retry() {
    let mut w = world().await;
    let (_, _, set) = w.split(512).await;
    let n = total(&set[1]);
    w.om.resolve_with(MARKET, 1).unwrap();
    let q: PayoutQuote = w
        .call(
            "ork/v1/payout_quote",
            &serde_json::json!({"market": MARKET, "amount": n}),
        )
        .await
        .unwrap();
    let out = premint(q.keyset_id, q.payout);
    let redeem = RedeemRequest {
        market: MARKET.into(),
        inputs: set[1].clone(),
        outputs: out.blinded_messages(),
    };

    // The collateral mint is down: claims are burnt and the payout is
    // pending.
    w.mint.fail_next.store(true, Ordering::SeqCst);
    let e = w
        .call::<PayoutResponse>("ork/v1/redeem", &redeem)
        .await
        .unwrap_err();
    assert_eq!(code(&e), codes::PAYOUT_PENDING);

    // The identical request finishes it with the same outputs, instead of
    // failing as already spent.
    let paid: PayoutResponse = w.call("ork/v1/redeem", &redeem).await.unwrap();
    let coins = construct_proofs(paid.signatures, out.rs(), out.secrets(), &w.mint.keys).unwrap();
    assert_eq!(total(&coins), q.payout);
    assert!(w.pool.pending().is_empty());
}

#[tokio::test]
async fn limits_are_enforced() {
    let mut w = world().await;
    w.rpc = Rpc::new(
        serde_json::Value::Null,
        Limits {
            max_inputs: 2,
            max_outputs: 4,
            cache_entries: 1,
        },
    );
    let coins = w.mint.issue(1000).await; // 6 proofs
    let pres = w.outcome_pres(999);
    let e = w
        .call::<SplitResponse>(
            "ork/v1/split",
            &SplitRequest {
                market: MARKET.into(),
                inputs: coins,
                outputs: pres.iter().map(|p| p.blinded_messages()).collect(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code.to_code(), 11014, "max inputs exceeded: {}", e.detail);
}
