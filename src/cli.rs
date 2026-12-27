//! Command line of a strategy: trading, replay of a recording and backtest.

use std::collections::BTreeMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::engine::strategy::Strategy;
use crate::engine::{self, Engine};
use crate::http::BoxError;
use crate::recording::{Input, Reader};
use crate::rpc::Rpc;
use crate::solana::Keypair;
use crate::telegram::Telegram;
use crate::{backtest, report, run};

const USAGE: &str = "usage: live <settings> | trade <settings> | replay <settings> <file.rec> | \
                     backtest <settings> <grid> <split YYYY-MM-DD> <file.rec>...";

const DELIVERY: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings<P> {
    run: run::Settings,
    strategy: P,
}

/// Runs the command given in the arguments of the process with the strategy that `build` makes
/// of `strategy` in the settings file.
pub fn main<P: DeserializeOwned, S: Strategy + Send>(build: impl Fn(P, Telegram) -> S) -> Result<(), BoxError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [command @ ("live" | "trade"), settings] => {
            let mut settings: Settings<P> = read(settings)?;
            let env = |name: &str| std::env::var(name).map_err(|_| format!("{name} is not set or not Unicode"));
            let real = if *command == "trade" {
                let settings = settings.run.trade.take().ok_or("run.trade is not in the settings")?;
                let wallet = Keypair::from_base58(&env("WALLET_KEY")?)?;
                Some(run::Real { settings, wallet, rpc: Rpc::new(&env("RPC_URL")?)? })
            } else {
                None
            };
            let token = env("SHYFT_XTOKEN")?;
            tokio::runtime::Runtime::new()?.block_on(async {
                let (telegram, delivery) = Telegram::start(&env("TELEGRAM_BOT_TOKEN")?, env("TELEGRAM_CHAT_ID")?);
                let result = run::run(settings.run, token, build(settings.strategy, telegram), real).await;
                // The strategy is gone: its last messages go out and the delivery ends.
                if tokio::time::timeout(DELIVERY, delivery).await.is_err() {
                    eprintln!("[telegram] messages not delivered in {DELIVERY:?} are dropped");
                }
                result
            })
        }
        ["replay", settings, recording] => {
            let settings: Settings<P> = read(settings)?;
            let mut out = BufWriter::new(std::io::stdout().lock());
            let strategy = build(settings.strategy, Telegram::off());
            replay(settings.run.engine, strategy, Path::new(recording), &mut out)?;
            Ok(out.flush()?)
        }
        ["backtest", settings, grid, split, recordings @ ..] if !recordings.is_empty() => {
            let split = report::parse_day(split).ok_or_else(|| format!("{split} is not a day like 2026-01-31"))?;
            let (labels, cases): (Vec<_>, Vec<_>) = cases(read(settings)?, &read(grid)?)?.into_iter().unzip();
            let mut engines = Vec::with_capacity(cases.len());
            for (label, case) in labels.iter().zip(cases) {
                let settings: Settings<P> = serde_json::from_value(case).map_err(|e| format!("{label}: {e}"))?;
                engines.push(Engine::new(settings.run.engine, build(settings.strategy, Telegram::off())));
            }
            let recordings: Vec<_> = recordings.iter().map(PathBuf::from).collect();
            let ledgers = backtest::run(engines, &recordings, split, std::thread::available_parallelism()?.get())?;
            Ok(report::print(&labels, &ledgers, split, &mut std::io::stdout().lock())?)
        }
        _ => Err(USAGE.into()),
    }
}

/// Prints the lines of the `.jsonl` written along with the recording.
fn replay<S: Strategy>(
    settings: engine::Settings,
    strategy: S,
    recording: &Path,
    out: &mut impl Write,
) -> Result<(), BoxError> {
    let recording = Reader::open(recording)?;
    let mut engine = match recording.session {
        Some(session) => Engine::real(settings, strategy, session),
        None => Engine::new(settings, strategy),
    };
    let mut notes = Vec::new();
    for input in recording {
        match input? {
            Input::Event(event, now) => engine.on(&event, now, &mut notes),
            Input::Receipt(receipt, now) => engine.receipt(&receipt, now, &mut notes),
            Input::Stop(now) => engine.stop(now, &mut notes),
        }
        for note in notes.drain(..) {
            writeln!(out, "{}", serde_json::to_string(&note)?)?;
        }
    }
    Ok(())
}

fn read<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{path}: {e}"))
}

