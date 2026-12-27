# Writing a strategy

A strategy implements `Strategy` from `src/engine/strategy.rs`. It receives one event at a time and responds with orders. For a complete example, see `src/bin/crowd.rs`, which buys a coin once enough distinct wallets have bought it.

Read the [strategy rules](../CLAUDE.md#strategy-rules) before implementing `on_event`.

## Event processing

For each incoming event, the engine performs these steps in order.

1. On paper, settle orders due for execution. The strategy receives their results (`Opened`, `Closed`, `Abandoned`, `Rejected`) before the incoming event.
2. Update coin reserves and open positions in `Book`.
3. Check exit rules and submit sell orders.
4. Call `on_event`. The current event is already reflected in `book`.
5. Process the strategy’s orders. If a buy fails validation, the strategy receives `Rejected` immediately.

Other trades can move the price between `Order::Buy` and `Opened`. On paper, the configured execution delay separates them. In `trade`, results arrive between feed events, whenever the outcome of a transaction is known. See [Paper and real trading](#paper-and-real-trading).

## Events

| Event | Trigger | Suggested action |
|---|---|---|
| `Created` | A new coin appears | Initialize its state |
| `Trade` | A known coin trades | Update state and decide whether to buy or sell |
| `Tick` | A regular timer fires, even without trades | Evaluate time-based conditions |
| `Gap` | The feed disconnects or resumes with missing trades | Reset cross-coin statistics and decide whether to keep positions |
| `Opened` | A buy fills | Send a notification |
| `Closed` | A position sells | Notify and record `pnl` |
| `Abandoned` | The engine gives up a position it cannot sell | Notify and record `pnl` |
| `Rejected` | A buy fails for the reason in `reject` | Clear any pending buy flag |
| `Dropped` | The engine stops tracking the coin and sending events for it | Remove its state |

See `src/engine/event.rs` for field definitions. Keep these details in mind.

- The strategy only receives trades for coins whose creation the engine observed.
- A buy in the creation transaction arrives as a separate `Trade` with the same `place`. It counts toward the buyer threshold.
- `Trade::reserves` describes the curve after the trade. Use `reserves.price()` for the price and `reserves.real_token()` for the remaining tokens. On paper, they include the simulated purchase while the position is open.
- `place` locates the transaction on-chain. `time` records when the engine received it. Both can move slightly backward when trades arrive out of order. Use `time` for time windows and `place` for distances between transactions.

## Orders

**`Order::Buy`** requests the tokens that `lamports` would buy at the current price. The price can rise within `slippage_bps` before execution, so `Position::cost` can exceed `lamports`. A larger increase triggers `Rejected` with reason `Slippage` and the transaction fee in `cost`. A buy that could complete the curve within this limit is rejected with reason `Size`. On paper, a feed interruption cancels pending buys with reason `Gap`. In `trade`, a buy that never lands is rejected with reason `Expired`. Other rejections arrive immediately. Only `Slippage` incurs a fee.

**`Order::Sell`** sells the entire position. It silently does nothing if there is no position or a sale is already pending. Wait for `Opened` before trying to sell.

Each coin can have one position. After `Closed`, you can buy it again. Track previous purchases yourself to prevent reentry. After `Abandoned`, the engine blocks further buys of that coin.

## Exit rules

Each buy carries an `Exit`. Include all four settings and use `null` (`None`) to disable a rule. Express percentages as fractions, e.g. `0.2` for 20%. The engine checks `stop`, `trailing`, and `take` on each trade in the coin. It also checks `timeout_ms` on ticks. If several rules fire together, priority goes to `stop`, then `trailing`, `take`, and finally `timeout_ms`.

- Rules determine when to submit a sale. Execution delays can lead to a worse fill price.
- The engine compares the curve price with the average entry price excluding fees. The purchase itself raises the curve price, so a tight `take` can trigger on the next trade and close at a loss.
- With all rules disabled, only `Order::Sell` can close the position.

Use `Order::Sell` for custom exits. This example sells when the coin’s creator sells.

```rust
use std::collections::HashMap;

use pumpix::engine::book::Book;
use pumpix::engine::event::Event;
use pumpix::engine::strategy::{Order, Strategy};
use pumpix::key::Key;

struct CreatorExit {
    /// Creators by mint.
    creators: HashMap<Key, Key>,
}

impl Strategy for CreatorExit {
    fn on_event(&mut self, event: &Event, book: &Book, orders: &mut Vec<Order>) {
        match event {
            Event::Created(coin) => {
                self.creators.insert(coin.mint, coin.creator);
            }
            Event::Trade(trade) if !trade.buy && book.position(&trade.mint).is_some() => {
                if self.creators[&trade.mint] == trade.wallet {
                    orders.push(Order::Sell { mint: trade.mint });
                }
            }
            Event::Dropped { mint, .. } => {
                self.creators.remove(mint);
            }
            _ => {}
        }
    }
}
```

## Paper and real trading

The same strategy runs in `live` and `trade`. These differences can affect its logic.

| Situation | `live` and `backtest` | `trade` |
|---|---|---|
| Buy in flight during a `Gap` | `Rejected` with reason `Gap` | Stays in flight and can still open |
| Buy that never lands | Does not happen | `Rejected` with reason `Expired` and no cost, about a minute later, or at once if the engine has no recent blockhash to sign with |
| `Order::Sell` or `timeout_ms` after a `Gap` | The sale waits until the coin trades again | The sale is sent at once |
| No trades of a held coin for `idle_ms` after a `Gap` | `Abandoned` | Sold with reason `Timeout` |
| Curve completed by others while you hold the coin | `Abandoned` after `sell_attempts` failed sales | `Abandoned` at once, unless a sale is already in flight |
| Block with the buy dropped by the network after `Opened` | Does not happen | `Abandoned` with only fees in `pnl` and no tokens on the wallet |
| Shutdown | Positions stay unsold | Positions close with reason `Stopped`, and new buys are rejected with reason `Stopped` |

Keep these details of `trade` in mind.

- `Opened` arrives as soon as the buy appears in a block. `Closed`, `Slippage`, and `Expired` wait until the outcome is final. Until then, the position or pending buy counts toward `max_positions`.
- `Slippage` covers every buy that failed on-chain. A failure for another reason than the price limit or a completed curve also ends the session.
- The strategy never receives its own trades as `Trade`. They still move the reserves in `book`, and `Trade::reserves` comes from the chain unchanged.
- `Position::cost` includes the deposit for the token account. The sale returns it. If an earlier attempt to sell failed on-chain, `pnl` lacks the deposit, and the next start of `trade` returns it to the wallet.

In the slot where a coin is created, pump.fun charges everyone but its creator an extra 1% on each trade. The paper engine adds this to buys and sales that land in that slot.

## State

Store per-coin state in a `HashMap<Key, _>`. Insert on `Created` and remove on `Dropped`. The engine drops a coin after prolonged inactivity, curve completion, a feed interruption, or position abandonment. It retains coins with open positions or pending buys.

Use `book.position(&mint)` and `book.positions()` instead of storing copies of open positions. By the time `Closed` or `Abandoned` arrives, the position has left `book`. Read it from the event.

`Book` omits pending buys. Track them yourself or follow `crowd` and remove a coin from consideration when you submit the order.

After a `Gap`, the engine blocks buys of coins created before the interruption and emits `Dropped` for them. Let that event handle cleanup. For an open position, `book.reserves` returns `None` until the coin trades again. Handle any state shared across coins, such as wallet statistics, separately.

## Settings

The settings file has two sections. The engine reads `run`. See [engine settings](../README.md#engine-settings) for limits and delays and [real trading](../README.md#real-trading) for priority fees. The strategy reads `strategy` into its `Params` structure, which holds thresholds, buy size, and `Exit`. Put every parameter you plan to tune in this section instead of hardcoding it.

Add `#[serde(deny_unknown_fields)]` to `Params` so a misspelled field stops startup instead of going unnoticed.

## From idea to real trading

1. Define the entry condition using event fields. The strategy can only use information available in those events.
2. Copy `src/bin/crowd.rs` to `src/bin/<name>.rs`. Cargo builds a binary with that name. Replace `Params`, the strategy state, and `on_event`.
3. Copy `configs/crowd.json` to `configs/<name>.json`. Set `strategy`, choose a dedicated `run.dir`, and review the engine limits.
4. Check the build and review the [strategy rules and commands](../CLAUDE.md).
5. Backtest the strategy.
6. Run it on the live feed using the [quick start](../README.md#quick-start) and compare results with the backtest.
7. Replay that session with `replay`.
8. Read [Real trading](../README.md#real-trading), then run `trade` with a small buy size and low limits.

## Backtesting

```bash
cargo run --release --bin <name> -- backtest configs/<name>.json <grid.json> <date> <file.rec>...
```

Use recordings from previous sessions in `run.dir` or from [adapters](adapters.md). The grid maps JSON Pointer paths in the settings file to lists of values.

```json
{ "/strategy/buyers": [20, 30], "/strategy/exit/stop": [0.2, 0.3] }
```

The backtester evaluates every combination on trades opened before the split date. It reports trades opened on or after that date only for the selected combination. Use these holdout results to evaluate the strategy. The grid can vary only `strategy` fields. Market conditions such as execution delays stay fixed.

The engine selects the highest PnL after excluding the largest winning trade. It values positions still open at the split or at the end of the recordings as if sold at the last available price.

The `halted` column counts days cut short by `daily_loss_lamports`. Avoid comparing combinations that stopped trading at different times. For parameter selection, raise this limit in a separate settings file.

A recording of a `trade` session works too, but the backtester takes only its market events. Your real trades look like those of another wallet. The strategy sees them, can count that wallet as a buyer, and trades at prices they already moved. Prefer recordings of `live` sessions for choosing parameters.

Live paper trading and backtesting both assume that other participants trade as if your purchase never happened. The larger your purchase relative to the curve, the less reliable this assumption becomes.

## Replay

```bash
cargo run --release --bin <name> -- replay configs/<name>.json <file.rec>
```

`replay` processes one recording and prints the events that a live session writes to `.jsonl`. With the same settings, the output should match the original log byte for byte. Killing the process can truncate the end. Any other difference suggests a dependency on clock reads, randomness, or `HashMap` iteration order.

This works for `trade` sessions as well. Their recordings hold the outcome of every order, so `replay` needs no keys and sends nothing.

To calculate the result from `.jsonl`, sum `pnl` for `closed` and `abandoned`, then subtract `cost` for `rejected`.

## Avoiding backtest bias

- **Model execution delays.** Around a hundred other transactions can land between a signal and a buy. Test several realistic `delay_txs` values in separate runs. Including delays in the parameter grid would favor the most convenient market conditions.
- **Avoid look-ahead bias.** A wallet’s eventual profit, total volume, and holding time on a coin can reveal future activity. Compute features only from events available before the buy decision. Keep holdout days out of precomputed wallet lists too.
- **Preserve unseen data.** Once you adjust thresholds or code in response to holdout results, those days become training data. Evaluate the revised strategy on fresh days.

## Common mistakes

| Mistake | Consequence |
|---|---|
| Setting `lamports` above `max_buy_lamports` | Startup succeeds, but every buy triggers `Rejected` with reason `Size`. |
| Clearing a pending buy flag only on `Opened` | The first rejection prevents any further buys of that coin. |
| Retrying immediately on `Rejected` | The engine suppresses a second rejection for the same coin during one input event, leaving the flag set. Wait for the next event. |
| Counting buys instead of distinct wallets | One repeat buyer can look like a crowd. |
| Checking time only on `Trade` | The condition never fires when trading stops. Use `Tick`. |
