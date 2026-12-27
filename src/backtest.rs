use std::io;
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::thread;

use crate::engine::event::Event;
use crate::engine::strategy::Strategy;
use crate::engine::Engine;
use crate::http::BoxError;
use crate::recording::{Input, Reader};
use crate::report::Ledger;

/// Events given to one engine before the next takes its turn: a batch fits in the L2 cache.
const BATCH: usize = 1024;

/// Feeds `recordings`, one after another, to each of `engines`. The ledgers come in their order.
/// Positions held at `split`, Unix ms, and at the end are valued at the last price. Of a real
/// session only the events are taken.
pub fn run<S: Strategy + Send>(
    engines: Vec<Engine<S>>,
    recordings: &[PathBuf],
    split: f64,
    threads: usize,
) -> Result<Vec<Ledger>, BoxError> {
    let mut runs: Vec<_> = engines.into_iter().map(|engine| (engine, Ledger::default())).collect();
    let share = runs.len().div_ceil(threads);
    thread::scope(|scope| {
        let workers: Vec<_> =
            runs.chunks_mut(share).map(|part| scope.spawn(|| feed(part, recordings, split))).collect();
        workers.into_iter().try_for_each(|worker| worker.join().unwrap_or_else(|panic| resume_unwind(panic)))
    })?;
    Ok(runs.into_iter().map(|(_, ledger)| ledger).collect())
}

