//! Input of the engine in a file, so that a run can be repeated exactly.

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::cursor::Cursor;
use crate::engine::event::{Coin, Event, Place, Receipt, Session, Trade};
use crate::key::Key;
use crate::pump::curve::Reserves;

const MAGIC: [u8; 8] = *b"SOLREC01";
const CREATED: u8 = 1;
const TRADE: u8 = 2;
const TICK: u8 = 3;
const GAP: u8 = 4;
const SESSION: u8 = 5;
const FILLED: u8 = 6;
const FAILED: u8 = 7;
const EXPIRED: u8 = 8;
const REVERTED: u8 = 9;
const STOP: u8 = 10;

/// Bytes of a record after its tag.
fn size(tag: u8) -> io::Result<usize> {
    match tag {
        CREATED => Ok(92),
        TRADE => Ok(125),
        TICK | GAP => Ok(16),
        FILLED => Ok(80),
        FAILED | REVERTED => Ok(56),
        EXPIRED => Ok(48),
        STOP => Ok(8),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, format!("unknown record {tag}"))),
    }
}

pub struct Writer(BufWriter<File>);

impl Writer {
    /// Fails if the file exists.
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create_new(path)?);
        file.write_all(&MAGIC)?;
        Ok(Self(file))
    }

    /// `now` is what the engine is given along with the event. Each tick is written through to
    /// the file with all before it.
    pub fn write(&mut self, event: &Event, now: f64) -> io::Result<()> {
        let mut record = Vec::with_capacity(126);
        let mut put = |bytes: &[u8]| record.extend_from_slice(bytes);
        match event {
            Event::Created(coin) => {
                put(&[CREATED]);
                put(&now.to_le_bytes());
                put(&coin.time.to_le_bytes());
                put(&coin.place.slot.to_le_bytes());
                put(&coin.place.tx.to_le_bytes());
                put(&coin.mint.0);
                put(&coin.creator.0);
            }
            Event::Trade(trade) => {
                put(&[TRADE]);
                put(&now.to_le_bytes());
                put(&trade.time.to_le_bytes());
                put(&trade.place.slot.to_le_bytes());
                put(&trade.place.tx.to_le_bytes());
                put(&trade.mint.0);
                put(&trade.wallet.0);
                put(&[trade.buy as u8]);
                put(&trade.tokens.to_le_bytes());
                put(&trade.sol.to_le_bytes());
                put(&trade.reserves.virtual_token.to_le_bytes());
                put(&trade.reserves.virtual_sol.to_le_bytes());
            }
            Event::Tick { time } => {
                put(&[TICK]);
                put(&now.to_le_bytes());
                put(&time.to_le_bytes());
            }
            Event::Gap { time } => {
                put(&[GAP]);
                put(&now.to_le_bytes());
                put(&time.to_le_bytes());
            }
            own => panic!("only the engine itself makes {own:?}"),
        }
        self.0.write_all(&record)?;
        if matches!(event, Event::Tick { .. }) {
            self.0.flush()?;
        }
        Ok(())
    }

    /// Marks the recording as one of a real session. Goes before all else.
    pub fn session(&mut self, session: &Session) -> io::Result<()> {
        self.0.write_all(&[SESSION])?;
        self.0.write_all(&session.wallet.0)?;
        self.0.write_all(&session.day.to_le_bytes())?;
        self.0.write_all(&session.result.to_le_bytes())
    }

    pub fn receipt(&mut self, receipt: &Receipt, now: f64) -> io::Result<()> {
        let (tag, mint, time, amounts) = match *receipt {
            Receipt::Filled { mint, tokens, sol, lamports, cost, time } => {
                (FILLED, mint, time, vec![tokens, sol, lamports, cost])
            }
            Receipt::Failed { mint, cost, time } => (FAILED, mint, time, vec![cost]),
            Receipt::Expired { mint, time } => (EXPIRED, mint, time, vec![]),
            Receipt::Reverted { mint, cost, time } => (REVERTED, mint, time, vec![cost]),
        };
        self.0.write_all(&[tag])?;
        self.0.write_all(&now.to_le_bytes())?;
        self.0.write_all(&time.to_le_bytes())?;
        self.0.write_all(&mint.0)?;
        amounts.iter().try_for_each(|amount| self.0.write_all(&amount.to_le_bytes()))
    }

    pub fn stop(&mut self, now: f64) -> io::Result<()> {
        self.0.write_all(&[STOP])?;
        self.0.write_all(&now.to_le_bytes())
    }

    /// Writes all taken so far through to the file.
    pub fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// What the engine was given, with its `now`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Input {
    Event(Event, f64),
    Receipt(Receipt, f64),
    Stop(f64),
}

