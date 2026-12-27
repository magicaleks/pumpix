//! Turns a pfn trade pack into a recording.

mod pack;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use pumpix::engine::event::{Coin, Event, Trade};
use pumpix::engine::DAY_MS;
use pumpix::http::BoxError;
use pumpix::key::Key;
use pumpix::pump::curve::Reserves;
use pumpix::recording::Writer;
use pumpix::report::parse_day;

use crate::pack::{invalid, Pack, Record, Trades};

const USAGE: &str = "usage: pfn-pack <pack-dir> <first day YYYY-MM-DD> <last day> <out.rec>";
/// Block time can step back between slots, so coins join the merge this much ahead.
const JOIN_AHEAD_MS: f64 = 600e3;
/// The market never pauses for this long: past it the pack has lost trades.
const SILENCE_MS: f64 = 10e3;

struct Entry<'a> {
    mint: Key,
    first_time: f64,
    content: &'a [u8],
}

#[derive(Default)]
struct Counts {
    coins: u64,
    trades: u64,
    /// Coins whose first trade is not a buy from a fresh curve.
    stale: u64,
    /// Trades of another curve or not in whole atomic units.
    unusable: u64,
    gaps: u64,
}

/// Feeds the trades of `entries` in chain order until the first one at `end` or later.
fn merge(mut entries: Vec<Entry>, end: f64, mut feed: impl FnMut(&Event, f64) -> io::Result<()>) -> io::Result<Counts> {
    entries.sort_by(|a, b| a.first_time.total_cmp(&b.first_time));
    let mut pending = entries.into_iter().peekable();
    // Of every live coin: the next trade, whether it is the first one, and those after it.
    let mut heads: BTreeMap<_, (Record, bool, Trades)> = BTreeMap::new();
    let mut counts = Counts::default();
    let mut last = None;
    let mut time = 0.0f64;
    loop {
        let horizon = heads.first_key_value().map(|(_, (next, ..))| next.time + JOIN_AHEAD_MS);
        if let Some(entry) = pending.next_if(|e| horizon.is_none_or(|h| e.first_time <= h)) {
            let mut trades = Trades::new(entry.mint, entry.content)?;
            let first = trades.next().transpose()?;
            if let Some(first) = first.filter(|r| r.trade.is_some_and(|t| t.buy && t.before() == Some(Reserves::FRESH)))
            {
                heads.insert((first.at, entry.mint), (first, true, trades));
            } else {
                counts.stale += 1;
            }
            continue;
        }

        let Some(((at, mint), (record, new, mut trades))) = heads.pop_first() else { break };
        if last >= Some(at) {
            return Err(invalid(format!("trade of {mint} at {at:?} is out of order")));
        }
        if record.time >= end {
            break;
        }
        let silent = last.is_some() && record.time - time > SILENCE_MS;
        time = time.max(record.time);
        if silent {
            counts.gaps += 1;
            feed(&Event::Gap { time }, time)?;
        }
        let (place, _) = at;
        if last.is_none_or(|(last, _)| last.slot < place.slot) {
            feed(&Event::Tick { time }, time)?;
        }
        last = Some(at);

        if let Some(trade) = record.trade {
            if new {
                counts.coins += 1;
                feed(&Event::Created(Coin { mint, creator: trade.wallet, place, time }), time)?;
            }
            counts.trades += 1;
            feed(&Event::Trade(Trade { time, ..trade }), time)?;
        } else {
            counts.unusable += 1;
        }
        if let Some(next) = trades.next().transpose()? {
            heads.insert((next.at, mint), (next, false, trades));
        }
    }
    Ok(counts)
}

fn convert(entries: Vec<Entry>, end: f64, mut out: Writer) -> io::Result<Counts> {
    let counts = merge(entries, end, |event, now| out.write(event, now))?;
    out.finish()?;
    Ok(counts)
}

