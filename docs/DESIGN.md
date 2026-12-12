# ork design

Status: draft for review. This note records design decisions from the
2026-12-11 discussion.

## 0. Scope: a general-purpose oracle

ork is a general-purpose oracle-mint built on Cashu. It runs markets on
any event with a fixed set of mutually exclusive outcomes. Bitcoin
difficulty is the first, simplest example, not the point of the crate.

The crate is split into an event-agnostic core and examples:

- **Core** (`event`, `oracle`, `attestation`, `buckets`): the `Event`
  trait (id, outcome count, canonical terms, deterministic `settle` rule),
  complete-set issuance with one keyset per (event, outcome), signed
  attestations over `(terms, evidence, outcome)`, and redemption. The
  `Feed` trait fetches evidence; `resolve_with` takes it directly.
- **Transport-agnostic.** The core has no network code. Requests,
  evidence and attestations are plain serde data, so they can be carried
  over HTTP, Nostr or anything else.
- **Examples**: `Categorical` (named outcomes, declared by the oracle) and
  `difficulty::DifficultyEvent` (settled from block headers).

Sections 1 and 2 describe the difficulty example. Sections 3 to 7 apply
to every event; where they mention spans, buckets or epochs, read
"event" and "outcome" for other kinds of event. Section 6 (hashu) is
specific to events that resolve on a difficulty epoch boundary.

## 1. Outcome (difficulty example)

A market is named by the epoch whose difficulty it predicts. Epoch `n` is
blocks `n * 2016 .. (n + 1) * 2016 - 1`, and its difficulty `D(n)` is set
by its first block, `n * 2016`. So the market on epoch `n` resolves when
epoch `n` starts. In epoch 485, the next market is "486": it resolves at
block `486 * 2016`.

A span market predicts epochs `start..=end` (a single epoch is a span of
one) and covers the retargets that set each of them:

```
r = ln(D(end) / D(start - 1))
D(start - 1) = difficulty of block (start - 1) * 2016   (baseline: the epoch before the span)
D(end)       = difficulty of block end * 2016           (the last predicted epoch; resolves here)
```

Spans start at epoch 1 or later, since epoch 0 has no baseline.

- Log changes add: a span's `r` is the sum of its epochs' `r`.
- The retarget cap bounds each epoch's `r` to `±ln 4`, so a span of `k`
  epochs is bounded by `±k ln 4`.
- A span settles on its own summed `r`, never by combining per-epoch
  bucket outcomes. Bucket outcomes don't compose: knowing each epoch fell
  in "+1% to +5%" doesn't fix which bucket the span falls in.
- Settlement is integer math on the headers' `nBits`, with each edge
  precomputed as a fixed-point `exp(edge)` multiplier, so every verifier
  gets the same bucket (as in PR 1).

## 2. Thresholds (difficulty example)

- Bucket edges are fixed, in **log basis points** (lbp): 100 lbp = 0.01 in
  `ln` terms, about 1%. Example: `[-500, -100, 100, 500]`.
- Edges are set once and apply to every market and every epoch, because a
  log change means the same thing at any difficulty.
- Optional: wider edges per horizon, since the spread of `r` grows roughly
  with `sqrt(span length)`. Each span length maps to one edge set, fixed
  in config.
- A value exactly on an edge falls in the lower bucket.
- UP/DOWN is the special case of one edge at 0; a flat retarget resolves
  DOWN.

## 3. Issuance and settlement

Complete-set issuance, as in PR 1:

| Operation | When | In | Out |
|-----------|------|----|-----|
| `split` | before resolution | N units of collateral | N tokens of every bucket |
| `merge` | before resolution | N tokens of every bucket | N units of collateral |
| `resolve` | once block `end * 2016` is final | chain headers | signed attestation of `D(start - 1)`, `D(end)`, `r`, edges, winning bucket |
| `redeem` | after resolution | N winning tokens | N units of collateral minus the fee |

- Losing tokens are worth 0. All of the market's keysets retire at
  resolution.
- The oracle never takes a side: every outstanding complete set is backed
  1:1 by collateral it holds.
- One keyset per **(collateral pool, span, bucket)**, derived
  deterministically from the oracle's seed, so future markets' keys are
  known in advance. The collateral pool is part of the key (see section
  5): a token minted against one collateral must not redeem against
  another.

## 4. Wallet compatibility

Follow hashu's pattern instead of PR 1's custom unit per keyset:

- **One fixed Cashu unit** for all bucket tokens. Generic wallets
  understand one unit; PR 1's per-market units (`e486-488_b3`) would show
  up as dozens of currencies.
- **Bucket keysets are inactive.** Generic wallets only issue into and
  display active keysets, so they hide bucket tokens rather than adding
  them up as if they were money. Market-aware wallets know the keyset ids
  and handle them directly.
- **Swaps stay within one keyset.** The mint accepts a swap only when
  every input and output is in the same keyset. Tokens can change hands
  and be re-split freely, but never turn into another bucket or market.
  This is hashu's rule for future-epoch keysets (`Epochs::swap_future` in
  hashu-mint).
