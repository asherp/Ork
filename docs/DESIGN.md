# Ork design: one-epoch level markets

Dec 13, 2026 · Draft for review, tracked in [PR 10](https://github.com/asherp/ork/pull/10)

## Summary

Ork is a general-purpose oracle-mint built on Cashu; Bitcoin difficulty is its first example. This revision (2026-12-13) changes how markets are defined:

- **Markets are closed predicate terms** in a small fixed language (comparisons, and/or/not). Epochs, heights and thresholds are bound when the market is created. Keysets are derived from a hash of the term.
- **One-epoch level markets** replace multi-epoch log-change spans. Market n predicts the level D(n), resolves when epoch n starts, and is backed by epoch-n hashu.
- **Token units are `T` and `F`.**
- **At most one keyset is active per collateral pool:** none before the first resolution, then the latest winning keyset. Everything else is traded by keyset id, and the mint rejects swaps that mix keysets.
- Spreads, change bets and longer horizons are left to secondary markets built from level tokens.

**The reviewed decisions are recorded below.** Remaining implementation and policy choices are distinguished in section 9.

## 0. Scope: a general-purpose oracle

Ork runs markets on any event with a fixed set of mutually exclusive outcomes. Bitcoin difficulty is the first, simplest example, not the point of the crate.

- **Core:** the `Event` trait (id, outcomes, canonical terms, deterministic settle rule), complete-set issuance with one keyset per (event, outcome), signed attestations over (terms, evidence, outcome), and redemption.
- **Transport-agnostic:** the core has no network code. Requests, evidence and attestations are plain data carried over Nostr, HTTP or anything else.
- **Examples:** `Categorical` (outcome declared by the oracle) and difficulty (settled from block headers).

Section 1 applies to every event. Sections 2 and 3 describe the difficulty example. Sections 4 to 8 apply to every event. Section 7 (hashu) applies to events that resolve on a difficulty epoch boundary.

## 1. Markets are closed predicate terms

Every outcome of every market is a **predicate**: a boolean expression over observed values. A market is a list of such predicates, and a token of an outcome pays if and only if its predicate is true once the values are known.

**Closed terms.** Think of an outcome as λ obs. P(obs). Everything other than the observed values is bound when the market is created: epoch numbers, block heights and thresholds are constants in the term, never free variables filled in later. The term alone says exactly what is observed and when, so anyone can check a resolution from the term and the evidence.

**A small fixed language, not code.**

```
term  := obs CMP const
       | term "and" term | term "or" term | "not" term
       | "true" | "false"
obs   := an observation with constant arguments, e.g. D(486)
CMP   := "<" | "<=" | ">" | ">=" | "=="
const := an integer in the observation's canonical unit
```

- No variables, arithmetic, loops or user code. Every term terminates and every verifier gets the same answer from the same evidence.
- Observations are defined per event type (difficulty gives D(n)). Each fixes how its value is read from evidence and its integer unit, so comparisons are exact.
- Example: "difficulty of epoch 486 is above X and at most Y" is `D(486) > X and D(486) <= Y`.

**Canonical form and keysets.**

- Each term has one canonical byte encoding, fixed by the spec.
- A keyset is derived from the oracle's seed, H(canonical term) and the collateral pool. The same term always yields the same keyset, so future markets' keys are known in advance and two listings of one term can't silently differ.
- The readable term travels with the keyset in its Nostr event and the market definition. Cashu keyset info (NUT-02) has no free-form metadata field, so a generic wallet won't show it; an Ork client checks H(term) against the keyset before trusting the label.
- The attestation signs the canonical terms, the evidence, and which term came out true.

**Partitions.** A market's outcomes must be a partition: for every possible value, exactly one term is true. For level markets this is checked mechanically (adjacent intervals, no gaps or overlaps, open-ended tails). The oracle refuses to list a market it can't show is a partition.

## 2. One-epoch level markets (difficulty example)

This replaces the earlier multi-epoch log-change span markets.

**Epochs.** Epoch n is blocks n × 2016 to (n + 1) × 2016 − 1, and its difficulty D(n) is set by its first block. A market is named by the one epoch whose difficulty it predicts and resolves when that epoch starts. In epoch 485, the next market is "486", resolving at block 486 × 2016.

**Levels, not changes.** A market's outcomes are intervals of D(n):

```
D(n) <= X1
D(n) > X1 and D(n) <= X2
...
D(n) > Xk
```

Why levels:

- **Any future epoch can be hedged directly.** A change market for epoch n + 5 is measured against D(n + 4), which nobody knows yet. A level market for n + 5 names its thresholds outright, so a miner locking in n + 5 today buys exactly that.
- **Exact settlement.** D(n) > X is the same as "the target of block n × 2016 is below the target for X", an integer comparison on the header. No logarithms and no fixed-point rounding.
- **No baseline epoch.** Every epoch can be a market.

**Canonical atomic grid in Bitcoin target space.**

- Use a fixed, universal binary/native target-space grid for atomic difficulty outcomes. The block header's compact `nBits` representation encodes a target as `M × 256^(E−3)` (with consensus validation rules); settlement compares integer targets.
- Atomic outcome definitions must be stable across epochs and oracle mints so that equivalent predicates can be recognized. An oracle's signature, keyset and collateral pool still distinguish its liabilities.
- The wallet, rather than the oracle, groups adjacent atomic outcomes into human-readable relative ranges or historical quantile bands (for example, using two years of difficulty changes). These bundles are views or multi-token orders, not newly minted pooled claims.
- A bundle of adjacent outcomes does **not** automatically aggregate order-book liquidity. Secondary markets need multi-token orders or equivalent execution.
- Exact atomic grid indexing, boundary conventions and practical outcome count require implementation tests.

**Longer horizons and change bets are secondary.** Spreads, change bets and multi-epoch views are not listed by the oracle; traders build them from pairs of level tokens. This gives up the exact "log change over a span" payoff of the old span markets, which can't be rebuilt from per-epoch thresholds. In return the oracle lists one kind of market per epoch, and every one is directly hedgeable.

## 3. Units: T and F

Token units are the bare Cashu units **T** (true) and **F** (false). A token's unit says which way it pays on its keyset's predicate; its keyset says which predicate. Generic wallets see two short unit names instead of one currency per market.

**Resolved mapping.** Each outcome in a mutually exclusive, exhaustive partition receives a `T` keyset for its own predicate. Exactly one outcome wins. In a binary market, `F(P)` is equivalent to `T(not P)`; `F` is optional shorthand for that complement, not a separate claim on each cell of a multi-outcome partition. A complete set contains one `T` claim for every outcome.

## 4. Issuance and settlement

Complete-set issuance:

| Operation | When | In | Out |
| --- | --- | --- | --- |
| split | before resolution | N units of collateral | N tokens of every outcome |
| merge | before resolution | N tokens of every outcome | N units of collateral |
| resolve | once block n × 2016 is final | chain headers | signed attestation of the terms, evidence, D(n) and the true outcome |
| redeem | after resolution | N winning tokens | N units of collateral minus Ork redemption fee and applicable collateral-mint fees |

- Losing tokens are worth 0.
- Ork charges no additional fee on split or merge; any applicable collateral-mint fees are passed through. Ork charges its own fee only on redemption.
- The oracle never takes a side: every outstanding complete set is backed 1:1 by collateral it holds.
- One keyset per (collateral pool, term), derived deterministically. A token minted against one collateral can't redeem against another.

## 5. Keysets: at most one active per collateral pool

- **Startup:** no keyset is active until a funded market resolves. The invariant is *at most one* active keyset per collateral pool, not exactly one at every instant.
- **Resolution:** the winning outcome's keyset becomes active for its collateral pool; the previously active winner retires. Other outcomes remain inactive.
- **Unresolved outcomes:** clients discover and trade them by keyset ID; a generic wallet may not display them correctly.
- **Same-keyset swaps:** allowed even for inactive or retired keysets, subject to normal validity and spent-state checks. A swap must not mix keysets.
- **Cross-keyset conversion:** prohibited in ordinary swaps; only the defined split, merge and redemption operations can move value between collateral and outcome keysets.
- **Retired winners:** remain redeemable after retirement until the liability is discharged. Ork retains sufficient collateral (or the contractual rollover/conversion claim) to honor all outstanding winning tokens.
- **Compatibility:** an Ork-aware wallet is required for full semantics. Generic Cashu wallets may assume cross-keyset migration to an active keyset and therefore fail.

## 6. Collateral: other mints' tokens, no sats

The oracle takes no sats directly (no Lightning, no on-chain). It accepts only Cashu tokens from mints it chooses, and pays out in tokens from the same mints.

- **Deposit (split).** The user hands over tokens from an accepted mint. The oracle swaps them at that mint immediately, then blind-signs the complete set over the user's own outputs.
- **Payout (merge, redeem).** The collateral mint's blind signatures on the user's outputs, relayed by the oracle, so deposits can never be linked to payouts. The collateral mint's fee comes out of the payout.
- **Separate pools** per collateral mint, unit and (for hashu) epoch. Pools never mix.
- **Counterparty risk.** The oracle inherits the risk of every mint it accepts, and this is visible per market.
- **Crash safety.** Each deposit and payout spans two mints, so both steps are journaled: a crash between them neither loses collateral nor issues unbacked tokens.

## 7. Hashu as collateral

Hashu tokens (unit TiH, 2^40 hashes) are physically settled hashrate claims, not money: redeeming one directs that much work to the holder's pool. Hashu scopes keysets per epoch, and a voucher dated to epoch N is delivered while the network mines epoch N.

**Timing.** Market n resolves at the first block of epoch n, so it is backed only by hashu dated to epoch n. A miner hedging epoch 486 buys the 486 market and is paid in epoch-486 hashu. The collateral becomes redeemable the moment the market resolves, and is delivered at exactly the difficulty that settled it.

- Outcome tokens are **conditional forward hashrate**: "N TiH delivered during epoch n, if D(n) lands in this interval".
- Hashu sells at most 52 epochs ahead, which caps how far out hashu-backed markets can be listed.
- Unredeemed winners after epoch n ends are paid in whatever hashu converts expired vouchers into.
- **Correlation.** A TiH's sat value falls as D(n) rises. With level markets the interval pins D(n), so each winning token's sat value is known to within its interval's width.

## 8. Transport, Nostr publication and implementation

**One transport-independent API.** Ork exposes the same operations, payload schemas and business rules over HTTP and Nostr. Nostr-only operation is a v1 requirement; HTTP is optional. Transport-specific envelopes may differ without changing the underlying operation semantics.

- **Public Nostr events:** oracle identity/capabilities, collateral mints, immutable canonical market definitions, predicates and keyset mappings, and signed settlement attestations with verification evidence.
- **Discovery:** investigate/reuse NIP-87 for Cashu mint discovery. Publish Ork-specific market metadata as needed. NIP-69 may be useful for secondary-market orders, but is not a mint protocol.
- **Private operations:** NIP-44-encrypted request/response events carry the same JSON operation payloads as HTTP (`split`, `merge`, `swap`, `redeem`, and state queries), plus an operation name and correlation/request ID. The exact Nostr event kinds and envelope remain to be specified.
- **Recovery:** mint operations must be idempotent and crash-safe. Wallets can retry and query transaction state after relay delays, message loss or disconnection. The mint's durable state is authoritative, not relay delivery.
- **No new NIP or NUT required for the first implementation.** Reuse established formats where suitable; a dedicated standard may be proposed later.

**Code changes:**

- Difficulty example: implement one-epoch atomic target-space level markets with exact integer settlement.
- New term module: canonical encoding, hashing, evaluation and partition checking.
- Derive outcome keysets from canonical terms and collateral pools; `T` for every partition outcome, optional `F` complement for binary markets.
- Allow zero active keysets at startup, rotate winners on resolution, preserve redemption of retired winners, and permit same-keyset swaps regardless of active status.
- Add a shared API layer with HTTP and Nostr adapters, public market/settlement events, encrypted private requests, idempotency and recovery.
- Wallet: display predicates and compose adjacent atomic outcomes into ranges and quantile-based views.

## 9. Remaining implementation and policy choices

The design review settled the outcome-token mapping, startup activation, retired-winner redemption, atomic-grid direction, Nostr-only operation with a shared HTTP/Nostr API, and redemption-only Ork fees.

Items still requiring a concrete specification or policy decision:

1. **Atomic grid details:** exact target-space indexing, edge inclusivity, finite listing strategy and validation against Bitcoin compact-target rules.
2. **Fees:** redemption-fee rate, rounding, and whether rates differ by collateral pool. Split/merge have no Ork fee; underlying mint fees still apply.
3. **Collateral rollout:** Hashu-only initially or additional Cashu collateral mints (including sat-denominated mints).
4. **Collateral mint failure:** publication of failure status, suspension of splits, and treatment of outstanding claims.
5. **Nostr envelope:** event kinds, correlation format, relay selection, retention, encrypted response routing, and recovery behavior.
6. **Secondary markets:** atomic bundle order execution, liquidity and interoperability across independent oracles.

**Decisions retained:** Ork is a general-purpose oracle-mint; the first application is Bitcoin difficulty level markets, resolving at the start of the predicted epoch and backed by matching-epoch Hashu vouchers. Each collateral pool is isolated. Unredeemed winners retain their claim through the collateral's defined rollover/conversion behavior.
