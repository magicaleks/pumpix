# Data adapters

The engine and backtester share the `.rec` format. `live` and `trade` write it automatically. To use external data, write a standalone adapter that converts the source to `.rec`.

## Package layout

Create a separate package in `adapters/<name>`. In its `Cargo.toml`, include an empty `[workspace]` table and the dependency `pumpix = { path = "../.." }`. Keep source-specific dependencies in that package. See [pfn-pack](../adapters/pfn-pack) for an example and its source format. Use `pumpix::cursor::Cursor` for binary input. CI checks every directory under `adapters`, so builds must work without local files outside the repository.

Use `pumpix::recording::Writer` to write the recording.

- `create` returns an error if the file already exists.
- `write` takes an event and `now`, the Unix timestamp in milliseconds the engine receives with it. Write only `Created`, `Trade`, `Tick`, and `Gap`. The engine generates all other events. The `session`, `receipt`, and `stop` methods are for `trade` only.
- Call `finish` at the end to surface any errors from the final write.

## Recording requirements

The engine checks few of these constraints. Violations can silently distort backtest results.

- **Order.** Sort events by `place`, first by slot and then by transaction index. Preserve emission order within each transaction.
- **Coins.** Emit `Created` before the first trade only if the curve starts at `Reserves::FRESH` and the history includes the first trade. Skip coins with missing early history. If a later trade is missing, the engine detects the reserve mismatch and stops buying that coin.
- **Reserves.** Store post-trade virtual reserves in `Trade::reserves`. Changes from the previous reserves must exactly match `tokens` and `sol`.
- **Time.** Keep `time` nondecreasing. If the source lacks receipt timestamps, set `now` equal to `time` so the engine won’t reject a buy as late.
- **Ticks.** Emit `Tick` often enough for `timeout_ms` to fire on time, even during periods without trades.
- **Gaps.** Mark missing data with `Gap`. This blocks buys of coins created before the gap. The engine waits for another trade in each held coin before selling it.

Document missing data in the adapter’s `README.md`. For example, a wallet hash alone limits which features a strategy can compute.
