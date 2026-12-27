//! Simulated execution: a transaction lands a fixed delay after it is sent.

use std::collections::HashMap;

use crate::engine::book::Book;
use crate::engine::event::{Place, Receipt};
use crate::engine::{Settings, Tx};
use crate::key::Key;
use crate::pump::curve::{self, Fill, Reserves};

struct Sent {
    landing: Place,
    tx: Tx,
}

pub struct Paper {
    delay_slots: u64,
    delay_txs: u32,
    tx_cost: u64,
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
            tx_cost: settings.tx_cost_lamports,
            sent: Vec::new(),
            last: Place::default(),
            wallet: HashMap::new(),
        }
    }

    pub fn send(&mut self, tx: Tx) {
        let first = if self.delay_slots == 0 { self.last.tx } else { 0 };
        let landing = Place { slot: self.last.slot + self.delay_slots, tx: first.saturating_add(self.delay_txs) };
        self.sent.push(Sent { landing, tx });
    }

    /// Takes back the buys in flight and returns their coins.
    pub fn cancel_buys(&mut self) -> Vec<Key> {
        self.sent.extract_if(.., |s| matches!(s.tx, Tx::Buy { .. })).map(|s| s.tx.mint()).collect()
    }

    /// Drops all that concerns a coin whose position was given up.
    pub fn forget(&mut self, mint: &Key) {
        self.sent.retain(|s| s.tx.mint() != *mint);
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

    /// Lands what is due by `place` and moves the reserves in `book` by it. A transaction on a
    /// coin with unknown reserves waits for them.
    pub fn settle(&mut self, place: Place, time: f64, book: &mut Book) -> Vec<Receipt> {
        let Self { sent, last, wallet, tx_cost: cost, .. } = self;
        let cost = *cost;
        for Sent { landing, .. } in sent.iter_mut() {
            // Its slot ended too early: the transactions still to skip pass to the next one.
            if landing.slot < place.slot && *landing > *last {
                let passed = if landing.slot == last.slot { last.tx } else { 0 };
                *landing = Place { slot: place.slot, tx: landing.tx - passed };
            }
        }
        *last = place.max(*last);
        sent.extract_if(.., |s| s.landing <= place && book.reserves(&s.tx.mint()).is_some())
            .collect::<Vec<_>>()
            .into_iter()
            .map(|Sent { landing, tx }| {
                let mint = tx.mint();
                let curve = book.coins.get_mut(&mint).expect("only coins in the book are traded");
                let block0 = landing.slot == curve.created;
                let reserves = curve.reserves.as_mut().expect("only coins with known reserves are taken");
                let fill = match tx {
                    Tx::Buy { tokens, limit, .. } => {
                        curve::buy(tokens, *reserves, block0).filter(|f| f.lamports <= limit)
                    }
                    Tx::Sell { .. } if reserves.real_token() == 0 => None,
                    Tx::Sell { tokens, .. } => Some(curve::sell(tokens, *reserves, block0)),
                };
                let Some(fill) = fill else { return Receipt::Failed { mint, cost, time } };
                match tx {
                    Tx::Buy { .. } => {
                        reserves.virtual_token -= fill.tokens;
                        reserves.virtual_sol += fill.body;
                        wallet.insert(mint, fill);
                    }
                    Tx::Sell { .. } => {
                        // Back to the recorded curve.
                        let ours = wallet.remove(&mint).expect("what is sold was bought");
                        reserves.virtual_token += ours.tokens;
                        reserves.virtual_sol -= ours.body;
                    }
                }
                let Fill { tokens, body, lamports } = fill;
                Receipt::Filled { mint, tokens, sol: body, lamports, cost, time }
            })
            .collect()
    }
}
