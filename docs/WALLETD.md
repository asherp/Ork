# orkd: the Ork background wallet

An Ork oracle has to stay online. It answers requests over Nostr and posts
attestations when events resolve, so it can't live in a phone wallet that
the OS puts to sleep. `orkd` is a Cashu wallet that runs as a background
service on a desktop, server or Raspberry Pi. The oracle will later run
inside it as a service. Android can come after that by wrapping the same
Rust core.

Build it with the `walletd` feature (Unix only, no `protoc`):

```sh
cargo install ork --features walletd --bin orkd   # or: cargo build --release --features walletd
```

## What it does

- **Multi-mint wallet.** A CDK `WalletRepository` over one SQLite file, with
  one wallet per (mint, unit). Mints are reached over HTTP (`https://…`) or
  over Nostr (`nostr://nprofile1…`, through `NostrConnector`), so a
  Nostr-only ork oracle works with no HTTP. Receiving a token adds its mint
  and unit on the fly, outcome units included.
- **Owns its seed.** A 12-word BIP-39 mnemonic in `seed.mnemonic` (mode
  0600) is created on first start. Back it up. To restore, put your
  mnemonic in that file before the first start.
- **Local control socket.** `orkd.sock` (mode 0600, directory 0700) takes
  one JSON request per line and gives one JSON answer per line. Nothing
  listens on the network.
- **Upkeep.** Every `--poll` seconds (default 60) it checks proofs left
  pending with their mints and reclaims any that turned out unspent, for
  example a sent token nobody claimed or a swap interrupted by a crash.
- **Services.** Anything implementing `ork::walletd::Service` runs
  alongside the wallet with a `WalletHandle` and a shutdown signal, and
  answers control calls named `<service>/<method>`. The oracle is meant
  to be the first one.

Data lives in `$ORKD_DIR`, else `~/.orkd`, or wherever `--dir` points.

## Commands

```sh
orkd run [--relay wss://…]... [--poll SECS]   # the daemon, in the foreground
orkd info
orkd mints                                    # wallets and balances
orkd balance                                  # totals per unit
orkd add-mint nostr://nprofile1… [UNIT]       # or https://mint.example
orkd receive cashuB…
orkd send MINT_URL UNIT AMOUNT [MEMO]         # prints the token
orkd check                                    # reclaim pending proofs now
orkd stop
orkd call METHOD '{"json":"params"}'          # any control call
```

## Control protocol

Write `{"method": "...", "params": {...}}` and a newline to the socket. The
answer is `{"result": ...}` or `{"error": {"message": "..."}}`. For example:

```sh
echo '{"method":"balance"}' | socat - UNIX-CONNECT:$HOME/.orkd/orkd.sock
```

| method | params | result |
|---|---|---|
| `info` | | version, data dir, services, wallet count |
| `mints` | | `[{mint_url, unit, balance}]` |
| `add_mint` | `mint_url`, `unit?` | the wallets added (all units the mint lists if no unit) |
| `balance` | | `{spendable, pending, reserved}` per unit |
| `receive` | `token` | `{amount, mint_url, unit}` |
| `send` | `mint_url`, `unit`, `amount`, `memo?` | `{token, fee}` |
| `check` | | `{reclaimed}` |
| `stop` | | `{stopping: true}` |
| `<service>/<method>` | anything | whatever the service answers |

## Running it as a service

systemd (user unit, `~/.config/systemd/user/orkd.service`):

```ini
[Unit]
Description=Ork background wallet
After=network-online.target

[Service]
ExecStart=%h/.cargo/bin/orkd run
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now orkd
loginctl enable-linger $USER   # keep it running when you're logged out
```

On macOS, a launchd agent with `ProgramArguments` = `orkd run` and
`KeepAlive` = true does the same.

## Not yet

- The oracle as a service (next step).
- Minting and melting over Lightning. The CDK wallet supports it, but the
  control calls don't expose it yet, and ork oracles take no Lightning.
- Seed restore from the mints (NUT-09/13) as a control call.
- Android: wrap the same core with UniFFI in a foreground service.
