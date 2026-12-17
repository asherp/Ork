//! `orkd`: the Ork background wallet. See docs/WALLETD.md.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use ork::walletd::{client_call, methods, Config, Daemon};
use serde_json::{json, Value};

const USAGE: &str = "\
orkd: Ork background Cashu wallet

usage: orkd [--dir DIR] <command> [args]

  run [--relay URL]... [--poll SECS]   start the daemon (foreground)
  info                                 daemon status
  mints                                wallets and their balances
  balance                              totals per unit
  add-mint URL [UNIT]                  add a mint (https://… or nostr://nprofile1…)
  receive TOKEN                        receive a cashu token
  send MINT_URL UNIT AMOUNT [MEMO]     make a token
  check                                reclaim proofs left pending
  stop                                 stop the daemon
  call METHOD [JSON]                   any control call

DIR defaults to $ORKD_DIR, else ~/.orkd. RUST_LOG sets logging (default info).";

fn default_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ORKD_DIR") {
        return d.into();
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".orkd")
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("orkd: {msg}");
    ExitCode::FAILURE
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut dir = default_dir();
    if args.first().map(String::as_str) == Some("--dir") {
        if args.len() < 2 {
            return fail("--dir needs a path");
        }
        dir = args[1].clone().into();
        args.drain(..2);
    }
    let Some(cmd) = args.first().cloned() else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    let rest = &args[1..];
    let config = Config::new(dir);

    let (method, params) = match (cmd.as_str(), rest) {
        ("run", opts) => return run(config, opts).await,
        ("-h" | "--help" | "help", _) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ("info", []) => (methods::INFO.to_string(), json!({})),
        ("mints", []) => (methods::MINTS.to_string(), json!({})),
        ("balance", []) => (methods::BALANCE.to_string(), json!({})),
        ("check", []) => (methods::CHECK.to_string(), json!({})),
        ("stop", []) => (methods::STOP.to_string(), json!({})),
        ("add-mint", [url]) => (methods::ADD_MINT.to_string(), json!({ "mint_url": url })),
        ("add-mint", [url, unit]) => (
            methods::ADD_MINT.to_string(),
            json!({ "mint_url": url, "unit": unit }),
        ),
        ("receive", [token]) => (methods::RECEIVE.to_string(), json!({ "token": token })),
        ("send", [url, unit, amount, memo @ ..]) if memo.len() <= 1 => {
            let Ok(amount) = amount.parse::<u64>() else {
                return fail("AMOUNT must be a whole number");
            };
            (
                methods::SEND.to_string(),
                json!({ "mint_url": url, "unit": unit, "amount": amount, "memo": memo.first() }),
            )
        }
        ("call", [m]) => (m.clone(), json!({})),
        ("call", [m, p]) => match serde_json::from_str::<Value>(p) {
            Ok(v) => (m.clone(), v),
            Err(e) => return fail(format!("JSON: {e}")),
        },
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match client_call(&config.socket_path(), &method, params).await {
        Ok(v) => {
            // `send` prints the bare token so it can be piped.
            match v.get("token").and_then(Value::as_str) {
                Some(t) if method == methods::SEND => println!("{t}"),
                _ => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

async fn run(mut config: Config, opts: &[String]) -> ExitCode {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .try_init();
    let mut it = opts.iter();
    while let Some(o) = it.next() {
        match (o.as_str(), it.next()) {
            ("--relay", Some(r)) => match r.parse() {
                Ok(u) => config.extra_relays.push(u),
                Err(e) => return fail(format!("--relay {r}: {e}")),
            },
            ("--poll", Some(s)) => match s.parse::<u64>() {
                Ok(n) if n > 0 => config.poll_interval = Duration::from_secs(n),
                _ => return fail("--poll needs a positive number of seconds"),
            },
            _ => return fail(format!("unknown option {o}\n\n{USAGE}")),
        }
    }
    let daemon = match Daemon::open(config).await {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let stop = daemon.shutdown_handle();
    tokio::spawn(async move {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => return,
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        let _ = stop.send(true);
    });
    match daemon.run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}