- **The only cross-keyset operations** are the dedicated `split`, `merge`
  and `redeem` endpoints, which check the complete-set and resolution
  rules above.

Which unit to use is open (see section 7).

## 5. Collateral: other mints' tokens, no sats

The oracle takes no sats directly (no Lightning, no on-chain). It accepts
only cashu tokens from mints it chooses, and pays out in tokens from the
same mints.

- **Deposit (`split`).** The user hands over tokens from an accepted mint.
  The oracle swaps them at the source mint immediately, so the user can't
  double-spend them, then signs the complete set.
- **Payout (`merge`, `redeem`).** The oracle swaps its holdings at the
  source mint for fresh tokens and hands those over.
- **Separate pools** per (collateral mint, unit, and for hashu, epoch).
  Pools never mix, and each has its own bucket keysets.
- **Counterparty risk.** The oracle inherits the risk of every mint it
  accepts. If a collateral mint fails, that pool's tokens are unbacked.
  This should be visible to users per market.
- **Crash safety.** Each deposit and payout spans two mints (swap at the
  source, sign or burn at the oracle). Both steps need saga-style
  journaling so a crash between them neither loses collateral nor issues
  unbacked tokens.
- With no sats coming in, the oracle may not need an active "cash" keyset
  of its own at all. See section 7.

## 6. Hashu as collateral

Hashu tokens (unit `TiH`, 2^40 hashes) are **physically settled hashrate
claims, not money**: redeeming one directs that much work to the holder's
pool. Hashu scopes keysets per epoch: a voucher dated to epoch `N` is
delivered while the network mines epoch `N`. Future-epoch keysets are
derived from the seed, stay inactive, and allow same-keyset swaps until
their epoch starts.

**Timing.** Market `(start, end)` resolves at block `end * 2016`, the
first block of epoch `end`, so it is backed only by hashu vouchers **dated
to epoch `end`**. The market and its keyset share one number: a miner
hedging epoch 486 buys the 486 market and is paid in epoch-486 hashu. The
collateral becomes redeemable at the moment the market resolves, and is
delivered at exactly the difficulty `D(end)` that settled it. Delivery and
resolution line up by block height, not by wall clock. In code this is
`Span::hashu_epoch()`.

> Indexing (decided 2026-12-11): markets are labelled by the epoch whose
> difficulty they predict, so market `n` is backed by hashu keyset `n`.
> PR 1 had labelled them by the epoch before, which made the aligned hashu
> epoch `end + 1`.

Consequences:

- Bucket tokens are **conditional forward hashrate**: "N TiH delivered
  during epoch `end`, if `r` lands in bucket b".
- Before resolution, the oracle's collateral is future-epoch vouchers. It
  holds them and pays them out with same-keyset swaps at the hashu mint,
  which hashu already allows.
- Hashu sells at most 52 epochs ahead (`MAX_EPOCHS_AHEAD`), which caps how
  far out hashu-backed markets can be listed.
- Unredeemed winners after epoch `end` ends: the collateral becomes
  expired hashu vouchers, which hashu converts 1:1 into a later epoch (or
  into its expired-epoch pool, if configured). The oracle should redeem
  late winners in whatever hashu then gives it.
- **Correlation.** A TiH's expected sat value is about
  `(subsidy + fees) / (D * 2^32)` per hash, so a voucher mined at `D(end)`
  is worth roughly `e^(-r)` times one mined at `D(start - 1)`. The payout's sat
  value falls when difficulty rises. Anyone pricing these tokens in sats
  has to account for that; for a holder who wants hashrate, the payout is
  exactly what they need, and miners hedging difficulty get a payout that
  moves with their costs.

## 7. Open questions

1. **Bucket token unit.** One fixed unit for all bucket tokens, but which?
   Reuse the collateral's unit (`TiH` for hashu pools), or a new oracle
   unit? Reusing `TiH` displays nicely but may confuse a wallet that sees
   inactive TiH keysets from two different mints.
2. **Active keyset.** If the oracle takes no sats, does it need an active
   keyset at all? Some wallets may refuse a mint with none.
3. **Fee unit and timing.** Take the fee in collateral at `redeem` only, or
   also at `split`/`merge`? Per pool or flat?
4. **Sat-mint collateral in parallel.** Run sat-denominated pools (tokens
   from ordinary sat mints) alongside hashu pools from the start, or hashu
   only first?
5. ~~**Epoch indexing** for hashu backing.~~ Decided: market `n` is
   backed by hashu keyset `n` (section 6).
6. **Collateral mint failure.** What the oracle publishes, and whether it
   freezes `split` for that pool, if an accepted mint goes offline.
7. **PR 1 changes.** Moving from per-market units to one fixed unit with
   inactive keysets, adding collateral pools, and dropping `sat` as the
   built-in collateral are all changes to PR 1, held until this note is
   agreed.