/// A last record cut short by a killed writer is left out.
pub struct Reader {
    file: BufReader<File>,
    /// `None` for a recording of paper trading or of an adapter.
    pub session: Option<Session>,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = BufReader::with_capacity(1 << 20, File::open(path)?);
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} is not a recording", path.display())));
        }
        let session = if file.fill_buf()?.first() == Some(&SESSION) {
            let mut record = [0; 49];
            file.read_exact(&mut record)?;
            let mut c = Cursor(&record[1..]);
            Some(Session { wallet: Key(c.take()?), day: c.u64()?, result: i64::from_le_bytes(c.take()?) })
        } else {
            None
        };
        Ok(Self { file, session })
    }

    fn read(&mut self) -> io::Result<Input> {
        let mut tag = [0];
        self.file.read_exact(&mut tag)?;
        let mut record = [0; 125];
        let record = &mut record[..size(tag[0])?];
        self.file.read_exact(record)?;
        let mut c = Cursor(record);
        let now = c.f64()?;
        if tag[0] == STOP {
            return Ok(Input::Stop(now));
        }
        let time = c.f64()?;
        let event = match tag[0] {
            CREATED => {
                let place = Place { slot: c.u64()?, tx: c.u32()? };
                Event::Created(Coin { mint: Key(c.take()?), creator: Key(c.take()?), place, time })
            }
            TRADE => {
                let place = Place { slot: c.u64()?, tx: c.u32()? };
                Event::Trade(Trade {
                    mint: Key(c.take()?),
                    wallet: Key(c.take()?),
                    buy: c.flag()?,
                    tokens: c.u64()?,
                    sol: c.u64()?,
                    reserves: Reserves { virtual_token: c.u64()?, virtual_sol: c.u64()? },
                    place,
                    time,
                })
            }
            TICK => Event::Tick { time },
            GAP => Event::Gap { time },
            receipt => {
                let mint = Key(c.take()?);
                let receipt = match receipt {
                    FILLED => {
                        let (tokens, sol, lamports, cost) = (c.u64()?, c.u64()?, c.u64()?, c.u64()?);
                        Receipt::Filled { mint, tokens, sol, lamports, cost, time }
                    }
                    FAILED => Receipt::Failed { mint, cost: c.u64()?, time },
                    EXPIRED => Receipt::Expired { mint, time },
                    _ => Receipt::Reverted { mint, cost: c.u64()?, time },
                };
                return Ok(Input::Receipt(receipt, now));
            }
        };
        Ok(Input::Event(event, now))
    }
}

impl Iterator for Reader {
    type Item = io::Result<Input>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.read() {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => None,
            result => Some(result),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_come_back_as_written_and_a_cut_record_is_left_out() {
        let place = Place { slot: 7, tx: 9 };
        let trade = Trade {
            mint: Key([1; 32]),
            wallet: Key([2; 32]),
            buy: true,
            tokens: 3,
            sol: 4,
            reserves: Reserves { virtual_token: 5, virtual_sol: 6 },
            place,
            time: 0.1,
        };
        let events = [
            (Event::Created(Coin { mint: Key([1; 32]), creator: Key([3; 32]), place, time: 0.1 }), 0.2),
            (Event::Trade(trade), 0.3),
            (Event::Gap { time: 0.4 }, 0.5),
            (Event::Tick { time: 0.6 }, 0.7),
        ];
        let path = std::env::temp_dir().join(format!("recording-{}.rec", std::process::id()));
        let mut writer = Writer::create(&path).unwrap();
        for (event, now) in &events {
            writer.write(event, *now).unwrap();
        }
        writer.finish().unwrap();
        let read = || Reader::open(&path).unwrap().collect::<io::Result<Vec<_>>>().unwrap();
        let events = events.map(|(event, now)| Input::Event(event, now));
        let whole = read();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        let cut = read();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(whole, events);
        assert_eq!(cut, events[..3]);
    }

    #[test]
    fn a_real_session_comes_back_as_written() {
        let session = Session { wallet: Key([1; 32]), day: 2, result: -3 };
        let mint = Key([4; 32]);
        let receipts = [
            (Receipt::Filled { mint, tokens: 5, sol: 6, lamports: 7, cost: 8, time: 0.1 }, 0.2),
            (Receipt::Failed { mint, cost: 9, time: 0.3 }, 0.4),
            (Receipt::Expired { mint, time: 0.5 }, 0.6),
            (Receipt::Reverted { mint, cost: 10, time: 0.7 }, 0.8),
        ];
        let path = std::env::temp_dir().join(format!("session-{}.rec", std::process::id()));
        let mut writer = Writer::create(&path).unwrap();
        writer.session(&session).unwrap();
        for (receipt, now) in &receipts {
            writer.receipt(receipt, *now).unwrap();
        }
        writer.stop(0.9).unwrap();
        writer.write(&Event::Tick { time: 1.0 }, 1.1).unwrap();
        writer.finish().unwrap();
        let reader = Reader::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(reader.session, Some(session));
        let mut inputs = receipts.map(|(receipt, now)| Input::Receipt(receipt, now)).to_vec();
        inputs.extend([Input::Stop(0.9), Input::Event(Event::Tick { time: 1.0 }, 1.1)]);
        assert_eq!(reader.collect::<io::Result<Vec<_>>>().unwrap(), inputs);
    }
}
