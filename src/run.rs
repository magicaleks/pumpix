use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::future::pending;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tokio::signal::ctrl_c;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::MissedTickBehavior;

use crate::desk::Desk;
use crate::engine::event::{Event, Session};
use crate::engine::strategy::Strategy;
use crate::engine::{self, Engine, DAY_MS};
use crate::feed::{self, Update};
use crate::http::BoxError;
use crate::key::Key;
use crate::pump::events::Logged;
use crate::recording::{Input, Reader, Writer};
use crate::rpc::Rpc;
use crate::solana::Keypair;
use crate::trade;

pub(crate) const TICK: Duration = Duration::from_millis(100);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Yellowstone gRPC endpoint.
    pub endpoint: String,
    /// Every start writes here, under its Unix ms, `.jsonl` with positions and refused orders
    /// and `.rec` with all the engine was given.
    pub dir: PathBuf,
    pub engine: engine::Settings,
    /// Only trading for real needs it.
    pub trade: Option<trade::Settings>,
}

/// What it takes to trade for real.
pub struct Real {
    pub settings: trade::Settings,
    pub wallet: Keypair,
    pub rpc: Rpc,
}

pub fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock after 1970").as_secs_f64() * 1e3
}

/// The engine and the files it is recorded in.
struct Recorded<S> {
    engine: Engine<S>,
    recording: Writer,
    log: File,
    notes: Vec<Event>,
}

impl<S: Strategy> Recorded<S> {
    fn take(&mut self, input: Input) -> io::Result<()> {
        let Self { engine, recording, log, notes } = self;
        match &input {
            Input::Event(event, now) => {
                recording.write(event, *now)?;
                engine.on(event, *now, notes);
            }
            Input::Receipt(receipt, now) => {
                recording.receipt(receipt, *now)?;
                engine.receipt(receipt, *now, notes);
            }
            Input::Stop(now) => {
                recording.stop(*now)?;
                engine.stop(*now, notes);
            }
        }
        if notes.is_empty() {
            return Ok(());
        }
        recording.flush()?;
        for note in notes.drain(..) {
            log.write_all((serde_json::to_string(&note)? + "\n").as_bytes())?;
        }
        Ok(())
    }
}

/// Trades on paper without `real` until the feed fails. For real a failed feed, an unusual
/// failure or a signal stops trading, and the run goes on until all is sold. `token` opens the
/// gRPC endpoint.
pub async fn run<S: Strategy>(
    settings: Settings,
    token: String,
    strategy: S,
    real: Option<Real>,
) -> Result<(), BoxError> {
    let Settings { endpoint, dir, engine, .. } = settings;
    std::fs::create_dir_all(&dir)?;
    let (mut desk, session, _lock) = match real {
        None => (None, None, None),
        Some(Real { settings, wallet, rpc }) => {
            let lock = File::create(dir.join("lock"))?;
            lock.try_lock().map_err(|e| format!("another process trades in {}: {e}", dir.display()))?;
            let wallet_key = wallet.public;
            let desk = Desk::open(settings, &engine, wallet, rpc).await?;
            let day = (now_ms() / DAY_MS) as u64;
            let session = Session { wallet: wallet_key, day, result: result_of(day, &dir)? };
            desk.check_balance(&engine, session.result).await?;
            (Some(desk), Some(session), Some(lock))
        }
    };

    let start = now_ms() as u64;
    let mut recording = Writer::create(&dir.join(format!("{start}.rec")))?;
    if let Some(session) = &session {
        recording.session(session)?;
    }
    // A log never lies next to a recording that does not tell whose it is.
    recording.flush()?;
    let log = File::create_new(dir.join(format!("{start}.jsonl")))?;
    let engine = match session {
        Some(session) => Engine::real(engine, strategy, session),
        None => Engine::new(engine, strategy),
    };
    let mut recorded = Recorded { engine, recording, log, notes: Vec::new() };

    let (updates, mut feed) = unbounded_channel();
    let stream = tokio::spawn(feed::run(endpoint, token, session.map(|s| s.wallet), updates));
    let mut stream = pin!(async { Ok::<(), BoxError>(stream.await??) });
    let mut fed = true;
    let mut signal = pin!(stop_signal());
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut stopped = false;
    let mut fault: Option<BoxError> = None;
    loop {
        let mut faults: Vec<BoxError> = Vec::new();
        let mut event = None;
        let mut stop = false;
        tokio::select! {
            biased;
            result = &mut signal, if desk.is_some() && !stopped => {
                result?;
                stop = true;
            }
            _ = tick.tick() => event = Some(Event::Tick { time: now_ms() }),
            result = async {
                match &mut desk {
                    Some(desk) => desk.answer().await,
                    None => pending().await,
                }
            } => result?,
            update = feed.recv(), if fed => match update {
                Some(update) => {
                    if let Some(desk) = &mut desk {
                        desk.see(&update);
                    }
                    event = match update {
                        Update::Logged(Logged::Created { coin, .. }) => Some(Event::Created(coin)),
                        Update::Logged(Logged::Trade(trade)) => Some(Event::Trade(trade)),
                        Update::Gap { time } => Some(Event::Gap { time }),
                        Update::Landed(_) => None,
                    };
                }
                None => {
                    let failure = stream.as_mut().await.expect_err("the feed ends only by failing");
                    let Some(desk) = &mut desk else {
                        recorded.recording.finish()?;
                        return Err(failure);
                    };
                    fed = false;
                    desk.trader.watched = false;
                    faults.push(failure);
                }
            },
        }
        let now = now_ms();
        if let Some(event) = event {
            recorded.take(Input::Event(event, now))?;
        }
        let Some(desk) = &mut desk else { continue };
        let (receipts, failures) = desk.trader.settle(now)?;
        faults.extend(failures.into_iter().map(BoxError::from));
        for receipt in receipts {
            recorded.take(Input::Receipt(receipt, now))?;
        }
        for failure in faults {
            eprintln!("[trade] {failure}");
            fault.get_or_insert(failure);
            stop = true;
        }
        if stop && !stopped {
            eprintln!("[trade] stopping once all is sold");
            stopped = true;
            recorded.take(Input::Stop(now))?;
        }
        desk.send(recorded.engine.orders(), now);
        if stopped && recorded.engine.idle() && desk.trader.idle() {
            break;
        }
    }
    recorded.recording.finish()?;
    fault.map_or(Ok(()), Err)
}

