//! Command line of a strategy: trading, replay of a recording and backtest.

use std::collections::BTreeMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::engine::strategy::Strategy;
use crate::engine::Engine;
use crate::http::BoxError;
use crate::recording::Reader;
use crate::telegram::Telegram;
use crate::{backtest, report, run};

const USAGE: &str = "usage: live <settings> | replay <settings> <file.rec> | \
                     backtest <settings> <grid> <split YYYY-MM-DD> <file.rec>...";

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
        ["live", settings] => {
            let settings: Settings<P> = read(settings)?;
            let env = |name: &str| std::env::var(name).map_err(|e| format!("{name}: {e}"));
            tokio::runtime::Runtime::new()?.block_on(async {
                let telegram = Telegram::start(&env("TELEGRAM_BOT_TOKEN")?, env("TELEGRAM_CHAT_ID")?);
                run::run(settings.run, env("SHYFT_XTOKEN")?, build(settings.strategy, telegram)).await
            })
        }
        ["replay", settings, recording] => {
            let settings: Settings<P> = read(settings)?;
            let mut engine = Engine::new(settings.run.engine, build(settings.strategy, Telegram::off()));
            let mut out = BufWriter::new(std::io::stdout().lock());
            let mut notes = Vec::new();
            for item in Reader::open(Path::new(recording))? {
                let (event, now) = item?;
                engine.on(&event, now, &mut notes);
                for note in notes.drain(..) {
                    writeln!(out, "{}", serde_json::to_string(&note)?)?;
                }
            }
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
