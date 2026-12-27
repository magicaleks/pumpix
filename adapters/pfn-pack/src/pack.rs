//! Reader of a pack: segments of a `.header` file, read whole, and a `.content` file, mapped.
//! Values are little-endian.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use memmap2::{Advice, Mmap};
use pumpix::cursor::Cursor;
use pumpix::engine::event::{Place, Trade};
use pumpix::key::Key;
use pumpix::pump::curve::Reserves;

const HEADER_SIZE: usize = 106;
const RECORD_SIZE: usize = 71;
const PROGRAM_PUMP: u8 = 1;
const FLAG_MAYHEM: u8 = 0x10;
const FLAG_CASHBACK: u8 = 0x20;
/// Flags of a coin traded on its bonding curve against SOL.
const FLAGS_SOL_CURVE: u8 = 0x03;
/// How far from a whole atomic unit a decimal amount may be: half an ulp at the size of the
/// token reserves is 0.0625.
const ATOMIC_TOLERANCE: f64 = 0.25;

pub fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub struct Header {
    pub mint: Key,
    trades: u32,
    pub first_time: f64,
    pub last_time: f64,
    /// The history starts with the purchase of the creator, and the coin is not a mayhem one.
    pub whole: bool,
    position: usize,
    size: usize,
}

impl Header {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut c = Cursor(bytes);
        c.skip(8)?;
        let position = c.f64()? as usize;
        let size = c.f64()? as usize;
        c.skip(8)?;
        let mint = Key(c.take()?);
        let [flags] = c.take()?;
        let creator_first = c.flag()?;
        let trades = c.u32()?;
        c.skip(20)?;
        let (first_time, last_time) = (c.f64()?, c.f64()?);
        let whole = creator_first && flags & FLAG_MAYHEM == 0 && trades > 0;
        Ok(Self { mint, trades, first_time, last_time, whole, position, size })
    }
}

pub struct Segment {
    path: PathBuf,
    headers: Vec<Header>,
    content: Mmap,
}

impl Segment {
    fn open(path: PathBuf) -> io::Result<Self> {
        let raw = std::fs::read(&path)?;
        if raw.len() % HEADER_SIZE != 0 {
            return Err(invalid(format!("{}: not a whole number of headers", path.display())));
        }
        let headers = raw.as_chunks::<HEADER_SIZE>().0.iter().map(|h| Header::decode(h)).collect::<io::Result<_>>()?;
        // SAFETY: a pack only grows, and what its headers point to does not change.
        let content = unsafe { Mmap::map(&File::open(path.with_extension("content"))?)? };
        // Entries are small and scattered: read-ahead would mostly load what is not needed.
        content.advise(Advice::Random)?;
        Ok(Self { path, headers, content })
    }

    pub fn content(&self, header: &Header) -> io::Result<&[u8]> {
        let content = self.content.get(header.position..header.position + header.size);
        content.ok_or_else(|| invalid(format!("{}: an entry is past the end of the content", self.path.display())))
    }
}

pub struct Pack(Vec<Segment>);

impl Pack {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let paths = std::fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect::<io::Result<Vec<_>>>()?;
        let mut headers: Vec<_> = paths.into_iter().filter(|p| p.extension().is_some_and(|e| e == "header")).collect();
        headers.sort();
        Ok(Self(headers.into_iter().map(Segment::open).collect::<io::Result<_>>()?))
    }

    /// Every coin traded since is in the pack: the earliest last trade in the oldest segment.
    pub fn covered_from(&self) -> Option<f64> {
        self.0.first()?.headers.iter().map(|h| h.last_time).min_by(f64::total_cmp)
    }

    /// One entry per coin. Older versions of an entry stay in the pack, the longest is current.
    pub fn entries(&self) -> impl Iterator<Item = (&Segment, &Header)> {
        let mut entries = BTreeMap::new();
        for segment in &self.0 {
            for header in &segment.headers {
                let current = entries.entry(header.mint).or_insert((segment, header));
                if current.1.trades < header.trades {
                    *current = (segment, header);
                }
            }
        }
        entries.into_values()
    }
}

/// Trades of one coin in the order of the pack.
pub struct Trades<'a> {
    mint: Key,
    records: &'a [[u8; RECORD_SIZE]],
}

impl<'a> Trades<'a> {
    pub fn new(mint: Key, content: &'a [u8]) -> io::Result<Self> {
        let mut c = Cursor(content);
        c.skip(4)?;
        let (count, size) = (c.u32()? as usize, c.u32()? as usize);
        if size != RECORD_SIZE {
            return Err(invalid(format!("{mint}: records of {size} bytes, expected {RECORD_SIZE}")));
        }
        let records = c.0.as_chunks().0.get(..count);
        Ok(Self { mint, records: records.ok_or_else(|| invalid(format!("{mint}: fewer than {count} records")))? })
    }
}

impl Iterator for Trades<'_> {
    type Item = io::Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        let (record, rest) = self.records.split_first()?;
        self.records = rest;
        Some(Record::decode(record, self.mint))
    }
}

pub struct Record {
    /// Place of the transaction and the ordinal of the trade, which grows within it.
    pub at: (Place, u32),
    /// Block time, Unix ms.
    pub time: f64,
    /// `None` off the SOL curve and for amounts not in whole atomic units.
    pub trade: Option<Trade>,
}

impl Record {
    fn decode(bytes: &[u8], mint: Key) -> io::Result<Self> {
        let mut c = Cursor(bytes);
        let mut wallet = [0; 32];
        wallet[..8].copy_from_slice(&c.take::<8>()?);
        let place = Place { slot: c.u32()?.into(), tx: c.u32()? };
        let ordinal = c.u32()?;
        let buy = c.take()? == [1];
        let amounts = [c.f64()? * 1e6, c.f64()? * 1e9, c.f64()? * 1e6, c.f64()? * 1e9].map(atomic);
        let [program, flags] = c.take()?;
        c.skip(8)?;
        let time = c.f64()?;
        let trade = match amounts {
            [Some(tokens), Some(sol), Some(virtual_token), Some(virtual_sol)]
                if program == PROGRAM_PUMP && flags & !FLAG_CASHBACK == FLAGS_SOL_CURVE =>
            {
                let reserves = Reserves { virtual_token, virtual_sol };
                Some(Trade { mint, wallet: Key(wallet), buy, tokens, sol, reserves, place, time })
            }
            _ => None,
        };
        Ok(Self { at: (place, ordinal), time, trade })
    }
}

fn atomic(amount: f64) -> Option<u64> {
    let whole = amount.round();
    ((0.0..9e18).contains(&whole) && (amount - whole).abs() <= ATOMIC_TOLERANCE).then_some(whole as u64)
}