/// The settings with every combination of values from `grid`, a map of JSON pointers, and the
/// labels of the combinations.
fn cases(settings: Value, grid: &BTreeMap<String, Vec<Value>>) -> Result<Vec<(String, Value)>, String> {
    let mut cases = vec![(String::new(), settings)];
    for (pointer, values) in grid {
        if !pointer.starts_with("/strategy/") {
            return Err(format!("{pointer} is not under /strategy/: a grid varies only the strategy, not the market"));
        }
        if values.is_empty() {
            return Err(format!("{pointer} has no values in the grid"));
        }
        let last = pointer.rsplit('/').next();
        let unique = grid.keys().filter(|p| p.rsplit('/').next() == last).count() == 1;
        let name = last.filter(|_| unique).unwrap_or(pointer);
        let mut product = Vec::with_capacity(cases.len() * values.len());
        for (label, case) in &cases {
            for value in values {
                let mut case = case.clone();
                let field = case.pointer_mut(pointer).ok_or_else(|| format!("{pointer} is not in the settings"))?;
                *field = value.clone();
                product.push((format!("{label} {name}={value}").trim_start().to_string(), case));
            }
        }
        cases = product;
    }
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::engine::book::Book;
    use crate::engine::event::{Coin, Event, Place, Receipt, Session};
    use crate::engine::strategy::{Exit, Order};
    use crate::key::Key;
    use crate::recording::Writer;

    struct BuyEvery;

    impl Strategy for BuyEvery {
        fn on_event(&mut self, event: &Event, _: &Book, orders: &mut Vec<Order>) {
            if let Event::Created(coin) = event {
                orders.push(Order::Buy { mint: coin.mint, lamports: 100_000_000, exit: Exit::default() });
            }
        }
    }

    #[test]
    fn the_replay_of_a_real_session_repeats_its_log() {
        let settings = || engine::Settings {
            slippage_bps: 1000,
            tx_cost_lamports: 1000,
            delay_slots: 1,
            delay_txs: 0,
            max_lag_ms: 1000.0,
            max_buy_lamports: 100_000_000,
            max_positions: 1,
            daily_loss_lamports: 1_000_000_000,
            idle_ms: 60_000.0,
            sell_attempts: 2,
        };
        let mint = |slot| Key([slot as u8; 32]);
        let created = |slot| {
            let time = slot as f64;
            let coin = Coin { mint: mint(slot), creator: Key([8; 32]), place: Place { slot, tx: 0 }, time };
            Input::Event(Event::Created(coin), time)
        };
        let filled = |lamports, time| {
            let receipt = Receipt::Filled { mint: mint(3), tokens: 7, sol: lamports, lamports, cost: 5000 };
            Input::Receipt(receipt, time)
        };
        let inputs = [
            created(1),
            Input::Receipt(Receipt::Expired { mint: mint(1) }, 2.0),
            created(3),
            created(4),
            filled(100_000_000, 5.0),
            Input::Stop(6.0),
            filled(90_000_000, 7.0),
        ];
        let session = Session { wallet: Key([9; 32]), day: 0, result: -1 };
        let path = std::env::temp_dir().join(format!("replay-{}.rec", std::process::id()));
        let mut recording = Writer::create(&path).unwrap();
        recording.session(&session).unwrap();
        let mut engine = Engine::real(settings(), BuyEvery, session);
        let mut notes = Vec::new();
        for input in &inputs {
            match input {
                Input::Event(event, now) => {
                    recording.write(event, *now).unwrap();
                    engine.on(event, *now, &mut notes);
                }
                Input::Receipt(receipt, now) => {
                    recording.receipt(receipt, *now).unwrap();
                    engine.receipt(receipt, *now, &mut notes);
                }
                Input::Stop(now) => {
                    recording.stop(*now).unwrap();
                    engine.stop(*now, &mut notes);
                }
            }
        }
        recording.finish().unwrap();

        let mut out = Vec::new();
        replay(settings(), BuyEvery, &path, &mut out).unwrap();
        std::fs::remove_file(&path).unwrap();
        let log: String = notes.iter().map(|note| serde_json::to_string(note).unwrap() + "\n").collect();
        assert_eq!(String::from_utf8(out).unwrap(), log);
        assert!(matches!(
            notes[..],
            [Event::Rejected { .. }, Event::Rejected { .. }, Event::Opened(_), Event::Closed { .. }]
        ));
    }

    fn cases_of(grid: Value) -> Result<Vec<(String, Value)>, String> {
        let settings = json!({ "run": { "delay": 1 }, "strategy": { "buyers": 2, "age": 1, "exit": { "age": null } } });
        cases(settings, &serde_json::from_value(grid).unwrap())
    }

    #[test]
    fn the_grid_gives_every_combination() {
        let grid = json!({ "/strategy/buyers": [3, 4], "/strategy/age": [5, 6], "/strategy/exit/age": [0.5] });
        let case = |label: &str, age, buyers| {
            let strategy = json!({ "buyers": buyers, "age": age, "exit": { "age": 0.5 } });
            (label.to_string(), json!({ "run": { "delay": 1 }, "strategy": strategy }))
        };
        let expected = [
            case("/strategy/age=5 buyers=3 /strategy/exit/age=0.5", 5, 3),
            case("/strategy/age=5 buyers=4 /strategy/exit/age=0.5", 5, 4),
            case("/strategy/age=6 buyers=3 /strategy/exit/age=0.5", 6, 3),
            case("/strategy/age=6 buyers=4 /strategy/exit/age=0.5", 6, 4),
        ];
        assert_eq!(cases_of(grid).unwrap(), expected);
    }

    #[test]
    fn a_pointer_out_of_the_strategy_settings_is_an_error() {
        let error = |pointer: &str| cases_of(json!({ pointer: [3] })).unwrap_err();
        assert_eq!(error("/strategy/buyer"), "/strategy/buyer is not in the settings");
        assert!(error("/run/delay").starts_with("/run/delay is not under /strategy/"));
    }
}
