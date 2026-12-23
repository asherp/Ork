# Running the Ork demo oracle on testnet 5

This is the setup for a public demo: an Ork oracle-mint that runs
difficulty markets on **Bitcoin testnet 5** epochs, takes **test Cashu
ecash** as collateral, and is reachable **only over Nostr**. Moving it to
mainnet is a config change (`network`, chain source, collateral mint);
nothing in the code is testnet-specific.

> **Trust disclaimer for this demo.** The testnet 5 oracle reads the chain
> from two public block explorers (testnet5.info and rbitcoin.space) and
> settles only when both agree. It trusts them to report the real testnet 5
> chain; it doesn't verify proof of work itself. That's acceptable for
> test coins. With real money at stake, the oracle should validate the
> chain itself from a full node it operates, peered widely enough that no
> single peer can feed it a false chain. Either way, anyone can re-check
> every attestation against the chain.

## Testnet 5 in brief

Testnet 5 is defined in BIP95 and was first mined in November 2026 (genesis
`00000000000008c1637e7d3252dc1c333d4546fd6fff6a474b200d674a91d497`). What
matters to Ork:

- **Epochs.** No change to the retarget schedule was announced, so epochs
  are still 2016 blocks at a 10-minute target. Ork's epoch math
  (`difficulty::BLOCKS_PER_EPOCH`) applies unchanged.
- **No 20-minute rule.** Unlike testnet 3 and 4, a block can't drop to
  minimum difficulty because it came late. So every block's `nBits` is the
  epoch's real difficulty, which makes the epoch-start block a clean
  settlement source.
- **Minimum difficulty about 1 million** (`nBits` `0x1a0fffff`), so mining
  needs ASICs and early epochs may move sharply. The example config uses
  wide buckets for that reason.
- **BIP54 from block 1** (timestamp limits at period boundaries, among
  others), which removes the timewarp tricks that could otherwise be used
  to steer a retarget.
- **Network magic** `FIVE`, P2P port 18353, RPC port 18352.

Released Bitcoin Core doesn't support testnet 5 yet; a patch for the 32.x
branch exists. The `bitcoin-kernel/testnet5` node (JavaScript) syncs it and
serves an Esplora-compatible API.

### Chain source without a node

The oracle needs only block headers: the tip height and the `nBits` of
each epoch's first block. It doesn't need a node:

- **Public explorers.** Mempool-style explorers serve an
  Esplora-compatible API, which `[chain] esplora` reads. The community
  list (awesome-testnet5) names testnet5.info and rbitcoin.space with
  APIs, and testnet5.com; mempool.space doesn't support testnet 5 yet.
  List two or more: `ork` only settles a block when every source agrees on
  its hash and `nBits` (`ork::chain::Quorum`), so a wrong or compromised
  explorer can delay a resolution but not change it. Anyone can check an
  attestation against any explorer afterwards.
