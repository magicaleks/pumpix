//! Trading core: one event in, the engine's own events out. Reads no clock and does no IO, so
//! recorded events repeat a run exactly.

pub mod book;
pub mod event;
pub mod paper;
pub mod strategy;

use std::collections::VecDeque;

use serde::Deserialize;

use crate::engine::book::{Book, Holding, Stage};
use crate::engine::event::{Event, Position, Reason, Receipt, Reject, Session, Trade};
use crate::engine::paper::Paper;
use crate::engine::strategy::{Exit, Order, Strategy};
use crate::key::Key;
use crate::pump::curve;

pub const DAY_MS: f64 = 86_400_000.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// How much more than ordered a buy may cost.
    pub slippage_bps: u64,
    /// On paper: cost of one transaction, landed or failed.
    pub tx_cost_lamports: u64,
    /// On paper: slots from the event behind an order to its landing.
    pub delay_slots: u64,
    /// On paper: transactions to skip in the landing slot.
    pub delay_txs: u32,
    /// The oldest event a buy may answer.
    pub max_lag_ms: f64,
    pub max_buy_lamports: u64,
    /// Buys in flight count too.
    pub max_positions: usize,
    /// Loss of a UTC day that stops buys until the next one.
    pub daily_loss_lamports: u64,
    /// Time without trades after which a coin is dropped, or after a gap a position is given up
    /// on paper and sold for real.
    pub idle_ms: f64,
    /// Failed sales after which a position is abandoned.
    pub sell_attempts: u32,
}

/// A transaction to make.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tx {
    /// `limit` is the most to pay, lamports with fees.
    Buy {
        mint: Key,
        tokens: u64,
        limit: u64,
    },
    Sell {
        mint: Key,
        tokens: u64,
    },
}

impl Tx {
    pub fn mint(&self) -> Key {
        let (Self::Buy { mint, .. } | Self::Sell { mint, .. }) = *self;
        mint
    }
}

enum Execution {
    Paper(Paper),
    /// `orders` are not yet taken by `Engine::orders`.
    Real {
        wallet: Key,
        orders: Vec<Tx>,
    },
}

pub struct Engine<S> {
    settings: Settings,
    strategy: S,
    book: Book,
    execution: Execution,
    /// Events to handle before the next landing or input event.
    queue: VecDeque<Event>,
    /// Coins refused during the current input event.
    refused: Vec<Key>,
    /// Time of the current input event.
    time: f64,
    late: bool,
    /// On paper: time of the last trade or creation. Without them the stream may be down.
    heard: f64,
    /// UTC day since the epoch and its realized result.
    day: u64,
    result: i64,
    stopped: bool,
}

impl<S: Strategy> Engine<S> {
    /// Trades on paper.
    pub fn new(settings: Settings, strategy: S) -> Self {
        Self {
            execution: Execution::Paper(Paper::new(&settings)),
            settings,
            strategy,
            book: Book::default(),
            queue: VecDeque::new(),
            refused: Vec::new(),
            time: 0.0,
            late: false,
            heard: 0.0,
            day: 0,
            result: 0,
            stopped: false,
        }
    }

    /// Trades for real: every transaction of `orders` is to be answered by `receipt`.
    pub fn real(settings: Settings, strategy: S, Session { wallet, day, result }: Session) -> Self {
        let execution = Execution::Real { wallet, orders: Vec::new() };
        Self { execution, day, result, ..Self::new(settings, strategy) }
    }

    /// Takes an event of the stream or a tick. `now` is Unix ms; the engine's own events,
    /// except `Dropped`, are added to `notes`.
    pub fn on(&mut self, event: &Event, now: f64, notes: &mut Vec<Event>) {
        let (time, place) = match *event {
            Event::Created(coin) => (coin.time, Some(coin.place)),
            Event::Trade(trade) => (trade.time, Some(trade.place)),
            Event::Tick { time } | Event::Gap { time } => (time, None),
            own => panic!("only the engine itself makes {own:?}"),
        };
        self.begin(time, now);
        if let Some(place) = place {
            self.heard = time;
            if let Execution::Paper(paper) = &mut self.execution {
                for receipt in paper.settle(place, &mut self.book) {
                    self.land(&receipt, notes);
                }
            }
        }
        match *event {
            Event::Trade(t) => {
                let reserves = match &self.execution {
                    Execution::Paper(paper) => paper.with_ours(&t.mint, t.reserves),
                    Execution::Real { .. } => t.reserves,
                };
                self.handle(Event::Trade(Trade { reserves, ..t }), notes);
            }
            Event::Gap { .. } => {
                self.handle(*event, notes);
                if let Execution::Paper(paper) = &mut self.execution {
                    for mint in paper.cancel_buys() {
                        self.book.buying.remove(&mint);
                        self.handle(Event::Rejected { mint, reject: Reject::Gap, cost: 0, time }, notes);
                    }
                }
                self.sweep(notes);
            }
            Event::Tick { .. } => {
                self.handle(*event, notes);
                let time = match self.execution {
                    Execution::Paper(_) => self.heard,
                    Execution::Real { .. } => time,
                };
                for mint in self.book.lost(time, self.settings.idle_ms) {
                    match self.execution {
                        Execution::Paper(_) => {
                            let event = self.abandon(&mint);
                            self.handle(event, notes);
                        }
                        Execution::Real { .. } => self.sell(mint, Reason::Timeout),
                    }
                }
                self.sweep(notes);
            }
            _ => self.handle(*event, notes),
        }
    }

