//! Input events of the engine in a file, so that a run can be repeated exactly.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::cursor::Cursor;
use crate::engine::event::{Coin, Event, Place, Trade};
use crate::key::Key;
use crate::pump::curve::Reserves;

const MAGIC: [u8; 8] = *b"SOLREC01";
const CREATED: u8 = 1;
const TRADE: u8 = 2;
const TICK: u8 = 3;
const GAP: u8 = 4;

/// Bytes of a record after its tag.
fn size(tag: u8) -> io::Result<usize> {
    match tag {
        CREATED => Ok(92),
        TRADE => Ok(125),
        TICK | GAP => Ok(16),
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

    pub fn finish(mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Events with their `now`. A last record cut short by a killed writer is left out.
pub struct Reader(BufReader<File>);

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = BufReader::with_capacity(1 << 20, File::open(path)?);
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} is not a recording", path.display())));
        }
        Ok(Self(file))
    }

    fn read(&mut self) -> io::Result<(Event, f64)> {
        let mut tag = [0];
        self.0.read_exact(&mut tag)?;
        let mut record = [0; 125];
        let record = &mut record[..size(tag[0])?];
        self.0.read_exact(record)?;
        let mut c = Cursor(record);
        let now = c.f64()?;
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
            _ => Event::Gap { time },
        };
        Ok((event, now))
    }
}

impl Iterator for Reader {
    type Item = io::Result<(Event, f64)>;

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
        let whole = read();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        let cut = read();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(whole, events);
        assert_eq!(cut, events[..3]);
    }
}
