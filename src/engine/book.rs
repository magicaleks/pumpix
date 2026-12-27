use std::collections::hash_map::{Entry, HashMap};
use std::collections::HashSet;

use crate::engine::event::{Event, Place, Position, Reason, Reject};
use crate::key::Key;
use crate::pump::curve::Reserves;

pub(super) struct Curve {
    /// `None` from a gap to the next trade.
    pub reserves: Option<Reserves>,
    /// Time of the last trade or gap.
    seen: f64,
    /// Of the last trade.
    place: Place,
    /// Slot of the creation.
    pub created: u64,
    /// Not to be bought again: some of its trades are lost or a position in it was abandoned.
    pub closed: bool,
}

#[derive(PartialEq)]
pub(super) enum Stage {
    Open,
    Selling,
    /// The last sale failed.
    Retry(Reason),
}

pub(super) struct Holding {
    pub position: Position,
    pub stage: Stage,
    pub failures: u32,
}

impl Holding {
    /// `price` is `None` when only time has passed.
    fn exit(&self, price: Option<f64>, time: f64) -> Option<Reason> {
        match self.stage {
            Stage::Open => {}
            Stage::Selling => return None,
            Stage::Retry(reason) => return Some(reason),
        }
        let Position { price: entry, peak, exit, opened, .. } = self.position;
        let fell = |from: f64, share: Option<f64>| price.zip(share).is_some_and(|(p, s)| p <= from * (1.0 - s));
        if fell(entry, exit.stop) {
            Some(Reason::Stop)
        } else if fell(peak, exit.trailing) {
            Some(Reason::Trailing)
        } else if price.zip(exit.take).is_some_and(|(p, s)| p >= entry * (1.0 + s)) {
            Some(Reason::Take)
        } else if exit.timeout_ms.is_some_and(|timeout| time - opened >= timeout) {
            Some(Reason::Timeout)
        } else {
            None
        }
    }
}

/// Coins seen from their creation on and our positions.
#[derive(Default)]
pub struct Book {
    pub(super) coins: HashMap<Key, Curve>,
    /// Coins with a buy in flight.
    pub(super) buying: Vec<Key>,
    pub(super) holdings: Vec<Holding>,
    /// A creation comes again when its block was rolled back.
    dropped: HashSet<Key>,
}

impl Book {
    /// `None` for an unknown coin and for a held one that has not traded since a gap.
    pub fn reserves(&self, mint: &Key) -> Option<Reserves> {
        self.coins.get(mint)?.reserves
    }

    pub fn position(&self, mint: &Key) -> Option<&Position> {
        self.holding(mint).map(|h| &h.position)
    }

    pub(super) fn holding(&self, mint: &Key) -> Option<&Holding> {
        self.holdings.iter().find(|h| h.position.mint == *mint)
    }

    pub(super) fn holding_mut(&mut self, mint: &Key) -> Option<&mut Holding> {
        self.holdings.iter_mut().find(|h| h.position.mint == *mint)
    }

    pub fn positions(&self) -> impl Iterator<Item = &Position> {
        self.holdings.iter().map(|h| &h.position)
    }

