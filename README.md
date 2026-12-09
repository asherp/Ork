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