    /// Takes what became of a real order. `now` and `notes` as in `on`.
    pub fn receipt(&mut self, receipt: &Receipt, now: f64, notes: &mut Vec<Event>) {
        self.begin(now, now);
        self.land(receipt, notes);
    }

    /// Sells all positions, also those that open later, and refuses buys from now on.
    pub fn stop(&mut self, now: f64, notes: &mut Vec<Event>) {
        self.begin(now, now);
        self.stopped = true;
        let held: Vec<Key> = self.book.positions().map(|p| p.mint).collect();
        for mint in held {
            self.sell(mint, Reason::Stopped);
        }
        self.drain(notes);
    }

    /// Takes the real transactions ordered since the last call.
    pub fn orders(&mut self) -> Vec<Tx> {
        match &mut self.execution {
            Execution::Paper(_) => Vec::new(),
            Execution::Real { orders, .. } => std::mem::take(orders),
        }
    }

    /// Whether there are no positions and no buys in flight.
    pub fn idle(&self) -> bool {
        self.book.buying.is_empty() && self.book.holdings.is_empty()
    }

    fn begin(&mut self, time: f64, now: f64) {
        self.time = time;
        self.late = now - time > self.settings.max_lag_ms;
        self.refused.clear();
        let day = (time / DAY_MS) as u64;
        if day > self.day {
            self.day = day;
            self.result = 0;
        }
    }

