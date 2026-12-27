use serde::Serialize;

use crate::engine::strategy::Exit;
use crate::key::Key;
use crate::pump::curve::Reserves;

/// Where a transaction sits on chain: slot and index within it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default, Serialize)]
pub struct Place {
    pub slot: u64,
    pub tx: u32,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
pub struct Coin {
    pub mint: Key,
    pub creator: Key,
    pub place: Place,
    /// When it was received, Unix ms.
    pub time: f64,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
pub struct Trade {
    pub mint: Key,
    pub wallet: Key,
    pub buy: bool,
    /// Atomic tokens moved.
    pub tokens: u64,
    /// Lamports that entered or left the curve, without fees.
    pub sol: u64,
    /// Reserves after the trade. On paper they include our open buy, as they would on chain.
    pub reserves: Reserves,
    pub place: Place,
    /// When it was received, Unix ms.
    pub time: f64,
}

impl Trade {
    /// Reserves before the trade; `None` when the numbers do not fit together.
    pub fn before(&self) -> Option<Reserves> {
        let Reserves { virtual_token, virtual_sol } = self.reserves;
        let (virtual_token, virtual_sol) = if self.buy {
            (virtual_token.checked_add(self.tokens)?, virtual_sol.checked_sub(self.sol)?)
        } else {
            (virtual_token.checked_sub(self.tokens)?, virtual_sol.checked_add(self.sol)?)
        };
        Some(Reserves { virtual_token, virtual_sol })
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
pub struct Position {
    pub mint: Key,
    pub tokens: u64,
    /// Lamports spent on the buy, with fees.
    pub cost: u64,
    /// Lamports per atomic token paid to the curve.
    pub price: f64,
    /// The highest price since the buy.
    pub peak: f64,
    pub exit: Exit,
    /// Unix ms.
    pub opened: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Stop,
    Take,
    Trailing,
    /// The exit rule, or no trade of the coin for `idle_ms` since a gap.
    Timeout,
    Strategy,
    /// The engine was stopped.
    Stopped,
}

/// Why a buy gave no position.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reject {
    /// The engine did not see all of the coin's trades, its curve is complete, or a position in
    /// it was abandoned.
    UnknownCoin,
    /// The coin already has a position or a buy in flight.
    Held,
    /// The event behind the order is too old.
    Late,
    /// Nothing to buy for the money, more than `max_buy_lamports`, or so close to the end of the
    /// curve that the buy could complete it within its price limit: pump would then sell the rest
    /// from the pool to come, where the engine does not trade.
    Size,
    Positions,
    DailyLoss,
    /// The transaction failed on chain: past the price limit or on a curve complete by then.
    Slippage,
    /// On paper: the stream was interrupted before the buy landed.
    Gap,
    /// The transaction never landed.
    Expired,
    /// The engine was stopped.
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Created(Coin),
    Trade(Trade),
    Tick {
        time: f64,
    },
    /// The stream was interrupted or came back: the trades in between are lost.
    Gap {
        time: f64,
    },
    Opened(Position),
    /// `pnl` is net of all costs, lamports.
    Closed {
        position: Position,
        pnl: i64,
        reason: Reason,
        time: f64,
    },
    /// Every attempt to sell failed, the curve is complete or, on paper, the coin did not trade
    /// again after a gap: the tokens stay on the wallet, `pnl` counts them as lost. Or the buy
    /// itself is gone from the chain.
    Abandoned {
        position: Position,
        pnl: i64,
        time: f64,
    },
    /// `cost` is what a transaction that failed on chain took, lamports.
    Rejected {
        mint: Key,
        reject: Reject,
        cost: u64,
        time: f64,
    },
    /// The engine forgot the coin; nothing more will come about it.
    Dropped {
        mint: Key,
        time: f64,
    },
}

/// Start of a real session.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Session {
    pub wallet: Key,
    /// UTC day since the epoch and its realized result so far, lamports.
    pub day: u64,
    pub result: i64,
}

/// What became of an order: one receipt each, except for `Reverted`. `cost` is what the network
/// took, lamports.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Receipt {
    Filled {
        mint: Key,
        tokens: u64,
        /// Lamports that entered or left the curve, without fees.
        sol: u64,
        /// What the wallet paid or received, without `cost`.
        lamports: u64,
        cost: u64,
    },
    Failed {
        mint: Key,
        cost: u64,
    },
    /// Never landed and never will.
    Expired {
        mint: Key,
    },
    /// A filled buy is not on the chain: its block was dropped. A sale in flight gets its own
    /// receipt all the same.
    Reverted {
        mint: Key,
        cost: u64,
    },
}