- **A compact-filter light client** (BIP-157/158, e.g. the `bip157` /
  Kyoto crate, as used by rose's `server = "kyoto"`). This would be the
  trust-minimised option: it syncs and checks the header chain itself from
  P2P peers. Today it can't follow testnet 5: `bip157` 0.6 builds on
  rust-bitcoin 0.32, whose `Network` has no testnet 5 (support was added
  upstream after 0.32), and its DNS seed table covers mainnet, testnet 3,
  testnet 4 and signet only. A testnet 5 DNS seed
  (`seed.testnet5.achownodes.org`) exists, and peers must serve filters
  (patched Core with `-blockfilterindex=1 -peerblockfilters=1`). Once
  `bip157` supports testnet 5 it can sit behind the same
  `DifficultySource` trait. Ork only needs headers, so even a headers-only
  P2P sync would do.

## What runs

`ork run` is one process. It only connects out: to Nostr relays, to the
chain source, and to the collateral mint over HTTPS. Nothing listens on a
port, so it can run behind NAT on any always-on machine.

On every poll (60 s by default) it:

1. reads the chain tip, and opens markets on the next `epochs_ahead`
   epochs that aren't offered yet (new keysets, republished catalog);
2. resolves every market whose settling block (`n * 2016`) has
   `confirmations` confirmations: fetches the two headers' `nBits`, signs
   the attestation, posts it as a kind 1 note, and retires the keysets;
3. retries any payout left pending at the collateral mint.

It answers requests (split, merge, swap, redeem, quotes, keys) as they
arrive, and republishes its profile, NIP-87 announcement, keysets and
markets every 6 hours so relays keep them.

Markets are the existing single-epoch span markets: market `eN` settles on
`ln(D(N) / D(N-1))` in the configured buckets (see `README.md`). When the
D(n)-level design in docs/DESIGN.md (PR 10) is implemented, the binary
switches to it.

## Data directory

| File | What | Keep secret | Back up |
|------|------|-------------|---------|
| `identity.key` | Nostr identity secret (hex) | yes | yes |
| `attestation.key` | attestation signing secret (hex), separate from the identity so either can rotate | yes | yes |
| `mint.seed` | seed for the outcome keysets | yes | yes |
| `mint.sqlite` | keysets, spent proofs, signed outputs | | yes |
| `pool.json` | the collateral ecash and pending payouts, rewritten after every change | yes (it is spendable ecash) | yes |
| `attestations/eN.json` | every resolution and the id of its note | | yes |
| `state.json` | network, first epoch offered, bucket edges, fixed at `init` | | yes |

Secrets are written `0600` in a `0700` directory. Losing `pool.json` loses
the collateral; losing `mint.sqlite` lets claims be spent twice. On
testnet that's an embarrassment, not a loss, but treat it as practice for
mainnet.

## Steps

```sh
cargo install ork --features cli        # or: cargo build --release --features cli
cp examples/testnet5.toml ork.toml       # then fill in the CHOOSE values
ork init ork.toml                        # checks the chain is testnet 5, makes keys
ork keys ork.toml                        # npub and attestation key, to announce
ork run ork.toml                         # RUST_LOG=debug for more detail
```

`ork init` refuses a chain source whose block 0 isn't the testnet 5
genesis, and `ork run` checks it again on every start, so the oracle can't
quietly follow the wrong chain. Running `init` again keeps existing keys.

Run it under a supervisor (systemd, a container restart policy) so it comes
back after a crash; everything it needs is in the data directory.

Optional: set `ORK_PUBLIC_URLS` (comma-separated) to add HTTP or onion
URLs to the NIP-87 announcement once those front ends exist.

## Using it

A user needs test ecash from the collateral mint (test mints pay fake
Lightning invoices, so it's free) and a wallet that speaks Ork over Nostr:
`ork::nostr::client::NostrConnector` (PR 12), also usable as a CDK
`MintConnector`. With it they can split test ecash into a complete set for
an open epoch, trade claims peer to peer, merge back before resolution, and
redeem the winning bucket after. Payouts are the collateral mint's own
blind signatures on the user's outputs, so deposits can't be linked to
payouts.

## Moving to mainnet

Change `network = "mainnet"`, point `[chain]` at a mainnet node or Esplora,
and `[collateral]` at a real mint (or hashu, later). Use a fresh data
directory: keys and state are per network.

## Decisions for the operator

These are deliberately config, not code:

1. **Collateral mint.** Decided: the public test mint
   `testnut.cashu.space` (no setup; its uptime and resets are out of our
   control). Running our own CDK mint with the fake-wallet backend stays
   an option; switching is a config change and a fresh `pool.json`.
2. **Chain source.** Decided for the demo: the public explorers
   testnet5.info and rbitcoin.space, which must agree, with the disclaimer
   above. On mainnet, use a full node the operator runs, with many peers.
3. **Host.** Any always-on machine; nothing inbound is needed.
4. **Relays.** The example lists three large public relays.
5. **Bucket edges.** Fixed at `ork init` for the life of the data
   directory, because they are part of each market's terms.

## Known gaps

- **Network in the terms.** A difficulty market's terms and attestation
  name the epochs but not the chain, so a testnet 5 attestation for `e3`
  and a mainnet one for `e3` sign the same terms string. They differ by
  oracle key, and the announcement carries `n=testnet5`, but adding the
  network to `DifficultyEvent::terms` would make attestations
  self-describing. That changes the signed format, so it's left for a
  decision.
- **Late trading.** Splits stay open until the settling block has its
  confirmations, when the outcome is already public. With complete sets
  this can't hurt the oracle (it never takes a side), but claim buyers
  should know prices converge before resolution.
- **Lightning.** The oracle has no Lightning of its own; collateral is
  always another mint's ecash.