fn main() -> Result<(), BoxError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, first, last, out] = args.as_slice() else { return Err(USAGE.into()) };
    let (Some(start), Some(last_start)) = (parse_day(first), parse_day(last)) else { return Err(USAGE.into()) };
    if start > last_start {
        return Err(format!("{first} is after {last}").into());
    }

    let pack = Pack::open(Path::new(dir))?;
    if pack.covered_from().is_none_or(|covered| start < covered) {
        return Err(format!("the pack does not hold all coins of {first}").into());
    }
    let end = last_start + DAY_MS;
    if pack.entries().all(|(_, header)| header.last_time < end - SILENCE_MS) {
        return Err(format!("the pack ends before {last} does").into());
    }
    let mut entries = Vec::new();
    for (segment, header) in pack.entries() {
        let first_time = header.first_time;
        if header.whole && (start..end).contains(&first_time) {
            entries.push(Entry { mint: header.mint, first_time, content: segment.content(header)? });
        }
    }

    let out = Path::new(out);
    let converted = convert(entries, end, Writer::create(out)?);
    if converted.is_err() {
        std::fs::remove_file(out)?;
    }
    let Counts { coins, trades, stale, unusable, gaps } = converted?;
    eprintln!("written: {coins} coins, {trades} trades, {gaps} gaps");
    eprintln!("left out: {stale} coins without a fresh start, {unusable} unusable trades");
    Ok(())
}

#[cfg(test)]
mod tests {
    use pumpix::engine::event::Place;

    use super::*;

    const SOL: u64 = 1_000_000_000;

    /// A buy of one token for 1 SOL that brings the curve to `virtual_sol`.
    fn record(slot: u32, tx: u32, ordinal: u32, time: f64, virtual_sol: u64) -> Vec<u8> {
        let mut record = Vec::new();
        record.extend(7f64.to_le_bytes());
        for place in [slot, tx, ordinal] {
            record.extend(place.to_le_bytes());
        }
        record.push(1);
        let tokens = 1_073_000_000.0 - (virtual_sol - 30 * SOL) as f64 / 1e9;
        for amount in [1.0, 1.0, tokens, virtual_sol as f64 / 1e9] {
            record.extend(amount.to_le_bytes());
        }
        record.extend([1, 3]);
        record.resize(63, 0);
        record.extend(time.to_le_bytes());
        record
    }

    fn content(records: &[Vec<u8>]) -> Vec<u8> {
        let header = [0, records.len() as i32, 71].map(i32::to_le_bytes);
        [header.concat(), records.concat()].concat()
    }

