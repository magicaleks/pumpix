//! Trading core: one event in, the engine's own events out. Reads no clock and does no IO, so
//! recorded events repeat a run exactly.

pub mod book;
pub mod event;
pub mod paper;
pub mod strategy;

use std::collections::VecDeque;

use serde::Deserialize;

use crate::engine::book::{Book, Holding, Stage};
use crate::engine::event::{Event, Position, Reason, Reject, Trade};
use crate::engine::paper::{Paper, Sent, Tx};
use crate::engine::strategy::{Exit, Order, Strategy};
use crate::key::Key;
use crate::pump::curve::{self, Fill};

pub const DAY_MS: f64 = 86_400_000.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// How much more than ordered a buy may cost.
    pub slippage_bps: u64,
    /// Cost of one transaction, landed or failed.
    pub tx_cost_lamports: u64,
    /// Slots from the event behind an order to its landing.
    pub delay_slots: u64,
    /// Transactions to skip in the landing slot.
    pub delay_txs: u32,
    /// The oldest event a buy may answer.
    pub max_lag_ms: f64,
    pub max_buy_lamports: u64,
    /// Buys in flight count too.
    pub max_positions: usize,
    /// Loss of a UTC day that stops buys until the next one.
    pub daily_loss_lamports: u64,
    /// Time without trades after which a coin is dropped, or a position given up after a gap.
    pub idle_ms: f64,
    /// Failed sales after which a position is abandoned.
    pub sell_attempts: u32,
}

pub struct Engine<S> {
    settings: Settings,
    strategy: S,
    book: Book,
    paper: Paper,
    /// Events to handle before the next landing or input event.
    queue: VecDeque<Event>,
    /// Coins refused during the current input event.
    refused: Vec<Key>,
    /// Time of the current input event.
    time: f64,
    late: bool,
    /// Time of the last trade or creation: without them the stream may be down.
    heard: f64,
    /// UTC day since the epoch and its realized result.
    day: u64,
    result: i64,
}

impl<S: Strategy> Engine<S> {
    pub fn new(settings: Settings, strategy: S) -> Self {
        Self {
            paper: Paper::new(&settings),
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
        }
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
        self.time = time;
        self.late = now - time > self.settings.max_lag_ms;
        self.refused.clear();
        let day = (time / DAY_MS) as u64;
        if day > self.day {
            self.day = day;
            self.result = 0;
        }
        if let Some(place) = place {
            self.heard = time;
            for (sent, fill) in self.paper.settle(place, &mut self.book) {
                if let Some(event) = self.land(sent, fill) {
                    self.handle(event, notes);
                }
            }
        }
        match *event {
            Event::Trade(t) => {
                let reserves = self.paper.with_ours(&t.mint, t.reserves);
                self.handle(Event::Trade(Trade { reserves, ..t }), notes);
            }
            Event::Gap { .. } => {
                self.handle(*event, notes);
                for mint in self.paper.cancel_buys() {
                    self.handle(Event::Rejected { mint, reject: Reject::Gap, cost: 0, time }, notes);
                }
                self.sweep(notes);
            }
            Event::Tick { .. } => {
                self.handle(*event, notes);
                for mint in self.book.lost(self.heard, self.settings.idle_ms) {
                    let event = self.abandon(&mint);
                    self.handle(event, notes);
                }
                self.sweep(notes);
            }
            _ => self.handle(*event, notes),
        }
    }

