# cachu-oracle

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

## This crate: `oracular`

`oracular` is a Rust implementation of an oracle-mint built on [CDK](https://github.com/cashubtc/cdk) (Cashu Development Kit) crates. It is an early scaffold, not ready for real funds.

The first market type is a Bitcoin **difficulty epoch**: will the difficulty go UP or DOWN at the next retarget?

- Epoch `n` covers blocks `n * 2016` to `(n + 1) * 2016 - 1`.
- It resolves **UP** if the difficulty of block `(n + 1) * 2016` is strictly greater than that of block `n * 2016`, and **DOWN** otherwise (ties resolve DOWN).
- Collateral is `sat` ecash. Each side has its own keyset, with custom units such as `e458_up` and `e458_down`, so claims are ordinary Cashu proofs.
- Every resolution is a BIP-340 Schnorr-signed, timestamped `Attestation`, so the oracle's track record can be audited.

| Operation | When | In | Out |
|-----------|------|----|-----|
| `split` | before resolution | N sat | N UP + N DOWN |
| `merge` | before resolution | N UP + N DOWN | N sat |
| `resolve` | once the retarget block exists | on-chain difficulty | signed `Attestation` |
| `redeem` | after resolution | N winning claims | N sat minus the redemption fee |

Not built yet: a Lightning payment backend for deposits and withdrawals, HTTP endpoints for the operations above, persistent storage for attestations and their publication, a live difficulty source (Bitcoin Core or Esplora), and crash-safe (saga-based) processing. Hashrate-backed collateral (hashu) is a later idea; collateral is a CDK unit, so it can be added as another unit.

### Build and test

You only need Rust 1.85 or newer. No `protoc` is required: the crate uses CDK's building blocks (`cdk-common`, `cdk-signatory` without its gRPC feature, `cdk-sqlite`) rather than the `cdk` crate's `mint` feature, which forces a protobuf build step.

```sh
cargo test
```

### Publish to crates.io

```sh
git clone https://github.com/asherp/cachu-oracle && cd cachu-oracle
cargo login            # paste a token from https://crates.io/settings/tokens
cargo publish --dry-run
cargo publish
```

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