fn feed<S: Strategy>(runs: &mut [(Engine<S>, Ledger)], recordings: &[PathBuf], split: f64) -> Result<(), BoxError> {
    let mut batch = Vec::with_capacity(BATCH);
    let mut notes = Vec::new();
    let mut end = None;
    let mut passed = false;
    for path in recordings {
        let named = |e: io::Error| format!("{}: {e}", path.display());
        let mut events = Reader::open(path).map_err(named)?.filter_map(|input| match input {
            Ok(Input::Event(event, now)) => Some(Ok((event, now))),
            Ok(Input::Receipt(..) | Input::Stop(_)) => None,
            Err(e) => Some(Err(e)),
        });
        let Some((first, start)) = events.next().transpose().map_err(named)? else { continue };
        if let Some(end) = end {
            if start < end {
                return Err(format!("{} starts before the end of the recording given before it", path.display()).into());
            }
            batch.push((Event::Gap { time: start }, start));
        }
        batch.push((first, start));
        while let Some((_, now)) = batch.last() {
            end = Some(*now);
            let first_after = batch.iter().position(|(_, now)| !passed && *now >= split);
            passed |= first_after.is_some();
            for (engine, ledger) in &mut *runs {
                for (i, (event, now)) in batch.iter().enumerate() {
                    if first_after == Some(i) {
                        ledger.value(engine.open());
                    }
                    engine.on(event, *now, &mut notes);
                    for note in notes.drain(..) {
                        ledger.add(&note);
                    }
                }
            }
            batch.clear();
            for item in events.by_ref().take(BATCH) {
                batch.push(item.map_err(named)?);
            }
        }
    }
    for (engine, ledger) in runs {
        ledger.value(engine.open().filter(|(position, _)| !passed || position.opened >= split));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, Sender};

    use super::*;
    use crate::engine::book::Book;
    use crate::engine::event::{Coin, Place, Trade};
    use crate::engine::strategy::{Exit, Order};
    use crate::engine::Settings;
    use crate::key::Key;
    use crate::pump::curve::Reserves;
    use crate::recording::Writer;
    use crate::report;

    /// Buys every new coin and sells it at once.
    struct Flip {
        lamports: u64,
        seen: Sender<Event>,
    }

    impl Strategy for Flip {
        fn on_event(&mut self, event: &Event, _: &Book, orders: &mut Vec<Order>) {
            // The test may not listen.
            let _ = self.seen.send(*event);
            match event {
                Event::Created(coin) => {
                    orders.push(Order::Buy { mint: coin.mint, lamports: self.lamports, exit: Exit::default() });
                }
                Event::Opened(position) => orders.push(Order::Sell { mint: position.mint }),
                _ => {}
            }
        }
    }

    fn settings() -> Settings {
        Settings {
            slippage_bps: 1000,
            tx_cost_lamports: 1000,
            delay_slots: 1,
            delay_txs: 0,
            max_lag_ms: 1000.0,
            max_buy_lamports: 1_000_000_000,
            max_positions: 3,
            daily_loss_lamports: u64::MAX,
            idle_ms: 60_000.0,
            sell_attempts: 2,
        }
    }

    fn engine(lamports: u64, seen: Sender<Event>) -> Engine<Flip> {
        Engine::new(settings(), Flip { lamports, seen })
    }

    fn record(name: &str, events: impl IntoIterator<Item = (Event, f64)>) -> PathBuf {
        let path = std::env::temp_dir().join(format!("backtest-{name}-{}.rec", std::process::id()));
        let mut writer = Writer::create(&path).unwrap();
        for (event, now) in events {
            writer.write(&event, now).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    #[test]
    fn two_threads_give_the_same_as_one() {
        let coins = (0..3 * BATCH as u64).map(|slot| {
            let mut mint = [0; 32];
            mint[..8].copy_from_slice(&slot.to_le_bytes());
            let time = slot as f64 * 400.0;
            (Event::Created(Coin { mint: Key(mint), creator: Key([1; 32]), place: Place { slot, tx: 0 }, time }), time)
        });
        let recordings = [record("threads", coins)];
        let cases = ["1", "2", "3"].map(String::from);
        let [one, two] = [1, 2].map(|threads| {
            let engines = (1..=3).map(|i| engine(i * 100_000_000, channel().0)).collect();
            let ledgers = run(engines, &recordings, f64::MAX, threads).unwrap();
            let mut out = Vec::new();
            report::print(&cases, &ledgers, 0.0, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        });
        std::fs::remove_file(&recordings[0]).unwrap();
        assert_eq!(one, two);
    }

    #[test]
    fn a_position_held_at_the_split_is_valued_there_and_not_by_what_comes_later() {
        let place = |slot| Place { slot, tx: 0 };
        let time = |slot: u64| slot as f64 * 400.0;
        let coin = Event::Created(Coin { mint: Key([1; 32]), creator: Key([1; 32]), place: place(10), time: time(10) });
        // Trades of a coin the engine does not know only move the chain on.
        let other = |slot| {
            let (mint, wallet, reserves) = (Key([2; 32]), Key([3; 32]), Reserves::FRESH);
            let trade =
                Trade { mint, wallet, buy: true, tokens: 0, sol: 0, reserves, place: place(slot), time: time(slot) };
            (Event::Trade(trade), time(slot))
        };
        let recordings = [record("split", [(coin, time(10)), other(11), other(12), other(13)])];
        let trades = |split: f64| {
            let settings = Settings { max_positions: 1, ..settings() };
            let engine = Engine::new(settings, Flip { lamports: 100_000_000, seen: channel().0 });
            let ledgers = run(vec![engine], &recordings, split, 1).unwrap();
            let mut out = Vec::new();
            report::print(&["a".to_string()], &ledgers, split, &mut out).unwrap();
            let report = String::from_utf8(out).unwrap();
            let line = |name| {
                report
                    .lines()
                    .find(|l| l.starts_with(name))
                    .unwrap()
                    .split_whitespace()
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            [line("trades"), line("open")]
        };
        let (held, closed) = (trades(time(12)), trades(time(13)));
        std::fs::remove_file(&recordings[0]).unwrap();
        assert_eq!(held, ["1 0", "1 0"], "bought at slot 11, sold at 12");
        assert_eq!(closed, ["1 0", "0 0"]);
    }

    #[test]
    fn a_gap_comes_between_recordings_and_they_must_ascend() {
        let tick = |time| (Event::Tick { time }, time);
        let recordings = [record("first", [tick(1.0), tick(2.0)]), record("second", [tick(5.0), tick(6.0)])];
        let (seen, events) = channel();
        run(vec![engine(1, seen)], &recordings, f64::MAX, 1).unwrap();
        let [first, second] = recordings;
        let reversed = run(vec![engine(1, channel().0)], &[second.clone(), first.clone()], f64::MAX, 1);
        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
        let gap = Event::Gap { time: 5.0 };
        assert_eq!(events.iter().collect::<Vec<_>>(), [tick(1.0).0, tick(2.0).0, gap, tick(5.0).0, tick(6.0).0]);
        assert!(reversed.is_err());
    }
}
