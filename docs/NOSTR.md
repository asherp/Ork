# Running ork entirely over Nostr

Status: draft for review. Nothing here is implemented. This note proposes
how an ork oracle can run with **no HTTP server**: no domain, no TLS
certificate, no open port. The oracle is a process holding a Nostr key that
talks to relays, and everything a user needs (what markets exist, their
keys, the mint operations, and the signed outcomes) travels as Nostr
events.

It builds on [DESIGN.md](DESIGN.md) (markets, keysets, collateral pools)
and is written for a general-purpose oracle: Bitcoin difficulty is the
first example, not the only event type.

## 1. Goals and non-goals

Goals:

- An operator can run an oracle from a laptop or a home server behind NAT.
  Relays are the only public surface.
- A user can discover an oracle, check its track record, read its markets
  and keysets, split, merge, swap and redeem, all through relays.
- Everything public is signed by one identity, so the track record is
  portable across relays and nobody needs to trust a website.
- Mint operations reuse the Cashu NUT JSON bodies unchanged, so the same
  handlers serve any transport (Nostr now, HTTP later if wanted).

Non-goals:

- Making other mints speak Nostr. The oracle is a **client** of its
  collateral mints (DESIGN.md section 5) and reaches them over whatever
  they speak, usually HTTPS. Outbound HTTP is fine; what goes away is the
  oracle's own server.
- A trading venue. As before, claims change hands peer to peer.

## 2. What exists today (December 2026)

Checked on the web and in hashu on 2026-12-11:

| Convention | Status | What ork takes from it |
|---|---|---|
| NIP-01 / NIP-44 v2 / NIP-59 / NIP-17 | merged | signing, encryption, gift wraps, DMs |
| NIP-47 (Nostr Wallet Connect) | merged | request/response pattern: kinds 23194/23195, NIP-44 content `{method, params}` → `{result_type, error, result}`, `p`/`e`/`encryption`/`expiration` tags, an info event (13194) listing capabilities |
| NIP-87 (ecash mint discovery) | merged | kind 38172 mint announcement (`d` = mint pubkey, `u` = how to connect, `nuts`, `n` = network) and 38000 recommendations. hashu already publishes both (`hashu-mint/src/discovery.rs`) |
| NIP-60 / NIP-61 (Nostr wallets, nutzaps) | merged | wallets keep proofs and mint lists on relays; ork's bucket tokens are ordinary proofs, so such wallets can store them |
| NUT-18 payment requests, `nostr` transport (NUT-26 `creqB` encoding) | merged | **the standard way to move Cashu tokens over Nostr**: a request (`creqB…`) names amount, unit, accepted mints, an optional NUT-10 lock and a `nostr` transport (`nprofile` + `["n","17"]`); the payer sends `{id, memo, mint, unit, proofs}` as a NIP-17 DM. No reply is defined. hashu issue #204 plans to accept it. Ork uses it for person-to-person transfer of outcome tokens (section 5.2), not for oracle operations |
| NUT-12 DLEQ proofs, NUT-19 cached responses | merged | users verify relayed collateral signatures; safe retries (5.3, 5.6) |
| NIP-88 (DLC oracle announcement 88 / attestation 89) | **open PR, not merged** (nips #1658, #1681) | shows prior art for oracle events on Nostr; its content is DLC TLV with pre-committed nonces, which ork's attestation is not |
| A NUT for "mint API over Nostr" | **none found** | there is no standard Nostr transport for the mint API; individual projects sketch their own (for example a `nostr://` mint transport spec in MakePrisms/maxplayerai PR 1084, which I could not read: the fetch service was rate-limited) |

So **moving tokens** is standard (NUT-18 over NIP-17), and so is
discovery. Oracle events have only an unmerged proposal, and **blind
signing** (sending blinded messages and getting signatures back, which
swap, and a private split, need) has no Nostr standard: NUT-18 carries
proofs only. Ork uses the standards as is, and adds its own kinds only for
oracle events and the blind-signing calls, which every oracle operation
needs (5.1).

## 3. Identity and keys

Three keys, each with one job, so any of them can rotate without the
others (decided by Asher, 2026-12-11):

| Key | Signs | Lifetime |
|---|---|---|
| **Identity key** (the oracle's npub) | every Nostr event: profile, announcement, markets, keysets, attestation events, responses | long-lived; rotates only on compromise |
| **Attestation key** (`OracleMint::oracle_pubkey`) | the inner BIP-340 signature on each `Attestation` | rotates on a schedule or on compromise |
| **Keyset seed** | Cashu blind signatures | per DESIGN.md; never on Nostr |

The npub is what users follow and what the track record hangs on.
Attestation keys come and go under it.

### 3.1 Binding attestation keys (`K_KEYBIND`, regular 1xxx)

The identity key publishes one **regular** (never replaced) event per
attestation key:

```json
{
  "attestation_pubkey": "<x-only hex>",
  "valid_from": 1765497600,
  "pop": "<signature by the attestation key over 'ork/keybind/v1|identity=<npub hex>|attestation=<hex>|valid_from=<unix>'>"
}
```

- `pop` (proof of possession) stops an identity from claiming someone
  else's attestation key, and stops a stolen attestation key from being
  claimed by a second identity without the first noticing.
- Every market event names the attestation key that will resolve it
  (`attestor` field and `p`-style tag). Rotation never touches an open
  market: a market keeps its named key until it resolves, and new markets
  name the new key. Clients accept an attestation only if its inner key is
  the market's `attestor` and that key is bound to the oracle's identity.
- Track record = all attestation events authored by the identity, each
  with an inner signature from a bound key. It stays continuous across
  attestation-key rotations because the author never changes.

### 3.2 Retiring and revoking an attestation key (`K_KEYREVOKE`, regular)

Signed by the identity key: `{attestation_pubkey, reason: "retired" |
"compromised", effective_at}`.

- **Retired**: no new markets name it; it still resolves the open markets
  that already do.
- **Compromised**: attestations under that key published after
  `effective_at` are invalid. Open markets naming it need a decision (open
  question 7): re-name them to a new key by a published, identity-signed
  amendment, or refund them by complete-set merge.
- Self-declared times (`attested_at`, Nostr `created_at`) can be
  backdated by a thief. To pin when an attestation really existed, the
  oracle can timestamp each one with OpenTimestamps (NIP-03, kind 1040).
  A client then trusts an attestation from a compromised key only if it
  was timestamped before `effective_at`.

### 3.3 Rotating the identity key (`K_IDROTATE`, regular)

Nostr has no merged key-migration NIP, so ork defines its own, using the
two keys to vouch for each other:

- **Planned**: the old identity signs `{successor: <new npub>}` and the new
  identity signs `{predecessor: <old npub>}`. Clients follow the chain and
  merge the two track records.
- **Identity key stolen**: the current attestation key co-signs the
  successor (`{successor, signed_by_attestation_key}`), so an oracle can
  recover as long as one of the two keys is safe. A thief holding only the
  identity key can't produce that co-signature.
- **Attestation key stolen**: handled by 3.2 with the identity key.
- If both claim conflicting successors, clients show the conflict and
  trust neither until the operator resolves it out of band. Losing both
  keys at once is unrecoverable by design.

NIP-26 delegation is not used: it is marked unrecommended and relays
don't enforce it.

### 3.4 Other identity events

- Kind 0 profile (with NIP-24 `bot: true`) so ordinary clients show the
  oracle by name, and an `ork` field listing the current attestation key.
- Kind 10002 (NIP-65) lists the relays the oracle reads and writes. Clients
  send requests to those relays.

## 4. Public events

All public data is signed, plain JSON in `content`, with tags for relay
filtering. Kind numbers below are **placeholders** (marked `K_*`) until we
agree on them; see section 9.

### 4.1 Oracle announcement (NIP-87, kind 38172)

Reuse NIP-87 so existing mint finders list the oracle:

- `d` = the oracle's NUT-06 pubkey.
- `u` = `nostr:<nprofile>` (identity key + relays) instead of an `https://`
  URL. This is the one non-standard bit: NIP-87 expects a URL. Clients that
  don't understand it simply can't connect, which is correct.
- `nuts` = supported NUTs, `n` = network, `t` = `ork`.
- `content` = NUT-06 mint info JSON, plus an `ork` object: protocol
  version, accepted collateral mints, fee schedule, event types offered.

The oracle also publishes a kind 38000 recommendation for each **accepted
collateral mint**. That makes its collateral list public and machine
readable with an existing NIP.

### 4.2 Market (event) definition (`K_MARKET`, addressable 3xxxx)

One addressable event per market. A market is one `Event` from the core
crate (PR 7's `trait Event`), so `d` = `Event::id()` (for difficulty,
`e486-488`).

```json
{
  "version": 1,
  "event_type": "btc-difficulty",
  "id": "e486-488",
  "attestor": "<x-only hex of the attestation key that will resolve it>",
  "terms": "<Event::terms(): the canonical single-line string the attestation signs>",
  "outcomes": ["< -5%", "-5%..-1%", "-1%..+1%", "+1%..+5%", ">= +5%"],
  "resolves_at": { "block_height": 983808 },
  "pools": [
    { "pool": "<collateral mint url or nprofile>|TiH|486",
      "keysets": ["00ab…", "00cd…", "…one per outcome…"] }
  ]
}
```

- Every field maps to the core trait: `outcomes[i]` = `describe(i)`, its
  length = `outcomes()`, and `terms` is exactly `terms()`. Clients recompute
  nothing type-specific to check that an attestation matches the market:
  they compare `terms` strings. Event-type logic (difficulty's span and
  edges, a categorical event's declared answer) lives inside `terms` and
  the evidence, not in the Nostr schema.
- `resolves_at` is a display hint (block height or Unix time) for clients
  and is not signed into `terms`. The core has no such field; it can stay
  Nostr-only unless we want it in the trait.
- `pools` maps each collateral pool to its keysets, one per outcome
  (DESIGN.md sections 3 and 5).
- Tags: `t` = event type, `k` = `K_KEYSET` with one `a` tag per keyset
  event, `expiration` not set (the definition stays after resolution so
  attestations can point at it).
- Being addressable, the operator *could* edit a market after users bought
  claims. Clients must pin the event id they bought against, and the
  attestation (4.4) commits to that id, so an edit is visible.

### 4.3 Keysets (`K_KEYSET`, addressable 3xxxx)

One addressable event per keyset, `d` = keyset id, `content` = the NUT-01
`keys` object (`{"id", "unit", "keys": {amount: pubkey}}`), plus
`active`/`final_expiry` per NUT-02.

- Keysets are derived from the seed, so future markets' keys can be
  published long before they open (useful for hashu-backed markets listed
  up to 52 epochs ahead).
- A keyset with 64 amounts is about 5 KB of JSON; separate events keep each
  well under relay size limits even for markets with many outcomes.
- A client checks that the keyset id it computes from the keys (NUT-02
  derivation) matches `d`. The oracle can't later swap keys under an id.
- Retirement at resolution is a republish with `active: false`.

### 4.4 Attestation (`K_ATTESTATION`, **regular** 1xxx)

The resolution of a market. **Regular, not replaceable**: relays keep
every one, so the oracle cannot quietly rewrite history.

- `content` = the core `Attestation<E>` JSON (event, evidence, outcome,
  attested_at, oracle_pubkey, signature), unchanged: it still carries its
  own BIP-340 signature over the `ork/attestation/v3` canonical message
  (`event=<id>|terms=<terms>|outcomes=<n>|evidence=…|outcome=<i>|…`),
  so it verifies without Nostr (copy it into an email and it still checks).
  The Nostr event is signed by the identity key; the inner signature is
  by the market's `attestor` key (section 3.1).
- Tags: `a` = the market's address, `e` = the exact market event id the
  attestation is for, `t` = event type, `outcome` = winning index,
  `block` (for difficulty) = the resolving height.
- **Equivocation is provable.** Two attestations by the same oracle for the
  same market with different outcomes are a public, signed fraud proof.
  Clients should query several relays and alert on a conflict.
- Track record = `{"kinds":[K_ATTESTATION], "authors":[identity]}`. Anyone
  can re-run `settle(evidence)` and check the outcome; for difficulty the
  evidence is two block heights and their `nBits`, checkable against any
  node.
- Evidence itself can arrive over Nostr too (for example a categorical
  event resolved by a signed report from a named source): the oracle feeds
  it to the core's `resolve_with(id, evidence)`, so no HTTP data source is
  needed either.

### 4.5 Optional: reserves (`K_RESERVES`, replaceable 1xxxx)

Per pool: outstanding complete sets, collateral held at the source mint,
redeemed and unredeemed winners. Not a proof (the oracle could lie about
holdings) but cheap to publish and a hook for a real proof of reserves
later.

### 4.6 Optional: DLC compatibility (NIP-88)

If NIP-88 lands, an oracle could also publish DLC-style announcements
(with pre-committed nonces) so the same outcomes settle DLCs. That needs a
different signing scheme (adaptor-friendly, nonce committed in advance),
so it's an add-on, not a replacement for 4.4.

## 5. Mint operations over Nostr

### 5.1 Rule: deposits are never linkable to payouts

Decided by Asher, 2026-12-12. **Every token the oracle issues or pays out
is blind-signed over outputs the user made.** The oracle never generates a
user's secrets, never sees them before they are spent, and never sends a
user a finished token it made itself. Concretely:

- **Outcome tokens** (split, swap) are blind signatures on the user's
  blinded messages, as in any Cashu mint.
- **Collateral payouts** (merge, redeem) are blind signatures *from the
  collateral mint* on the user's blinded messages, relayed by the oracle
  (5.3). The oracle only sees blinded messages and blind signatures, so
  it can't recognise the collateral when it is later spent.
- **No oracle-made payouts.** No P2PK-locked tokens minted by the oracle
  for the user, no nutzaps from the oracle: both would let it recognise
  the tokens later.
- **Transport doesn't link either.** Each request comes from a fresh Nostr
  key (5.5), never the user's npub. A deposit and a payout from the same
  person look like two unrelated keys.

What remains is amount and timing correlation (deposit 1337, redeem 1337
an hour later). Wallets should split deposits and redemptions into
standard denominations and spread them over time; the oracle can't fix
that alone.

### 5.2 Where NUT-18 still fits

NUT-18 (with the `nostr` transport, NIP-17 DMs) is the standard for
**moving finished tokens between people**, and ork uses it as is for
that: one user sends outcome tokens to another by paying their NUT-18
request. The receiver then swaps them at the oracle (5.3, `v1/swap`) so
the sender can't spend them again.

NUT-18 can't carry the oracle's own operations, because it carries
proofs only and every oracle operation needs the user's blinded outputs
in the same atomic request. An earlier draft paid the oracle by NUT-18 and
had the oracle send back tokens it made; that is ruled out by 5.1.

### 5.3 Oracle operations: NIP-47-style encrypted request/response

Every operation is one request and one response, both **ephemeral**
events (kinds 2xxxx, not stored by relays), content encrypted with
NIP-44 v2.

Request (`K_REQ`, by the client):

```
tags:    ["p", <oracle pubkey>], ["encryption", "nip44_v2"], ["expiration", <now + 60>]
content: nip44({ "method": "v1/swap", "params": <NUT-03 SwapRequest JSON> })
```

Response (`K_RESP`, by the oracle):

```
tags:    ["p", <client pubkey>], ["e", <request id>]
content: nip44({ "result_type": "v1/swap", "result": <NUT JSON> | null,
                 "error": { "code": <NUT error code>, "detail": "…" } | null })
```

`method` names mirror the NUT HTTP paths, so the mapping to existing
handlers is mechanical:

| method | body | notes |
|---|---|---|
| `v1/info` | — | also published (4.1), kept for clients that want it fresh |
| `v1/keys`, `v1/keys/{id}`, `v1/keysets` | — | also published (4.3) |
| `v1/swap` | NUT-03 | same-keyset only (DESIGN.md section 4) |
| `v1/checkstate` | NUT-07 | |
| `v1/restore` | NUT-09 | |
| `ork/v1/split` | collateral proofs + blinded outputs per outcome keyset | the oracle swaps the collateral at its source mint, then signs the outputs |
| `ork/v1/payout_quote` | pool, amount | the collateral mint's current keyset and input fee. The fee comes out of the user's payout: outputs total N (minus the oracle's fee on redeem) minus the collateral mint's fee |
| `ork/v1/merge` | one input set per outcome + blinded outputs for the **collateral mint's** keyset | relayed payout (below) |
| `ork/v1/redeem` | winning proofs + blinded outputs for the collateral mint's keyset | relayed payout, minus the fee |

**Relayed payouts.** For merge and redeem the oracle spends its pool
proofs at the collateral mint in a NUT-03 swap whose *outputs are the
user's blinded messages*, and returns the collateral mint's blind
signatures (with NUT-12 DLEQ proofs, so the user can check them against
the collateral mint's keys without trusting the oracle). The user
unblinds them into collateral tokens whose secrets the oracle never saw.
Order of operations, for crash safety: burn the user's outcome tokens and
journal the payout first; then swap at the collateral mint; the swap is
retried with the same outputs until it succeeds (the collateral mint's
NUT-19 cache, or NUT-09 restore, recovers signatures after a crash).

No mint/melt quotes (NUT-04/05): the oracle takes no Lightning
(DESIGN.md section 5).

### 5.4 Why ephemeral events and not DMs or a DVM

- **Ephemeral beats gift-wrapped DMs (NIP-17) for RPC.** Gift wraps are
  stored by relays and back-dated up to two days, so they need dedup and
  carry bearer data in long-lived storage. Ephemeral events vanish once
  delivered, which suits a blind-signature exchange. DMs stay right for
  person-to-person token transfer (5.2).
- **NIP-47's shape is already familiar** to wallet developers and has a
  stable error envelope. We reuse the shape with our own kinds, since NWC
  kinds mean "Lightning wallet" to existing apps.
- **NIP-90 (DVMs)** is built around paid jobs and public results; a poor
  fit for private, synchronous mint calls.

### 5.5 Privacy

- Clients **must** use a fresh key per request, never their npub (5.1).
  Relays and the oracle then see "someone asked the oracle something",
  not who. This matches Cashu's model of anonymous HTTP clients.
- Content is NIP-44 encrypted to the oracle's key; only kind, size, `p` and
  timing leak. Clients can pad requests (NIP-44 already pads to buckets).
- The response is encrypted to the request's key, so only the requester
  can read the blind signatures. They are useless to anyone without the
  blinding factors anyway.

### 5.6 Reliability and replay

Ephemeral events are fire-and-forget: if the oracle is offline the request
is lost, and a relay could deliver a request twice. Both are handled by
making operations **idempotent**, which Cashu already is:

- Swap/split/merge/redeem with the same inputs and outputs: the oracle
  caches the response by request hash (as NUT-19 does for HTTP) and replays
  it. A second execution would fail anyway (inputs spent), so the cache
  just turns that failure into the original success.
- Client: send to all the oracle's relays, wait for the first matching
  `e`-tagged response, retry the identical request after a timeout. Never
  re-blind on retry, or the cache misses.
- Requests carry `expiration` (NIP-40); the oracle ignores expired ones.

### 5.7 Abuse limits

Anyone can publish to the oracle's key, and per-pubkey limits are useless
against fresh keys. So:

- Hard size cap per request (relays already cap events, typically 64 to
  128 KB).
- Cap outputs per request, and charge the normal input fees (NUT-02).
- Optional NIP-13 proof of work on requests, raised under load and
  advertised in the announcement.
- Cheap reads (`info`, `keys`) are answered from the published events;
  clients should read those instead of asking.

## 6. Collateral from other mints

Unchanged from DESIGN.md section 5, but now without a server:

- The oracle reaches its collateral mints as a CDK wallet client, over
  HTTPS (or Tor). That is outbound only.
- The accepted list is public (38000 recommendations, 4.1) and each market
  names its pool (4.2), so users see the counterparty risk before buying.
- Payouts (merge, redeem) are the collateral mint's blind signatures on
  the user's own outputs, relayed by the oracle (5.3). The user ends up with
  ordinary collateral-mint tokens the oracle can't recognise; a NIP-60
  wallet stores them directly.
- If a collateral mint itself offers a Nostr transport some day, the oracle
  can use it; nothing in ork depends on that.

## 7. Wallet side

- Split, merge and redeem need a market-aware wallet, since the user must
  make blinded outputs for the outcome keysets or the collateral mint.
  Generic NUT-18 wallets can still receive and send outcome tokens (5.2).
- CDK's wallet talks to mints through its `MintConnector` trait (HTTP by
  default). An ork `NostrConnector` implementing that trait for the NUT
  methods gives any CDK wallet swap/checkstate/restore against the oracle
  over Nostr, without forking CDK. The `ork/v1/*` methods are extra calls
  on top.
- The connection string is the `nostr:nprofile…` from the announcement.
- Bucket tokens are normal proofs, so NIP-60 wallets store and send them;
  they just won't value them (inactive keysets, DESIGN.md section 4).

## 8. Implementation plan (after review)

1. Add a `nostr` cargo feature with `nostr` / `nostr-sdk` 0.44 (the
   versions hashu uses; no protoc). Core types stay transport-free.
2. `ork::nostr::events`: build and verify announcement, market, keyset and
   attestation events (pure functions, unit tested; no network).
3. Relayed payouts in the core: swap at the collateral mint with the
   user's outputs, journaled (5.3). Needs a CDK wallet client for the
   collateral mint (outbound HTTPS).
4. `ork::nostr::server`: subscribe to `K_REQ` addressed to the oracle,
   decrypt, dispatch to `OracleMint<E>` (keyed by event id), cache by request hash, publish
   `K_RESP`. Plus a publisher that keeps 4.1 to 4.3 current and posts 4.4
   on resolution.
5. `ork::nostr::client` (`NostrConnector`) and an integration test against
   a local in-process relay (`nostr-relay-builder`), covering split → swap →
   resolve → redeem with no HTTP anywhere.
6. A small `ork` binary: `ork run` (oracle), `ork markets`, `ork split`,
   `ork redeem`.

Each step is its own PR. Steps 2 and 5 depend on the core/example split
landing first, so they use the generic market types.

## 9. Open questions

1. ~~**One key for Nostr and attestations?**~~ Decided (Asher,
   2026-12-11): separate keys so either can rotate (section 3).
2. **Kind numbers.** Pick unused numbers now and propose a NIP later, or
   align with NIP-88 (88/89) even though it's unmerged and DLC-shaped?
   Proposal: our own numbers, chosen to avoid NIP-88's.
3. ~~**Ephemeral RPC vs NIP-17 DMs; oracle-made payouts?**~~ Decided
   (Asher, 2026-12-11/12): reuse NUT-18 for person-to-person token
   transfer, and deposits must never be linkable to payouts, so every
   oracle operation is blind-signed over user outputs, via the encrypted
   request/response (5.1, 5.3).
4. **Keep an optional HTTP transport?** The dispatcher makes it cheap.
   Proposed: Nostr only for now; HTTP later if a wallet needs it.
5. **NIP-87 `u` as `nostr:nprofile`.** Fine for ork clients, ignored by
   others. Or skip NIP-87 until it allows non-URL transports?
6. **Upstream.** Worth proposing the request/response transport as a NUT
   ("mint API over Nostr") once it works here? It isn't ork-specific.
7. **Compromised attestation key with open markets.** Re-name them to a
   new key by an identity-signed amendment (fast, but the identity alone
   can then change who resolves), or refund them by merge (slow, but no
   key can be swapped after users bought in)? Proposed: amendment, with a
   waiting period before it takes effect so holders can merge out first.
8. ~~**Collateral mint fees on relayed payouts.**~~ Decided (Asher,
   2026-12-12): the collateral mint's input fee on the payout swap comes
   out of the user's payout, quoted by `payout_quote` (5.3).
