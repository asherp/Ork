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

`ork` is a Rust implementation of an oracle-mint built on [CDK](https://github.com/cashubtc/cdk) (Cashu Development Kit) crates. It is an early scaffold, not ready for real funds.

Markets are on Bitcoin **difficulty change** over a span of epochs.

- Markets are named by the epoch whose difficulty they predict. Epoch `n` covers blocks `n * 2016` to `(n + 1) * 2016 - 1`, and its difficulty is set by block `n * 2016`, so the market on epoch `n` resolves when epoch `n` starts. During epoch 485, the next market is `e486`.
- A span predicts epochs `start..=end` (a single epoch is a span of one). The outcome is the log change `r = ln(D(end) / D(start - 1))`, where `D(start - 1)` is the difficulty of block `(start - 1) * 2016` and `D(end)` that of block `end * 2016`. Logs add, so a span's `r` is the sum of its epochs' `r`, and one set of edges means the same thing for any epoch.
- **Buckets** are set once, as edges in log basis points (for example `[-500, -100, 100, 500]`, about ±1% and ±5%), and apply to every market. Longer spans can get their own wider edges. A value exactly on an edge falls in the lower bucket. UP/DOWN is a single edge at 0, where a flat retarget resolves DOWN.
- Settlement is exact integer math on the block headers' `nBits`: each edge is precomputed as a fixed-point `exp(r)` multiplier, so every machine gets the same bucket.
- Collateral is `sat` ecash. Every (span, bucket) pair has its own keyset, with custom units such as `e486_b3` or `e486-488_b0`, so claims are ordinary Cashu proofs.
- Every resolution is a BIP-340 Schnorr-signed, timestamped `Attestation` carrying both `nBits` values, `r`, the edges and the winning bucket, so anyone can check it against the chain.

| Operation | When | In | Out |
|-----------|------|----|-----|
| `split` | before resolution | N sat | a complete set: N of every bucket |
| `merge` | before resolution | a complete set | N sat |
| `resolve` | once the span's end block is final | on-chain `nBits` | signed `Attestation`; the market's keysets retire |
| `redeem` | after resolution | N claims in the winning bucket | N sat minus the redemption fee |

Not built yet: a Lightning payment backend for deposits and withdrawals, HTTP endpoints for the operations above, persistent storage for attestations and their publication, a live difficulty source (Bitcoin Core or Esplora), and crash-safe (saga-based) processing. Hashrate-backed collateral (hashu) is a later idea; collateral is a CDK unit, so it can be added as another unit. A hashu-backed market on epoch `n` would pay out in hashu's epoch-`n` keyset (`Span::hashu_epoch`), which unlocks at the same block the market resolves.

### Build and test

You only need Rust 1.85 or newer. No `protoc` is required: the crate uses CDK's building blocks (`cdk-common`, `cdk-signatory` without its gRPC feature, `cdk-sqlite`) rather than the `cdk` crate's `mint` feature, which forces a protobuf build step.

```sh
cargo test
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
