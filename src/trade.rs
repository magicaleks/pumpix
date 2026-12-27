//! What becomes of the transactions behind the engine's orders, and which ones to sign next.
//! Reads no clock and does no IO.

use std::collections::HashMap;

use serde::Deserialize;

use crate::engine::event::Receipt;
use crate::engine::Tx;
use crate::feed::Landed;
use crate::http::BoxError;
use crate::key::Key;
use crate::pump::instructions::{trade, BUY_UNITS, LOADED, SELL_UNITS};
use crate::rpc::{Blockhash, Confirmation, EpochInfo, Statuses};
use crate::solana::{close_ata, compute_budget, create_ata, sign, Instruction, Keypair, Signature};

/// A buy is not signed with an older blockhash: the node must be there to tell the outcome.
const BUY_FRESH_MS: f64 = 10_000.0;
/// The same for a sale. A blockhash lives for 150 blocks, 30 s when a slot takes 200 ms.
const SALE_FRESH_MS: f64 = 25_000.0;
/// Twice the time in which a transaction lands or its blockhash expires.
const UNDECIDED_MS: f64 = 120_000.0;
/// How long the feed may take to show a sale.
const UNSEEN_MS: f64 = 1600.0;
/// The same for the RPC node, which tells only of confirmed transactions.
const UNCONFIRMED_MS: f64 = 5000.0;

const COMPLETE: Option<u32> = Some(6005);
/// Errors a buy may well meet: the price past the limit, a complete curve. Too few tokens left is
/// not one: the last buy of a curve goes on to the pool.
const USUAL: [Option<u32>; 2] = [Some(6002), COMPLETE];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Priority fee of a transaction.
    pub fee_lamports: u64,
    /// Up to this the priority fee doubles each time a sale does not land.
    pub max_fee_lamports: u64,
}

enum Fate {
    /// Not seen in a block.
    Sent,
    /// In a block that may still be dropped.
    Landed(Landed),
    /// Final: in a confirmed block, or `None` when it never landed and never will.
    Settled(Option<Landed>),
}

struct Attempt {
    signature: Signature,
    /// Unix ms.
    sent: f64,
    fee: u64,
    last_valid_block_height: u64,
    fate: Fate,
}

impl Attempt {
    fn settled(&self) -> bool {
        matches!(self.fate, Fate::Settled(_))
    }

    fn landed(&self) -> Option<&Landed> {
        match &self.fate {
            Fate::Landed(landed) | Fate::Settled(Some(landed)) => Some(landed),
            Fate::Sent | Fate::Settled(None) => None,
        }
    }
}

struct Buy {
    mint: Key,
    attempt: Attempt,
    /// The engine has the receipt of the fill.
    filled: bool,
}

struct Sale {
    mint: Key,
    tokens: u64,
    /// Unix ms.
    ordered: f64,
    attempts: Vec<Attempt>,
    /// The buy of these tokens is not on the chain.
    reverted: bool,
}

/// How a sale stands by what is known of its attempts now. A dropped block can turn it back.
enum Standing<'a> {
    Selling,
    Sold(&'a Landed),
    /// The curve is complete or there is nothing to sell.
    Pointless,
    Failed,
}

impl Sale {
    fn standing(&self, sell_attempts: usize) -> Standing<'_> {
        let landed = || self.attempts.iter().filter_map(Attempt::landed);
        if let Some(sold) = landed().find(|l| l.result.is_ok()) {
            Standing::Sold(sold)
        } else if self.reverted || landed().any(|l| l.result == Err(COMPLETE)) {
            Standing::Pointless
        } else if landed().count() >= sell_attempts {
            Standing::Failed
        } else {
            Standing::Selling
        }
    }
}

pub struct Trader {
    pub settings: Settings,
    /// Failed transactions after which a sale is given up.
    sell_attempts: usize,
    pub wallet: Keypair,
    pub buyback_wallet: Key,
    /// Whether the feed shows the transactions of the wallet.
    pub watched: bool,
    blockhash: Blockhash,
    /// When `blockhash` was asked for, Unix ms.
    asked: f64,
    /// Token programs of the coins.
    programs: HashMap<Key, Key>,
    /// Transactions signed so far.
    signed: u32,
    /// When `settle` was last called, Unix ms.
    settled: f64,
    /// Coins whose buy was not sent.
    unsent: Vec<Key>,
    buys: Vec<Buy>,
    sales: Vec<Sale>,
}