    fn entry(mint: u8, content: &[u8]) -> Entry<'_> {
        Entry { mint: Key([mint; 32]), first_time: 1000.0, content }
    }

    /// Kind, mint, slot, transaction and time of an event; a tick and a gap have only the time.
    type Seen = (&'static str, u8, u64, u32, f64);

    fn merged(entries: Vec<Entry>) -> io::Result<(Vec<Seen>, Counts)> {
        let mut seen = Vec::new();
        let counts = merge(entries, 90_000.0, |event, now| {
            seen.push(match event {
                Event::Tick { time } => ("tick", 0, 0, 0, *time),
                Event::Gap { time } => ("gap", 0, 0, 0, *time),
                Event::Created(c) => ("created", c.mint.0[0], c.place.slot, c.place.tx, c.time),
                Event::Trade(t) => ("trade", t.mint.0[0], t.place.slot, t.place.tx, t.time),
                other => panic!("{other:?}"),
            });
            assert_eq!(seen.last().unwrap().4, now);
            Ok(())
        })?;
        Ok((seen, counts))
    }

    #[test]
    fn a_real_record_is_read_whole() {
        let hex = "289acb45c8172d43e4a9641ca101000003000000017e8b2ebab34197410000000000000840902ebaa82012cd41\
                   00000000008040400103b8414e3a37a8ee41000025d540237a42";
        let bytes: Vec<u8> =
            (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        let content = content(std::slice::from_ref(&bytes));
        let record = Trades::new(Key([1; 32]), &content).unwrap().next().unwrap().unwrap();
        assert_eq!(record.at, (Place { slot: 476_359_140, tx: 417 }, 3));
        let trade = record.trade.unwrap();
        assert_eq!(trade.before(), Some(Reserves::FRESH));
        assert_eq!((trade.tokens, trade.sol, trade.time), (97_545_454_545_454, 3 * SOL, 1_796_169_618_000.0));
        assert_eq!(trade.wallet.0[..8], bytes[..8]);
        assert_eq!(trade.wallet.0[8..], [0; 24]);
    }

    #[test]
    fn trades_of_all_coins_merge_by_transaction_and_ordinal() {
        let a = content(&[
            record(10, 5, 1, 1000.0, 31 * SOL),
            record(10, 5, 300, 1000.0, 32 * SOL),
            record(11, 256, 1, 0.0, 33 * SOL),
            record(12, 0, 1, 90_000.0, 34 * SOL),
        ]);
        let b = content(&[record(10, 5, 2, 1000.0, 31 * SOL), record(11, 1, 1, 0.0, 32 * SOL)]);
        let (seen, counts) = merged(vec![entry(1, &a), entry(2, &b)]).unwrap();
        assert_eq!(
            seen,
            [
                ("tick", 0, 0, 0, 1000.0),
                ("created", 1, 10, 5, 1000.0),
                ("trade", 1, 10, 5, 1000.0),
                ("created", 2, 10, 5, 1000.0),
                ("trade", 2, 10, 5, 1000.0),
                ("trade", 1, 10, 5, 1000.0),
                ("tick", 0, 0, 0, 1000.0),
                ("trade", 2, 11, 1, 1000.0),
                ("trade", 1, 11, 256, 1000.0),
            ]
        );
        assert_eq!((counts.coins, counts.trades), (2, 5));
    }

    #[test]
    fn a_coin_without_a_fresh_start_is_left_out() {
        let late = content(&[record(10, 0, 1, 1000.0, 32 * SOL)]);
        let mut sell = record(10, 1, 1, 1000.0, 31 * SOL);
        sell[20] = 2;
        let sell = content(&[sell]);
        let (seen, counts) = merged(vec![entry(1, &late), entry(2, &sell)]).unwrap();
        assert_eq!((seen.len(), counts.stale), (0, 2));
    }

    #[test]
    fn a_trade_not_in_whole_units_is_left_out_alone() {
        let mut broken = record(10, 1, 1, 1000.0, 32 * SOL);
        broken[29..37].copy_from_slice(&f64::NAN.to_le_bytes());
        let coin = content(&[record(10, 0, 1, 1000.0, 31 * SOL), broken, record(10, 2, 1, 1000.0, 33 * SOL)]);
        let (seen, counts) = merged(vec![entry(1, &coin)]).unwrap();
        assert_eq!(seen[2..], [("trade", 1, 10, 0, 1000.0), ("trade", 1, 10, 2, 1000.0)]);
        assert_eq!(counts.unusable, 1);
    }

    #[test]
    fn a_long_silence_is_a_gap() {
        let coin = content(&[record(10, 0, 1, 1000.0, 31 * SOL), record(90, 0, 1, 12_000.0, 32 * SOL)]);
        let (seen, _) = merged(vec![entry(1, &coin)]).unwrap();
        assert_eq!(seen[3..], [("gap", 0, 0, 0, 12_000.0), ("tick", 0, 0, 0, 12_000.0), ("trade", 1, 90, 0, 12_000.0)]);
    }

    #[test]
    fn a_coin_out_of_order_is_an_error() {
        for (tx, ordinal) in [(4, 9), (5, 0), (5, 1)] {
            let coin = content(&[record(10, 5, 1, 1000.0, 31 * SOL), record(10, tx, ordinal, 1000.0, 32 * SOL)]);
            assert!(merged(vec![entry(1, &coin)]).is_err());
        }
    }
}