    /// Open positions and what each would bring if sold now, net of all costs.
    pub fn open(&self) -> impl Iterator<Item = (Position, i64)> + '_ {
        self.book.holdings.iter().map(|h| {
            let reserves = self.book.reserves(&h.position.mint).filter(|r| r.real_token() > 0);
            let value = reserves.map_or(0, |r| curve::sell(h.position.tokens, r, false).lamports);
            (h.position, value as i64 - (h.spent + self.settings.tx_cost_lamports) as i64)
        })
    }

    /// Books the result of a transaction.
    fn land(&mut self, receipt: &Receipt, notes: &mut Vec<Event>) {
        let time = self.time;
        let (mint, cost, reject) = match *receipt {
            Receipt::Filled { mint, tokens, sol, lamports, cost, .. } => {
                let event = if let Some(exit) = self.book.buying.remove(&mint) {
                    let price = sol as f64 / tokens as f64;
                    let peak = self.book.reserves(&mint).map_or(price, |r| r.price());
                    let position = Position { mint, tokens, cost: lamports, price, peak, exit, opened: time };
                    let spent = lamports + cost;
                    self.book.holdings.push(Holding { position, stage: Stage::Open, failures: 0, spent });
                    Event::Opened(position)
                } else {
                    let holding = self.book.holding(&mint).expect("a position being sold is held");
                    let Stage::Selling(reason) = holding.stage else { panic!("{mint} was not being sold") };
                    let position = holding.position;
                    let pnl = lamports as i64 - (holding.spent + cost) as i64;
                    self.result += pnl;
                    Event::Closed { position, pnl, reason, time }
                };
                return self.handle(event, notes);
            }
            Receipt::Reverted { mint, cost, .. } => {
                // It may have been given up meanwhile, its curve complete.
                let Some(holding) = self.book.holding_mut(&mint) else { return };
                holding.spent = cost;
                if !matches!(holding.stage, Stage::Selling(_)) {
                    let event = self.abandon(&mint);
                    self.handle(event, notes);
                }
                return;
            }
            Receipt::Failed { mint, cost, .. } => (mint, cost, Reject::Slippage),
            Receipt::Expired { mint, .. } => (mint, 0, Reject::Expired),
        };
        let event = if self.book.buying.remove(&mint).is_some() {
            self.result -= cost as i64;
            Event::Rejected { mint, reject, cost, time }
        } else {
            let holding = self.book.holding_mut(&mint).expect("a position being sold is held");
            let Stage::Selling(reason) = holding.stage else { panic!("{mint} was not being sold") };
            holding.spent += cost;
            holding.failures += 1;
            if matches!(self.execution, Execution::Paper(_)) && holding.failures < self.settings.sell_attempts {
                holding.stage = Stage::Retry(reason);
                return;
            }
            self.abandon(&mint)
        };
        self.handle(event, notes);
    }

    /// Gives a position up as lost.
    fn abandon(&mut self, mint: &Key) -> Event {
        if let Execution::Paper(paper) = &mut self.execution {
            paper.forget(mint);
        }
        let holding = self.book.holding_mut(mint).expect("only a held position is given up");
        holding.stage = Stage::Lost;
        let (position, pnl) = (holding.position, -(holding.spent as i64));
        self.result += pnl;
        Event::Abandoned { position, pnl, time: self.time }
    }

    /// Coins go last, so that nothing about a coin comes after its `Dropped`.
    fn sweep(&mut self, notes: &mut Vec<Event>) {
        for mint in self.book.sweep(self.time, self.settings.idle_ms) {
            self.handle(Event::Dropped { mint, time: self.time }, notes);
        }
    }

    fn handle(&mut self, event: Event, notes: &mut Vec<Event>) {
        self.queue.push_back(event);
        self.drain(notes);
    }

    /// Passes the events of the queue and all they entail to the book, the exit rules and the
    /// strategy. The strategy does not see trades of coins the book does not know, nor real
    /// trades of our own.
    ///
    /// A coin is refused at most once per input event: later refusals are silent, so a
    /// strategy that answers `Rejected` with the same order does not loop.
    fn drain(&mut self, notes: &mut Vec<Event>) {
        while let Some(event) = self.queue.pop_front() {
            if !self.book.take(&event) {
                continue;
            }
            if matches!(
                event,
                Event::Opened(_) | Event::Closed { .. } | Event::Abandoned { .. } | Event::Rejected { .. }
            ) {
                notes.push(event);
            }
            if let (Event::Trade(Trade { mint, .. }) | Event::Opened(Position { mint, .. }), Execution::Real { .. }) =
                (event, &self.execution)
            {
                let complete = self.book.reserves(&mint).is_some_and(|r| r.real_token() == 0);
                // Such a curve buys nothing back. A sale in flight is decided by its receipt.
                if complete && self.book.holding(&mint).is_some_and(|h| matches!(h.stage, Stage::Open)) {
                    let event = self.abandon(&mint);
                    self.queue.push_back(event);
                }
            }
            match (event, &self.execution) {
                (Event::Trade(t), Execution::Real { wallet, .. }) if t.wallet == *wallet => continue,
                (Event::Opened(position), _) if self.stopped => self.sell(position.mint, Reason::Stopped),
                _ => {}
            }
            for (mint, reason) in self.book.exits(&event) {
                self.sell(mint, reason);
            }
            let mut orders = Vec::new();
            self.strategy.on_event(&event, &self.book, &mut orders);
            for order in orders {
                match order {
                    Order::Sell { mint } => self.sell(mint, Reason::Strategy),
                    Order::Buy { mint, lamports, exit } => {
                        let Err(reject) = self.buy(mint, lamports, exit) else { continue };
                        if !self.refused.contains(&mint) {
                            self.refused.push(mint);
                            self.queue.push_back(Event::Rejected { mint, reject, cost: 0, time: self.time });
                        }
                    }
                }
            }
        }
    }

    fn buy(&mut self, mint: Key, lamports: u64, exit: Exit) -> Result<(), Reject> {
        if self.stopped {
            return Err(Reject::Stopped);
        }
        let curve = self.book.coins.get(&mint).filter(|c| !c.closed);
        let reserves = curve.and_then(|c| c.reserves).filter(|r| r.real_token() > 0).ok_or(Reject::UnknownCoin)?;
        if self.book.buying.contains_key(&mint) || self.book.position(&mint).is_some() {
            return Err(Reject::Held);
        }
        if self.late {
            return Err(Reject::Late);
        }
        let tokens = curve::tokens_for(lamports, reserves);
        let limit = (lamports as u128 * (10_000 + self.settings.slippage_bps) as u128 / 10_000) as u64;
        if lamports > self.settings.max_buy_lamports
            || curve::last_buy(tokens, reserves).is_none_or(|last| last.lamports <= limit)
        {
            return Err(Reject::Size);
        }
        if self.book.buying.len() + self.book.holdings.len() >= self.settings.max_positions {
            return Err(Reject::Positions);
        }
        if self.result.min(0).unsigned_abs() >= self.settings.daily_loss_lamports {
            return Err(Reject::DailyLoss);
        }
        self.book.buying.insert(mint, exit);
        let tx = Tx::Buy { mint, tokens, limit };
        match &mut self.execution {
            Execution::Paper(paper) => paper.send(tx),
            Execution::Real { orders, .. } => orders.push(tx),
        }
        Ok(())
    }

    fn sell(&mut self, mint: Key, reason: Reason) {
        let holding = self.book.holding_mut(&mint).filter(|h| !matches!(h.stage, Stage::Selling(_) | Stage::Lost));
        let Some(holding) = holding else { return };
        holding.stage = Stage::Selling(reason);
        let tx = Tx::Sell { mint, tokens: holding.position.tokens };
        match &mut self.execution {
            Execution::Paper(paper) => paper.send(tx),
            Execution::Real { orders, .. } => orders.push(tx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::event::{Coin, Place};
    use crate::pump::curve::Reserves;

    const A: Key = Key([1; 32]);
    const B: Key = Key([2; 32]);
    const FRESH: Reserves = Reserves::FRESH;
    const UP_7: Reserves = Reserves { virtual_token: 1_038_387_096_774_193, virtual_sol: 31_000_000_000 };
    const UP_14: Reserves = Reserves { virtual_token: 1_005_937_500_000_000, virtual_sol: 32_000_000_000 };
    const LAST_TOKEN: Reserves = Reserves { virtual_token: 279_900_000_000_001, virtual_sol: 115_005_359_056 };
    const DONE: Reserves = Reserves { virtual_token: 279_900_000_000_000, virtual_sol: 115_005_359_057 };
    const SLOT_MS: f64 = 400.0;
    const OURS: Key = Key([9; 32]);
    /// What an order of 0.1 SOL gives at `FRESH`, and the curve after it.
    const TOKENS: u64 = 3_520_918_746_848;
    const BOUGHT: Reserves = Reserves { virtual_token: 1_069_479_081_253_152, virtual_sol: 30_098_765_432 };

    struct Script<F> {
        act: F,
        seen: Vec<Event>,
    }

    impl<F: Fn(&Event) -> Option<Order>> Strategy for Script<F> {
        fn on_event(&mut self, event: &Event, _: &Book, orders: &mut Vec<Order>) {
            self.seen.push(*event);
            orders.extend((self.act)(event));
        }
    }

    fn settings() -> Settings {
        Settings {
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
        }
    }

    fn engine<F: Fn(&Event) -> Option<Order>>(settings: Settings, act: F) -> Engine<Script<F>> {
        Engine::new(settings, Script { act, seen: Vec::new() })
    }

    fn feed<S: Strategy>(engine: &mut Engine<S>, events: impl IntoIterator<Item = Event>) -> Vec<Event> {
        let mut notes = Vec::new();
        for event in events {
            engine.on(&event, 0.0, &mut notes);
        }
        notes
    }

    fn created(mint: Key) -> Event {
        Event::Created(Coin { mint, creator: B, place: Place { slot: 9, tx: 0 }, time: 9.0 * SLOT_MS })
    }

    /// The trade that moves the curve between the given reserves.
    fn trade(mint: Key, [from, to]: [Reserves; 2], slot: u64, tx: u32) -> Event {
        Event::Trade(Trade {
            mint,
            wallet: B,
            buy: to.virtual_sol >= from.virtual_sol,
            tokens: from.virtual_token.abs_diff(to.virtual_token),
            sol: from.virtual_sol.abs_diff(to.virtual_sol),
            reserves: to,
            place: Place { slot, tx },
            time: slot as f64 * SLOT_MS,
        })
    }

    /// A trade of a coin the engine does not know: only its place matters.
    fn other(slot: u64, tx: u32) -> Event {
        trade(B, [FRESH; 2], slot, tx)
    }

    fn buy(exit: Exit) -> Option<Order> {
        Some(Order::Buy { mint: A, lamports: 100_000_000, exit })
    }

    #[test]
    fn orders_land_after_the_delay_on_the_reserves_before_the_landing() {
        let settings = Settings { delay_txs: 3, ..settings() };
        let mut engine = engine(settings, |event| match event {
            Event::Trade(t) if t.place.slot == 10 && t.place.tx == 5 => buy(Exit::default()),
            Event::Opened(_) => Some(Order::Sell { mint: A }),
            _ => None,
        });
        let early = [
            created(A),
            trade(A, [FRESH; 2], 10, 5),
            trade(A, [FRESH, UP_14], 10, 9),
            other(10, 4),
            trade(A, [UP_14, UP_7], 11, 2),
        ];
        assert_eq!(feed(&mut engine, early), []);

        let opened = feed(&mut engine, [other(11, 3)]);
        let [Event::Opened(position)] = opened[..] else { panic!("{opened:?}") };
        assert_eq!((position.tokens, position.cost), (3_520_918_746_848, 106_789_497));
        let with_ours = Reserves { virtual_token: 1_034_866_178_027_345, virtual_sol: 31_105_471_107 };
        assert_eq!(engine.book.reserves(&A), Some(with_ours));

        assert_eq!(feed(&mut engine, [trade(A, [UP_7; 2], 12, 2)]), []);
        assert_eq!(engine.book.reserves(&A), Some(with_ours));
        let closed = feed(&mut engine, [other(12, 3)]);
        let [Event::Closed { pnl, reason: Reason::Strategy, .. }] = closed[..] else { panic!("{closed:?}") };
        assert_eq!(pnl, 104_152_716 - 106_789_497 - 2 * 1000);
        assert_eq!(engine.book.reserves(&A), Some(UP_7));
    }

    #[test]
    fn a_landing_past_the_end_of_its_slot_moves_on_by_the_rest() {
        let settings = Settings { delay_slots: 0, delay_txs: 5, ..settings() };
        let mut engine = engine(settings, |event| match event {
            Event::Trade(_) => buy(Exit::default()),
            _ => None,
        });
        let others = [(10, 10), (10, 9), (12, 2)].map(|(slot, tx)| other(slot, tx));
        assert_eq!(feed(&mut engine, [created(A), trade(A, [FRESH; 2], 10, 8)].into_iter().chain(others)), []);
        assert!(matches!(feed(&mut engine, [other(12, 3)])[..], [Event::Opened(_)]));
    }

    #[test]
    fn a_failed_buy_counts_in_the_daily_loss() {
        let settings = Settings { daily_loss_lamports: 1000, ..settings() };
        let mut engine = engine(settings, |event| match event {
            Event::Trade(_) => buy(Exit::default()),
            _ => None,
        });
        let time = 11.0 * SLOT_MS;
        assert_eq!(
            feed(
                &mut engine,
                [created(A), trade(A, [FRESH; 2], 10, 0), trade(A, [FRESH, UP_14], 10, 1), trade(A, [UP_14; 2], 11, 0)]
            ),
            [
                Event::Rejected { mint: A, reject: Reject::Held, cost: 0, time: 10.0 * SLOT_MS },
                Event::Rejected { mint: A, reject: Reject::Slippage, cost: 1000, time },
                Event::Rejected { mint: A, reject: Reject::DailyLoss, cost: 0, time },
            ]
        );
        let next_day = (DAY_MS / SLOT_MS) as u64;
        assert_eq!(feed(&mut engine, [trade(A, [UP_14; 2], next_day, 0)]), []);
        assert!(engine.book.buying.contains_key(&A));
    }

    #[test]
    fn a_position_whose_curve_our_buy_completes_is_abandoned() {
        let mut engine = engine(settings(), |event| match event {
            Event::Trade(t) if t.place.slot == 10 => buy(Exit { timeout_ms: Some(0.0), ..Exit::default() }),
            _ => None,
        });
        let tick = Event::Tick { time: 13.0 * SLOT_MS };
        let notes = feed(
            &mut engine,
            [
                created(A),
                trade(A, [FRESH; 2], 10, 0),
                trade(A, [FRESH, LAST_TOKEN], 11, 0),
                other(12, 0),
                tick,
                other(13, 0),
                tick,
            ],
        );
        assert!(matches!(notes[..], [Event::Opened(_), Event::Abandoned { .. }]), "{notes:?}");
        assert_eq!(engine.result, -100_000_000 - 3 * 1000);
        assert!(matches!(engine.strategy.seen.last(), Some(Event::Dropped { mint: A, .. })));
    }

    #[test]
    fn an_order_on_a_trade_that_came_late_still_waits_the_whole_delay() {
        let settings = Settings { delay_slots: 0, delay_txs: 150, ..settings() };
        let mut engine = engine(settings, |event| match event {
            Event::Trade(_) => buy(Exit::default()),
            _ => None,
        });
        let events = [created(A), other(10, 900), trade(A, [FRESH; 2], 10, 100), other(10, 1049)];
        assert_eq!(feed(&mut engine, events), []);
        assert!(matches!(feed(&mut engine, [other(10, 1050)])[..], [Event::Opened(_)]));
    }

    #[test]
    fn a_coin_with_a_lost_trade_is_not_bought() {
        let mut engine = engine(settings(), |event| match event {
            Event::Trade(_) => buy(Exit::default()),
            _ => None,
        });
        let notes = feed(&mut engine, [created(A), trade(A, [UP_7, UP_14], 10, 0)]);
        assert!(matches!(notes[..], [Event::Rejected { reject: Reject::UnknownCoin, .. }]), "{notes:?}");
    }

    fn dropped(seen: &[Event]) -> Vec<Key> {
        seen.iter().filter_map(|e| if let Event::Dropped { mint, .. } = e { Some(*mint) } else { None }).collect()
    }

    #[test]
    fn a_gap_drops_free_coins_and_takes_back_a_buy_in_flight() {
        let mut engine = engine(settings(), |event| match event {
            Event::Trade(_) => buy(Exit::default()),
            _ => None,
        });
        let time = 10.0 * SLOT_MS;
        let notes = feed(&mut engine, [created(B), created(A), trade(A, [FRESH; 2], 10, 0), Event::Gap { time }]);
        assert_eq!(notes, [Event::Rejected { mint: A, reject: Reject::Gap, cost: 0, time }]);
        assert_eq!(dropped(&engine.strategy.seen), [A, B]);
        assert_eq!(feed(&mut engine, [other(12, 0)]), []);
    }

    #[test]
    fn a_dropped_coin_does_not_come_back_when_its_creation_is_received_again() {
        let mut engine = engine(settings(), |_| None);
        let gap = Event::Gap { time: 10.0 * SLOT_MS };
        feed(&mut engine, [created(A), gap, created(A), trade(A, [FRESH, UP_7], 11, 0)]);
        assert_eq!(engine.strategy.seen, [created(A), gap, Event::Dropped { mint: A, time: 10.0 * SLOT_MS }]);
    }

    #[test]
    fn a_position_is_sold_after_a_gap_only_at_a_price_seen_since() {
        let holding = || {
            let mut engine = engine(settings(), |event| match event {
                Event::Trade(t) if t.place.slot == 10 => buy(Exit::default()),
                Event::Gap { .. } => Some(Order::Sell { mint: A }),
                _ => None,
            });
            let gap = Event::Gap { time: 12.0 * SLOT_MS };
            let notes = feed(&mut engine, [created(A), trade(A, [FRESH; 2], 10, 0), other(11, 0), gap, other(14, 0)]);
            assert!(matches!(notes[..], [Event::Opened(_)]), "{notes:?}");
            engine
        };
        let mut sold = holding();
        let notes = feed(&mut sold, [trade(A, [UP_7, UP_14], 15, 0), other(15, 1)]);
        assert!(matches!(notes[..], [Event::Closed { .. }]), "{notes:?}");

        let mut lost = holding();
        let tick = Event::Tick { time: 999.0 * SLOT_MS };
        assert_eq!(feed(&mut lost, [tick, other(161, 0), tick]), [], "the stream was down");
        let notes = feed(&mut lost, [other(162, 0), tick]);
        assert!(matches!(notes[..], [Event::Abandoned { pnl, .. }] if pnl < -99_000_000), "{notes:?}");
        assert_eq!(dropped(&lost.strategy.seen), [A]);
    }

    #[test]
    fn an_old_trade_does_not_move_the_price_back() {
        let mut engine = engine(settings(), |_| None);
        feed(&mut engine, [created(A), trade(A, [FRESH, UP_7], 10, 0), trade(A, [UP_7, UP_14], 10, 1)]);
        feed(&mut engine, [trade(A, [FRESH, UP_7], 10, 0)]);
        assert_eq!(engine.book.reserves(&A), Some(UP_14));
        assert_eq!(engine.strategy.seen.len(), 3);
    }

    #[test]
    fn nothing_about_a_coin_comes_after_it_is_dropped() {
        let mut engine = engine(settings(), |event| match event {
            Event::Tick { .. } => buy(Exit::default()),
            _ => None,
        });
        let notes =
            feed(&mut engine, [created(A), trade(A, [FRESH, LAST_TOKEN], 10, 0), trade(A, [LAST_TOKEN, DONE], 10, 1)]);
        assert_eq!(notes, []);
        feed(&mut engine, [Event::Tick { time: 10.0 * SLOT_MS }]);
        let seen = &engine.strategy.seen;
        assert!(matches!(seen[seen.len() - 2..], [Event::Rejected { .. }, Event::Dropped { .. }]), "{seen:?}");
    }

    #[test]
    fn a_repeated_refused_order_does_not_loop() {
        let mut engine = engine(Settings { max_positions: 0, ..settings() }, |event| match event {
            Event::Trade(_) | Event::Rejected { .. } => buy(Exit::default()),
            _ => None,
        });
        let notes = feed(&mut engine, [created(A), trade(A, [FRESH; 2], 10, 0)]);
        assert_eq!(notes, [Event::Rejected { mint: A, reject: Reject::Positions, cost: 0, time: 10.0 * SLOT_MS }]);
    }

    #[test]
    fn trades_in_the_slot_of_creation_pay_the_tax() {
        for (delay_slots, delay_txs, landings, block0) in
            [(0, 1, [(9, 1), (9, 2)], true), (1, 0, [(10, 0), (11, 0)], false)]
        {
            let mut engine = engine(Settings { delay_slots, delay_txs, ..settings() }, |event| match event {
                Event::Created(_) => buy(Exit::default()),
                Event::Opened(_) => Some(Order::Sell { mint: A }),
                _ => None,
            });
            let landings = landings.map(|(slot, tx)| other(slot, tx));
            let notes = feed(&mut engine, [created(A)].into_iter().chain(landings));
            let [Event::Opened(position), Event::Closed { pnl, .. }] = notes[..] else { panic!("{notes:?}") };
            let bought = curve::buy(TOKENS, FRESH, block0).unwrap();
            let after =
                Reserves { virtual_token: FRESH.virtual_token - TOKENS, virtual_sol: FRESH.virtual_sol + bought.body };
            let sold = curve::sell(TOKENS, after, block0);
            assert_eq!(position.cost, bought.lamports);
            assert_eq!(pnl, sold.lamports as i64 - bought.lamports as i64 - 2 * 1000);
        }
    }

    fn session(result: i64) -> Session {
        Session { wallet: OURS, day: 0, result }
    }

    /// A real engine with a buy of `A` in flight, ordered at slot 10.
    fn real(exit: Exit) -> Engine<Script<impl Fn(&Event) -> Option<Order>>> {
        let act = move |event: &Event| match event {
            Event::Trade(t) if t.place.slot == 10 => buy(exit),
            _ => None,
        };
        let mut engine = Engine::real(settings(), Script { act, seen: Vec::new() }, session(0));
        assert_eq!(feed(&mut engine, [created(A), trade(A, [FRESH; 2], 10, 0)]), []);
        assert_eq!(engine.orders(), [Tx::Buy { mint: A, tokens: TOKENS, limit: 110_000_000 }]);
        engine
    }

    fn answer<S: Strategy>(engine: &mut Engine<S>, receipt: Receipt) -> Vec<Event> {
        let mut notes = Vec::new();
        engine.receipt(&receipt, 13.0 * SLOT_MS, &mut notes);
        notes
    }

    fn stop<S: Strategy>(engine: &mut Engine<S>) -> Vec<Event> {
        let mut notes = Vec::new();
        engine.stop(12.0 * SLOT_MS, &mut notes);
        notes
    }

    const BUY: Receipt =
        Receipt::Filled { mint: A, tokens: TOKENS, sol: 98_765_432, lamports: 100_000_000, cost: 5000 };
    const SALE: Receipt =
        Receipt::Filled { mint: A, tokens: TOKENS, sol: 98_765_431, lamports: 97_530_862, cost: 6000 };
    const FAILED: Receipt = Receipt::Failed { mint: A, cost: 7000 };
    const SELL: Tx = Tx::Sell { mint: A, tokens: TOKENS };

    fn ours(reserves: [Reserves; 2], slot: u64) -> Event {
        let Event::Trade(trade) = trade(A, reserves, slot, 0) else { unreachable!() };
        Event::Trade(Trade { wallet: OURS, ..trade })
    }

    #[test]
    fn the_receipt_of_a_buy_may_come_before_or_after_its_trade() {
        for receipt_first in [true, false] {
            let mut engine = real(Exit::default());
            let mut notes = if receipt_first { answer(&mut engine, BUY) } else { Vec::new() };
            notes.extend(feed(&mut engine, [ours([FRESH, BOUGHT], 11)]));
            if !receipt_first {
                notes.extend(answer(&mut engine, BUY));
            }
            let [Event::Opened(position)] = notes[..] else { panic!("{notes:?}") };
            assert_eq!((position.tokens, position.cost), (TOKENS, 100_000_000));
            assert_eq!(position.price, 98_765_432.0 / TOKENS as f64);
            assert_eq!(engine.book.position(&A).unwrap().peak, BOUGHT.price());
            assert_eq!(engine.book.reserves(&A), Some(BOUGHT));
        }
    }

    #[test]
    fn a_real_buy_outlives_a_gap_and_is_sold_when_the_coin_stays_idle() {
        let mut engine = real(Exit::default());
        assert_eq!(feed(&mut engine, [Event::Gap { time: 12.0 * SLOT_MS }]), []);
        let notes = answer(&mut engine, BUY);
        assert!(matches!(notes[..], [Event::Opened(p)] if p.peak == p.price), "{notes:?}");

        let tick = |slot: f64| Event::Tick { time: slot * SLOT_MS };
        assert_eq!(feed(&mut engine, [tick(161.0)]), []);
        assert_eq!(engine.orders(), []);
        assert_eq!(feed(&mut engine, [tick(162.0), tick(162.0)]), []);
        assert_eq!(engine.orders(), [SELL]);
        let notes = answer(&mut engine, SALE);
        let [Event::Closed { pnl, reason: Reason::Timeout, .. }] = notes[..] else { panic!("{notes:?}") };
        assert_eq!(pnl, 97_530_862 - 100_000_000 - 5000 - 6000);
        assert_eq!(engine.result, pnl);
    }

    #[test]
    fn our_own_real_trade_moves_the_curve_but_is_not_seen_by_exits_and_the_strategy() {
        let mut engine = real(Exit { take: Some(0.001), ..Exit::default() });
        answer(&mut engine, BUY);
        feed(&mut engine, [ours([FRESH, BOUGHT], 11)]);
        assert_eq!(engine.book.reserves(&A), Some(BOUGHT));
        assert_eq!(engine.orders(), []);
        assert!(matches!(engine.strategy.seen.last(), Some(Event::Opened(_))));
        feed(&mut engine, [trade(A, [BOUGHT; 2], 12, 0)]);
        assert_eq!(engine.orders(), [SELL]);
    }

    #[test]
    fn a_real_buy_that_expired_or_failed_frees_its_place() {
        let time = 13.0 * SLOT_MS;
        for (receipt, reject, cost) in
            [(Receipt::Expired { mint: A }, Reject::Expired, 0), (FAILED, Reject::Slippage, 7000)]
        {
            let mut engine = real(Exit::default());
            assert_eq!(answer(&mut engine, receipt), [Event::Rejected { mint: A, reject, cost, time }]);
            assert_eq!(engine.result, -(cost as i64));
            assert!(engine.idle());
            assert_eq!(feed(&mut engine, [trade(A, [FRESH; 2], 10, 1)]), []);
            assert!(matches!(engine.orders()[..], [Tx::Buy { .. }]));
        }
    }

    #[test]
    fn a_real_sale_that_failed_is_not_repeated() {
        let mut engine = real(Exit::default());
        answer(&mut engine, BUY);
        stop(&mut engine);
        assert_eq!(engine.orders(), [SELL]);
        let notes = answer(&mut engine, FAILED);
        assert!(matches!(notes[..], [Event::Abandoned { pnl: -100_012_000, .. }]), "{notes:?}");
        assert_eq!(engine.orders(), []);
    }

    #[test]
    fn a_position_whose_buy_is_gone_costs_only_fees() {
        let reverted = Receipt::Reverted { mint: A, cost: 3000 };
        let mut held = real(Exit::default());
        answer(&mut held, BUY);
        let notes = answer(&mut held, reverted);
        assert!(matches!(notes[..], [Event::Abandoned { pnl: -3000, .. }]), "{notes:?}");
        assert!(held.idle());

        let mut selling = real(Exit::default());
        answer(&mut selling, BUY);
        stop(&mut selling);
        assert_eq!(answer(&mut selling, reverted), []);
        let notes = answer(&mut selling, FAILED);
        assert!(matches!(notes[..], [Event::Abandoned { pnl: -10_000, .. }]), "{notes:?}");
        assert_eq!(selling.result, -10_000);
    }

    #[test]
    fn a_real_position_is_abandoned_as_soon_as_its_curve_is_complete() {
        for opened_before in [true, false] {
            let mut engine = real(Exit { take: Some(0.5), ..Exit::default() });
            let mut notes = if opened_before { answer(&mut engine, BUY) } else { Vec::new() };
            notes.extend(feed(&mut engine, [ours([FRESH, BOUGHT], 11), trade(A, [BOUGHT, DONE], 12, 0)]));
            if !opened_before {
                notes.extend(answer(&mut engine, BUY));
            }
            assert!(matches!(notes[..], [Event::Opened(_), Event::Abandoned { pnl: -100_005_000, .. }]), "{notes:?}");
            assert_eq!(engine.result, -100_005_000);
            assert_eq!(engine.orders(), []);
            assert!(engine.idle());
        }
    }

    #[test]
    fn a_sale_in_flight_when_the_curve_completes_is_decided_by_its_receipt() {
        let mut engine = real(Exit::default());
        answer(&mut engine, BUY);
        stop(&mut engine);
        assert_eq!(feed(&mut engine, [ours([FRESH, BOUGHT], 11), trade(A, [BOUGHT, DONE], 12, 0)]), []);
        assert!(matches!(answer(&mut engine, SALE)[..], [Event::Closed { .. }]));
    }

    #[test]
    fn a_buy_that_could_complete_the_curve_is_refused() {
        // At the end of the curve the tokens of this order cost 100_256_432 lamports.
        let near = Reserves { virtual_token: 280_500_000_000_000, virtual_sol: 114_759_358_288 };
        let rejects = |slippage_bps| {
            let mut engine = engine(Settings { slippage_bps, ..settings() }, |event| match event {
                Event::Trade(_) => buy(Exit::default()),
                _ => None,
            });
            feed(&mut engine, [created(A), trade(A, [FRESH, near], 10, 0)])
        };
        assert_eq!(rejects(0), []);
        let time = 10.0 * SLOT_MS;
        assert_eq!(rejects(100), [Event::Rejected { mint: A, reject: Reject::Size, cost: 0, time }]);
    }

    #[test]
    fn a_buy_may_turn_out_gone_after_its_position_was_given_up() {
        let mut engine = real(Exit { take: Some(0.5), ..Exit::default() });
        answer(&mut engine, BUY);
        feed(&mut engine, [ours([FRESH, BOUGHT], 11), trade(A, [BOUGHT, DONE], 12, 0)]);
        assert!(engine.idle());
        assert_eq!(answer(&mut engine, Receipt::Reverted { mint: A, cost: 0 }), []);
    }

    #[test]
    fn a_stopped_engine_refuses_buys_and_sells_what_opens_later() {
        let mut engine = real(Exit::default());
        assert_eq!(stop(&mut engine), []);
        assert_eq!(engine.orders(), []);
        assert!(!engine.idle());
        let notes = feed(&mut engine, [trade(A, [FRESH; 2], 10, 1)]);
        assert!(matches!(notes[..], [Event::Rejected { reject: Reject::Stopped, cost: 0, .. }]), "{notes:?}");
        assert!(matches!(answer(&mut engine, BUY)[..], [Event::Opened(_)]));
        assert_eq!(engine.orders(), [SELL]);
        assert!(matches!(answer(&mut engine, SALE)[..], [Event::Closed { reason: Reason::Stopped, .. }]));
        assert!(engine.idle());
    }

    #[test]
    fn a_session_goes_on_with_the_result_of_its_day() {
        let act = |event: &Event| if let Event::Trade(_) = event { buy(Exit::default()) } else { None };
        let mut engine = Engine::real(settings(), Script { act, seen: Vec::new() }, session(-1_000_000_000));
        let notes = feed(&mut engine, [created(A), trade(A, [FRESH; 2], 10, 0)]);
        assert!(matches!(notes[..], [Event::Rejected { reject: Reject::DailyLoss, .. }]), "{notes:?}");
        let next_day = (DAY_MS / SLOT_MS) as u64;
        assert_eq!(feed(&mut engine, [trade(A, [FRESH; 2], next_day, 0)]), []);
        assert!(matches!(engine.orders()[..], [Tx::Buy { .. }]));
    }
}