impl Trader {
    pub fn new(
        settings: Settings,
        sell_attempts: u32,
        wallet: Keypair,
        buyback_wallet: Key,
        blockhash: Blockhash,
        asked: f64,
    ) -> Self {
        Self {
            settings,
            sell_attempts: sell_attempts as usize,
            wallet,
            buyback_wallet,
            watched: false,
            blockhash,
            asked,
            programs: HashMap::new(),
            signed: 0,
            settled: 0.0,
            unsent: Vec::new(),
            buys: Vec::new(),
            sales: Vec::new(),
        }
    }

    /// Takes a blockhash requested at `asked`. Answers may come out of order.
    pub fn renew(&mut self, blockhash: Blockhash, asked: f64) {
        if asked > self.asked {
            (self.blockhash, self.asked) = (blockhash, asked);
        }
    }

    /// Takes a coin that may be traded from now on.
    pub fn created(&mut self, mint: Key, token_program: Key) {
        self.programs.insert(mint, token_program);
    }

    /// Whether every order has its receipt and every transaction its outcome.
    pub fn idle(&self) -> bool {
        self.unsent.is_empty() && self.buys.is_empty() && self.sales.is_empty()
    }

    /// Attempts whose outcome is not final.
    fn unsettled(&mut self) -> impl Iterator<Item = &mut Attempt> {
        let buys = self.buys.iter_mut().map(|b| &mut b.attempt);
        buys.chain(self.sales.iter_mut().flat_map(|s| &mut s.attempts)).filter(|a| !a.settled())
    }

    /// Transactions whose outcome is to be asked for.
    pub fn pending(&mut self) -> Vec<Signature> {
        self.unsettled().map(|a| a.signature).collect()
    }

    /// Takes a transaction of our wallet seen in a block, `confirmed` when the block stays.
    pub fn landed(&mut self, landed: Landed, confirmed: bool) {
        let Some(attempt) = self.unsettled().find(|a| a.signature == landed.signature) else { return };
        attempt.fate = if confirmed { Fate::Settled(Some(landed)) } else { Fate::Landed(landed) };
    }

    /// Takes the statuses of `signatures`, which must have been asked for after `epoch`. Returns
    /// the confirmed ones that are not known as they landed: `landed` is to be given them.
    pub fn check(&mut self, epoch: &EpochInfo, signatures: &[Signature], statuses: &Statuses) -> Vec<Signature> {
        let mut unknown = Vec::new();
        for (signature, status) in signatures.iter().zip(&statuses.statuses) {
            let Some(attempt) = self.unsettled().find(|a| a.signature == *signature) else { continue };
            match status {
                Some(status) if status.confirmation_status != Confirmation::Processed => {
                    match attempt.landed().filter(|l| l.slot == status.slot).cloned() {
                        Some(landed) => attempt.fate = Fate::Settled(Some(landed)),
                        None => unknown.push(*signature),
                    }
                }
                // A node behind the slot of `epoch` may not have seen the last blocks to take it.
                None if epoch.block_height > attempt.last_valid_block_height
                    && statuses.slot >= epoch.absolute_slot =>
                {
                    attempt.fate = Fate::Settled(None);
                }
                _ => {}
            }
        }
        unknown
    }

