# pumpix

pumpix is a trading engine for the pump.fun bonding curve. Add a strategy with one file in `src/bin` and one in `configs`. Leave `src/engine` unchanged.

Read `docs/strategies.md` before working on a strategy. Use `src/bin/crowd.rs` as a reference. See `README.md` for setup and engine settings.

## Commands

- Check all targets with `cargo check --offline --all-targets`.
- Run all tests with `cargo test --offline` or one test with `cargo test --offline <name>`.
- Run `trade` only when the user asks for it. It spends real SOL and sells the tokens on the wallet.
- Use `replay` to detect hidden clock reads, randomness, and iteration order dependencies. See “Replay” in `docs/strategies.md`.

## Code map

- `src/engine/strategy.rs`: `Strategy`, `Order`, `Exit`
- `src/engine/event.rs` defines events, `Position`, and reasons for exits and rejections.
- `src/engine/book.rs` exposes coin and position data to strategies.
- `src/engine/mod.rs` turns events into orders and enforces limits. `src/engine/paper.rs` simulates their execution.
- `src/run.rs` feeds the engine and records its input. `src/cli.rs` parses commands.
- `src/feed.rs` streams pump.fun events and the wallet's own transactions.
- `src/trade.rs` signs real orders, retries sales, and turns outcomes into a `Receipt`. `src/desk.rs` connects it to the RPC node (`src/rpc.rs`) and the slot leaders (`src/tpu.rs`).
- `src/pump/instructions.rs` builds pump.fun instructions. `tests/mainnet.rs` simulates them on a node.
- `src/pump/curve.rs` computes prices, remaining tokens, and buy and sell amounts including fees. Never reimplement curve formulas in a strategy.

## Strategy rules

The same events must produce the same orders in live sessions and replays. Follow these rules in `on_event`.

- Read time only from events. Never use `SystemTime`, `Instant`, or `run::now_ms`.
- Never use random numbers.
- Keep orders independent of `HashMap` and `HashSet` iteration order, which varies between runs. Iterate over a `Vec` or `BTreeMap`, or sort first.
- Avoid network and disk I/O, locks, and waits. Even position exits must wait for `on_event` to return. You may call the nonblocking `Telegram::send`.

These rules apply throughout the strategy.

- Remove coin state on `Event::Dropped` to prevent unbounded memory growth.
- Leave `stop`, `take`, `trailing`, and `timeout_ms` to the engine. Use `Order::Sell` for other exit conditions.
- Send notifications from the strategy. The engine sends none.

## Real trading rules

- Keep `src/engine` and `src/trade.rs` free of clock reads and I/O. Pass the time in.
- Record every input before the engine takes it, or `replay` will not match the log.
- Never print `WALLET_KEY` or `RPC_URL`, including in errors.

## Data adapters

Adapters convert external data into recordings for backtesting. You can add or modify adapters without approval or engine changes. Keep the engine independent of adapters and free of references to their sources. See `docs/adapters.md`.