async fn stop_signal() -> io::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[derive(Deserialize)]
struct Held {
    mint: Key,
    cost: u64,
    opened: f64,
}

/// A line of a log.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Note {
    Opened(Held),
    Closed { position: Held, pnl: i64, time: f64 },
    Abandoned { position: Held, pnl: i64, time: f64 },
    Rejected { cost: u64, time: f64 },
}

/// Result of a UTC day by the logs of the real sessions in `dir`, lamports. What a killed session
/// left open counts as lost.
fn result_of(day: u64, dir: &Path) -> Result<i64, BoxError> {
    let of_day = |time: f64| (time / DAY_MS) as u64 == day;
    let mut result = 0;
    for entry in std::fs::read_dir(dir)? {
        let log = entry?.path();
        let recording = log.with_extension("rec");
        if log.extension() != Some(OsStr::new("jsonl")) || !recording.exists() {
            continue;
        }
        let named = |e: io::Error| format!("{}: {e}", recording.display());
        if Reader::open(&recording).map_err(named)?.session.is_none() {
            continue;
        }
        let mut held = HashMap::new();
        for line in std::fs::read_to_string(&log)?.lines() {
            match serde_json::from_str(line).map_err(|e| format!("{}: {e}", log.display()))? {
                Note::Opened(position) => {
                    held.insert(position.mint, position);
                }
                Note::Closed { position, pnl, time } | Note::Abandoned { position, pnl, time } => {
                    held.remove(&position.mint);
                    if of_day(time) {
                        result += pnl;
                    }
                }
                Note::Rejected { cost, time } if of_day(time) => result -= cost as i64,
                Note::Rejected { .. } => {}
            }
        }
        result -= held.values().filter(|h| of_day(h.opened)).map(|h| h.cost as i64).sum::<i64>();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::event::{Position, Reason, Reject};
    use crate::engine::strategy::Exit;

    #[test]
    fn the_result_of_a_day_is_that_of_all_its_real_sessions() {
        const DAY: u64 = 3;
        let time = |day: u64| (day as f64 + 0.5) * DAY_MS;
        let position = |mint, cost, day| {
            let (mint, exit, opened) = (Key([mint; 32]), Exit::default(), time(day));
            Position { mint, tokens: 1, cost, price: 1.0, peak: 1.0, exit, opened }
        };
        let closed = |position, pnl, day| Event::Closed { position, pnl, reason: Reason::Take, time: time(day) };
        let rejected =
            |cost, day| Event::Rejected { mint: Key([9; 32]), reject: Reject::Slippage, cost, time: time(day) };
        let (a, b, c) = (position(1, 1000, 2), position(2, 2000, DAY), position(3, 4000, 2));
        let across_midnight = [
            rejected(1, 2),
            Event::Opened(a),
            closed(a, -300, DAY),
            Event::Opened(b),
            Event::Abandoned { position: b, pnl: -2010, time: time(DAY) },
            rejected(5, DAY),
        ];
        let killed = [Event::Opened(b), closed(b, 70, DAY), Event::Opened(b), Event::Opened(c)];
        let paper = [Event::Opened(b), closed(b, 1_000_000, DAY)];

        let dir = std::env::temp_dir().join(format!("result-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for (name, real, notes) in [("1", true, &across_midnight[..]), ("2", true, &killed), ("3", false, &paper)] {
            let mut recording = Writer::create(&dir.join(name).with_extension("rec")).unwrap();
            if real {
                recording.session(&Session { wallet: Key([8; 32]), day: 2, result: -7 }).unwrap();
            }
            recording.finish().unwrap();
            let log: String = notes.iter().map(|note| serde_json::to_string(note).unwrap() + "\n").collect();
            std::fs::write(dir.join(name).with_extension("jsonl"), log).unwrap();
        }
        let result = result_of(DAY, &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result.unwrap(), -300 - 2010 - 5 + 70 - 2000);
    }
}