    /// Receipts for what has been learned since the last call, and new reasons to stop trading.
    pub fn settle(&mut self, now: f64) -> Result<(Vec<Receipt>, Vec<String>), BoxError> {
        let before = std::mem::replace(&mut self.settled, now);
        let Self { sell_attempts, unsent, buys, sales, .. } = self;
        let mut receipts: Vec<_> = unsent.drain(..).map(|mint| Receipt::Expired { mint }).collect();
        let mut faults = Vec::new();
        for Buy { mint, attempt, filled } in buys.iter_mut() {
            let mint = *mint;
            match &attempt.fate {
                Fate::Landed(landed) | Fate::Settled(Some(landed)) if landed.result.is_ok() => {
                    if !*filled {
                        *filled = true;
                        let paid = -landed.change - landed.fee as i64;
                        receipts.push(fill(mint, landed, paid, landed.fee)?);
                    }
                }
                Fate::Sent | Fate::Landed(_) => {}
                Fate::Settled(landed) => {
                    let cost = landed.as_ref().map_or(0, |l| l.fee);
                    receipts.push(if *filled {
                        sales.iter_mut().filter(|s| s.mint == mint).for_each(|s| s.reverted = true);
                        Receipt::Reverted { mint, cost }
                    } else if landed.is_some() {
                        Receipt::Failed { mint, cost }
                    } else {
                        Receipt::Expired { mint }
                    });
                    if landed.as_ref().is_some_and(|l| l.result.is_err_and(|code| !USUAL.contains(&code))) {
                        faults.push(format!("the buy of {mint} failed unusually: {}", name(&attempt.signature)));
                    }
                }
            }
        }
        buys.retain(|b| !b.attempt.settled());

        let over = sales.extract_if(.., |sale| {
            sale.attempts.iter().all(Attempt::settled)
                && !buys.iter().any(|b| b.mint == sale.mint)
                && !matches!(sale.standing(*sell_attempts), Standing::Selling)
        });
        for sale in over {
            let mint = sale.mint;
            let cost = sale.attempts.iter().filter_map(Attempt::landed).map(|l| l.fee).sum();
            let standing = sale.standing(*sell_attempts);
            if let Standing::Sold(landed) = standing {
                receipts.push(fill(mint, landed, landed.change + landed.fee as i64, cost)?);
                continue;
            }
            if let Standing::Failed = standing {
                faults.push(format!("{mint} is not sold: {sell_attempts} transactions failed"));
            }
            receipts.push(Receipt::Failed { mint, cost });
        }

        // Each order gets here once.
        let overdue = |since: f64| (before..now).contains(&(since + UNDECIDED_MS));
        for buy in buys.iter().filter(|b| overdue(b.attempt.sent)) {
            faults.push(format!("the buy of {} has no outcome in two minutes", buy.mint));
        }
        let unsold = |sale: &&Sale| !matches!(sale.standing(*sell_attempts), Standing::Sold(_));
        for sale in sales.iter().filter(unsold).filter(|s| overdue(s.ordered)) {
            faults.push(format!("the sale of {} has no outcome in two minutes", sale.mint));
        }
        Ok((receipts, faults))
    }

    /// Takes new orders and signs what is to be sent now: buys once, sales until one lands.
    pub fn send(&mut self, orders: Vec<Tx>, now: f64) -> Vec<Vec<u8>> {
        let age = now - self.asked;
        let mut transactions = Vec::new();
        for order in orders {
            match order {
                Tx::Buy { mint, .. } if age > BUY_FRESH_MS => self.unsent.push(mint),
                Tx::Buy { mint, tokens, limit } => {
                    let (user, program) = (self.wallet.public, self.programs[&mint]);
                    let create = create_ata(user, program, mint);
                    let buy = trade(true, user, mint, program, self.buyback_wallet, tokens, limit);
                    let (attempt, tx) = self.sign(BUY_UNITS, self.settings.fee_lamports, &[create, buy], now);
                    self.buys.push(Buy { mint, attempt, filled: false });
                    transactions.push(tx);
                }
                Tx::Sell { mint, tokens } => {
                    self.sales.push(Sale { mint, tokens, ordered: now, attempts: Vec::new(), reverted: false });
                }
            }
        }
        if age > SALE_FRESH_MS {
            return transactions;
        }
        let resend_ms = if self.watched { UNSEEN_MS } else { UNCONFIRMED_MS };
        let mut sales = std::mem::take(&mut self.sales);
        for sale in &mut sales {
            if !matches!(sale.standing(self.sell_attempts), Standing::Selling) {
                continue;
            }
            let fee = match sale.attempts.last() {
                None => self.settings.fee_lamports,
                Some(failed) if failed.landed().is_some() => failed.fee,
                Some(lost) if now - lost.sent >= resend_ms => (lost.fee * 2).min(self.settings.max_fee_lamports),
                Some(_) => continue,
            };
            let (user, mint, program) = (self.wallet.public, sale.mint, self.programs[&sale.mint]);
            let mut instructions = vec![trade(false, user, mint, program, self.buyback_wallet, sale.tokens, 0)];
            // Anyone can send tokens to the account; closing it then fails the sale with it.
            if sale.attempts.iter().all(|a| a.landed().is_none()) {
                instructions.push(close_ata(user, program, mint));
            }
            let (attempt, tx) = self.sign(SELL_UNITS, fee, &instructions, now);
            sale.attempts.push(attempt);
            transactions.push(tx);
        }
        self.sales = sales;
        transactions
    }

