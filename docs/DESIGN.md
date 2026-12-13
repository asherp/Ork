# ork design

Status: draft for review. This note records design decisions from the
2026-12-11 discussion, revised by the 2026-12-13 discussion (markets as
closed predicate terms, `T`/`F` units, one-epoch level markets, one
active keyset). Code still follows the 2026-12-11 model until this
revision is agreed; section 8 lists what would change.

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

Section 1 (terms) applies to every event. Sections 2 and 3 describe the
difficulty example. Sections 4 to 8 apply to every event; where they
mention epochs or levels, read "event" and "outcome" for other kinds of
event. Section 7 (hashu) is specific to events that resolve on a
difficulty epoch boundary.

## 1. Markets are closed predicate terms

Every outcome of every market is a **predicate**: a boolean expression
over observed values. A market is a list of such predicates. A token of
an outcome pays if and only if its predicate is true once the observed
values are known.

**Closed terms.** Think of an outcome as `λ obs. P(obs)`. Everything other
than the observed values is bound when the market is created: epoch
numbers, block heights and thresholds are constants in the term, never
free variables filled in later. The term alone says exactly what is
observed and when, so anyone can check a resolution from the term and the
evidence.

**A small fixed language, not code.** Terms are written in a deliberately
tiny expression language:

```
term  := obs CMP const
       | term "and" term | term "or" term | "not" term
       | "true" | "false"
obs   := an observation constructor with constant arguments,
         e.g. D(486)   (difficulty of epoch 486)
CMP   := "<" | "<=" | ">" | ">=" | "=="
const := an integer literal in the observation's canonical unit
```

- No variables, arithmetic, loops or user code. Every term terminates and
  every verifier gets the same answer from the same evidence.
- Observation constructors are defined per event type (difficulty gives
  `D(n)`; other examples add their own). Each constructor fixes how its
  value is read from evidence and its integer unit, so comparisons are
  exact integer comparisons.
- Example: the outcome "difficulty of epoch 486 is above X and at most Y"
  is `D(486) > X and D(486) <= Y`.

**Canonical form and keysets.**

- Each term has one canonical byte encoding (fixed operator spelling,
  fixed parenthesisation, decimal integers, no whitespace choices). The
  encoding is part of the spec, not left to serde.
- A keyset is derived from the oracle's seed and `H(canonical term)` (and
  the collateral pool, section 6). The same term always yields the same
  keyset, so keys for future markets are known in advance and two
  listings of one term can't silently differ.
- The readable term travels with the keyset: in the Nostr keyset event
  (NOSTR.md 4.3) and the market definition. NUT-02 keyset info has no
  free-form metadata field, so a generic wallet won't show it; an ork
  client checks `H(term)` against the keyset before trusting the label.
- The attestation signs the canonical terms, the evidence, and which term
  came out true (section 4).

**Partitions.** A market's outcomes must be a partition: for every
possible value of the observations, exactly one term is true. For level
markets on one observation (section 2) this is checked mechanically: the
terms are adjacent intervals with no gaps or overlaps and open-ended
tails. The oracle refuses to list a market it can't show is a partition.

## 2. One-epoch level markets (difficulty example)

This replaces the earlier multi-epoch log-change span markets.

**Epochs.** Epoch `n` is blocks `n * 2016 .. (n + 1) * 2016 - 1`, and its
difficulty `D(n)` is set by its first block, `n * 2016`. A market is named
by the one epoch whose difficulty it predicts, and it resolves when that
epoch starts. In epoch 485, the next market is "486": it resolves at block
`486 * 2016`.

**Levels, not changes.** A market predicts the **level** `D(n)`, not the
change from the previous epoch. Its outcomes are intervals of `D(n)`:

```
D(n) <= X1
D(n) > X1 and D(n) <= X2
...
D(n) > Xk
```

Why levels:

- **Any future epoch can be hedged directly.** A change market for epoch
  `n + 5` is measured against `D(n + 4)`, which nobody knows yet. A level
  market for `n + 5` names its thresholds outright, so a miner locking in
  `n + 5` today buys exactly that.
- **Exact settlement.** `D(n) > X` is equivalent to "target of block
  `n * 2016` < target for X", an integer comparison on the header's
  `nBits`. No `exp()` of a log edge and no fixed-point rounding.
- **No baseline epoch.** Every epoch, including epoch 0, can be a market.

**Edges are a property of the oracle, not of each market** (proposal, see
section 9):

- Thresholds come from one fixed, global **geometric grid** of levels
  (each edge a fixed ratio above the last), set once. The same level is
  the same edge in every market, so tokens on the same interval in
  different epochs line up for secondary markets.
