# ![pumpix](docs/pumpix.svg)

**pumpix** is a Rust engine for testing trading strategies on the pump.fun bonding curve. Run the same strategy on a live Solana feed, replay a recorded session, or compare parameters on historical data.

[Quick start](#quick-start) · [Replay](#replay) · [Backtesting](#backtesting) · [Write a strategy](#write-a-strategy) · [Engine settings](#engine-settings)

> **All trades are simulated.** Even in `live` mode, pumpix only reads market data. It models execution delays, slippage, and fees without submitting transactions to Solana.

## Quick start

The [`crowd` strategy](src/bin/crowd.rs) watches newly created coins. When **30 distinct wallets** have bought a coin, it places a single buy order for **0.1 SOL**. Each wallet counts once.

With the [example settings](configs/crowd.json), the engine submits a sell order when the price falls 30%, rises 50%, or 60 seconds pass after entry, whichever comes first. Execution delays can move the fill price beyond the threshold.

You need Rust and Cargo to run from source. Already have a `.rec` file? Skip to [replay](#replay) or [backtesting](#backtesting). Both work offline without API keys or Telegram.

**1. Set up the live feed**

```bash
cp -n .env.example .env
```

Set all three variables in `.env`.

| Variable | Purpose |
|---|---|
| `SHYFT_XTOKEN` | Access token for the Yellowstone gRPC endpoint in `run.endpoint` |
| `TELEGRAM_BOT_TOKEN` | Bot token for trade notifications |
| `TELEGRAM_CHAT_ID` | Chat where `crowd` sends notifications |

**2. Run the strategy**

```bash
set -a && . ./.env && set +a
cargo run --release --bin crowd -- live configs/crowd.json
```

Each session creates two files with the same timestamp in `storage/crowd/`. Change `run.dir` to choose another directory.

- **`.rec`** contains the input events for replay and backtesting.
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

Configure execution and limits in [`run.engine`](configs/crowd.json). The values below come from the `crowd` example. One SOL equals 1,000,000,000 lamports.

| Setting | Example | Effect |
|---|---:|---|
| `slippage_bps` | 1,500 | Allows a buy to cost up to 15% more at execution |
| `tx_cost_lamports` | 2,005,000 | Sets the cost of each transaction, including failed attempts |
| `delay_slots` | 0 | Delays execution by this many slots |
| `delay_txs` | 150 | Skips transactions from the order when `delay_slots` is zero, otherwise from the start of the target slot |
| `max_lag_ms` | 200 | Rejects buys triggered by events that waited longer than this in the queue |
| `max_buy_lamports` | 200,000,000 | Caps the requested buy amount |
| `max_positions` | 5 | Caps open positions and pending buys combined |
| `daily_loss_lamports` | 1,000,000,000 | Blocks new buys at the daily loss limit until the next UTC day |
| `idle_ms` | 600,000 | Drops an inactive coin after this interval if it has no position or pending buy |
| `sell_attempts` | 5 | Sets the number of failed sales before the engine emits `Abandoned` |

## Roadmap

- Submit transactions through senders and directly to the TPU
- Restore positions after a restart
- Support PumpSwap