    /// `false` for a trade of an unknown coin, for what is older than the coin's last trade and
    /// for a repeated creation.
    pub(super) fn take(&mut self, event: &Event) -> bool {
        match event {
            Event::Created(coin) => {
                if self.dropped.contains(&coin.mint) {
                    return false;
                }
                let Entry::Vacant(entry) = self.coins.entry(coin.mint) else { return false };
                let (seen, place) = (coin.time, coin.place);
                let reserves = Some(Reserves::FRESH);
                entry.insert(Curve { reserves, seen, place, created: place.slot, closed: false });
            }
            Event::Trade(trade) => {
                let curve = self.coins.get_mut(&trade.mint).filter(|c| c.place <= trade.place);
                let Some(curve) = curve else { return false };
                curve.place = trade.place;
                curve.closed |= trade.before() != curve.reserves;
                curve.reserves = Some(trade.reserves);
                curve.seen = trade.time;
                if let Some(holding) = self.holding_mut(&trade.mint) {
                    holding.position.peak = holding.position.peak.max(trade.reserves.price());
                }
            }
            Event::Gap { time } => {
                self.coins.values_mut().for_each(|c| *c = Curve { reserves: None, seen: *time, closed: true, ..*c });
            }
            Event::Opened(position) => {
                self.buying.retain(|m| *m != position.mint);
                self.holdings.push(Holding { position: *position, stage: Stage::Open, failures: 0 });
            }
            Event::Rejected { mint, reject: Reject::Slippage | Reject::Gap, .. } => self.buying.retain(|m| m != mint),
            Event::Closed { position, .. } => self.holdings.retain(|h| h.position.mint != position.mint),
            Event::Abandoned { position, .. } => {
                self.holdings.retain(|h| h.position.mint != position.mint);
                self.coins.get_mut(&position.mint).expect("a held coin stays in the book").closed = true;
            }
            Event::Dropped { mint, .. } => {
                self.dropped.insert(*mint);
            }
            Event::Tick { .. } | Event::Rejected { .. } => {}
        }
        true
    }

    /// Positions to sell after `event`.
    pub(super) fn exits(&self, event: &Event) -> Vec<(Key, Reason)> {
        let (trade, time) = match event {
            Event::Trade(trade) => (Some(trade), trade.time),
            Event::Tick { time } => (None, *time),
            _ => return Vec::new(),
        };
        let price = trade.map(|t| t.reserves.price());
        self.holdings
            .iter()
            .filter(|h| trade.is_none_or(|t| t.mint == h.position.mint))
            .filter_map(|h| Some((h.position.mint, h.exit(price, time)?)))
            .collect()
    }

    /// Held coins that have not traded for `idle_ms` since a gap.
    pub(super) fn lost(&self, time: f64, idle_ms: f64) -> Vec<Key> {
        let lost = |mint: &Key| self.coins[mint].reserves.is_none() && time - self.coins[mint].seen >= idle_ms;
        self.positions().map(|p| p.mint).filter(lost).collect()
    }

    /// Forgets the coins that cannot be traded any more or are idle, and returns them.
    pub(super) fn sweep(&mut self, time: f64, idle_ms: f64) -> Vec<Key> {
        let Self { coins, buying, holdings, .. } = self;
        let dropped = coins.extract_if(|mint, curve| {
            (curve.closed || curve.reserves.is_some_and(|r| r.real_token() == 0) || time - curve.seen >= idle_ms)
                && !buying.contains(mint)
                && !holdings.iter().any(|h| h.position.mint == *mint)
        });
        let mut dropped: Vec<Key> = dropped.map(|(mint, _)| mint).collect();
        // The order of the map differs from run to run.
        dropped.sort_unstable();
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::strategy::Exit;

    #[test]
    fn exits_go_stop_trailing_take_timeout() {
        let exit = Exit { stop: Some(0.2), take: Some(0.5), trailing: Some(0.3), timeout_ms: Some(1000.0) };
        let reason = |price, peak, time| {
            let position = Position { mint: Key([1; 32]), tokens: 1, cost: 1, price: 100.0, peak, exit, opened: 500.0 };
            Holding { position, stage: Stage::Open, failures: 0 }.exit(price, time)
        };
        assert_eq!(reason(Some(79.0), 200.0, 1500.0), Some(Reason::Stop));
        assert_eq!(reason(Some(160.0), 250.0, 1500.0), Some(Reason::Trailing));
        assert_eq!(reason(Some(160.0), 160.0, 1500.0), Some(Reason::Take));
        assert_eq!(reason(Some(100.0), 100.0, 1500.0), Some(Reason::Timeout));
        assert_eq!(reason(None, 250.0, 1500.0), Some(Reason::Timeout));
        assert_eq!(reason(Some(100.0), 100.0, 1499.0), None);
    }
}