    /// Open positions and what each would bring if sold now, net of all costs.
    pub fn open(&self) -> impl Iterator<Item = (Position, i64)> + '_ {
        self.book.holdings.iter().map(|h| {
            let reserves = self.book.reserves(&h.position.mint).filter(|r| r.real_token() > 0);
            let value = reserves.map_or(0, |r| curve::sell(h.position.tokens, r, false).lamports as i64);
            (h.position, value - self.spent(h, 1))
        })
    }

    /// Cost of a position with its buy, its failed sales and `sales` more.
    fn spent(&self, holding: &Holding, sales: u32) -> i64 {
        let txs = 1 + holding.failures + sales;
        holding.position.cost as i64 + self.settings.tx_cost_lamports as i64 * txs as i64
    }

    /// Books the result of a transaction. `None` for a failed sale to be retried.
    fn land(&mut self, sent: Sent, fill: Option<Fill>) -> Option<Event> {
        let (mint, time) = (sent.mint, self.time);
        match (sent.tx, fill) {
            (Tx::Buy { exit, .. }, Some(fill)) => {
                let price = fill.body as f64 / fill.tokens as f64;
                let peak = self.book.reserves(&mint).expect("a coin just bought has reserves").price();
                let (tokens, cost) = (fill.tokens, fill.lamports);
                Some(Event::Opened(Position { mint, tokens, cost, price, peak, exit, opened: time }))
            }
            (Tx::Buy { .. }, None) => {
                let cost = self.settings.tx_cost_lamports;
                self.result -= cost as i64;
                Some(Event::Rejected { mint, reject: Reject::Slippage, cost, time })
            }
            (Tx::Sell(reason), Some(fill)) => {
                let holding = self.book.holding(&mint).expect("a position being sold is held");
                let position = holding.position;
                let pnl = fill.lamports as i64 - self.spent(holding, 1);
                self.result += pnl;
                Some(Event::Closed { position, pnl, reason, time })
            }
            (Tx::Sell(reason), None) => {
                let holding = self.book.holding_mut(&mint).expect("a position being sold is held");
                holding.failures += 1;
                holding.stage = Stage::Retry(reason);
                (holding.failures >= self.settings.sell_attempts).then(|| self.abandon(&mint))
            }
        }
    }

    /// Gives a position up as lost.
    fn abandon(&mut self, mint: &Key) -> Event {
        self.paper.forget(mint);
        let holding = self.book.holding(mint).expect("only a held position is given up");
        let (position, pnl) = (holding.position, -self.spent(holding, 0));
        self.result += pnl;
        Event::Abandoned { position, pnl, time: self.time }
    }

    /// Coins go last, so that nothing about a coin comes after its `Dropped`.
    fn sweep(&mut self, notes: &mut Vec<Event>) {
        for mint in self.book.sweep(self.time, self.settings.idle_ms) {
            self.handle(Event::Dropped { mint, time: self.time }, notes);
        }
    }

    /// Passes `event` and all it entails to the book, the exit rules and the strategy. The
    /// strategy does not see trades of coins the book does not know.
    ///
    /// A coin is refused at most once per input event: later refusals are silent, so a
    /// strategy that answers `Rejected` with the same order does not loop.
    fn handle(&mut self, event: Event, notes: &mut Vec<Event>) {
        self.queue.push_back(event);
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
        let curve = self.book.coins.get(&mint).filter(|c| !c.closed);
        let reserves = curve.and_then(|c| c.reserves).filter(|r| r.real_token() > 0).ok_or(Reject::UnknownCoin)?;
        if self.book.buying.contains(&mint) || self.book.position(&mint).is_some() {
            return Err(Reject::Held);
        }
        if self.late {
            return Err(Reject::Late);
        }
        let tokens = curve::tokens_for(lamports, reserves);
        if tokens == 0 || lamports > self.settings.max_buy_lamports {
            return Err(Reject::Size);
        }
        if self.book.buying.len() + self.book.holdings.len() >= self.settings.max_positions {
            return Err(Reject::Positions);
        }
        if self.result.min(0).unsigned_abs() >= self.settings.daily_loss_lamports {
            return Err(Reject::DailyLoss);
        }
        let limit = (lamports as u128 * (10_000 + self.settings.slippage_bps) as u128 / 10_000) as u64;
        self.book.buying.push(mint);
        self.paper.send(mint, Tx::Buy { tokens, limit, exit });
        Ok(())
    }

    fn sell(&mut self, mint: Key, reason: Reason) {
        let Some(holding) = self.book.holding_mut(&mint).filter(|h| h.stage != Stage::Selling) else { return };
        holding.stage = Stage::Selling;
        self.paper.send(mint, Tx::Sell(reason));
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
        assert_eq!(engine.book.buying, [A]);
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
}
