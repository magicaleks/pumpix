# ![pumpix](docs/pumpix.svg)

**pumpix** is a Rust engine for trading strategies on the pump.fun bonding curve. Run the same strategy on paper against a live Solana feed, trade with real SOL, replay a recorded session, or compare parameters on historical data.

[Quick start](#quick-start) · [Replay](#replay) · [Backtesting](#backtesting) · [Write a strategy](#write-a-strategy) · [Engine settings](#engine-settings)

> **`live` trades on paper, `trade` spends real SOL.** `live` only reads market data and models execution delays, slippage, and fees. `trade` signs transactions with your wallet and sends them to Solana. Read [Real trading](#real-trading) before you use it.

## Quick start

The [`crowd` strategy](src/bin/crowd.rs) watches newly created coins. When **30 distinct wallets** have bought a coin, it places a single buy order for **0.1 SOL**. Each wallet counts once.

With the [example settings](configs/crowd.json), the engine submits a sell order when the price falls 30%, rises 50%, or 60 seconds pass after entry, whichever comes first. Execution delays can move the fill price beyond the threshold.

You need Rust and Cargo on Linux or macOS to run from source. Already have a `.rec` file? Skip to [replay](#replay) or [backtesting](#backtesting). Both work offline without API keys or Telegram.

**1. Set up the live feed**

```bash
cp -n .env.example .env
```

Set these three variables in `.env`. Leave the other two empty until you [trade for real](#real-trading).

| Variable | Purpose |
|---|---|
| `SHYFT_XTOKEN` | Access token for the Yellowstone gRPC endpoint in `run.endpoint` |
| `TELEGRAM_BOT_TOKEN` | Bot token for trade notifications |
| `TELEGRAM_CHAT_ID` | Chat where `crowd` sends notifications |

**2. Run the strategy on paper**

```bash
set -a && . ./.env && set +a
cargo run --release --bin crowd -- live configs/crowd.json
```

Each session creates two files with the same timestamp in `storage/crowd/`. Change `run.dir` to choose another directory.

- **`.rec`** contains the engine's input for replay and backtesting.
- **`.jsonl`** logs position openings, closures, abandoned positions, and rejected buys.

## Replay

Replace `1768435200000` with your recording’s filename without the extension. With the same code and settings, the output of `replay` should match the original log byte for byte.

```bash
set -o pipefail
run=storage/crowd/1768435200000
cargo run --release --bin crowd -- replay configs/crowd.json "$run.rec" | diff -u "$run.jsonl" -
```

If the files match, `diff` prints nothing. If they differ, check how the strategy handles [time and event ordering](docs/strategies.md#replay).

## Backtesting

The [parameter grid](configs/crowd.grid.json) covers **12 combinations** for `crowd` — 3 buyer thresholds × 2 stop losses × 2 take-profit targets. Pass non-overlapping recordings in chronological order. Replace `2026-01-15` with a date inside your recorded period.

```bash
cargo run --release --bin crowd -- backtest \
  configs/crowd.json configs/crowd.grid.json 2026-01-15 storage/crowd/*.rec
```

| Report field | How to read it |
|---|---|
| `Training` | For trades opened before January 15 UTC, the engine ranks combinations by PnL excluding the largest winning trade. |
| `Holdout` | For trades opened from January 15 UTC onward, the report shows only the winning combination. |
| `halted` | Number of days the daily loss limit cut short. A nonzero count makes comparisons unreliable because trading periods differ. |

To test on external data, use an [adapter](docs/adapters.md) to convert it to `.rec`. See [`pfn-pack`](adapters/pfn-pack/README.md) for a working example.

## Write a strategy

Copy [`src/bin/crowd.rs`](src/bin/crowd.rs) and [`configs/crowd.json`](configs/crowd.json) under a new name. In `Strategy::on_event`, inspect the event and current market state, then append orders to `orders`. Here’s how `crowd` specifies the buy amount and exit rules.

```rust
orders.push(Order::Buy {
    mint: trade.mint,
    lamports: self.params.lamports,
    exit: self.params.exit,
});
```

The engine checks limits, tracks positions, and executes exits. The [strategy guide](docs/strategies.md) covers event ordering, the `Book` API, and rejection reasons.

## Engine settings

Configure execution and limits in [`run.engine`](configs/crowd.json). Settings marked “Paper only” shape the simulation and have no effect in `trade`. The values below come from the `crowd` example. One SOL equals 1,000,000,000 lamports.

| Setting | Example | Effect |
|---|---:|---|
| `slippage_bps` | 1,500 | Allows a buy to cost up to 15% more at execution |
| `tx_cost_lamports` | 205,000 | Paper only. Sets the cost of each transaction, including failed attempts. To match `trade`, use `fee_lamports` plus the 5,000 lamport signature fee |
| `delay_slots` | 0 | Paper only. Delays execution by this many slots |
| `delay_txs` | 150 | Paper only. Skips transactions from the order when `delay_slots` is zero, otherwise from the start of the target slot |
| `max_lag_ms` | 200 | Rejects buys triggered by events that waited longer than this in the queue |
| `max_buy_lamports` | 200,000,000 | Caps the requested buy amount |
| `max_positions` | 5 | Caps open positions and pending buys combined |
| `daily_loss_lamports` | 1,000,000,000 | Blocks new buys at the daily loss limit until the next UTC day |
| `idle_ms` | 600,000 | Drops an inactive coin after this interval if it has no position or pending buy. After a feed interruption, a position in a coin that stays inactive this long is abandoned on paper and sold in `trade` |
| `sell_attempts` | 5 | Sets the number of failed sales before the engine emits `Abandoned`. In `trade`, only transactions that failed on-chain count, and reaching the limit also ends the session |

## Real trading

`trade` runs the same strategy and limits as `live` but sends its orders to Solana, directly to the validators that lead the coming slots. It needs outbound UDP.

Costs take a share of every trade. The curve charges 1.25% on each side, and a priority fee of 0.0002 SOL adds another 0.2% per side to a 0.1 SOL trade. Failed transactions pay the priority fee too. Buys are capped by `slippage_bps`, but **sales accept any price**, so a position can close far below its stop. Start with amounts you can afford to lose.

**1. Prepare a dedicated wallet**

Use a wallet for this program alone. At every start, `trade` sells the tokens on it that a pump.fun curve still buys for SOL, whoever bought them, and closes its empty token accounts. Mayhem and cashback coins stay, as do amounts worth less than the fee.

Add two variables to `.env` and keep the file private.

| Variable | Purpose |
|---|---|
| `WALLET_KEY` | Secret key of the wallet, 64 bytes in base58, as wallets export it |
| `RPC_URL` | Solana RPC node, `https://` only |

**2. Set the priority fees**

`trade` requires the [`run.trade`](configs/crowd.json) section. The other commands ignore its values.

| Setting | Example | Effect |
|---|---:|---|
| `fee_lamports` | 200,000 | Sets the priority fee of each buy and of the first attempt to sell |
| `max_fee_lamports` | 1,600,000 | Caps the priority fee of a sale, which doubles each time a sale is not seen in a block and is sent again |

The limits in [`run.engine`](#engine-settings) apply as they do on paper. At startup, the wallet must cover what is left of `daily_loss_lamports` for the day plus `max_positions` buys of `max_buy_lamports` with slippage, the highest priority fee, and the deposit for a token account. The example settings need about 2.17 SOL.

`daily_loss_lamports` counts realized results, so open positions can push the loss past it. The count survives restarts because `trade` reads it from the logs of earlier real sessions in `run.dir`. Keep those files and the directory for at least the current UTC day.

**3. Check the transactions without sending them**

This test simulates a 0.01 SOL buy and its sale on your RPC node. The wallet needs SOL for the purchase. Set `MINT` to a coin still on its curve that the wallet does not hold.

```bash
set -a && . ./.env && set +a
MINT=<mint> cargo test --test mainnet -- --ignored --nocapture
```

**4. Start trading**

```bash
cargo run --release --bin crowd -- trade configs/crowd.json
```

Before the first trade, the program sells leftover tokens, waits about a minute until transactions of an earlier session can no longer land, and checks the balance. It exits with an error if a leftover cannot be sold or the balance is too low.

Run one process per wallet. A lock in `run.dir` stops a second one with the same directory, but nothing detects a process that uses the same wallet with another directory. The two would sell each other's tokens.

### Stopping and restarting

Once trading has started, Ctrl-C or SIGTERM makes the program refuse new buys, sell every position, and exit when all transactions are final. This usually takes seconds, but a lost transaction can stretch it to minutes, and without an answer from the RPC node it does not end. Further signals change nothing. In `live`, a signal ends the program at once.

The program also refuses new buys, sells everything, and exits with an error in these cases.

- A sale fails `sell_attempts` times, or a buy fails for an unexpected reason.
- An order has no outcome in two minutes.
- The feed sends something the program cannot decode. A lost connection is not such a case, the program reconnects.

If it cannot write its files or read its own trade, it exits at once and leaves its positions on the wallet. A crash or SIGKILL leaves them there too.

**Nobody watches the positions while the program is down.** Run it under a supervisor that restarts it. The next start sells what is left and goes on trading. It does not resume the old positions, and the daily loss counts those opened that day as lost in full. Allow several minutes for a stop before the supervisor kills the process. With systemd, set `Restart=on-failure` and `TimeoutStopSec=300`.

### Completed curves

pumpix does not trade on PumpSwap. When a curve completes while you hold the coin, the engine emits `Abandoned`, the tokens stay on the wallet, and the log counts them as lost. Sell them yourself. The engine refuses a buy that could complete the curve within its price limit.

## Roadmap

- Submit transactions through senders
- Restore positions after a restart
- Support PumpSwap
