//! Integer execution against the pump.fun bonding curve quoted in SOL.
//!
//! Mirrors `@pump-fun/pump-sdk`: a buy pays the fees on top of the body, a sell has them
//! taken out of it.

use serde::Serialize;

/// Constant gap between the virtual and real token reserves of a curve.
const VIRTUAL_MINUS_REAL_TOKEN: u64 = 279_900_000_000_000;
const PROTOCOL_BPS: u64 = 95;
const CREATOR_BPS: u64 = 30;

/// Virtual reserves: atomic tokens and lamports.
#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
pub struct Reserves {
    pub virtual_token: u64,
    pub virtual_sol: u64,
}

impl Reserves {
    pub const FRESH: Self = Self { virtual_token: 1_073_000_000_000_000, virtual_sol: 30_000_000_000 };

    /// Lamports per atomic token.
    pub fn price(&self) -> f64 {
        self.virtual_sol as f64 / self.virtual_token as f64
    }

    /// Tokens left to buy.
    pub fn real_token(&self) -> u64 {
        self.virtual_token.checked_sub(VIRTUAL_MINUS_REAL_TOKEN).expect("a curve never sells its virtual tokens")
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Fill {
    pub tokens: u64,
    /// The curve's side of the trade, lamports, without fees.
    pub body: u64,
    /// Paid on a buy, received on a sell, with fees.
    pub lamports: u64,
}

fn fees(body: u64) -> u64 {
    [PROTOCOL_BPS, CREATOR_BPS].map(|bps| (body as u128 * bps as u128).div_ceil(10_000) as u64).iter().sum()
}

/// The most tokens `lamports`, fees included, can buy.
pub fn tokens_for(lamports: u64, reserves: Reserves) -> u64 {
    let mut body = (lamports as u128 * 10_000 / (10_000 + PROTOCOL_BPS + CREATOR_BPS) as u128) as u64;
    // Fees round up one by one, so the estimate can be a few lamports over the budget.
    while body + fees(body) > lamports {
        body -= 1;
    }
    if body == 0 {
        return 0;
    }
    let tokens = (body as u128 * reserves.virtual_token as u128 - 1) / (reserves.virtual_sol as u128 + body as u128);
    (tokens as u64).min(reserves.real_token())
}

/// `None` when `tokens` is zero or more than the curve has left.
pub fn buy(tokens: u64, reserves: Reserves) -> Option<Fill> {
    if tokens == 0 || tokens > reserves.real_token() {
        return None;
    }
    let left = reserves.virtual_token - tokens;
    let body = (tokens as u128 * reserves.virtual_sol as u128 / left as u128) as u64 + 1;
    Some(Fill { tokens, body, lamports: body + fees(body) })
}

pub fn sell(tokens: u64, reserves: Reserves) -> Fill {
    let total = reserves.virtual_token as u128 + tokens as u128;
    let body = (tokens as u128 * reserves.virtual_sol as u128 / total) as u64;
    // Two fees of at least a lamport each exceed a body of one.
    Fill { tokens, body, lamports: body.saturating_sub(fees(body)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRESH: Reserves = Reserves::FRESH;

    #[test]
    fn a_buy_rounds_up_and_pays_fees_on_top() {
        let tokens = 1_000_000_000_000;
        assert_eq!(buy(tokens, FRESH), Some(Fill { tokens, body: 27_985_075, lamports: 28_334_890 }));
    }

    #[test]
    fn a_buy_adds_a_lamport_to_an_exact_division() {
        let reserves = Reserves { virtual_token: 600_000_000_000_000, virtual_sol: 30_000_000_000 };
        assert_eq!(buy(200_000_000_000_000, reserves).unwrap().body, 15_000_000_001);
    }

    #[test]
    fn a_sell_rounds_down_and_pays_fees_out_of_the_body() {
        let tokens = 1_000_000_000_000;
        assert_eq!(sell(tokens, FRESH), Fill { tokens, body: 27_932_960, lamports: 27_583_797 });
    }

    #[test]
    fn each_fee_rounds_up_on_its_own() {
        assert_eq!(fees(1_000_000_000), 12_500_000);
        assert_eq!(fees(7), 2);
    }

    #[test]
    fn a_buy_is_limited_by_the_real_reserve() {
        assert_eq!(FRESH.real_token(), 793_100_000_000_000);
        assert!(buy(793_100_000_000_000, FRESH).is_some());
        assert_eq!(buy(793_100_000_000_001, FRESH), None);
        assert_eq!(buy(0, FRESH), None);
        assert_eq!(tokens_for(1_000_000_000_000, FRESH), 793_100_000_000_000);
    }

    #[test]
    fn a_budget_buys_the_most_tokens_it_covers() {
        for lamports in [3, 100, 28_334_890, 30_000_000, 1_000_000_001] {
            let tokens = tokens_for(lamports, FRESH);
            assert!(buy(tokens, FRESH).unwrap().lamports <= lamports);
            assert!(buy(tokens + 1, FRESH).unwrap().lamports > lamports);
        }
        assert_eq!(tokens_for(2, FRESH), 0);
    }
}
