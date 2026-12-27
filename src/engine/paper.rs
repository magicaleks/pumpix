//! Simulated execution: a transaction lands a fixed delay after it is sent.

use std::collections::HashMap;

use crate::engine::book::Book;
use crate::engine::event::{Place, Reason};
use crate::engine::strategy::Exit;
use crate::engine::Settings;
use crate::key::Key;
use crate::pump::curve::{self, Fill, Reserves};

pub enum Tx {
    /// `limit` is the most to pay, lamports with fees.
    Buy {
        tokens: u64,
        limit: u64,
        exit: Exit,
    },
    Sell(Reason),
}

pub struct Sent {
    landing: Place,
    pub mint: Key,
    pub tx: Tx,
}

pub struct Paper {
    delay_slots: u64,
    delay_txs: u32,
    /// Transactions in flight.
    sent: Vec<Sent>,
    /// The furthest place seen.
    last: Place,
    /// Our buys not sold yet.
    wallet: HashMap<Key, Fill>,
}

impl Paper {
    pub fn new(settings: &Settings) -> Self {
        Self {
            delay_slots: settings.delay_slots,
            delay_txs: settings.delay_txs,
            sent: Vec::new(),
            last: Place::default(),
            wallet: HashMap::new(),
        }
    }

    pub fn send(&mut self, mint: Key, tx: Tx) {
        let first = if self.delay_slots == 0 { self.last.tx } else { 0 };
        let landing = Place { slot: self.last.slot + self.delay_slots, tx: first.saturating_add(self.delay_txs) };
        self.sent.push(Sent { landing, mint, tx });
    }

    /// Takes back the buys in flight and returns their coins.
    pub fn cancel_buys(&mut self) -> Vec<Key> {
        self.sent.extract_if(.., |s| matches!(s.tx, Tx::Buy { .. })).map(|s| s.mint).collect()
    }

    /// Drops all that concerns a coin whose position was given up.
    pub fn forget(&mut self, mint: &Key) {
        self.sent.retain(|s| s.mint != *mint);
        self.wallet.remove(mint);
    }

    /// The curve as it would be with our buy, which the recorded trades know nothing of. It is
    /// complete once they leave no more tokens than we hold.
    pub fn with_ours(&self, mint: &Key, recorded: Reserves) -> Reserves {
        let Some(ours) = self.wallet.get(mint) else { return recorded };
        Reserves {
            virtual_token: recorded.virtual_token - ours.tokens.min(recorded.real_token()),
            virtual_sol: recorded.virtual_sol + ours.body,
        }
    }

    /// Lands what is due by `place` and moves the reserves in `book` by it. A transaction that
    /// failed has no fill. One on a coin with unknown reserves waits for them.
    pub fn settle(&mut self, place: Place, book: &mut Book) -> Vec<(Sent, Option<Fill>)> {
        let Self { sent, last, wallet, .. } = self;
        for Sent { landing, .. } in sent.iter_mut() {
            // Its slot ended too early: the transactions still to skip pass to the next one.
            if landing.slot < place.slot && *landing > *last {
                let passed = if landing.slot == last.slot { last.tx } else { 0 };
                *landing = Place { slot: place.slot, tx: landing.tx - passed };
            }
        }
        *last = place.max(*last);
        sent.extract_if(.., |s| s.landing <= place && book.reserves(&s.mint).is_some())
            .collect::<Vec<_>>()
            .into_iter()
            .map(|sent| {
                let curve = book.coins.get_mut(&sent.mint).expect("only coins in the book are traded");
                let block0 = sent.landing.slot == curve.created;
                let reserves = curve.reserves.as_mut().expect("only coins with known reserves are taken");
                let fill = match sent.tx {
                    Tx::Buy { tokens, limit, .. } => {
                        curve::buy(tokens, *reserves, block0).filter(|f| f.lamports <= limit)
                    }
                    Tx::Sell(_) if reserves.real_token() == 0 => None,
                    Tx::Sell(_) => Some(curve::sell(wallet[&sent.mint].tokens, *reserves, block0)),
                };
                match (&sent.tx, fill) {
                    (Tx::Buy { .. }, Some(fill)) => {
                        reserves.virtual_token -= fill.tokens;
                        reserves.virtual_sol += fill.body;
                        wallet.insert(sent.mint, fill);
                    }
                    (Tx::Sell(_), Some(_)) => {
                        // Back to the recorded curve.
                        let ours = wallet.remove(&sent.mint).expect("what is sold was bought");
                        reserves.virtual_token += ours.tokens;
                        reserves.virtual_sol -= ours.body;
                    }
                    (_, None) => {}
                }
                (sent, fill)
            })
            .collect()
    }
}
