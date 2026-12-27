# pfn-pack

Convert a pfn trade pack into a `.rec` recording for backtesting. This adapter also serves as an example. `src/pack.rs` parses the source format and `src/main.rs` orders and writes events.

## Usage

```bash
cargo run --release -- <pack-dir> <first-day> <last-day> <output.rec>
```

Use UTC dates such as `2026-01-31`. The range includes the last day. The adapter refuses to overwrite an existing file and removes partial output on error.

The recording includes coins created on the standard SOL curve during the selected days and their trades through the final day. The adapter skips coins whose first recorded trade is not a buy on a fresh curve because their early history is missing. It excludes incomplete days because they contain only coins that continued trading later, which would bias the backtest.

## Pack format

A pack is a directory of segments. Each segment has two files with the same base name. The `.header` file lists coins and the `.content` file stores trades. Numbers are little-endian and fields have no alignment padding.

### Header · 106 bytes per coin

| Offset | Type | Field |
|---|---|---|
| 8 | f64 | Start offset of trades in `.content` |
| 16 | f64 | Length of trade data in bytes |
| 32 | [u8; 32] | Mint address |
| 64 | u8 | Pair flags (`0x10` for mayhem) |
| 65 | u8 | 1 if history starts with the creator’s buy |
| 66 | u32 | Trade count |
| 90 | f64 | First trade time |
| 98 | f64 | Last trade time |

New trades append a new version of the coin to the pack. Earlier versions remain. Use the version with the most trades.

### Content · 71 bytes per trade

Each coin’s trades in `.content` start with a 12-byte prefix containing four metadata bytes, the trade count (u32), and the record size (u32), which is 71.

| Offset | Type | Field |
|---|---|---|
| 0 | [u8; 8] | Wallet hash |
| 8 | u32 | Slot |
| 12 | u32 | Transaction index within the slot |
| 16 | u32 | Trade index within the transaction |
| 20 | u8 | 1 for a buy |
| 21 | f64 | Token amount |
| 29 | f64 | SOL excluding fees |
| 37 | f64 | Virtual token reserves after the trade |
| 45 | f64 | Virtual SOL reserves after the trade |
| 53 | u8 | Program (1 for the pump.fun curve) |
| 54 | u8 | Pair flags (`0x03` for the standard SOL curve, `0x20` for cashback) |
| 63 | f64 | Block time in milliseconds |

The pack expresses amounts in tokens and SOL. The adapter converts them to atomic units.

The wallet hash is an f64 derived from address bytes 12 through 19 read as a u64. The low 53 bits give the magnitude and the next bit sets the sign.

## Data limitations

| Missing data | Effect on strategies |
|---|---|
| Wallet addresses | The wallet `Key` contains a zero-padded hash. You can compare wallets but cannot look them up in an explorer. |
| Coin creator | The adapter approximates `creator` with the wallet from the first trade. |
| Receipt time | Both `time` and `now` use block time at whole-second precision. `place` orders trades within a second. Buys never receive `Late`. Set delays with `delay_slots` and `delay_txs`. |
| Some coins | Excluding mayhem coins, non-SOL pairs, and coins with missing early history understates market activity. |
| Some trades | Missing trades cause reserve mismatches that block further buys. The adapter inserts a `Gap` after more than 10 seconds without trades. Early in a recording, low coin counts can cause false gaps. |
