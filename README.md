# ork

An **oracle-mint** is a [Cashu](https://cashu.space) mint that defines events, issues YES and NO claims against deposited collateral, resolves outcomes, and redeems winning claims for a fee.

It doesn't run trading. Claims change hands peer to peer or on independent exchanges, and the mint doesn't operate those venues or set prices.

## How it works

1. **Define the event.** The operator publishes the event and its resolution criteria.
2. **Take collateral.** Users deposit whatever the mint accepts, such as sats, another asset, or hashrate.
3. **Issue claims.** Each deposit of 100 units creates 100 YES and 100 NO tokens, all backed by the same 100 units.
4. **Merge or redeem.**
   - *Before resolution:* holding equal YES and NO tokens lets you merge them back into collateral.
   - *After resolution:* winning tokens redeem for the collateral minus the oracle's fee.

## Economics

- **No directional exposure.** Every YES/NO token pair is fully backed, so the mint never bets against its users.
- **Fee revenue.** The mint earns from redemption fees, not from trading against users.
- **No central operator.** Users choose which oracle-mints to trust. Mints compete on reputation, solvency, fees, and how reliably they resolve events.

## Variant: split roles

Instead of one oracle-mint doing everything, the roles can be separated:

- **Oracles** only publish signed outcomes.
- **Ordinary mints** only handle ecash.
- **Traders** create conditional claims with each other.

## This crate: `ork`

`ork` is a general-purpose oracle-mint in Rust, built on [CDK](https://github.com/cashubtc/cdk) (Cashu Development Kit) crates. It can run markets on any event with a fixed set of mutually exclusive outcomes. It is an early scaffold, not ready for real funds.

### The core

- **Events.** Anything that implements the `Event` trait: a stable id, a number of outcomes, canonical terms, and a deterministic rule (`settle`) that turns evidence into the winning outcome.
- **Complete sets.** Every (event, outcome) pair has its own keyset, with a custom unit such as `cup-final_b1` or `e486_b3`, so claims are ordinary Cashu proofs.
- **Attestations.** Every resolution is a BIP-340 Schnorr-signed, timestamped `Attestation` carrying the event's terms, the evidence and the winning outcome. Anyone can check the signature and re-run `settle` on the evidence.
- **Feeds.** A `Feed` fetches evidence for an event (a node, an API, an operator). You can also skip feeds and pass evidence straight to `resolve_with`.
- **No transport.** The core has no network code. Requests, evidence and attestations are plain data, so they can travel over HTTP, Nostr or anything else.

| Operation | When | In | Out |
|-----------|------|----|-----|
| `split` | before resolution | N sat | a complete set: N of every outcome |
| `merge` | before resolution | a complete set | N sat |
| `resolve` / `resolve_with` | once the evidence is final | evidence, from a `Feed` or passed in | signed `Attestation`; the market's keysets retire |
| `redeem` | after resolution | N claims in the winning outcome | N sat minus the redemption fee |

### Collateral from other mints

The oracle can also take its collateral as ecash from another Cashu mint, such as a sat mint or hashu. It holds that ecash in a `Pool` and reaches the other mint through the `CollateralMint` trait (keysets, keys, swap, restore) as an ordinary client. **Deposits can never be linked to payouts**:

| Operation | In | Out |
|-----------|----|-----|
| `split_into` | N + fee of the collateral mint's ecash | a complete set of N, after the oracle swaps the deposit at the collateral mint |
| `merge_from` | a complete set, and the user's blinded outputs for the collateral mint | the collateral mint's signatures on those outputs |
| `redeem_from` | winning claims, and the user's blinded outputs for the collateral mint | the collateral mint's signatures, minus the redemption fee |

For merges and redemptions, the oracle spends its pool at the collateral mint in a swap whose outputs are the user's own blinded messages, and relays the signatures back with their DLEQ proofs. The oracle never sees the user's secrets. The collateral mint's input fee comes out of the payout, and `Pool::quote` says how much it is. Claims are burnt before the swap. If the swap fails or its response is lost, the payout stays pending, and `Pool::retry` finishes it with the same outputs (falling back to NUT-09 restore).

### Built-in events

- **`Categorical`**: a question with named outcomes, such as YES/NO or Home/Away/Draw, resolved by the oracle's declaration. The attestation proves what the oracle said and when, and the oracle's reputation backs whether it is true.
- **`difficulty::DifficultyEvent`**: Bitcoin difficulty change over a span of epochs. This is the first worked example, and a model for events anyone can re-check from public data.

Numeric events can reuse `BucketScheme`, which splits a log change `r = ln(new / old)` into buckets with fixed edges in log basis points and exact integer multipliers.

### Example: Bitcoin difficulty

- Markets are named by the epoch whose difficulty they predict. Epoch `n` covers blocks `n * 2016` to `(n + 1) * 2016 - 1`, and its difficulty is set by block `n * 2016`, so the market on epoch `n` resolves when epoch `n` starts. During epoch 485, the next market is `e486`.
- A span predicts epochs `start..=end` (a single epoch is a span of one). The outcome is the log change `r = ln(D(end) / D(start - 1))`, where `D(start - 1)` is the difficulty of block `(start - 1) * 2016` and `D(end)` that of block `end * 2016`. Logs add, so one set of edges means the same thing for any epoch.
- Buckets are set once, for example `[-500, -100, 100, 500]` (about ±1% and ±5%), and longer spans can get their own wider edges (`DifficultyMarkets`). A value exactly on an edge falls in the lower bucket. UP/DOWN is a single edge at 0, where a flat retarget resolves DOWN.
- Settlement is exact integer math on the block headers' `nBits`, so every machine gets the same bucket. The evidence is the two heights and their `nBits`.
- A hashu-backed market on epoch `n` would pay out in hashu's epoch-`n` keyset (`Span::hashu_epoch`), which unlocks at the same block the market resolves.

### Not built yet

A Lightning payment backend for deposits and withdrawals, an HTTP front end for the operations above, crash-safe (saga-based) processing, and separate keysets per collateral pool (for now one pool backs all of an oracle's outcome keysets).

### Build and test

You only need Rust 1.85 or newer. No `protoc` is required: the crate uses CDK's building blocks (`cdk-common`, `cdk-signatory` without its gRPC feature, `cdk-sqlite`) rather than the `cdk` crate's `mint` feature, which forces a protobuf build step.

```sh
cargo test
```

CI (`.github/workflows/ci.yml`) runs on every push and pull request: `cargo fmt --check`, clippy, and the tests with default and with all features, all with warnings as errors, plus the docs build.

### Nostr (`nostr` feature)

An oracle can run with no server at all: everything it publishes and every operation travels over Nostr relays. The design is in [docs/NOSTR.md](docs/NOSTR.md). So far the `nostr` feature builds and verifies the oracle's public events, all on existing Nostr kinds: its profile naming the current attestation key, a NIP-87 announcement with a `nostr:` address, market and keyset definitions (NIP-78), and attestations as notes in the oracle's public feed. It also builds and checks the encrypted request and response events (NIP-47 kinds 23194/23195, NIP-44 v2) that carry every mint operation.

The `nostr-server` feature runs the oracle on relays: `ork::nostr::server::Server` answers requests (swap, checkstate, restore, split, payout quote, merge, redeem), publishes the oracle's profile, announcement, keysets and markets, and posts each attestation when a market resolves. Requests are dispatched by `ork::rpc`, which has no transport of its own, so an optional HTTP front end can reuse it. Retrying an identical request is always safe.

The `nostr-client` feature is the wallet side: `ork::nostr::client::NostrConnector` connects from the oracle's `nostr:nprofile…` address and sends each request from a fresh key (so requests can't be linked to each other or to the user), retrying the identical request if no answer comes. It covers info, keys, keysets, swap, checkstate, restore, split, payout quote (optionally naming the collateral mint and unit), merge and redeem, and reads markets, keysets, attestations and the current attestation key from the oracle's published events. The `cdk-wallet` feature adds CDK's wallet `MintConnector` on top, so an unmodified CDK `Wallet` can use a Nostr-only mint; standard mint and melt calls are mapped too, for mints that offer them over the same envelope. It uses the `cdk` crate's `wallet` feature only, so still no `protoc`.

```sh
cargo test --all-features
```

### Running an oracle (`cli` feature)

The `ork` binary runs an oracle on Bitcoin difficulty markets, over Nostr only, with its collateral held at another Cashu mint. It reads block headers from a node's JSON-RPC or an Esplora API (`chain` feature, `ork::chain`), talks to the collateral mint over the standard Cashu HTTP API (`http-mint` feature, `ork::http_mint::HttpMint`), and keeps its keysets and spent proofs in SQLite (`OracleMint::open`), its collateral and pending payouts in a JSON file (`Pool::open`), and its attestations on disk (`OracleMint::restore_resolution`), so it survives restarts. It opens markets on upcoming epochs as the chain moves and resolves each once its block is confirmed.

The first deployment is a demo on Bitcoin testnet 5 with test ecash as collateral: [docs/TESTNET5.md](docs/TESTNET5.md) and [examples/testnet5.toml](examples/testnet5.toml).

```sh
cargo run --features cli -- init examples/testnet5.toml
cargo run --features cli -- run examples/testnet5.toml
```

### Publish to crates.io

```sh
git clone https://github.com/asherp/ork && cd ork
cargo login            # paste a token from https://crates.io/settings/tokens
cargo publish --dry-run
cargo publish
```

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
