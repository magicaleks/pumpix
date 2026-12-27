//! Example strategy: buys a new coin once enough different wallets have bought it.

use std::collections::{HashMap, HashSet};

use pumpix::cli;
use pumpix::engine::book::Book;
use pumpix::engine::event::Event;
use pumpix::engine::strategy::{Exit, Order, Strategy};
use pumpix::http::BoxError;
use pumpix::key::Key;
use pumpix::telegram::Telegram;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    buyers: usize,
    lamports: u64,
    exit: Exit,
}

struct Crowd {
    params: Params,
    telegram: Telegram,
    /// Buyers of the coins not bought yet.
    buyers: HashMap<Key, HashSet<Key>>,
}

impl Strategy for Crowd {
    fn on_event(&mut self, event: &Event, _: &Book, orders: &mut Vec<Order>) {
        match event {
            Event::Created(coin) => {
                self.buyers.insert(coin.mint, HashSet::new());
            }
            Event::Trade(trade) if trade.buy => {
                let Some(buyers) = self.buyers.get_mut(&trade.mint) else { return };
                buyers.insert(trade.wallet);
                if buyers.len() >= self.params.buyers {
                    self.buyers.remove(&trade.mint);
                    orders.push(Order::Buy {
                        mint: trade.mint,
                        lamports: self.params.lamports,
                        exit: self.params.exit,
                    });
                }
            }
            Event::Opened(position) => {
                self.telegram.send(format!("Куплено {} за {:.4} SOL", position.mint, position.cost as f64 / 1e9));
            }
            Event::Closed { position, pnl, .. } => {
                self.telegram.send(format!("Продано {}, результат {:+.4} SOL", position.mint, *pnl as f64 / 1e9));
            }
            Event::Abandoned { position, .. } => {
                self.telegram.send(format!("Не удалось продать {}", position.mint));
            }
            Event::Dropped { mint, .. } => {
                self.buyers.remove(mint);
            }
            _ => {}
        }
    }
}

fn main() -> Result<(), BoxError> {
    cli::main(|params, telegram| Crowd { params, telegram, buyers: HashMap::new() })
}