- Each epoch's canonical market uses the grid edges within a window
  around the current difficulty, with open-ended tails. The retarget cap
  (a factor of 4 per epoch) bounds how far `D(n)` can move from today's
  difficulty, so the window can widen for epochs further out without
  ever needing an unbounded number of outcomes.
- A value exactly on an edge falls in the lower interval.

**Longer horizons and change bets are secondary.** Spreads ("`D(n+1)`
above X and `D(n)` below Y"), change bets and multi-epoch views are not
listed by the oracle. Traders build them from pairs of level tokens in
secondary markets. This loses the exact "log change over a span" payoff
of the old span markets, which can't be rebuilt from per-epoch thresholds;
the trade-off is that the oracle lists one kind of market per epoch and
every one of them is directly hedgeable.

## 3. Units: `T` and `F`

Token units are the bare Cashu units **`T`** (true) and **`F`** (false). A
token's unit says which way it pays on its keyset's predicate; its keyset
says which predicate. Generic wallets see two short unit names instead of
one currency per market (PR 1's `e486-488_b3`).

How `T`/`F` map onto a partition is open (section 9, question 1). The two
readings:

- **Binary pair.** A market on predicate `P` has two keysets, `T` on `P`
  and `F` on `P`. A complete set is one of each. A k-way partition is then
  k binary markets.
- **Cells are all `T`.** Each cell of a partition is a `T` keyset on its
  own term; `F` on `P` is the same claim as `T` on `not P`, so it is only
  used for a two-way partition. A complete set is one `T` of every cell.

## 4. Issuance and settlement

Complete-set issuance, as in PR 1:

| Operation | When | In | Out |
|-----------|------|----|-----|
| `split` | before resolution | N units of collateral | N tokens of every outcome |
| `merge` | before resolution | N tokens of every outcome | N units of collateral |
| `resolve` | once block `n * 2016` is final | chain headers | signed attestation of the terms, the header evidence, `D(n)` and the outcome that is true |
| `redeem` | after resolution | N winning tokens | N units of collateral minus the fee |

- Losing tokens are worth 0.
- The oracle never takes a side: every outstanding complete set is backed
  1:1 by collateral it holds.
- One keyset per **(collateral pool, term)**, derived deterministically
  (section 1). The collateral pool is part of the key (section 6): a token
  minted against one collateral must not redeem against another.

## 5. Keysets: one active, the rest by id

Follow hashu's pattern for how wallets see keysets:

- **Exactly one active keyset** per (oracle, collateral pool). When epoch
  `n`'s canonical market resolves, its winning keyset becomes the active
  one and every other keyset of that market retires (losers are worth 0).
  The previous active keyset (epoch `n - 1`'s winner) retires at the same
  moment.
- **Always exactly one.** There is always a current difficulty, and the
  canonical market for the current epoch is a partition, so exactly one of
  its keysets is true. The active keyset therefore always names "the
  interval today's difficulty is in". Only canonical one-epoch level
  markets pick the active keyset; any other market's keysets stay
  inactive for life.
- **Open markets trade by keyset id.** Keysets of unresolved markets are
  inactive, so generic wallets hide them. ork clients know their ids from
  the market listing and handle them directly.
- **Swaps stay within one keyset.** The mint accepts a swap only when
  every input and output is in the same keyset. Tokens can change hands
  and be re-split freely, but never turn into another outcome or market.
  This is hashu's rule for future-epoch keysets (`Epochs::swap_future` in
  hashu-mint).
- **The only cross-keyset operations** are the dedicated `split`, `merge`
  and `redeem` endpoints, which check the complete-set and resolution
  rules above.

## 6. Collateral: other mints' tokens, no sats

The oracle takes no sats directly (no Lightning, no on-chain). It accepts
only cashu tokens from mints it chooses, and pays out in tokens from the
same mints.

- **Deposit (`split`).** The user hands over tokens from an accepted mint.
  The oracle swaps them at the source mint immediately, so the user can't
  double-spend them, then signs the complete set.
- **Payout (`merge`, `redeem`).** The oracle swaps its holdings at the
  source mint for fresh tokens and hands those over.
- **Separate pools** per (collateral mint, unit, and for hashu, epoch).
  Pools never mix, and each has its own keysets.
- **Counterparty risk.** The oracle inherits the risk of every mint it
  accepts. If a collateral mint fails, that pool's tokens are unbacked.
  This should be visible to users per market.
- **Crash safety.** Each deposit and payout spans two mints (swap at the
  source, sign or burn at the oracle). Both steps need saga-style
  journaling so a crash between them neither loses collateral nor issues
  unbacked tokens.

## 7. Hashu as collateral

Hashu tokens (unit `TiH`, 2^40 hashes) are **physically settled hashrate
claims, not money**: redeeming one directs that much work to the holder's
pool. Hashu scopes keysets per epoch: a voucher dated to epoch `N` is
delivered while the network mines epoch `N`. Future-epoch keysets are
derived from the seed, stay inactive, and allow same-keyset swaps until
their epoch starts.

**Timing.** Market `n` resolves at block `n * 2016`, the first block of
epoch `n`, so it is backed only by hashu vouchers **dated to epoch `n`**.
A miner hedging epoch 486 buys the 486 market and is paid in epoch-486
hashu. The collateral becomes redeemable at the moment the market
resolves, and is delivered at exactly the difficulty `D(n)` that settled
it. Delivery and resolution line up by block height, not by wall clock.
(Decided 2026-12-11; one-epoch markets make it the only case.)

Consequences:

- Outcome tokens are **conditional forward hashrate**: "N TiH delivered
  during epoch `n`, if `D(n)` lands in this interval".
- Before resolution, the oracle's collateral is future-epoch vouchers. It
  holds them and pays them out with same-keyset swaps at the hashu mint,
  which hashu already allows.
- Hashu sells at most 52 epochs ahead (`MAX_EPOCHS_AHEAD`), which caps how
  far out hashu-backed markets can be listed.
- Unredeemed winners after epoch `n` ends: the collateral becomes expired
  hashu vouchers, which hashu converts 1:1 into a later epoch (or into its
  expired-epoch pool, if configured). The oracle should redeem late
  winners in whatever hashu then gives it.
- **Correlation.** A TiH's expected sat value is about
  `(subsidy + fees) / (D * 2^32)` per hash, so the payout's sat value
  falls as `D(n)` rises. With level markets the interval pins `D(n)`, so
  each winning token's sat value is known to within its interval's width.

## 8. Code changes this implies (held until agreed)

- `difficulty`: replace `Span` and log-change edges with one-epoch level
  markets on `D(n)` and a global level grid; settle by integer target
  comparison.
- New `term` module: the expression language, canonical encoding, hashing,
  evaluation against evidence, and the partition check.
- `buckets`/`Event`: outcomes become terms; keysets derive from
  `H(term)`; units become `T`/`F` instead of `{id}_b{i}`.
- `oracle`: one active keyset per pool, rotated at each canonical
  resolution; reject cross-keyset swaps.
- NOSTR.md: market definitions list terms; keyset events carry the
  readable term.

## 9. Open questions

1. **`T`/`F` and partitions.** Binary pairs (`T`/`F` on each predicate,
   k-way partitions as k binary markets) or partition cells as `T`
   keysets with `F` only for two-way markets (section 3)? With binary
   pairs, "exactly one active keyset" no longer falls out directly: a
   ladder of k thresholds has k winning keysets.
2. **Active keyset at launch.** Before the first canonical market
   resolves, which keyset is active? Options: list and immediately settle
   a market for the current epoch, whose `D(n)` is already known (no
   trading, it just picks the keyset), or run with no active keyset until
   the first resolution, if wallets tolerate that.
3. **What the active keyset is for.** It holds the current epoch's
   winning tokens and is the one generic wallets display. Does it carry
   anything beyond that? Also: generic wallets routinely swap tokens from
   inactive keysets into the active one, which the mint must refuse. Does
   that break any common wallet?
4. **Retiring the previous winner.** When epoch `n` resolves, epoch
   `n - 1`'s winning keyset retires. Inactive keysets still redeem in
   Cashu, so its holders lose nothing, but confirm they can still `redeem`
   through the oracle after it stops being active.
5. **Level grid.** Grid ratio, base level, window width per horizon, and
   whether the grid can ever change (changing it would change every
   future keyset).
6. **Language scope.** Is "comparisons, and/or/not" enough? Change bets
   would need ratios of two observations (`D(n+1) * 100 > D(n) * 105`);
   these are left to secondary markets for now.
7. **Where the term lives for generic wallets.** NUT-02 has no metadata
   field; the term is in the Nostr keyset event only. Is that enough, or
   should the readable term also go in the unit string or a NUT proposal
   later?
8. **Fee unit and timing.** Take the fee in collateral at `redeem` only, or
   also at `split`/`merge`? Per pool or flat?
9. **Sat-mint collateral in parallel.** Run sat-denominated pools (tokens
   from ordinary sat mints) alongside hashu pools from the start, or hashu
   only first?
10. **Collateral mint failure.** What the oracle publishes, and whether it
    freezes `split` for that pool, if an accepted mint goes offline.

Resolved since the 2026-12-11 draft: bucket token unit (now `T`/`F`),
whether the oracle needs an active keyset (yes, exactly one, section 5),
and epoch indexing for hashu backing (market `n` is backed by hashu
keyset `n`).