    fn sign(&mut self, units: u32, fee: u64, instructions: &[Instruction], now: f64) -> (Attempt, Vec<u8>) {
        self.signed += 1;
        // Equal transactions on one blockhash would be one to the chain: the limit of loaded
        // bytes sets them apart at no cost.
        let budget = compute_budget(units, fee * 1_000_000 / units as u64, LOADED - self.signed % 1024);
        let (tx, signature) = sign(&self.wallet, &[&budget, instructions].concat(), self.blockhash.hash);
        let last_valid_block_height = self.blockhash.last_valid_block_height;
        (Attempt { signature, sent: now, fee, last_valid_block_height, fate: Fate::Sent }, tx)
    }
}

fn name(signature: &Signature) -> String {
    bs58::encode(signature).into_string()
}

fn fill(mint: Key, landed: &Landed, lamports: i64, cost: u64) -> Result<Receipt, BoxError> {
    let signature = || name(&landed.signature);
    let trade = landed.trades.iter().find(|t| t.mint == mint);
    let trade = trade.ok_or_else(|| format!("no trade of {mint} in {}", signature()))?;
    let lamports = u64::try_from(lamports).map_err(|_| format!("{lamports} lamports for {mint} in {}", signature()))?;
    Ok(Receipt::Filled { mint, tokens: trade.tokens, sol: trade.sol, lamports, cost })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::event::{Place, Trade};
    use crate::pump::curve::Reserves;
    use crate::rpc::Status;
    use crate::solana::tests::keypair;
    use crate::solana::TOKEN_2022;

    const MINT: Key = Key([1; 32]);
    const BUYBACK: Key = Key([2; 32]);
    const BUY: Tx = Tx::Buy { mint: MINT, tokens: 7, limit: 900 };
    const SELL: Tx = Tx::Sell { mint: MINT, tokens: 7 };
    const FEE: u64 = 5100;
    /// The last height of the first blockhash.
    const HEIGHT: u64 = 150;

    fn trader() -> Trader {
        let settings = Settings { fee_lamports: 1000, max_fee_lamports: 3000 };
        let blockhash = Blockhash { hash: [0; 32], last_valid_block_height: HEIGHT };
        let mut trader = Trader::new(settings, 3, keypair(), BUYBACK, blockhash, 0.0);
        trader.watched = true;
        trader.created(MINT, TOKEN_2022);
        trader
    }

    /// The transactions sent for `orders` at `now`.
    fn send(trader: &mut Trader, orders: &[Tx], now: f64) -> Vec<Vec<u8>> {
        trader.send(orders.to_vec(), now)
    }

    /// The signature of the only transaction sent.
    fn sent(trader: &mut Trader, orders: &[Tx], now: f64) -> Signature {
        let [tx] = &send(trader, orders, now)[..] else { panic!("not one transaction") };
        tx[1..65].try_into().unwrap()
    }

    /// Our sale as the transaction number `signed`.
    fn sale(signed: u32, fee: u64, close: bool) -> Vec<u8> {
        let wallet = keypair();
        let mut instructions =
            compute_budget(SELL_UNITS, fee * 1_000_000 / SELL_UNITS as u64, LOADED - signed).to_vec();
        instructions.push(trade(false, wallet.public, MINT, TOKEN_2022, BUYBACK, 7, 0));
        if close {
            instructions.push(close_ata(wallet.public, TOKEN_2022, MINT));
        }
        sign(&wallet, &instructions, [0; 32]).0
    }

    /// A transaction in slot 10 that moved `change` lamports besides its fee.
    fn landed(signature: Signature, result: Result<(), Option<u32>>, change: i64) -> Landed {
        let trade = Trade {
            mint: MINT,
            wallet: keypair().public,
            buy: change < 0,
            tokens: 7,
            sol: 800,
            reserves: Reserves::FRESH,
            place: Place { slot: 10, tx: 0 },
            time: 0.0,
        };
        let trades = if result.is_ok() { vec![trade] } else { Vec::new() };
        Landed { signature, slot: 10, result, fee: FEE, change: change - FEE as i64, trades }
    }

    fn bought(signature: Signature) -> Landed {
        landed(signature, Ok(()), -880)
    }

    fn failed(signature: Signature, code: u32) -> Landed {
        landed(signature, Err(Some(code)), 0)
    }

    const CONFIRMED: Option<Status> = Some(Status { slot: 10, confirmation_status: Confirmation::Confirmed });

    /// Tells that the chain is at slot 500 and the given height and that a node at `slot` answers
    /// `status` for every pending signature.
    fn check(trader: &mut Trader, block_height: u64, slot: u64, status: Option<Status>) -> Vec<Signature> {
        let signatures = trader.pending();
        let statuses = Statuses { slot, statuses: vec![status; signatures.len()] };
        trader.check(&EpochInfo { absolute_slot: 500, block_height }, &signatures, &statuses)
    }

    /// Receipts of a trader without a reason to stop.
    fn settle(trader: &mut Trader) -> Vec<Receipt> {
        let (receipts, faults) = trader.settle(1.0).unwrap();
        assert_eq!(faults, [""; 0]);
        receipts
    }

    const FILLED: Receipt = Receipt::Filled { mint: MINT, tokens: 7, sol: 800, lamports: 880, cost: FEE };
    const EXPIRED: Receipt = Receipt::Expired { mint: MINT };

    fn sold(cost: u64) -> Receipt {
        Receipt::Filled { mint: MINT, tokens: 7, sol: 800, lamports: 790, cost }
    }

    fn gone(cost: u64) -> Receipt {
        Receipt::Failed { mint: MINT, cost }
    }

    fn reverted(cost: u64) -> Receipt {
        Receipt::Reverted { mint: MINT, cost }
    }

    #[test]
    fn a_buy_is_filled_as_soon_as_seen_and_watched_until_confirmed() {
        let mut trader = trader();
        let buy = sent(&mut trader, &[BUY], 0.0);
        assert_eq!(settle(&mut trader), []);
        trader.landed(bought(buy), false);
        assert_eq!(settle(&mut trader), [FILLED]);
        assert_eq!(settle(&mut trader), []);
        assert!(!trader.idle());
        assert_eq!(check(&mut trader, 100, 500, CONFIRMED), [[0; 64]; 0]);
        assert_eq!(settle(&mut trader), []);
        assert!(trader.idle());
        assert_eq!(send(&mut trader, &[], 5000.0), [[0; 0]; 0]);
    }

    #[test]
    fn a_failed_buy_is_told_only_when_confirmed() {
        for (code, usual) in [(6002, true), (6005, true), (6021, false), (6057, false)] {
            let mut trader = trader();
            let buy = sent(&mut trader, &[BUY], 0.0);
            trader.landed(failed(buy, code), false);
            assert_eq!(settle(&mut trader), []);
            check(&mut trader, 100, 500, CONFIRMED);
            let (receipts, faults) = trader.settle(1.0).unwrap();
            assert_eq!(receipts, [gone(FEE)]);
            assert_eq!(faults.is_empty(), usual, "{code}");
            assert!(trader.idle());
        }
    }

    #[test]
    fn a_failed_buy_that_lands_again_in_another_block_is_filled() {
        let mut trader = trader();
        let buy = sent(&mut trader, &[BUY], 0.0);
        trader.landed(failed(buy, 6002), false);
        trader.landed(bought(buy), false);
        assert_eq!(settle(&mut trader), [FILLED]);
    }

    #[test]
    fn a_buy_expires_only_by_a_node_that_has_seen_all_blocks_to_take_it() {
        let mut trader = trader();
        sent(&mut trader, &[BUY], 0.0);
        let processed = Some(Status { slot: 10, confirmation_status: Confirmation::Processed });
        for (height, slot, status) in [(HEIGHT, 500, None), (HEIGHT + 1, 499, None), (HEIGHT + 1, 500, processed)] {
            check(&mut trader, height, slot, status);
            assert_eq!(settle(&mut trader), []);
        }
        check(&mut trader, HEIGHT + 1, 500, None);
        assert_eq!(settle(&mut trader), [EXPIRED]);
        assert!(trader.idle());
    }

    #[test]
    fn a_filled_buy_whose_block_was_dropped_is_reverted() {
        let filled = || {
            let mut trader = trader();
            let buy = sent(&mut trader, &[BUY], 0.0);
            trader.landed(bought(buy), false);
            assert_eq!(settle(&mut trader), [FILLED]);
            (trader, buy)
        };
        let (mut trader, _) = filled();
        check(&mut trader, HEIGHT + 1, 500, None);
        assert_eq!(settle(&mut trader), [reverted(0)]);
        assert!(trader.idle());

        let (mut trader, buy) = filled();
        trader.landed(failed(buy, 6002), true);
        assert_eq!(settle(&mut trader), [reverted(FEE)]);
        assert!(trader.idle());
    }

    #[test]
    fn a_sale_of_a_reverted_buy_ends_without_a_fault() {
        let mut trader = trader();
        let buy = sent(&mut trader, &[BUY], 0.0);
        trader.landed(bought(buy), false);
        assert_eq!(settle(&mut trader), [FILLED]);
        let sale = sent(&mut trader, &[SELL], 100.0);
        trader.landed(failed(sale, 3012), true);
        assert_eq!(settle(&mut trader), []);
        sent(&mut trader, &[], 200.0);
        check(&mut trader, HEIGHT + 1, 500, None);
        assert_eq!(settle(&mut trader), [reverted(0), gone(FEE)]);
        assert!(trader.idle());
    }

    #[test]
    fn a_lost_sale_is_signed_anew_with_a_higher_fee_up_to_the_limit() {
        let mut trader = trader();
        assert_eq!(send(&mut trader, &[SELL], 0.0), [sale(1, 1000, true)]);
        assert_eq!(send(&mut trader, &[], 1599.0), [[0; 0]; 0]);
        assert_eq!(send(&mut trader, &[], 1600.0), [sale(2, 2000, true)]);
        assert_eq!(send(&mut trader, &[], 3200.0), [sale(3, 3000, true)]);
        trader.watched = false;
        assert_eq!(send(&mut trader, &[], 8199.0), [[0; 0]; 0]);
        assert_eq!(send(&mut trader, &[], 8200.0), [sale(4, 3000, true)]);
    }

    #[test]
    fn a_sale_failed_by_dust_is_signed_anew_at_once_without_closing_the_account() {
        let mut trader = trader();
        let first = sent(&mut trader, &[SELL], 0.0);
        trader.landed(failed(first, 11), false);
        assert_eq!(send(&mut trader, &[], 1.0), [sale(2, 1000, false)]);
        assert_eq!(send(&mut trader, &[], 2.0), [[0; 0]; 0]);
    }

    #[test]
    fn a_sale_has_one_receipt_when_its_transactions_and_the_buy_are_settled() {
        let mut trader = trader();
        let buy = sent(&mut trader, &[BUY], 0.0);
        trader.landed(bought(buy), false);
        assert_eq!(settle(&mut trader), [FILLED]);
        let first = sent(&mut trader, &[SELL], 0.0);
        let second = sent(&mut trader, &[], 1600.0);
        trader.landed(landed(first, Ok(()), 790), true);
        assert_eq!(send(&mut trader, &[], 9000.0), [[0; 0]; 0]);
        assert_eq!(settle(&mut trader), []);
        trader.landed(failed(second, 3012), true);
        assert_eq!(settle(&mut trader), []);
        trader.landed(bought(buy), true);
        assert_eq!(settle(&mut trader), [sold(2 * FEE)]);
        assert!(trader.idle());
    }

    #[test]
    fn a_sale_whose_block_was_dropped_is_signed_anew() {
        let mut trader = trader();
        let first = sent(&mut trader, &[SELL], 0.0);
        trader.landed(landed(first, Ok(()), 790), false);
        assert_eq!(send(&mut trader, &[], 9000.0), [[0; 0]; 0]);
        check(&mut trader, HEIGHT + 1, 500, None);
        assert_eq!(settle(&mut trader), []);
        assert_eq!(send(&mut trader, &[], 9000.0), [sale(2, 2000, true)]);
    }

    #[test]
    fn a_sale_on_a_complete_curve_is_not_repeated() {
        let mut trader = trader();
        let first = sent(&mut trader, &[SELL], 0.0);
        trader.landed(failed(first, 6005), false);
        assert_eq!(send(&mut trader, &[], 9000.0), [[0; 0]; 0]);
        assert_eq!(settle(&mut trader), []);
        check(&mut trader, 100, 500, CONFIRMED);
        assert_eq!(settle(&mut trader), [gone(FEE)]);
    }

    #[test]
    fn a_sale_that_keeps_failing_stops_trading() {
        let mut trader = trader();
        for orders in [&[SELL][..], &[], &[]] {
            let sale = sent(&mut trader, orders, 0.0);
            trader.landed(failed(sale, 6057), false);
        }
        assert_eq!(send(&mut trader, &[], 9000.0), [[0; 0]; 0]);
        check(&mut trader, 100, 500, CONFIRMED);
        let (receipts, faults) = trader.settle(1.0).unwrap();
        assert_eq!(receipts, [gone(3 * FEE)]);
        assert_eq!(faults.len(), 1);
        assert!(trader.idle());
    }

    #[test]
    fn an_outcome_told_by_both_the_feed_and_the_node_counts_once() {
        for feed_first in [true, false] {
            let mut trader = trader();
            let buy = sent(&mut trader, &[BUY], 0.0);
            if feed_first {
                trader.landed(bought(buy), false);
            }
            trader.landed(bought(buy), true);
            assert_eq!(settle(&mut trader), [FILLED]);
            trader.landed(bought(buy), false);
            trader.landed(bought(buy), true);
            assert_eq!(settle(&mut trader), []);
            assert!(trader.idle());
        }
    }

    #[test]
    fn a_confirmed_transaction_is_asked_for_unless_the_feed_showed_it_in_that_slot() {
        let mut trader = trader();
        let buy = sent(&mut trader, &[BUY], 0.0);
        assert_eq!(check(&mut trader, 100, 500, CONFIRMED), [buy]);
        assert_eq!(settle(&mut trader), []);
        trader.landed(Landed { slot: 9, ..bought(buy) }, false);
        assert_eq!(check(&mut trader, 100, 500, CONFIRMED), [buy]);
        assert!(!trader.pending().is_empty());
        trader.landed(bought(buy), false);
        assert_eq!(check(&mut trader, 100, 500, CONFIRMED), [[0; 64]; 0]);
        assert!(trader.pending().is_empty());
    }

    #[test]
    fn without_a_fresh_blockhash_a_buy_is_not_sent_and_a_sale_waits() {
        let mut trader = trader();
        assert_eq!(send(&mut trader, &[BUY, SELL], 25_001.0), [[0; 0]; 0]);
        assert_eq!(settle(&mut trader), [EXPIRED]);
        trader.renew(Blockhash { hash: [0; 32], last_valid_block_height: HEIGHT }, 30_000.0);
        assert_eq!(send(&mut trader, &[BUY], 40_001.0), [sale(1, 1000, true)]);
        assert_eq!(settle(&mut trader), [EXPIRED]);
    }

    #[test]
    fn an_order_without_an_outcome_stops_trading_once_and_is_still_waited_for() {
        for order in [BUY, SELL] {
            let mut trader = trader();
            sent(&mut trader, &[order], 0.0);
            let mut faults = |now| trader.settle(now).unwrap().1.len();
            assert_eq!([119_999.0, 120_000.0, 120_001.0, 120_002.0].map(&mut faults), [0, 0, 1, 0]);
            assert!(!trader.idle());
        }
    }
}
