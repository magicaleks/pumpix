use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::MissedTickBehavior;

use crate::engine::event::Event;
use crate::engine::strategy::Strategy;
use crate::engine::{self, Engine};
use crate::feed::{self, Update};
use crate::http::BoxError;
use crate::pump::events::Logged;
use crate::recording::Writer;

const TICK: Duration = Duration::from_millis(100);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Yellowstone gRPC endpoint.
    pub endpoint: String,
    /// Every start writes here, under its Unix ms, `.jsonl` with positions and refused orders
    /// and `.rec` with all the engine was given.
    pub dir: PathBuf,
    pub engine: engine::Settings,
}

pub fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock after 1970").as_secs_f64() * 1e3
}

/// Trades until the feed fails; `token` opens the gRPC endpoint.
pub async fn run<S: Strategy>(settings: Settings, token: String, strategy: S) -> Result<(), BoxError> {
    std::fs::create_dir_all(&settings.dir)?;
    let start = now_ms() as u64;
    let mut log = File::create_new(settings.dir.join(format!("{start}.jsonl")))?;
    let mut recording = Writer::create(&settings.dir.join(format!("{start}.rec")))?;
    let mut engine = Engine::new(settings.engine, strategy);
    let (updates, mut feed) = unbounded_channel();
    let stream = tokio::spawn(feed::run(settings.endpoint, token, None, updates));
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut notes = Vec::new();
    loop {
        let event = tokio::select! {
            biased;
            _ = tick.tick() => Event::Tick { time: now_ms() },
            update = feed.recv() => match update {
                Some(Update::Logged(Logged::Created { coin, .. })) => Event::Created(coin),
                Some(Update::Logged(Logged::Trade(trade))) => Event::Trade(trade),
                Some(Update::Gap { time }) => Event::Gap { time },
                Some(Update::Landed(_)) => unreachable!("no wallet is followed"),
                None => break,
            },
        };
        let now = now_ms();
        recording.write(&event, now)?;
        engine.on(&event, now, &mut notes);
        for note in notes.drain(..) {
            writeln!(log, "{}", serde_json::to_string(&note)?)?;
        }
    }
    recording.finish()?;
    Ok(stream.await??)
}
